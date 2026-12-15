mod hydrate;
mod render;
mod store;

use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use metis_tui_protocol::{BodyRef, Durability, WireEnvelope};
use metis_tui_render::{ColorCapability, StyledRow};
use metis_tui_visual::{
    CellDimensions, ImageCellSize, ImageDecodeLimits, ImageDimensions, ImageFormatKind,
    parse_image_dimensions, transcode_to_png,
};
use metis_tui_widgets::{
    BashExecutionCard, CompactToolCard, ThinkingDisplayMode, ToolDiffPayload,
};
use serde_json::Value;

pub use store::DocStore;

pub const DEFAULT_DOC_BUDGET_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CONCURRENT_PAGE_REQUESTS: usize = 2;
pub const DEFAULT_OVERSCAN_ENTRIES: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    User,
    Assistant,
    ToolCall,
    ToolResult,
    Compaction,
    BranchSummary,
    Bash,
    Custom(String),
    Notice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCardData {
    pub card: CompactToolCard,
    pub body_ref: Option<BodyRef>,
    pub fetched_text: Option<String>,
}

impl ToolCardData {
    pub(crate) fn accounted_bytes(&self) -> usize {
        self.card.tool_call_id.capacity()
            + self.card.parent_tool_call_id.as_ref().map_or(0, String::capacity)
            + self.card.group_id.as_ref().map_or(0, String::capacity)
            + self.card.tool_name.capacity()
            + self.card.args_summary.as_ref().map_or(0, String::capacity)
            + self.card.tool_summary.as_ref().map_or(0, String::capacity)
            + self.card.codemode_script.as_ref().map_or(0, String::capacity)
            + self.card.codemode_groups.iter().map(|g| {
                g.id.capacity()
                    + g.summary.capacity()
                    + g.parent_group_id.as_ref().map_or(0, String::capacity)
                    + g.error.as_ref().map_or(0, String::capacity)
                    + 32
            }).sum::<usize>()
            + self.card.output_preview.capacity()
            + self.card.language.as_ref().map_or(0, String::capacity)
            + self
                .card
                .custom_rendered_lines
                .as_ref()
                .map_or(0, |v| v.iter().map(String::capacity).sum::<usize>())
            + self.fetched_text.as_ref().map_or(0, String::capacity)
            + match &self.card.diff {
                Some(ToolDiffPayload::BeforeAfter { old, new, .. }) => old.capacity() + new.capacity(),
                Some(ToolDiffPayload::Unified { diff, .. }) => diff.capacity(),
                None => 0,
            }
            + 160
    }

    pub(crate) fn to_render_card(&self) -> CompactToolCard {
        let mut out = self.card.clone();
        if let Some(fetched) = &self.fetched_text {
            out.output_preview = fetched.clone();
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentBlock {
    pub part_id: String,
    pub block_kind: String,
    pub text: String,
    pub next_byte_offset: u64,
}

impl ContentBlock {
    fn accounted_bytes(&self) -> usize {
        self.part_id.capacity() + self.block_kind.capacity() + self.text.capacity() + 64
    }
}

#[derive(Debug, Clone)]
pub struct EntryImage {
    pub image_id: u32,
    pub generation: u64,
    pub mime_type: String,
    pub path: Option<String>,
    pub png_bytes: Option<Arc<Vec<u8>>>,
    pub dims: Option<ImageDimensions>,
    pub accounted_bytes: usize,
}

impl EntryImage {
    pub fn from_raw(
        image_id: u32,
        mime_type: String,
        path: Option<String>,
        raw_bytes: Option<&[u8]>,
    ) -> Self {
        let limits = ImageDecodeLimits::default();
        let hint = ImageFormatKind::from_mime(&mime_type);
        let (png_bytes, dims): (Option<Arc<Vec<u8>>>, Option<ImageDimensions>) = match raw_bytes {
            Some(raw) if !raw.is_empty() => {
                if let Ok((png, d)) = transcode_to_png(raw, hint, &limits) {
                    (Some(Arc::new(png)), Some(d))
                } else {
                    (None, parse_image_dimensions(raw, hint).map(|(_, d)| d))
                }
            }
            _ => (None, None),
        };
        let png_len = png_bytes.as_ref().map_or(0, |b| b.len());
        let decoded = dims.map_or(0, |d| d.decoded_rgba_bytes().min(usize::MAX as u64) as usize);
        let accounted_bytes = png_len.saturating_add(decoded).saturating_add(128);
        Self {
            image_id,
            generation: 1,
            mime_type,
            path,
            png_bytes,
            dims,
            accounted_bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThinkingRunClock {
    pub started_at: Option<Instant>,
    pub ended_at: Option<Instant>,
    pub duration_ms: Option<u64>,
    pub folded_on_end: bool,
}

impl ThinkingRunClock {
    pub fn active(now: Instant) -> Self {
        Self {
            started_at: Some(now),
            ended_at: None,
            duration_ms: None,
            folded_on_end: false,
        }
    }

    pub fn is_open(&self) -> bool {
        self.started_at.is_some() && self.ended_at.is_none()
    }

    pub fn elapsed_ms(&self, now: Instant) -> Option<u64> {
        if let Some(ms) = self.duration_ms {
            return Some(ms);
        }
        self.started_at
            .map(|start| self.ended_at.unwrap_or(now).saturating_duration_since(start).as_millis() as u64)
    }

    pub fn close(&mut self, now: Instant) -> bool {
        if self.ended_at.is_some() {
            return false;
        }
        self.ended_at = Some(now);
        if let Some(start) = self.started_at {
            self.duration_ms = Some(now.saturating_duration_since(start).as_millis() as u64);
        }
        true
    }
}

#[derive(Debug, Clone)]
pub struct HydratedBody {
    pub blocks: Vec<ContentBlock>,
    pub images: Vec<EntryImage>,
    pub tool_card: Option<ToolCardData>,
    pub child_tools: Vec<ToolCardData>,
    pub bash_card: Option<BashExecutionCard>,
    pub custom_payload: Option<Value>,
    pub custom_rendered_lines: Option<Vec<String>>,
    pub fetched_body: Option<String>,
    pub stop_reason: Option<String>,
    pub error_message: Option<String>,
    pub thinking_runs: Vec<ThinkingRunClock>,
    pub accounted_bytes: usize,
}

impl HydratedBody {
    pub(crate) fn empty() -> Self {
        Self {
            blocks: Vec::new(),
            images: Vec::new(),
            tool_card: None,
            child_tools: Vec::new(),
            bash_card: None,
            custom_payload: None,
            custom_rendered_lines: None,
            fetched_body: None,
            stop_reason: None,
            error_message: None,
            thinking_runs: Vec::new(),
            accounted_bytes: 64,
        }
    }

    pub fn recompute_bytes(&mut self) -> usize {
        let mut total = 64usize;
        for b in &self.blocks {
            total += b.accounted_bytes();
        }
        for img in &self.images {
            total += img.accounted_bytes;
        }
        if let Some(card) = &self.tool_card {
            total += card.accounted_bytes();
        }
        for child in &self.child_tools {
            total += child.accounted_bytes();
        }
        if let Some(bash) = &self.bash_card {
            total += bash.command.capacity() + bash.output.capacity() + 96;
        }
        if let Some(lines) = &self.custom_rendered_lines {
            total += lines.iter().map(String::capacity).sum::<usize>() + lines.len() * 24;
        }
        if let Some(fetched) = &self.fetched_body {
            total += fetched.capacity();
        }
        self.accounted_bytes = total;
        total
    }
}

#[derive(Debug, Clone)]
pub struct RenderedImagePlacement {
    pub image_id: u32,
    pub generation: u64,
    pub local_start_row: usize,
    pub cell_size: ImageCellSize,
    pub dims: ImageDimensions,
    pub png_bytes: Arc<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct ViewportImagePlacement {
    pub image_id: u32,
    pub generation: u64,
    pub abs_start_row: usize,
    pub cell_size: ImageCellSize,
    pub dims: ImageDimensions,
    pub png_bytes: Arc<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingRunRenderMeta {
    pub run_index: usize,
    pub local_start_row: usize,
    pub local_end_row: usize,
    pub mode: ThinkingDisplayMode,
    pub body_rows: usize,
    pub is_active: bool,
    pub displayed_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptClickTarget {
    Thinking { run_index: usize },
    GoalJudgeSummary,
    ToggleEntry,
    ExplorationMember(String),
    CodemodeScript,
    CodemodeOutput,
    CodemodeEarlierCalls,
    CodemodeChild(String),
}

impl TranscriptClickTarget {
    pub fn custom_type_label(&self) -> &'static str {
        match self {
            Self::Thinking { .. } => "thinking",
            Self::GoalJudgeSummary => "goal-judge-summary",
            Self::ToggleEntry => "collapsible",
            Self::ExplorationMember(_) => "exploration-member",
            Self::CodemodeScript => "codemode-script",
            Self::CodemodeOutput => "codemode-output",
            Self::CodemodeEarlierCalls => "codemode-earlier-calls",
            Self::CodemodeChild(_) => "codemode-child",
        }
    }

    pub fn run_index(&self) -> usize {
        match self {
            Self::Thinking { run_index } => *run_index,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalClickRegion {
    pub local_start_row: usize,
    pub local_end_row: usize,
    pub target: TranscriptClickTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryRenderKey {
    pub width: u16,
    pub tools_expanded: bool,
    pub thinking_state_hash: u64,
    pub kitty_graphics: bool,
    pub cell_dims: CellDimensions,
    pub is_live: bool,
    pub separator_before: bool,
    pub local_expanded: bool,
    pub exploration_hash: u64,
    pub sub_expansion_hash: u64,
    pub color_cap: ColorCapability,
}

#[derive(Debug, Clone)]
pub struct RenderedEntryCache {
    pub key: EntryRenderKey,
    pub thinking_runs: Vec<ThinkingRunRenderMeta>,
    pub click_regions: Vec<LocalClickRegion>,
    pub rows: Vec<StyledRow>,
    pub images: Vec<RenderedImagePlacement>,
    pub accounted_bytes: usize,
}

impl RenderedEntryCache {
    pub(crate) fn new(
        key: EntryRenderKey,
        thinking_runs: Vec<ThinkingRunRenderMeta>,
        click_regions: Vec<LocalClickRegion>,
        rows: Vec<StyledRow>,
        images: Vec<RenderedImagePlacement>,
    ) -> Self {
        let accounted_bytes = render::estimate_rows_bytes(&rows)
            + images.len() * 96
            + thinking_runs.len() * 48
            + click_regions.len() * 48;
        Self {
            key,
            thinking_runs,
            click_regions,
            rows,
            images,
            accounted_bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DocEntry {
    pub id: String,
    pub live_id: Option<String>,
    pub parent_id: Option<String>,
    pub kind: EntryKind,
    pub timestamp: String,
    pub durability: Option<Durability>,
    pub raw_bytes: u64,
    pub oversized: bool,
    pub truncated: bool,
    pub body_ref: Option<BodyRef>,
    pub image_rehydration_exhausted: bool,
    pub last_touch: u64,
    pub estimated_rows: usize,
    pub is_live: bool,
    pub cached_prompt_preview: Option<String>,
    pub hydrated: Option<HydratedBody>,
    pub rendered: Option<RenderedEntryCache>,
}

impl DocEntry {
    pub fn is_dehydrated(&self) -> bool {
        self.hydrated.is_none()
    }

    pub fn has_pending_image_rehydration(&self) -> bool {
        !self.image_rehydration_exhausted
            && self.durability.is_some()
            && self.body_ref.is_some()
            && self
                .hydrated
                .as_ref()
                .is_some_and(|h| h.images.iter().any(|img| img.png_bytes.is_none()))
    }

    pub fn cached_bytes(&self) -> usize {
        self.hydrated.as_ref().map_or(0, |h| h.accounted_bytes)
            + self.rendered.as_ref().map_or(0, |r| r.accounted_bytes)
    }

    pub fn row_count(&self) -> usize {
        self.rendered
            .as_ref()
            .map_or(self.estimated_rows, |r| r.rows.len())
    }

    pub fn first_user_line(&self) -> Option<String> {
        if self.kind != EntryKind::User {
            return None;
        }
        if let Some(body) = self.hydrated.as_ref() {
            let mut parts = Vec::new();
            for block in &body.blocks {
                for line in block.text.lines() {
                    let t = line.trim();
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
            if !parts.is_empty() {
                return Some(parts.join(" "));
            }
        }
        self.cached_prompt_preview.clone()
    }

    pub fn is_skill_user_entry(&self) -> bool {
        if self.kind != EntryKind::User {
            return false;
        }
        self.hydrated.as_ref().is_some_and(|b| {
            b.blocks
                .iter()
                .any(|blk| blk.text.contains("<skill ") || blk.text.contains("<skill>"))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollAnchor {
    pub entry_id: String,
    pub row_offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageDirection {
    Initial,
    Before,
    After,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InflightPageRequest {
    pub direction: PageDirection,
    pub viewport_generation: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PageApplyOutcome {
    Applied {
        added_entries: usize,
        drained_live_events: Vec<WireEnvelope>,
    },
    IgnoredObsoleteGeneration,
    StaleNeedReopen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickableTranscriptCard {
    pub entry_id: String,
    pub custom_type: String,
    pub run_index: usize,
    pub start_row_in_viewport: usize,
    pub end_row_in_viewport: usize,
    pub target: TranscriptClickTarget,
}

#[derive(Debug, Clone)]
pub struct PreparedViewport {
    pub total_rows: usize,
    pub scroll_top: usize,
    pub visible_entry_range: Range<usize>,
    pub sticky_prompt: Option<String>,
    pub sticky_prompt_entry_id: Option<String>,
    pub images: Vec<ViewportImagePlacement>,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
}

#[derive(Debug, Clone)]
pub struct RenderedTranscriptView {
    pub rows: Vec<StyledRow>,
    pub total_rows: usize,
    pub scroll_top: usize,
    pub visible_entry_range: Range<usize>,
    pub sticky_prompt: Option<String>,
    pub sticky_prompt_entry_id: Option<String>,
    pub images: Vec<ViewportImagePlacement>,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_protocol::{
        BlockDeltaPayload, EntryLinkPayload, HistoryItem, HistoryPagePayload, HistoryViewKind,
        SnapshotKey, ToolPhase, ToolPreviewPayload, ToolStartedPayload,
    };
    use metis_tui_render::Theme;
    use serde_json::json;

    fn sample_snapshot(leaf: &str) -> SnapshotKey {
        SnapshotKey {
            connection_id: "conn-1".into(),
            session_id: "sess-1".into(),
            store_generation: 1,
            branch_view_epoch: 1,
            snapshot_leaf_id: Some(leaf.into()),
            view_kind: HistoryViewKind::Chat,
            projection_rev: 1,
        }
    }

    fn make_history_item(id: &str, role: &str, text: &str) -> HistoryItem {
        HistoryItem {
            entry_id: id.into(),
            parent_id: None,
            entry_type: "message".into(),
            role: Some(role.into()),
            timestamp: "2026-01-01T00:00:00Z".into(),
            custom_type: None,
            tool_call_id: None,
            parent_tool_call_id: None,
            group_key: None,
            preview_text: Some(text.into()),
            truncated: false,
            oversized: false,
            raw_bytes: text.len() as u64,
            body_ref: Some(BodyRef {
                entry_id: id.into(),
                block_id: None,
                total_bytes: text.len() as u64,
                mime_type: None,
            }),
            body: Some(json!({
                "id": id,
                "type": "message",
                "message": { "role": role, "content": text }
            })),
        }
    }

    #[test]
    fn lru_eviction_drops_offscreen_bodies_and_rendered_rows_together_under_tight_budget() {
        let theme = Theme::metis_default();
        let mut store = DocStore::new(12 * 1024);
        let items: Vec<HistoryItem> = (0..40)
            .map(|i| make_history_item(&format!("e{i:03}"), "assistant", &"payload word ".repeat(30)))
            .collect();
        let req_id = "open-1".to_string();
        let generation = store.register_page_request(req_id.clone(), PageDirection::Initial);
        let outcome = store.apply_history_page(
            Some(&req_id),
            HistoryPagePayload {
                snapshot: sample_snapshot("e039"),
                items,
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );
        assert!(matches!(outcome, PageApplyOutcome::Applied { added_entries: 40, .. }));

        let view = store.build_viewport(80, 12, &theme, false, ThinkingDisplayMode::Hidden);
        assert!(store.eviction_count() > 0, "must evict offscreen entries under tight budget");
        assert!(
            store.cached_bytes() <= store.max_budget_bytes() + 16 * 1024,
            "cached bytes should stay bounded near viewport working set"
        );
        assert!(store.entries()[0].is_dehydrated());
        assert!(store.entries()[0].rendered.is_none());
        let evicted_est_rows = store.entries()[0].estimated_rows;
        let evictions_after_first = store.eviction_count();
        let tail_idx = view.visible_entry_range.end - 1;
        assert!(!store.entries()[tail_idx].is_dehydrated());

        for _ in 0..5 {
            let _ = store.build_viewport(80, 12, &theme, false, ThinkingDisplayMode::Hidden);
            assert!(store.entries()[0].is_dehydrated());
            assert!(store.entries()[0].rendered.is_none());
            assert_eq!(store.entries()[0].estimated_rows, evicted_est_rows);
            assert_eq!(store.eviction_count(), evictions_after_first);
        }

        assert!(store.entries()[0].body_ref.is_some());
        store.jump_to_ratio(0.0, 12);
        let (needed, _) = store.take_needed_rehydrations(12, 4);
        assert!(needed.iter().any(|(_, id)| id == "e000"));
        assert!(
            !store
                .take_needed_rehydrations(12, 4)
                .0
                .iter()
                .any(|(_, id)| id == "e000")
        );
        store.apply_body_part(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "e000".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: 28,
            text: Some("Recovered body for entry 000".into()),
            blob_id: None,
            eof: true,
            truncated: false,
        });
        assert!(!store.entries()[0].is_dehydrated());
        let recovered_view = store.build_viewport(80, 12, &theme, false, ThinkingDisplayMode::Hidden);
        let rendered_text: String = recovered_view
            .rows
            .iter()
            .map(|r| r.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered_text.contains("Recovered body for entry 000"));
        assert!(!rendered_text.contains("[e000 dehydrated"));
    }

    #[test]
    fn scroll_anchor_stays_stable_across_prepend_and_width_resize() {
        let theme = Theme::metis_default();
        let mut store = DocStore::default();

        let tail_items: Vec<HistoryItem> = (50..60)
            .map(|i| {
                make_history_item(
                    &format!("e{i:03}"),
                    "assistant",
                    &format!("Entry {i} with enough prose words to wrap across multiple rows on narrow screens."),
                )
            })
            .collect();
        let r1 = "r-open".to_string();
        let g1 = store.register_page_request(r1.clone(), PageDirection::Initial);
        store.apply_history_page(
            Some(&r1),
            HistoryPagePayload {
                snapshot: sample_snapshot("e059"),
                items: tail_items,
                older_cursor: Some("cur-49".into()),
                newer_cursor: None,
                has_more_older: true,
                has_more_newer: false,
                high_water_seq: 10,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: g1,
            },
        );
        let _ = store.build_viewport(80, 10, &theme, false, ThinkingDisplayMode::Hidden);
        store.scroll_by(-12, 10);
        assert!(!store.follow_tail());
        let anchor_before = store.anchor().cloned().expect("must have content-relative anchor");
        let view_before = store.build_viewport(80, 10, &theme, false, ThinkingDisplayMode::Hidden);
        let top_text_before = view_before.rows[0].plain_text();

        let older_items: Vec<HistoryItem> = (30..50)
            .map(|i| make_history_item(&format!("e{i:03}"), "user", &format!("Older prompt {i}")))
            .collect();
        let r2 = "r-before".to_string();
        let g2 = store.register_page_request(r2.clone(), PageDirection::Before);
        store.apply_history_page(
            Some(&r2),
            HistoryPagePayload {
                snapshot: sample_snapshot("e059"),
                items: older_items,
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: true,
                high_water_seq: 10,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: g2,
            },
        );

        let view_after_prepend = store.build_viewport(80, 10, &theme, false, ThinkingDisplayMode::Hidden);
        assert_eq!(store.anchor(), Some(&anchor_before));
        assert!(view_after_prepend.scroll_top > view_before.scroll_top);
        assert_eq!(view_after_prepend.rows[0].plain_text(), top_text_before);

        let _view_after_resize = store.build_viewport(42, 10, &theme, false, ThinkingDisplayMode::Hidden);
        assert_eq!(
            store.anchor().map(|a| a.entry_id.as_str()),
            Some(anchor_before.entry_id.as_str())
        );
    }

    #[test]
    fn entry_link_rebinds_live_entry_and_tool_preview_replaces_snapshot() {
        let mut store = DocStore::default();
        store.apply_block_delta(BlockDeltaPayload {
            run_id: "run-1".into(),
            live_id: "live-msg-1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "Hello ".into(),
        });
        store.apply_block_delta(BlockDeltaPayload {
            run_id: "run-1".into(),
            live_id: "live-msg-1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 6,
            delta: "Metis".into(),
        });
        store.apply_entry_link(EntryLinkPayload {
            live_id: Some("live-msg-1".into()),
            entry_id: "persisted-001".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: Durability::Written,
            snapshot_leaf_id: Some("persisted-001".into()),
            store_generation: 2,
            user_text: None,
        });
        assert!(store.get_entry("persisted-001").is_some());
        assert!(store.get_entry("live-msg-1").is_none());

        store.apply_tool_started(ToolStartedPayload {
            run_id: "run-1".into(),
            live_id: "tc-parent".into(),
            tool_call_id: "tc-parent".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "codemode".into(),
            phase: ToolPhase::ArgsReceived,
            args_summary: Some("script.ts".into()),
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        });
        store.apply_tool_preview(ToolPreviewPayload {
            run_id: "run-1".into(),
            live_id: "tc-parent".into(),
            tool_call_id: "tc-parent".into(),
            parent_tool_call_id: None,
            replace: true,
            preview_text: "first snapshot".into(),
            truncated: false,
            body_ref: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        store.apply_tool_preview(ToolPreviewPayload {
            run_id: "run-1".into(),
            live_id: "tc-parent".into(),
            tool_call_id: "tc-parent".into(),
            parent_tool_call_id: None,
            replace: true,
            preview_text: "replaced snapshot".into(),
            truncated: false,
            body_ref: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        store.apply_tool_started(ToolStartedPayload {
            run_id: "run-1".into(),
            live_id: "tc-child".into(),
            tool_call_id: "tc-child".into(),
            parent_tool_call_id: Some("tc-parent".into()),
            group_id: None,
            tool_name: "read".into(),
            phase: ToolPhase::Executing,
            args_summary: None,
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        });
        let parent = store.get_entry("tc-parent").expect("parent tool entry");
        let hydrated = parent.hydrated.as_ref().expect("hydrated");
        assert_eq!(
            hydrated.tool_card.as_ref().unwrap().card.codemode_script.as_deref(),
            Some("replaced snapshot")
        );
        assert!(hydrated.tool_card.as_ref().unwrap().card.output_preview.is_empty());
        assert_eq!(hydrated.child_tools.len(), 1);
        assert_eq!(hydrated.child_tools[0].card.tool_name, "read");
    }

    #[test]
    fn viewport_generation_cancels_obsolete_page_responses() {
        let mut store = DocStore::default();
        let req1 = "req-old".to_string();
        let gen1 = store.register_page_request(req1.clone(), PageDirection::Before);
        let cancelled = store.bump_viewport_generation();
        assert_eq!(cancelled, vec![req1.clone()]);

        let res = store.apply_history_page(
            Some(&req1),
            HistoryPagePayload {
                snapshot: sample_snapshot("e001"),
                items: vec![make_history_item("e001", "user", "stale")],
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: gen1,
            },
        );
        assert_eq!(res, PageApplyOutcome::IgnoredObsoleteGeneration);
        assert!(store.is_empty());
    }

    #[test]
    fn row_starts_cache_stays_coherent_across_mutations_and_widths() {
        let mut store = DocStore::default();
        let theme = Theme::metis_default();
        store.apply_block_delta(BlockDeltaPayload {
            run_id: "run-1".into(),
            live_id: "live-mid".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "first line".into(),
        });
        for idx in 0..8 {
            store.push_local_entry(
                format!("e-{idx}"),
                EntryKind::Assistant,
                format!("entry {idx} line 1\nentry {idx} line 2\nentry {idx} line 3"),
                false,
            );
        }
        let v1 = store.build_viewport(40, 6, &theme, false, ThinkingDisplayMode::Hidden);
        store.apply_block_delta(BlockDeltaPayload {
            run_id: "run-1".into(),
            live_id: "live-mid".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 10,
            delta: "\nline 2\nline 3\nline 4\nline 5\nline 6".into(),
        });
        let p2 = store.prepare_viewport(40, 6, &theme, false, ThinkingDisplayMode::Hidden);
        let v2 = store.build_viewport(40, 6, &theme, false, ThinkingDisplayMode::Hidden);
        assert_eq!(p2.total_rows, v2.total_rows);
        assert_eq!(p2.scroll_top, v2.scroll_top);
        assert!(v2.total_rows > v1.total_rows);

        let p3 = store.prepare_viewport(14, 6, &theme, false, ThinkingDisplayMode::Hidden);
        let v3 = store.build_viewport(14, 6, &theme, false, ThinkingDisplayMode::Hidden);
        assert_eq!(p3.total_rows, v3.total_rows);
        assert_eq!(p3.visible_entry_range, v3.visible_entry_range);
    }

    #[test]
    fn late_turn_images_never_corrupt_dehydrated_entry() {
        let theme = Theme::metis_default();
        let mut store = DocStore::new(12 * 1024);
        let items: Vec<HistoryItem> = (0..40)
            .map(|i| make_history_item(&format!("e{i:03}"), "assistant", &"payload word ".repeat(30)))
            .collect();
        let req_id = "open-dehyd".to_string();
        let generation = store.register_page_request(req_id.clone(), PageDirection::Initial);
        let _ = store.apply_history_page(
            Some(&req_id),
            HistoryPagePayload {
                snapshot: sample_snapshot("e039"),
                items,
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );
        let _ = store.build_viewport(80, 12, &theme, false, ThinkingDisplayMode::Hidden);
        assert!(store.entries()[0].is_dehydrated());
        assert!(store.entries()[0].body_ref.is_some());

        let img = EntryImage::from_raw(
            99,
            "image/png".into(),
            Some("/tmp/late.png".into()),
            Some(&[0x89, b'P', b'N', b'G']),
        );
        assert!(!store.apply_loaded_turn_images("e000", vec![img]));
        assert!(store.entries()[0].is_dehydrated());
        assert!(store.entries()[0].body_ref.is_some());

        store.jump_to_ratio(0.0, 12);
        let (needed, _) = store.take_needed_rehydrations(12, 4);
        assert!(needed.iter().any(|(_, id)| id == "e000"));
    }

    #[test]
    fn before_page_reconciles_cross_boundary_tool_call_and_preserves_dump_order() {
        let mut store = DocStore::new(1024 * 1024);
        let result_item = HistoryItem {
            entry_id: "tr-1".into(),
            parent_id: Some("a-1".into()),
            entry_type: "message".into(),
            role: Some("toolResult".into()),
            timestamp: "2026-12-01T00:00:02Z".into(),
            custom_type: None,
            tool_call_id: Some("call-1".into()),
            parent_tool_call_id: None,
            group_key: Some("call-1".into()),
            preview_text: Some("ok".into()),
            body: Some(serde_json::json!({
                "type": "message",
                "id": "tr-1",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call-1",
                    "toolName": "tool",
                    "content": [{ "type": "text", "text": "ok" }]
                }
            })),
            body_ref: None,
            truncated: false,
            oversized: false,
            raw_bytes: 120,
        };
        let r0 = "open-tool".to_string();
        let generation = store.register_page_request(r0.clone(), PageDirection::Initial);
        let _ = store.apply_history_page(
            Some(&r0),
            HistoryPagePayload {
                snapshot: sample_snapshot("tr-1"),
                items: vec![result_item, make_history_item("u-tail", "user", "line-a\nline-b\nline-c")],
                older_cursor: Some("cur-1".into()),
                newer_cursor: None,
                has_more_older: true,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );

        let assistant_item = HistoryItem {
            entry_id: "a-1".into(),
            parent_id: None,
            entry_type: "message".into(),
            role: Some("assistant".into()),
            timestamp: "2026-12-01T00:00:01Z".into(),
            custom_type: None,
            tool_call_id: Some("call-1".into()),
            parent_tool_call_id: None,
            group_key: Some("call-1".into()),
            preview_text: Some("running".into()),
            body: Some(serde_json::json!({
                "type": "message",
                "id": "a-1",
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "before-line" },
                        { "type": "toolCall", "id": "call-1", "name": "bash", "arguments": { "command": "ls" } }
                    ]
                }
            })),
            body_ref: None,
            truncated: false,
            oversized: false,
            raw_bytes: 200,
        };
        let r1 = "before-tool".to_string();
        let _ = store.register_page_request(r1.clone(), PageDirection::Before);
        let _ = store.apply_history_page(
            Some(&r1),
            HistoryPagePayload {
                snapshot: sample_snapshot("tr-1"),
                items: vec![assistant_item],
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );

        let a_entry = store.get_entry("a-1").expect("assistant present");
        assert!(a_entry.hydrated.as_ref().expect("hydrated").child_tools.is_empty());
        let tr_entry = store.get_entry("tr-1").expect("toolResult present");
        let card = &tr_entry.hydrated.as_ref().expect("hydrated").tool_card.as_ref().expect("card").card;
        assert_eq!(card.tool_name, "bash");
        assert_eq!(card.args_summary.as_deref(), Some("ls"));

        assert_eq!(store.plain_transcript_dump(2), "line-b\nline-c");
        assert_eq!(store.plain_transcript_dump(4), "before-line\nline-a\nline-b\nline-c");
    }

    #[test]
    fn codemode_history_hydrates_nested_calls_and_reconciles_script() {
        let mut store = DocStore::default();
        let req = "init-cm".to_string();
        let generation = store.register_page_request(req.clone(), PageDirection::Initial);
        let assistant_item = HistoryItem {
            entry_id: "a-cm".into(),
            parent_id: None,
            entry_type: "message".into(),
            role: Some("assistant".into()),
            timestamp: "2026-12-06T07:00:00Z".into(),
            custom_type: None,
            tool_call_id: None,
            parent_tool_call_id: None,
            group_key: None,
            preview_text: None,
            body: Some(serde_json::json!({
                "type": "message",
                "id": "a-cm",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "toolCall",
                        "id": "call-cm-1",
                        "name": "codemode",
                        "arguments": { "code": "await tools.read({ path: 'README.md', offset: 1, limit: 85 });" }
                    }]
                }
            })),
            body_ref: None,
            truncated: false,
            oversized: false,
            raw_bytes: 200,
        };
        let result_item = HistoryItem {
            entry_id: "tr-cm".into(),
            parent_id: Some("a-cm".into()),
            entry_type: "message".into(),
            role: Some("toolResult".into()),
            timestamp: "2026-12-06T07:00:01Z".into(),
            custom_type: None,
            tool_call_id: Some("call-cm-1".into()),
            parent_tool_call_id: None,
            group_key: Some("call-cm-1".into()),
            preview_text: Some("Script completed\nWall time 0.4 seconds\nOutput:\n{\"raw\":1}".into()),
            body: Some(serde_json::json!({
                "type": "message",
                "id": "tr-cm",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call-cm-1",
                    "toolName": "codemode",
                    "isError": false,
                    "content": [{ "type": "text", "text": "Script completed\nWall time 0.4 seconds\nOutput:\n{\"raw\":1}" }],
                    "details": {
                        "calls": [{ "id": "call-cm-1/read/1", "name": "read", "status": "ok", "durationMs": 12 }]
                    },
                    "nestedCalls": {
                        "calls": [{ "id": "call-cm-1/read/1", "name": "read", "arguments": { "path": "README.md", "offset": 1, "limit": 85 } }]
                    }
                }
            })),
            body_ref: None,
            truncated: false,
            oversized: false,
            raw_bytes: 320,
        };
        let _ = store.apply_history_page(
            Some(&req),
            HistoryPagePayload {
                snapshot: sample_snapshot("tr-cm"),
                items: vec![assistant_item, result_item],
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );
        let tr = store.get_entry("tr-cm").expect("codemode toolResult");
        let body = tr.hydrated.as_ref().expect("hydrated");
        let root = &body.tool_card.as_ref().expect("root card").card;
        assert!(root.args_summary.is_none());
        assert_eq!(
            root.codemode_script.as_deref(),
            Some("await tools.read({ path: 'README.md', offset: 1, limit: 85 });")
        );
        assert_eq!(
            root.status,
            metis_tui_widgets::ToolCardStatus::Succeeded { duration_ms: Some(400) }
        );
        assert_eq!(body.child_tools.len(), 1);
        assert_eq!(body.child_tools[0].card.tool_name, "read");
        assert_eq!(body.child_tools[0].card.args_summary.as_deref(), Some("README.md:1-85"));
    }

    #[test]
    fn parity_turn_summary_floats_write_diff_thinking_coalesce_compaction_and_pruner() {
        let mut store = DocStore::default();
        let theme = Theme::metis_default();
        let _ = store.reset_for_session(Some(sample_snapshot("p-end")));
        let req = "req-parity".to_string();
        let generation = store.register_page_request(req.clone(), PageDirection::Initial);

        let items = vec![
            HistoryItem {
                entry_id: "e-think".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("assistant".into()),
                timestamp: "2026-12-06T07:00:00Z".into(),
                custom_type: None,
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: None,
                body: Some(serde_json::json!({
                    "type": "message",
                    "id": "e-think",
                    "message": {
                        "role": "assistant",
                        "content": [
                            { "type": "thinking", "thinking": "first thought" },
                            { "type": "thinking", "thinking": "second thought" },
                            { "type": "text", "text": "Done." }
                        ]
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 180,
            },
            HistoryItem {
                entry_id: "e-write".into(),
                parent_id: Some("e-think".into()),
                entry_type: "message".into(),
                role: Some("toolResult".into()),
                timestamp: "2026-12-06T07:00:01Z".into(),
                custom_type: None,
                tool_call_id: Some("tc-w1".into()),
                parent_tool_call_id: None,
                group_key: Some("tc-w1".into()),
                preview_text: Some("Wrote foo.rs".into()),
                body: Some(serde_json::json!({
                    "type": "message",
                    "id": "e-write",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "tc-w1",
                        "toolName": "write",
                        "isError": false,
                        "content": [{ "type": "text", "text": "Wrote foo.rs" }],
                        "details": {
                            "metisWriteDiff": {
                                "kind": "added",
                                "rows": [
                                    { "kind": "add", "content": "fn a() {}" },
                                    { "kind": "add", "content": "fn b() {}" }
                                ]
                            }
                        }
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 220,
            },
            HistoryItem {
                entry_id: "e-sum".into(),
                parent_id: Some("e-write".into()),
                entry_type: "custom".into(),
                role: None,
                timestamp: "2026-12-06T07:00:02Z".into(),
                custom_type: Some("metis-pi:interaction-summary:v1".into()),
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: None,
                body: Some(serde_json::json!({
                    "type": "custom",
                    "id": "e-sum",
                    "customType": "metis-pi:interaction-summary:v1",
                    "data": {
                        "schemaVersion": 1,
                        "elapsedMs": 3289235.919525,
                        "thinkingMs": 1370412.4,
                        "outcome": "failed",
                        "usage": { "input": 11000, "output": 87000 }
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 160,
            },
            HistoryItem {
                entry_id: "e-comp".into(),
                parent_id: Some("e-sum".into()),
                entry_type: "compaction".into(),
                role: None,
                timestamp: "2026-12-06T07:00:03Z".into(),
                custom_type: None,
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: Some("Compacted summary".into()),
                body: Some(serde_json::json!({
                    "type": "compaction",
                    "id": "e-comp",
                    "tokensBefore": 400224,
                    "summary": "Compacted summary",
                    "details": {
                        "usage": { "input": 100000, "cacheRead": 20000, "cacheWrite": 3456 }
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 160,
            },
            HistoryItem {
                entry_id: "e-pruner".into(),
                parent_id: Some("e-comp".into()),
                entry_type: "custom_message".into(),
                role: None,
                timestamp: "2026-12-06T07:00:04Z".into(),
                custom_type: Some("context-prune-summary".into()),
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: Some("pruned body".into()),
                body: Some(serde_json::json!({
                    "type": "custom_message",
                    "id": "e-pruner",
                    "customType": "context-prune-summary",
                    "content": "pruned body",
                    "details": { "turnIndex": 3, "toolCallIds": ["tc-1", "tc-2"] }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 140,
            },
        ];

        let _ = store.apply_history_page(
            Some(&req),
            HistoryPagePayload {
                snapshot: sample_snapshot("e-pruner"),
                items,
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );
        let vp = store.build_viewport(120, 80, &theme, false, ThinkingDisplayMode::Hidden);
        let joined = vp.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
        let expected_divider = format!("<Context compacted>{}", "─".repeat(120 - "<Context compacted>".len()));
        assert_eq!(joined.matches("Thought").count(), 1, "consecutive thinking blocks must coalesce:\n{joined}");
        assert!(joined.contains("Ended after 54m 49s"), "float elapsedMs must format:\n{joined}");
        assert!(joined.contains("thought for 22m 50s"), "float thinkingMs must format:\n{joined}");
        assert!(joined.contains("legacy status unverified"), "v1 failed outcome:\n{joined}");
        assert!(joined.contains(&expected_divider), "collapsed compaction must render full-width divider:\n{joined}");
        assert!(!joined.contains("Compacted · estimated context:"), "collapsed compaction must stay divider-only:\n{joined}");
        assert!(joined.contains("[pruner] Turn 3 summary (2 tools)"), "{joined}");

        let vp_exp = store.build_viewport(120, 80, &theme, true, ThinkingDisplayMode::Hidden);
        let joined_exp = vp_exp.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
        assert!(joined_exp.contains(&expected_divider), "expanded compaction must keep divider header:\n{joined_exp}");
        assert!(joined_exp.contains("Compacted · estimated context: 400,224 tokens"), "{joined_exp}");
        assert!(joined_exp.contains("Summary request input (provider-reported): 123,456 tokens"), "{joined_exp}");

        let w_entry = store.get_entry("e-write").expect("write entry");
        assert!(
            w_entry.hydrated.as_ref().unwrap().tool_card.as_ref().unwrap().card.diff.is_some(),
            "metisWriteDiff must hydrate into card.diff"
        );
    }

    #[test]
    fn parity_batch2_action_fusion_skill_custom_messages_codemode_and_line_numbers() {
        let mut store = DocStore::default();
        let theme = Theme::metis_default();
        let _ = store.reset_for_session(Some(sample_snapshot("b2-end")));
        let req = "req-b2".to_string();
        let generation = store.register_page_request(req.clone(), PageDirection::Initial);

        let items = vec![
            make_history_item(
                "u-skill",
                "user",
                "<skill name=\"alpha\" location=\"/a\"><skill name=\"beta\">body</skill></skill>\n\nfix bug",
            ),
            HistoryItem {
                entry_id: "a-call".into(),
                parent_id: Some("u-skill".into()),
                entry_type: "message".into(),
                role: Some("assistant".into()),
                timestamp: "2026-12-06T08:00:00Z".into(),
                custom_type: None,
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: None,
                body: Some(serde_json::json!({
                    "type": "message",
                    "id": "a-call",
                    "message": {
                        "role": "assistant",
                        "content": [
                            {
                                "type": "toolCall",
                                "id": "tc-read",
                                "name": "read",
                                "arguments": { "path": "src/main.rs", "offset": 10, "limit": 11 }
                            },
                            { "type": "toolCall", "id": "tc-fus", "name": "write", "arguments": { "path": "src/lib.rs" } }
                        ]
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 200,
            },
            HistoryItem {
                entry_id: "tr-read".into(),
                parent_id: Some("a-call".into()),
                entry_type: "message".into(),
                role: Some("toolResult".into()),
                timestamp: "2026-12-06T08:00:01Z".into(),
                custom_type: None,
                tool_call_id: Some("tc-read".into()),
                parent_tool_call_id: None,
                group_key: Some("tc-read".into()),
                preview_text: Some("fn main() {}".into()),
                body: Some(serde_json::json!({
                    "type": "message",
                    "id": "tr-read",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "tc-read",
                        "toolName": "read",
                        "isError": false,
                        "content": [{ "type": "text", "text": "fn main() {}" }]
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 120,
            },
            HistoryItem {
                entry_id: "tr-fus".into(),
                parent_id: Some("tr-read".into()),
                entry_type: "message".into(),
                role: Some("toolResult".into()),
                timestamp: "2026-12-06T08:00:02Z".into(),
                custom_type: None,
                tool_call_id: Some("tc-fus".into()),
                parent_tool_call_id: None,
                group_key: Some("tc-fus".into()),
                preview_text: None,
                body: Some(serde_json::json!({
                    "type": "message",
                    "id": "tr-fus",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "tc-fus",
                        "toolName": "write",
                        "isError": true,
                        "content": [
                            { "type": "text", "text": "Wrote src/lib.rs" },
                            { "type": "text", "text": "[then_run:failed] cargo test" },
                            { "type": "text", "text": "test failed on line 9" }
                        ],
                        "details": {
                            "metisWriteDiff": {
                                "kind": "edit",
                                "rows": [
                                    { "kind": "context", "oldNumber": 40, "newNumber": 40, "content": "fn f() {" },
                                    { "kind": "remove", "oldNumber": 41, "content": "  1" },
                                    { "kind": "add", "newNumber": 41, "content": "  2" },
                                    { "kind": "add", "newNumber": 42, "content": "  3" }
                                ]
                            },
                            "metisActionFusion": {
                                "version": 1,
                                "mutationStatus": "success",
                                "command": {
                                    "command": "cargo test",
                                    "status": "failed",
                                    "exitCode": 101,
                                    "outputBlock": 2
                                }
                            }
                        }
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 400,
            },
            HistoryItem {
                entry_id: "cm-goal-cont".into(),
                parent_id: Some("tr-fus".into()),
                entry_type: "custom_message".into(),
                role: None,
                timestamp: "2026-12-06T08:00:03Z".into(),
                custom_type: Some("goal-continuation".into()),
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: Some("long internal prompt".into()),
                body: Some(serde_json::json!({
                    "type": "custom_message",
                    "id": "cm-goal-cont",
                    "customType": "goal-continuation",
                    "content": "long internal prompt"
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 120,
            },
            HistoryItem {
                entry_id: "cm-sub-att".into(),
                parent_id: Some("cm-goal-cont".into()),
                entry_type: "custom_message".into(),
                role: None,
                timestamp: "2026-12-06T08:00:04Z".into(),
                custom_type: Some("metis-subagent-attention".into()),
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: None,
                body: Some(serde_json::json!({
                    "type": "custom_message",
                    "id": "cm-sub-att",
                    "customType": "metis-subagent-attention",
                    "content": "Subagent update\n{\"summary\":\"worker-1 completed\"}"
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 120,
            },
            HistoryItem {
                entry_id: "cm-sum-b2".into(),
                parent_id: Some("cm-sub-att".into()),
                entry_type: "custom".into(),
                role: None,
                timestamp: "2026-12-06T08:00:05Z".into(),
                custom_type: Some("metis-pi:interaction-summary:v1".into()),
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: None,
                body: Some(serde_json::json!({
                    "type": "custom",
                    "id": "cm-sum-b2",
                    "customType": "metis-pi:interaction-summary:v1",
                    "data": {
                        "schemaVersion": 2,
                        "elapsedMs": 68_400,
                        "outcome": "completed",
                        "usage": { "input": 15_500, "output": 5_000 }
                    }
                })),
                body_ref: None,
                truncated: false,
                oversized: false,
                raw_bytes: 140,
            },
        ];

        let _ = store.apply_history_page(
            Some(&req),
            HistoryPagePayload {
                snapshot: sample_snapshot("cm-sum-b2"),
                items,
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );

        let read_card = &store.get_entry("tr-read").unwrap().hydrated.as_ref().unwrap().tool_card.as_ref().unwrap().card;
        assert_eq!(read_card.args_summary.as_deref(), Some("src/main.rs:10-20"));
        assert_eq!(read_card.language.as_deref(), Some("rs"));

        let fus_body = store.get_entry("tr-fus").unwrap().hydrated.as_ref().unwrap();
        let fus_mut = &fus_body.tool_card.as_ref().unwrap().card;
        assert!(matches!(fus_mut.status, metis_tui_widgets::ToolCardStatus::Succeeded { .. }));
        if let Some(metis_tui_widgets::ToolDiffPayload::Unified { diff, language }) = &fus_mut.diff {
            assert!(diff.starts_with("@@ -40,2 +40,3 @@"), "real line numbers preserved: {diff}");
            assert_eq!(language.as_deref(), Some("rs"));
        } else {
            panic!("expected unified diff on fused write");
        }
        assert_eq!(fus_body.child_tools.len(), 1);
        assert_eq!(fus_body.child_tools[0].card.tool_name, "bash");
        assert_eq!(fus_body.child_tools[0].card.args_summary.as_deref(), Some("cargo test"));
        assert!(matches!(
            fus_body.child_tools[0].card.status,
            metis_tui_widgets::ToolCardStatus::Failed { exit_code: Some(101), .. }
        ));

        let vp = store.build_viewport(120, 80, &theme, false, ThinkingDisplayMode::Hidden);
        let joined = vp.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("[skill] alpha + beta (Ctrl+O to expand)"), "{joined}");
        assert!(joined.contains("fix bug"), "{joined}");
        assert!(!joined.contains("<skill name="), "{joined}");
        assert!(joined.contains("Goal continuation prompt injected"), "{joined}");
        assert!(joined.contains("Subagents · worker-1 completed (Ctrl+O to expand)"), "{joined}");
        assert!(joined.contains("Worked for 1m 08s"), "{joined}");
        assert!(joined.contains("↑15.5k"), "{joined}");
        assert!(joined.contains("↓5.0k"), "{joined}");
    }

    #[test]
    fn tool_reconcile_guards_settled_aborted_and_stale_body_parts() {
        let mut store = DocStore::default();
        store.set_snapshot(sample_snapshot("e001"));
        store.apply_tool_started_with_live(
            ToolStartedPayload {
                run_id: "run-settled".into(),
                live_id: "tc-late".into(),
                tool_call_id: "tc-late".into(),
                parent_tool_call_id: None,
                group_id: None,
                tool_name: "read".into(),
                phase: ToolPhase::Executing,
                args_summary: Some("a.rs".into()),
                tool_summary: None,
                rendered_lines: None,
                rendered_width: None,
            },
            false,
        );
        let late = store.get_entry("tc-late").unwrap();
        assert!(!late.is_live);
        assert!(matches!(
            late.hydrated.as_ref().unwrap().tool_card.as_ref().unwrap().card.status,
            metis_tui_widgets::ToolCardStatus::Failed { .. }
        ));

        store.apply_tool_started(ToolStartedPayload {
            run_id: "run-abort".into(),
            live_id: "tc-abort".into(),
            tool_call_id: "tc-abort".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "bash".into(),
            phase: ToolPhase::Executing,
            args_summary: Some("sleep 10".into()),
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        });
        store.mark_live_settled_with_outcome(Some("aborted".into()), None, None);
        let aborted = store.get_entry("tc-abort").unwrap();
        assert!(!aborted.is_live);
        assert!(matches!(
            aborted.hydrated.as_ref().unwrap().tool_card.as_ref().unwrap().card.status,
            metis_tui_widgets::ToolCardStatus::Failed { .. }
        ));

        store.apply_tool_started(ToolStartedPayload {
            run_id: "run-img".into(),
            live_id: "tc-img".into(),
            tool_call_id: "tc-img".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "read".into(),
            phase: ToolPhase::Executing,
            args_summary: None,
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        });
        store.apply_tool_finished(metis_tui_protocol::ToolFinishedPayload {
            run_id: "run-img".into(),
            live_id: "tc-img".into(),
            tool_call_id: "tc-img".into(),
            parent_tool_call_id: None,
            tool_name: "read".into(),
            is_error: false,
            background: None,
            preview_text: "img".into(),
            truncated: true,
            body_ref: Some(BodyRef {
                entry_id: "tc-img".into(),
                block_id: None,
                total_bytes: 500,
                mime_type: None,
            }),
            duration_ms: Some(5),
            images: vec![metis_tui_protocol::ToolImagePayload {
                mime_type: "image/png".into(),
                data: None,
                path: None,
            }],
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        assert!(
            !store.take_needed_tool_expansions_in_viewport(40, 4).iter().any(|(_, id)| id == "tc-img"),
            "must not request body.part before entry.link durability"
        );
        store.apply_entry_link(EntryLinkPayload {
            live_id: Some("tc-img".into()),
            entry_id: "entry-img".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: Durability::Written,
            snapshot_leaf_id: Some("entry-img".into()),
            store_generation: 2,
            user_text: None,
        });
        store.register_body_request("req-2".into(), "entry-img".into());
        store.apply_body_part_for_req(
            Some("req-2"),
            metis_tui_protocol::BodyPartResultPayload {
                entry_id: "entry-img".into(),
                block_id: None,
                byte_offset: 0,
                total_bytes: 100,
                text: Some("{\"type\":\"m".into()),
                blob_id: None,
                eof: false,
                truncated: false,
            },
        );
        store.apply_body_part(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "entry-img".into(),
            block_id: None,
            byte_offset: 60,
            total_bytes: 100,
            text: Some("stale\"}".into()),
            blob_id: None,
            eof: true,
            truncated: false,
        });
        assert!(!store.get_entry("entry-img").unwrap().image_rehydration_exhausted);
    }

    #[test]
    fn codemode_and_custom_tool_history_hydrates_tool_summary_and_groups() {
        let mut store = DocStore::default();
        store.set_snapshot(sample_snapshot("tr-cm-g"));
        let page = metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot("tr-cm-g"),
            items: vec![
                metis_tui_protocol::HistoryItem {
                    entry_id: "asst-cm-g".into(),
                    parent_id: None,
                    entry_type: "message".into(),
                    role: Some("assistant".into()),
                    custom_type: None,
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    preview_text: Some(String::new()),
                    truncated: false,
                    oversized: false,
                    raw_bytes: 0,
                    body_ref: None,
                    tool_call_id: None,
                    parent_tool_call_id: None,
                    group_key: None,
                    body: Some(serde_json::json!({
                        "type": "message",
                        "message": {
                            "role": "assistant",
                            "content": [
                                {
                                    "type": "toolCall",
                                    "id": "call-cm-g",
                                    "name": "codemode",
                                    "arguments": {
                                        "toolSummary": "Check build and git status",
                                        "code": "await toolSummary('Inspect git', async (s) => s.bash({ command: 'git status' }));"
                                    }
                                }
                            ]
                        }
                    })),
                },
                metis_tui_protocol::HistoryItem {
                    entry_id: "tr-cm-g".into(),
                    parent_id: Some("asst-cm-g".into()),
                    entry_type: "message".into(),
                    role: Some("toolResult".into()),
                    custom_type: None,
                    timestamp: "2026-01-01T00:00:01Z".into(),
                    preview_text: Some("Script completed\nWall time 0.2 seconds\nOutput:\nok".into()),
                    truncated: false,
                    oversized: false,
                    raw_bytes: 0,
                    body_ref: None,
                    tool_call_id: Some("call-cm-g".into()),
                    parent_tool_call_id: None,
                    group_key: Some("call-cm-g".into()),
                    body: Some(serde_json::json!({
                        "type": "message",
                        "message": {
                            "role": "toolResult",
                            "toolCallId": "call-cm-g",
                            "toolName": "codemode",
                            "content": [{ "type": "text", "text": "Script completed\nWall time 0.2 seconds\nOutput:\nok" }],
                            "details": {
                                "groups": [
                                    { "id": "g1", "summary": "Inspect git", "status": "ok", "sequence": 0 }
                                ],
                                "calls": [
                                    {
                                        "id": "call-cm-g/1",
                                        "name": "bash",
                                        "args": "{\"command\":\"git status\"}",
                                        "status": "ok",
                                        "groupId": "g1",
                                        "sequence": 1
                                    }
                                ]
                            }
                        }
                    })),
                },
            ],
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 1,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 1,
        };
        store.apply_history_page(None, page);
        let tr = store.get_entry("tr-cm-g").expect("codemode result entry");
        let body = tr.hydrated.as_ref().expect("hydrated");
        let root = &body.tool_card.as_ref().unwrap().card;
        assert_eq!(root.tool_summary.as_deref(), Some("Check build and git status"));
        assert_eq!(root.codemode_groups.len(), 1);
        assert_eq!(root.codemode_groups[0].summary, "Inspect git");
        assert_eq!(body.child_tools.len(), 1);
        assert_eq!(body.child_tools[0].card.group_id.as_deref(), Some("g1"));
    }

    #[test]
    fn direct_bash_with_tool_summary_is_not_absorbed_into_exploration_group() {
        let mut store = DocStore::new(1024 * 1024);
        store.apply_tool_started(ToolStartedPayload {
            run_id: "r1".into(),
            live_id: "t1".into(),
            tool_call_id: "t1".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "bash".into(),
            phase: ToolPhase::Executing,
            args_summary: Some("ls -la".into()),
            tool_summary: Some("List workspace root".into()),
            rendered_lines: None,
            rendered_width: None,
        });
        store.apply_tool_finished(metis_tui_protocol::ToolFinishedPayload {
            run_id: "r1".into(),
            live_id: "t1".into(),
            tool_call_id: "t1".into(),
            parent_tool_call_id: None,
            tool_name: "bash".into(),
            is_error: false,
            background: None,
            preview_text: "Cargo.toml".into(),
            truncated: false,
            body_ref: None,
            duration_ms: Some(12),
            images: Vec::new(),
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        store.apply_tool_started(ToolStartedPayload {
            run_id: "r1".into(),
            live_id: "t2".into(),
            tool_call_id: "t2".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "bash".into(),
            phase: ToolPhase::Executing,
            args_summary: Some("ls -la".into()),
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        });
        store.apply_tool_finished(metis_tui_protocol::ToolFinishedPayload {
            run_id: "r1".into(),
            live_id: "t2".into(),
            tool_call_id: "t2".into(),
            parent_tool_call_id: None,
            tool_name: "bash".into(),
            is_error: false,
            background: None,
            preview_text: "Cargo.toml".into(),
            truncated: false,
            body_ref: None,
            duration_ms: Some(10),
            images: Vec::new(),
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        let theme = metis_tui_render::Theme::metis_default();
        let view = store.build_viewport(96, 40, &theme, false, ThinkingDisplayMode::Hidden);
        let text: String = view.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("• List workspace root"), "expected explicit toolSummary card:\n{text}");
        assert!(text.contains("• Explored"), "expected summaryless ls -la to remain Explored:\n{text}");
    }

    #[test]
    fn transcript_click_regions_exclude_blank_gaps_skill_prompt_and_isolate_codemode() {
        let mut store = DocStore::new(2 * 1024 * 1024);
        let theme = metis_tui_render::Theme::metis_default();
        let req_id = "open-skill".to_string();
        let generation = store.register_page_request(req_id.clone(), PageDirection::Initial);
        store.apply_history_page(
            Some(&req_id),
            HistoryPagePayload {
                snapshot: sample_snapshot("e-skill"),
                items: vec![make_history_item(
                    "e-skill",
                    "user",
                    "<skill name=\"demo\">skill body</skill>\nPlease check the config",
                )],
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );
        let view = store.build_viewport(80, 30, &theme, false, ThinkingDisplayMode::Hidden);
        let prompt_row = view
            .rows
            .iter()
            .position(|r| r.plain_text().contains("Please check the config"))
            .expect("missing user prompt row");
        assert!(
            view.clickable_cards
                .iter()
                .any(|c| c.target == TranscriptClickTarget::ToggleEntry && c.start_row_in_viewport == 0 && c.end_row_in_viewport == 1),
            "only skill header row should be clickable when collapsed: {:?}",
            view.clickable_cards
        );
        assert!(
            !view
                .clickable_cards
                .iter()
                .any(|c| prompt_row >= c.start_row_in_viewport && prompt_row < c.end_row_in_viewport),
            "clicking user prompt below skill must not toggle skill"
        );
        let last_row = view.rows.len() - 1;
        assert!(
            !view
                .clickable_cards
                .iter()
                .any(|c| last_row >= c.start_row_in_viewport && last_row < c.end_row_in_viewport),
            "trailing BlockBoundary blank row must not be clickable"
        );
    }

    #[test]
    fn initial_history_reload_preserves_live_codemode_nested_outputs_diffs_and_thinking_duration() {
        let mut store = DocStore::new(2 * 1024 * 1024);
        let theme = metis_tui_render::Theme::metis_default();
        let snap = sample_snapshot("init");
        store.set_snapshot(snap.clone());

        let t0 = Instant::now();
        store.apply_block_delta_at(
            BlockDeltaPayload {
                run_id: "r1".into(),
                live_id: "r1:msg:1".into(),
                part_id: "0".into(),
                block_kind: "thinking".into(),
                offset: 0,
                delta: "Planning the voxel town".into(),
            },
            true,
            t0,
        );
        store.apply_block_delta_at(
            BlockDeltaPayload {
                run_id: "r1".into(),
                live_id: "r1:msg:1".into(),
                part_id: "1".into(),
                block_kind: "text".into(),
                offset: 0,
                delta: "Building files".into(),
            },
            true,
            t0 + std::time::Duration::from_secs(43),
        );
        store.apply_entry_link(EntryLinkPayload {
            live_id: Some("r1:msg:1".into()),
            entry_id: "a1".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: Durability::Written,
            snapshot_leaf_id: Some("a1".into()),
            store_generation: 1,
            user_text: None,
        });

        store.apply_tool_started(ToolStartedPayload {
            run_id: "r1".into(),
            live_id: "cm1".into(),
            tool_call_id: "cm1".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "codemode".into(),
            phase: ToolPhase::Executing,
            args_summary: None,
            tool_summary: Some("Build engine".into()),
            rendered_lines: None,
            rendered_width: None,
        });
        store.apply_tool_preview(ToolPreviewPayload {
            run_id: "r1".into(),
            live_id: "cm1".into(),
            tool_call_id: "cm1".into(),
            parent_tool_call_id: None,
            preview_text: "await tools.write({ path: 'src/voxel.js', content: 'export const x = 1;' });".into(),
            replace: false,
            truncated: false,
            body_ref: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        store.apply_tool_started(ToolStartedPayload {
            run_id: "r1".into(),
            live_id: "cm1/1".into(),
            tool_call_id: "cm1/1".into(),
            parent_tool_call_id: Some("cm1".into()),
            group_id: Some("g1".into()),
            tool_name: "write".into(),
            phase: ToolPhase::Executing,
            args_summary: Some("src/voxel.js".into()),
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        });
        store.apply_tool_finished(metis_tui_protocol::ToolFinishedPayload {
            run_id: "r1".into(),
            live_id: "cm1/1".into(),
            tool_call_id: "cm1/1".into(),
            parent_tool_call_id: Some("cm1".into()),
            tool_name: "write".into(),
            is_error: false,
            background: None,
            duration_ms: Some(12),
            preview_text: "Successfully wrote 20 bytes to src/voxel.js".into(),
            truncated: false,
            body_ref: None,
            images: Vec::new(),
            diff: Some("@@ -0,0 +1 @@\n+export const x = 1;".into()),
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        store.apply_tool_finished(metis_tui_protocol::ToolFinishedPayload {
            run_id: "r1".into(),
            live_id: "cm1".into(),
            tool_call_id: "cm1".into(),
            parent_tool_call_id: None,
            tool_name: "codemode".into(),
            is_error: false,
            background: None,
            duration_ms: Some(250),
            preview_text: "Script completed\nWall time 0.25 seconds\nOutput:\n{}".into(),
            truncated: false,
            body_ref: None,
            images: Vec::new(),
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        });
        store.apply_entry_link(EntryLinkPayload {
            live_id: Some("cm1".into()),
            entry_id: "t1".into(),
            parent_id: Some("a1".into()),
            entry_type: "message".into(),
            durability: Durability::Written,
            snapshot_leaf_id: Some("t1".into()),
            store_generation: 1,
            user_text: None,
        });

        let reload_req = "reload-initial".to_string();
        let generation = store.register_page_request(reload_req.clone(), PageDirection::Initial);
        store.apply_history_page(
            Some(&reload_req),
            HistoryPagePayload {
                snapshot: sample_snapshot("t1"),
                items: vec![
                    HistoryItem {
                        entry_id: "a1".into(),
                        parent_id: None,
                        entry_type: "message".into(),
                        role: Some("assistant".into()),
                        timestamp: "2026-12-11T15:00:00Z".into(),
                        custom_type: None,
                        tool_call_id: None,
                        parent_tool_call_id: None,
                        group_key: None,
                        preview_text: Some("Building files".into()),
                        truncated: false,
                        oversized: false,
                        raw_bytes: 256,
                        body_ref: None,
                        body: Some(serde_json::json!({
                            "type": "message",
                            "message": {
                                "role": "assistant",
                                "content": [
                                    { "type": "thinking", "thinking": "Planning the voxel town" },
                                    { "type": "text", "text": "Building files" }
                                ]
                            }
                        })),
                    },
                    HistoryItem {
                        entry_id: "t1".into(),
                        parent_id: Some("a1".into()),
                        entry_type: "message".into(),
                        role: Some("toolResult".into()),
                        timestamp: "2026-12-11T15:00:01Z".into(),
                        custom_type: None,
                        tool_call_id: Some("cm1".into()),
                        parent_tool_call_id: None,
                        group_key: None,
                        preview_text: Some("Script completed".into()),
                        truncated: false,
                        oversized: false,
                        raw_bytes: 512,
                        body_ref: None,
                        body: Some(serde_json::json!({
                            "type": "message",
                            "message": {
                                "role": "toolResult",
                                "toolCallId": "cm1",
                                "toolName": "codemode",
                                "content": [{ "type": "text", "text": "Script completed\nWall time 0.25 seconds\nOutput:\n{}" }],
                                "details": {
                                    "calls": [{
                                        "id": "cm1/1",
                                        "name": "write",
                                        "args": "{\"path\":\"src/voxel.js\",\"content\":\"export const x = 1;",
                                        "status": "ok",
                                        "sequence": 1
                                    }]
                                }
                            }
                        })),
                    },
                ],
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 10,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: generation,
            },
        );

        let view = store.build_viewport(100, 40, &theme, false, ThinkingDisplayMode::Hidden);
        let text: String = view.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("Thought for 43s"), "thinking duration should survive reload:\n{text}");
        assert!(text.contains("export const x = 1;"), "nested write diff should survive reload:\n{text}");
        assert!(
            !text.contains("Nested results unavailable"),
            "live nested results must not regress to unavailable after reload:\n{text}"
        );
    }

    #[test]
    fn live_skill_entry_link_updates_user_entry_and_renders_skill_badge() {
        let mut store = DocStore::new(1024 * 1024);
        let theme = Theme::metis_default();
        let expanded = "<skill name=\"research-search\" location=\"/s/r/SKILL.md\">\nSearch rules\n\n\
            <skill name=\"delphi-idea-spark\" location=\"/s/d/SKILL.md\">\nDelphi rules\n</skill>\n</skill>\n\n\
            Continue deep research";

        store.push_local_entry(
            "local-p1".into(),
            EntryKind::User,
            "/skill:research-search /skill:delphi-idea-spark Continue deep research".into(),
            false,
        );
        store.apply_entry_link(EntryLinkPayload {
            live_id: Some("local-p1".into()),
            entry_id: "u-skill-1".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: Durability::Written,
            snapshot_leaf_id: Some("u-skill-1".into()),
            store_generation: 1,
            user_text: Some(expanded.into()),
        });

        store.apply_entry_link(EntryLinkPayload {
            live_id: Some("local-p2".into()),
            entry_id: "u-skill-2".into(),
            parent_id: Some("u-skill-1".into()),
            entry_type: "message".into(),
            durability: Durability::Written,
            snapshot_leaf_id: Some("u-skill-2".into()),
            store_generation: 2,
            user_text: Some("<skill name=\"solo\" location=\"/s/solo/SKILL.md\">\nSolo body\n</skill>\n\nDo solo".into()),
        });
        store.push_local_entry("local-p2".into(), EntryKind::User, "/skill:solo Do solo".into(), false);

        let view = store.build_viewport(100, 40, &theme, false, ThinkingDisplayMode::Hidden);
        let text: String = view.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
        assert!(
            text.contains("[skill] research-search + delphi-idea-spark (Ctrl+O to expand)"),
            "expected multi-skill badge live:\n{text}"
        );
        assert!(text.contains("Continue deep research"), "expected remainder prompt:\n{text}");
        assert!(
            !text.contains("/skill:research-search"),
            "raw /skill: token should be replaced by collapsed skill badge:\n{text}"
        );
        assert!(
            text.contains("[skill] solo (Ctrl+O to expand)"),
            "expected single-skill badge when link arrives before local entry:\n{text}"
        );
    }
}
