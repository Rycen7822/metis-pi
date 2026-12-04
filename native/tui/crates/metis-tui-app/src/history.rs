//! Bounded `DocStore` display cache, composite `SnapshotKey K` pagination, content-relative
//! scroll anchoring `(entry_id, row_offset)`, `entry.link` live binding, and tool execution cards.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use base64::Engine as _;
use metis_tui_protocol::{
    BlockDeltaPayload, BodyPartResultPayload, BodyRef, Durability, EntryLinkPayload, HistoryItem,
    HistoryPagePayload, HistoryViewKind, SnapshotKey, ToolFinishedPayload, ToolPhase,
    ToolPreviewPayload, ToolStartedPayload, WireEnvelope,
};
use metis_tui_render::{
    ColorCapability, CopySpan, CopySpanKind, MarkdownOptions, RowBreakKind, StreamingMarkdown,
    StyledRow, StyledSpan, Theme, ThemeToken, WrapInputSpan, WrapOptions, wrap_spans,
};
use metis_tui_visual::{
    CellDimensions, ImageCellSize, ImageDecodeLimits, ImageDimensions, ImageFormatKind,
    KittyIdAllocator, VisualMarkdownHooks, calculate_image_cell_size, image_fallback_row,
    parse_image_dimensions, transcode_to_png,
};
use metis_tui_widgets::{
    BashExecutionCard, CodemodeTreeCard, CompactToolCard, ThinkingBlockCard, ThinkingDisplayMode,
    ToolCardStatus, ToolDiffPayload,
};
use serde_json::Value;

/// Starting unified display cache budget (~32 MiB covering hydrated bodies + rendered rows/provenance).
pub const DEFAULT_DOC_BUDGET_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CONCURRENT_PAGE_REQUESTS: usize = 2;
pub const DEFAULT_OVERSCAN_ENTRIES: usize = 4;
const MAX_PENDING_LIVE_BUFFER: usize = 512;

/// Semantic kind of a transcript entry.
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

/// Lifecycle phase of a tool execution card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    ArgsReceived { args_summary: Option<String> },
    Executing,
    Finished { is_error: bool, duration_ms: Option<u64> },
}

/// Structured tool execution card state (supports nested `parent_tool_call_id` grouping).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCardData {
    pub tool_call_id: String,
    pub parent_tool_call_id: Option<String>,
    pub tool_name: String,
    pub args_summary: Option<String>,
    pub status: ToolStatus,
    pub preview_text: String,
    pub diff: Option<ToolDiffPayload>,
    pub language: Option<String>,
    pub exit_code: Option<i32>,
    pub total_lines: Option<usize>,
    pub truncated: bool,
    pub body_ref: Option<BodyRef>,
    pub fetched_text: Option<String>,
}

impl ToolCardData {
    fn accounted_bytes(&self) -> usize {
        self.tool_call_id.capacity()
            + self.parent_tool_call_id.as_ref().map_or(0, String::capacity)
            + self.tool_name.capacity()
            + self.args_summary.as_ref().map_or(0, String::capacity)
            + self.preview_text.capacity()
            + self.language.as_ref().map_or(0, String::capacity)
            + self.fetched_text.as_ref().map_or(0, String::capacity)
            + match &self.diff {
                Some(ToolDiffPayload::BeforeAfter { old, new, .. }) => old.capacity() + new.capacity(),
                Some(ToolDiffPayload::Unified { diff, .. }) => diff.capacity(),
                None => 0,
            }
            + match &self.status {
                ToolStatus::ArgsReceived { args_summary } => {
                    args_summary.as_ref().map_or(0, String::capacity)
                }
                _ => 0,
            }
            + 160
    }
}

/// A single streaming or hydrated content block within an entry (`text`, `thinking`, etc.).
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

/// An inline image attached to a transcript entry (user paste or assistant/tool output).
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

/// Hydrated entry payload kept inside `DocStore`'s unified byte budget.
#[derive(Debug, Clone)]
pub struct HydratedBody {
    pub blocks: Vec<ContentBlock>,
    pub images: Vec<EntryImage>,
    pub tool_card: Option<ToolCardData>,
    pub child_tools: Vec<ToolCardData>,
    pub bash_card: Option<BashExecutionCard>,
    pub custom_payload: Option<Value>,
    pub fetched_body: Option<String>,
    pub accounted_bytes: usize,
}

impl HydratedBody {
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
        if let Some(fetched) = &self.fetched_body {
            total += fetched.capacity();
        }
        self.accounted_bytes = total;
        total
    }
}

/// Positioned Kitty image placement cached alongside an entry's rendered rows.
#[derive(Debug, Clone)]
pub struct RenderedImagePlacement {
    pub image_id: u32,
    pub generation: u64,
    pub local_start_row: usize,
    pub cell_size: ImageCellSize,
    pub dims: ImageDimensions,
    pub png_bytes: Arc<Vec<u8>>,
}

/// Positioned Kitty image placement in absolute transcript row coordinates for the active viewport.
#[derive(Debug, Clone)]
pub struct ViewportImagePlacement {
    pub image_id: u32,
    pub generation: u64,
    pub abs_start_row: usize,
    pub cell_size: ImageCellSize,
    pub dims: ImageDimensions,
    pub png_bytes: Arc<Vec<u8>>,
}

/// Cached rendered `StyledRow`s + semantic `CopySpan` provenance + image anchors for one entry.
#[derive(Debug, Clone)]
pub struct RenderedEntryCache {
    pub width: u16,
    pub tools_expanded: bool,
    pub thinking_mode: ThinkingDisplayMode,
    pub kitty_graphics: bool,
    pub cell_dims: CellDimensions,
    pub rows: Vec<StyledRow>,
    pub images: Vec<RenderedImagePlacement>,
    pub accounted_bytes: usize,
}

impl RenderedEntryCache {
    fn new(
        width: u16,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
        kitty_graphics: bool,
        cell_dims: CellDimensions,
        rows: Vec<StyledRow>,
        images: Vec<RenderedImagePlacement>,
    ) -> Self {
        let accounted_bytes = estimate_rows_bytes(&rows) + images.len() * 96;
        Self {
            width,
            tools_expanded,
            thinking_mode,
            kitty_graphics,
            cell_dims,
            rows,
            images,
            accounted_bytes,
        }
    }

    fn matches(
        &self,
        width: u16,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
        kitty_graphics: bool,
        cell_dims: CellDimensions,
    ) -> bool {
        self.width == width
            && self.tools_expanded == tools_expanded
            && self.thinking_mode == thinking_mode
            && self.kitty_graphics == kitty_graphics
            && self.cell_dims == cell_dims
    }
}

/// Lightweight entry header + optional hydrated body + optional rendered rows.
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
    pub last_touch: u64,
    pub estimated_rows: usize,
    pub is_live: bool,
    pub hydrated: Option<HydratedBody>,
    pub rendered: Option<RenderedEntryCache>,
}

impl DocEntry {
    pub fn is_dehydrated(&self) -> bool {
        self.hydrated.is_none()
    }

    pub fn cached_bytes(&self) -> usize {
        self.hydrated.as_ref().map_or(0, |h| h.accounted_bytes)
            + self.rendered.as_ref().map_or(0, |r| r.accounted_bytes)
    }

    pub fn row_count(&self) -> usize {
        self.rendered
            .as_ref()
            .map_or_else(|| self.estimated_rows.max(1), |r| r.rows.len().max(1))
    }

    /// Plain summary line for sticky prompt header when this entry is a `User` prompt.
    pub fn first_user_line(&self) -> Option<String> {
        if self.kind != EntryKind::User {
            return None;
        }
        let body = self.hydrated.as_ref()?;
        for block in &body.blocks {
            if let Some(line) = block.text.lines().find(|l| !l.trim().is_empty()) {
                return Some(line.trim().to_string());
            }
        }
        None
    }
}

/// Content-relative viewport scroll anchor (`(entry_id, row_offset)`).
///
/// Guarantees prepending older history pages or reflowing on width resize never jumps scroll position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollAnchor {
    pub entry_id: String,
    pub row_offset: usize,
}

/// Direction of an in-flight or completed history page fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageDirection {
    Initial,
    Before,
    After,
}

/// Tracked in-flight history page request metadata for `viewport_generation` cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InflightPageRequest {
    pub direction: PageDirection,
    pub viewport_generation: u64,
}

/// Result of applying a `HistoryPagePayload` to `DocStore`.
#[derive(Debug, Clone, PartialEq)]
pub enum PageApplyOutcome {
    Applied {
        added_entries: usize,
        drained_live_events: Vec<WireEnvelope>,
    },
    IgnoredObsoleteGeneration,
    StaleNeedReopen,
}

/// Visible clickable custom transcript card (e.g. `goal-judge-summary`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickableTranscriptCard {
    pub entry_id: String,
    pub custom_type: String,
    pub start_row_in_viewport: usize,
    pub end_row_in_viewport: usize,
}

/// Slice of rendered rows ready for painting into a viewport along with row-to-entry mapping.
#[derive(Debug, Clone)]
pub struct RenderedTranscriptView {
    pub rows: Vec<StyledRow>,
    pub total_rows: usize,
    pub scroll_top: usize,
    pub visible_entry_range: Range<usize>,
    pub sticky_prompt: Option<String>,
    pub images: Vec<ViewportImagePlacement>,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
}

/// Unified bounded display cache and pagination store.
pub struct DocStore {
    max_budget_bytes: usize,
    cached_bytes: usize,
    touch_clock: u64,
    entries: Vec<DocEntry>,
    id_to_index: HashMap<String, usize>,
    live_id_to_index: HashMap<String, usize>,
    tool_id_to_index: HashMap<String, usize>,

    // Composite SnapshotKey K & pagination state.
    snapshot: Option<SnapshotKey>,
    older_cursor: Option<String>,
    newer_cursor: Option<String>,
    has_more_older: bool,
    has_more_newer: bool,
    high_water_seq: u64,
    viewport_generation: u64,
    inflight_pages: HashMap<String, InflightPageRequest>,
    awaiting_initial_open: bool,
    pending_live_events: VecDeque<WireEnvelope>,

    // Content-relative scroll state.
    follow_tail: bool,
    anchor: Option<ScrollAnchor>,
    unread_count: usize,
    last_render_width: u16,
    last_tools_expanded: bool,
    last_thinking_mode: ThinkingDisplayMode,
    eviction_count: u64,

    // Visual pipeline state (StreamingMarkdown + VisualMarkdownHooks + Kitty image layout).
    streaming_md: StreamingMarkdown,
    streaming_md_key: Option<(String, String)>,
    image_ids: KittyIdAllocator,
    kitty_graphics: bool,
    cell_dims: CellDimensions,
    home_dir: Option<String>,
}

impl fmt::Debug for DocStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DocStore")
            .field("entries", &self.entries.len())
            .field("cached_bytes", &self.cached_bytes)
            .field("max_budget_bytes", &self.max_budget_bytes)
            .field("kitty_graphics", &self.kitty_graphics)
            .field("cell_dims", &self.cell_dims)
            .finish()
    }
}

impl Default for DocStore {
    fn default() -> Self {
        Self::new(DEFAULT_DOC_BUDGET_BYTES)
    }
}

impl DocStore {
    pub fn new(max_budget_bytes: usize) -> Self {
        let home_dir = std::env::var("HOME")
            .ok()
            .or_else(|| std::env::var("USERPROFILE").ok());
        Self {
            max_budget_bytes: max_budget_bytes.max(1024),
            cached_bytes: 0,
            touch_clock: 1,
            entries: Vec::new(),
            id_to_index: HashMap::new(),
            live_id_to_index: HashMap::new(),
            tool_id_to_index: HashMap::new(),
            snapshot: None,
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 0,
            viewport_generation: 1,
            inflight_pages: HashMap::new(),
            awaiting_initial_open: false,
            pending_live_events: VecDeque::new(),
            follow_tail: true,
            anchor: None,
            unread_count: 0,
            last_render_width: 80,
            last_tools_expanded: false,
            last_thinking_mode: ThinkingDisplayMode::Hidden,
            eviction_count: 0,
            streaming_md: StreamingMarkdown::new(MarkdownOptions::default()),
            streaming_md_key: None,
            image_ids: KittyIdAllocator::default(),
            kitty_graphics: false,
            cell_dims: CellDimensions::default(),
            home_dir,
        }
    }

    pub fn kitty_graphics(&self) -> bool {
        self.kitty_graphics
    }

    pub fn set_kitty_graphics(&mut self, enabled: bool) {
        self.kitty_graphics = enabled;
    }

    pub fn cell_dims(&self) -> CellDimensions {
        self.cell_dims
    }

    pub fn set_cell_dims(&mut self, dims: CellDimensions) {
        if dims.width_px > 0 && dims.height_px > 0 {
            self.cell_dims = dims;
        }
    }

    pub fn allocate_image_id(&mut self) -> u32 {
        self.image_ids.allocate()
    }

    pub fn max_budget_bytes(&self) -> usize {
        self.max_budget_bytes
    }

    pub fn cached_bytes(&self) -> usize {
        self.cached_bytes
    }

    pub fn eviction_count(&self) -> u64 {
        self.eviction_count
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[DocEntry] {
        &self.entries
    }

    pub fn get_entry(&self, entry_id: &str) -> Option<&DocEntry> {
        self.id_to_index.get(entry_id).and_then(|&idx| self.entries.get(idx))
    }

    pub fn snapshot(&self) -> Option<&SnapshotKey> {
        self.snapshot.as_ref()
    }

    pub fn older_cursor(&self) -> Option<&str> {
        self.older_cursor.as_deref()
    }

    pub fn newer_cursor(&self) -> Option<&str> {
        self.newer_cursor.as_deref()
    }

    pub fn has_more_older(&self) -> bool {
        self.has_more_older
    }

    pub fn has_more_newer(&self) -> bool {
        self.has_more_newer
    }

    pub fn high_water_seq(&self) -> u64 {
        self.high_water_seq
    }

    pub fn viewport_generation(&self) -> u64 {
        self.viewport_generation
    }

    pub fn follow_tail(&self) -> bool {
        self.follow_tail
    }

    pub fn anchor(&self) -> Option<&ScrollAnchor> {
        self.anchor.as_ref()
    }

    pub fn unread_count(&self) -> usize {
        self.unread_count
    }

    pub fn awaiting_initial_open(&self) -> bool {
        self.awaiting_initial_open
    }

    pub fn inflight_page_count(&self) -> usize {
        self.inflight_pages.len()
    }

    pub fn can_request_more_pages(&self) -> bool {
        self.inflight_pages.len() < MAX_CONCURRENT_PAGE_REQUESTS
    }

    /// Clear everything on session switch / reload and prepare for a fresh `history.open`.
    pub fn reset_for_session(&mut self, snapshot: Option<SnapshotKey>) -> Vec<String> {
        let cancelled = self.bump_viewport_generation();
        self.entries.clear();
        self.id_to_index.clear();
        self.live_id_to_index.clear();
        self.tool_id_to_index.clear();
        self.cached_bytes = 0;
        self.snapshot = snapshot;
        self.older_cursor = None;
        self.newer_cursor = None;
        self.has_more_older = false;
        self.has_more_newer = false;
        self.high_water_seq = 0;
        self.awaiting_initial_open = true;
        self.pending_live_events.clear();
        self.follow_tail = true;
        self.anchor = None;
        self.unread_count = 0;
        self.streaming_md.invalidate();
        self.streaming_md_key = None;
        cancelled
    }

    /// Bump `viewport_generation` and return all in-flight page request IDs superseded by the bump.
    pub fn bump_viewport_generation(&mut self) -> Vec<String> {
        self.viewport_generation = self.viewport_generation.saturating_add(1);
        let current = self.viewport_generation;
        let mut stale_ids = Vec::new();
        self.inflight_pages.retain(|req_id, req| {
            if req.viewport_generation < current {
                stale_ids.push(req_id.clone());
                false
            } else {
                true
            }
        });
        stale_ids
    }

    /// Register an outgoing page request (`history.open` / `history.before` / `history.after`).
    pub fn register_page_request(&mut self, req_id: String, direction: PageDirection) -> u64 {
        if direction == PageDirection::Initial {
            self.awaiting_initial_open = true;
        }
        let generation = self.viewport_generation;
        self.inflight_pages.insert(
            req_id,
            InflightPageRequest {
                direction,
                viewport_generation: generation,
            },
        );
        generation
    }

    /// Buffer a live data envelope arriving while initial `history.open` is still in flight.
    pub fn buffer_live_event(&mut self, env: WireEnvelope) {
        if self.pending_live_events.len() >= MAX_PENDING_LIVE_BUFFER {
            self.pending_live_events.pop_front();
        }
        self.pending_live_events.push_back(env);
    }

    /// Update snapshot key without wiping entries (used on pure tail appends or invalidation check).
    pub fn set_snapshot(&mut self, snapshot: SnapshotKey) {
        self.snapshot = Some(snapshot);
    }

    /// Apply an incoming `history.page` response matching `request_id` (if tracked).
    pub fn apply_history_page(
        &mut self,
        request_id: Option<&str>,
        page: HistoryPagePayload,
    ) -> PageApplyOutcome {
        let direction = request_id
            .and_then(|id| self.inflight_pages.remove(id))
            .map_or(PageDirection::Initial, |meta| meta.direction);

        if page.viewport_generation > 0 && page.viewport_generation < self.viewport_generation {
            return PageApplyOutcome::IgnoredObsoleteGeneration;
        }
        if matches!(direction, PageDirection::Before | PageDirection::After)
            && let Some(cur) = &self.snapshot
            && (page.snapshot.session_id != cur.session_id
                || page.snapshot.connection_id != cur.connection_id
                || page.snapshot.branch_view_epoch != cur.branch_view_epoch
                || page.snapshot.store_generation != cur.store_generation)
        {
            return PageApplyOutcome::IgnoredObsoleteGeneration;
        }
        if page.stale {
            return PageApplyOutcome::StaleNeedReopen;
        }

        let mut added_entries = 0usize;
        match direction {
            PageDirection::Initial => {
                // Keep any unlinked active live entries so streaming isn't lost across reset recovery.
                let surviving_live: Vec<DocEntry> = self
                    .entries
                    .drain(..)
                    .filter(|e| e.is_live && e.durability.is_none())
                    .collect();
                self.cached_bytes = 0;
                self.entries.clear();
                self.snapshot = Some(page.snapshot);
                self.older_cursor = page.older_cursor;
                self.newer_cursor = page.newer_cursor;
                self.has_more_older = page.has_more_older;
                self.has_more_newer = page.has_more_newer;
                self.high_water_seq = page.high_water_seq;
                self.awaiting_initial_open = false;

                for item in page.items {
                    let entry = self.entry_from_history_item(item);
                    self.cached_bytes += entry.cached_bytes();
                    self.entries.push(entry);
                    added_entries += 1;
                }
                for live in surviving_live {
                    if !self.entries.iter().any(|e| e.id == live.id) {
                        self.cached_bytes += live.cached_bytes();
                        self.entries.push(live);
                    }
                }
                self.rebuild_indices();
            }
            PageDirection::Before => {
                self.older_cursor = page.older_cursor;
                self.has_more_older = page.has_more_older;
                let mut prepended = Vec::with_capacity(page.items.len());
                for item in page.items {
                    if self.id_to_index.contains_key(&item.entry_id) {
                        continue;
                    }
                    let entry = self.entry_from_history_item(item);
                    self.cached_bytes += entry.cached_bytes();
                    prepended.push(entry);
                    added_entries += 1;
                }
                if !prepended.is_empty() {
                    prepended.append(&mut self.entries);
                    self.entries = prepended;
                    self.rebuild_indices();
                }
            }
            PageDirection::After => {
                self.newer_cursor = page.newer_cursor;
                self.has_more_newer = page.has_more_newer;
                for item in page.items {
                    if self.id_to_index.contains_key(&item.entry_id) {
                        continue;
                    }
                    let entry = self.entry_from_history_item(item);
                    self.cached_bytes += entry.cached_bytes();
                    self.entries.push(entry);
                    added_entries += 1;
                }
                if added_entries > 0 {
                    self.rebuild_indices();
                }
            }
        }

        let drained_live_events = if direction == PageDirection::Initial {
            let hw = self.high_water_seq;
            self.pending_live_events
                .drain(..)
                .filter(|env| env.seq.is_none_or(|s| s > hw))
                .collect()
        } else {
            Vec::new()
        };

        PageApplyOutcome::Applied {
            added_entries,
            drained_live_events,
        }
    }

    /// Push a local user prompt entry immediately (or notice entry) onto the transcript tail.
    pub fn push_local_entry(&mut self, id: String, kind: EntryKind, text: String, is_live: bool) {
        self.push_local_entry_with_images(id, kind, text, Vec::new(), is_live);
    }

    /// Push a local transcript entry with optional attached inline images.
    pub fn push_local_entry_with_images(
        &mut self,
        id: String,
        kind: EntryKind,
        text: String,
        images: Vec<EntryImage>,
        is_live: bool,
    ) {
        if self.id_to_index.contains_key(&id) {
            return;
        }
        let touch = self.next_touch();
        let mut body = HydratedBody {
            blocks: vec![ContentBlock {
                part_id: "0".into(),
                block_kind: "text".into(),
                text,
                next_byte_offset: 0,
            }],
            images,
            tool_card: None,
            child_tools: Vec::new(),
            bash_card: None,
            custom_payload: None,
            fetched_body: None,
            accounted_bytes: 0,
        };
        body.recompute_bytes();
        let bytes = body.accounted_bytes;
        let entry = DocEntry {
            id: id.clone(),
            live_id: if is_live { Some(id) } else { None },
            parent_id: self.entries.last().map(|e| e.id.clone()),
            kind,
            timestamp: String::new(),
            durability: None,
            raw_bytes: bytes as u64,
            oversized: false,
            truncated: false,
            body_ref: None,
            last_touch: touch,
            estimated_rows: 2,
            is_live,
            hydrated: Some(body),
            rendered: None,
        };
        self.cached_bytes += entry.cached_bytes();
        let idx = self.entries.len();
        if let Some(lid) = &entry.live_id {
            self.live_id_to_index.insert(lid.clone(), idx);
        }
        self.id_to_index.insert(entry.id.clone(), idx);
        self.entries.push(entry);
        if !self.follow_tail {
            self.unread_count = self.unread_count.saturating_add(1);
        }
    }

    /// Attach an inline image (raw PNG/JPEG/GIF/WebP bytes) to an existing entry by ID or live ID.
    pub fn attach_image_to_entry(
        &mut self,
        entry_id: &str,
        mime_type: String,
        path: Option<String>,
        raw_bytes: Option<&[u8]>,
    ) -> Option<u32> {
        let idx = self
            .id_to_index
            .get(entry_id)
            .or_else(|| self.live_id_to_index.get(entry_id))
            .copied()?;
        let image_id = self.image_ids.allocate();
        let img = EntryImage::from_raw(image_id, mime_type, path, raw_bytes);
        let touch = self.next_touch();
        let entry = &mut self.entries[idx];
        let old_bytes = entry.cached_bytes();
        entry.last_touch = touch;
        let body = entry.hydrated.get_or_insert_with(empty_hydrated_body);
        body.images.push(img);
        body.recompute_bytes();
        entry.rendered = None;
        let new_bytes = entry.cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
        Some(image_id)
    }

    /// Apply a streaming `block.delta` frame, respecting byte offsets to avoid duplicate writes.
    pub fn apply_block_delta(&mut self, payload: BlockDeltaPayload) {
        let touch = self.next_touch();
        let idx = if let Some(&i) = self.live_id_to_index.get(&payload.live_id) {
            i
        } else if let Some(&i) = self.id_to_index.get(&payload.live_id) {
            i
        } else {
            let mut body = empty_hydrated_body();
            body.recompute_bytes();
            let entry = DocEntry {
                id: payload.live_id.clone(),
                live_id: Some(payload.live_id.clone()),
                parent_id: self.entries.last().map(|e| e.id.clone()),
                kind: EntryKind::Assistant,
                timestamp: String::new(),
                durability: None,
                raw_bytes: 0,
                oversized: false,
                truncated: false,
                body_ref: None,
                last_touch: touch,
                estimated_rows: 2,
                is_live: true,
                hydrated: Some(body),
                rendered: None,
            };
            self.cached_bytes += entry.cached_bytes();
            let new_idx = self.entries.len();
            self.id_to_index.insert(entry.id.clone(), new_idx);
            self.live_id_to_index.insert(payload.live_id.clone(), new_idx);
            self.entries.push(entry);
            if !self.follow_tail {
                self.unread_count = self.unread_count.saturating_add(1);
            }
            new_idx
        };

        let entry = &mut self.entries[idx];
        let old_bytes = entry.cached_bytes();
        entry.last_touch = touch;
        entry.is_live = true;
        let body = entry.hydrated.get_or_insert_with(empty_hydrated_body);
        let block = if let Some(b) = body
            .blocks
            .iter_mut()
            .find(|b| b.part_id == payload.part_id && b.block_kind == payload.block_kind)
        {
            b
        } else {
            body.blocks.push(ContentBlock {
                part_id: payload.part_id.clone(),
                block_kind: payload.block_kind.clone(),
                text: String::new(),
                next_byte_offset: 0,
            });
            body.blocks.last_mut().expect("just pushed block")
        };

        if payload.offset >= block.next_byte_offset || block.text.is_empty() {
            block.text.push_str(&payload.delta);
            block.next_byte_offset = payload.offset.saturating_add(payload.delta.len() as u64);
        }
        body.recompute_bytes();
        entry.rendered = None;
        let new_bytes = entry.cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
    }

    /// Push a live `!` / `!!` `BashExecutionCard` entry onto the transcript tail.
    pub fn push_bash_entry(&mut self, id: String, command: String, exclude_from_context: bool) {
        if self.id_to_index.contains_key(&id) {
            return;
        }
        let touch = self.next_touch();
        let mut body = empty_hydrated_body();
        body.bash_card = Some(BashExecutionCard::new(command, exclude_from_context));
        body.recompute_bytes();
        let entry = DocEntry {
            id: id.clone(),
            live_id: Some(id),
            parent_id: self.entries.last().map(|e| e.id.clone()),
            kind: EntryKind::Bash,
            timestamp: String::new(),
            durability: None,
            raw_bytes: body.accounted_bytes as u64,
            oversized: false,
            truncated: false,
            body_ref: None,
            last_touch: touch,
            estimated_rows: 2,
            is_live: true,
            hydrated: Some(body),
            rendered: None,
        };
        self.cached_bytes += entry.cached_bytes();
        let idx = self.entries.len();
        self.id_to_index.insert(entry.id.clone(), idx);
        if let Some(lid) = &entry.live_id {
            self.live_id_to_index.insert(lid.clone(), idx);
        }
        self.entries.push(entry);
        self.jump_to_bottom();
    }

    /// Update a live `!`/`!!` `BashExecutionCard` entry once execution finishes or aborts.
    pub fn finish_bash_entry(
        &mut self,
        id: &str,
        output: String,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
    ) {
        let Some(&idx) = self.id_to_index.get(id).or_else(|| self.live_id_to_index.get(id)) else {
            return;
        };
        let touch = self.next_touch();
        let entry = &mut self.entries[idx];
        let old_bytes = entry.cached_bytes();
        entry.last_touch = touch;
        entry.is_live = false;
        if let Some(body) = &mut entry.hydrated {
            if let Some(card) = &mut body.bash_card {
                card.running = false;
                card.output = output;
                card.exit_code = exit_code;
                card.duration_ms = duration_ms;
            }
            body.recompute_bytes();
        }
        entry.rendered = None;
        let new_bytes = entry.cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
    }

    /// Extract the latest assistant message plain text (used by `/copy` and `Ctrl+X`).
    pub fn latest_assistant_text(&self) -> Option<String> {
        for entry in self.entries.iter().rev() {
            if entry.kind != EntryKind::Assistant {
                continue;
            }
            if let Some(body) = &entry.hydrated {
                let text = join_text_blocks(&body.blocks);
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    /// Jump scroll position to the previous (`direction < 0`) or next (`direction > 0`)
    /// `EntryKind::User` prompt (OSC 133 `Ctrl+Up` / `Ctrl+Down` prompt navigation).
    pub fn jump_to_prompt(&mut self, direction: i8, viewport_height: usize) -> Option<String> {
        let (starts, total_rows) = self.compute_entry_row_starts();
        let max_top = total_rows.saturating_sub(viewport_height);
        let current = self.resolve_scroll_top_with_starts(&starts, total_rows, viewport_height);

        let user_indices: Vec<(usize, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.kind == EntryKind::User)
            .map(|(i, _)| (i, starts[i]))
            .collect();
        if user_indices.is_empty() {
            return None;
        }

        let target = if direction < 0 {
            user_indices.iter().rev().find(|(_, row)| *row < current).copied()
        } else {
            user_indices.iter().find(|(_, row)| *row > current).copied()
        };

        let (entry_idx, target_row) = target?;
        if target_row >= max_top {
            self.jump_to_bottom();
        } else {
            self.follow_tail = false;
            self.anchor = Some(ScrollAnchor {
                entry_id: self.entries[entry_idx].id.clone(),
                row_offset: 0,
            });
        }
        Some(self.entries[entry_idx].id.clone())
    }

    /// Jump scroll position directly to a rendered row index (used by `SearchOverlay`).
    pub fn jump_to_viewport_row(&mut self, abs_row: usize, viewport_height: usize) {
        let (starts, total_rows) = self.compute_entry_row_starts();
        let max_top = total_rows.saturating_sub(viewport_height);
        self.set_scroll_top_from_starts(&starts, abs_row.min(max_top), max_top);
    }

    /// Collect all currently rendered transcript rows (for `SearchOverlay` search across loaded history).
    pub fn all_rendered_rows(&self) -> Vec<(usize, StyledRow)> {
        let (starts, _) = self.compute_entry_row_starts();
        let mut out = Vec::new();
        for (idx, &start) in starts.iter().enumerate() {
            if let Some(rendered) = &self.entries[idx].rendered {
                for (local, row) in rendered.rows.iter().enumerate() {
                    out.push((start + local, row.clone()));
                }
            }
        }
        out
    }

    /// Apply `tool.started` distinguishing `args_received` vs `executing` and grouping nested tools.
    pub fn apply_tool_started(&mut self, payload: ToolStartedPayload) {
        let touch = self.next_touch();
        let args_summary = payload.args_summary.clone();
        let status = match payload.phase {
            ToolPhase::ArgsReceived => ToolStatus::ArgsReceived {
                args_summary: payload.args_summary.clone(),
            },
            ToolPhase::Executing | ToolPhase::Unknown(_) => ToolStatus::Executing,
        };
        let language = args_summary.as_deref().and_then(infer_language_from_summary);

        // Nested tool call: attach under parent tool card if present.
        if let Some(parent_id) = &payload.parent_tool_call_id
            && let Some(&parent_idx) = self.tool_id_to_index.get(parent_id)
        {
            let entry = &mut self.entries[parent_idx];
            let old_bytes = entry.cached_bytes();
            entry.last_touch = touch;
            let body = entry.hydrated.get_or_insert_with(empty_hydrated_body);
            if let Some(child) = body
                .child_tools
                .iter_mut()
                .find(|c| c.tool_call_id == payload.tool_call_id)
            {
                child.status = status;
                if args_summary.is_some() {
                    child.args_summary = args_summary;
                }
                if language.is_some() {
                    child.language = language;
                }
                if !payload.tool_name.is_empty() {
                    child.tool_name = payload.tool_name;
                }
            } else {
                body.child_tools.push(ToolCardData {
                    tool_call_id: payload.tool_call_id.clone(),
                    parent_tool_call_id: Some(parent_id.clone()),
                    tool_name: payload.tool_name,
                    args_summary,
                    status,
                    preview_text: String::new(),
                    diff: None,
                    language,
                    exit_code: None,
                    total_lines: None,
                    truncated: false,
                    body_ref: None,
                    fetched_text: None,
                });
            }
            body.recompute_bytes();
            entry.rendered = None;
            let new_bytes = entry.cached_bytes();
            self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
            self.tool_id_to_index.insert(payload.tool_call_id, parent_idx);
            return;
        }

        if let Some(&idx) = self.tool_id_to_index.get(&payload.tool_call_id) {
            let entry = &mut self.entries[idx];
            let old_bytes = entry.cached_bytes();
            entry.last_touch = touch;
            entry.is_live = true;
            let body = entry.hydrated.get_or_insert_with(empty_hydrated_body);
            if let Some(card) = &mut body.tool_card {
                card.status = status;
                if args_summary.is_some() {
                    card.args_summary = args_summary;
                }
                if language.is_some() {
                    card.language = language;
                }
            }
            body.recompute_bytes();
            entry.rendered = None;
            let new_bytes = entry.cached_bytes();
            self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
            return;
        }

        let card = ToolCardData {
            tool_call_id: payload.tool_call_id.clone(),
            parent_tool_call_id: payload.parent_tool_call_id.clone(),
            tool_name: payload.tool_name,
            args_summary,
            status,
            preview_text: String::new(),
            diff: None,
            language,
            exit_code: None,
            total_lines: None,
            truncated: false,
            body_ref: None,
            fetched_text: None,
        };
        let mut body = empty_hydrated_body();
        body.tool_card = Some(card);
        body.recompute_bytes();
        let entry = DocEntry {
            id: payload.live_id.clone(),
            live_id: Some(payload.live_id.clone()),
            parent_id: self.entries.last().map(|e| e.id.clone()),
            kind: EntryKind::ToolCall,
            timestamp: String::new(),
            durability: None,
            raw_bytes: 0,
            oversized: false,
            truncated: false,
            body_ref: None,
            last_touch: touch,
            estimated_rows: 2,
            is_live: true,
            hydrated: Some(body),
            rendered: None,
        };
        self.cached_bytes += entry.cached_bytes();
        let idx = self.entries.len();
        self.id_to_index.insert(entry.id.clone(), idx);
        self.live_id_to_index.insert(payload.live_id, idx);
        self.tool_id_to_index.insert(payload.tool_call_id, idx);
        self.entries.push(entry);
        if !self.follow_tail {
            self.unread_count = self.unread_count.saturating_add(1);
        }
    }

    /// Apply `tool.preview`: strictly REPLACES preview text (never incremental append!).
    pub fn apply_tool_preview(&mut self, payload: ToolPreviewPayload) {
        let Some(&idx) = self
            .tool_id_to_index
            .get(&payload.tool_call_id)
            .or_else(|| self.live_id_to_index.get(&payload.live_id))
        else {
            return;
        };
        let touch = self.next_touch();
        let entry = &mut self.entries[idx];
        let old_bytes = entry.cached_bytes();
        entry.last_touch = touch;
        let body = entry.hydrated.get_or_insert_with(empty_hydrated_body);
        if let Some(card) = find_tool_card_mut(body, &payload.tool_call_id) {
            // Bounded replacement snapshot semantics (`replace == true` by protocol contract).
            card.preview_text = payload.preview_text;
            card.truncated = payload.truncated;
            card.body_ref = payload.body_ref;
        }
        body.recompute_bytes();
        entry.rendered = None;
        let new_bytes = entry.cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
    }

    /// Apply `tool.finished` completing a tool card (top-level or nested child).
    pub fn apply_tool_finished(&mut self, payload: ToolFinishedPayload) {
        if !self.tool_id_to_index.contains_key(&payload.tool_call_id) {
            self.apply_tool_started(ToolStartedPayload {
                run_id: payload.run_id.clone(),
                live_id: payload.live_id.clone(),
                tool_call_id: payload.tool_call_id.clone(),
                parent_tool_call_id: payload.parent_tool_call_id.clone(),
                tool_name: payload.tool_name.clone(),
                phase: ToolPhase::Executing,
                args_summary: None,
            });
        }
        let Some(&idx) = self.tool_id_to_index.get(&payload.tool_call_id) else {
            return;
        };
        let touch = self.next_touch();
        let entry = &mut self.entries[idx];
        let old_bytes = entry.cached_bytes();
        entry.last_touch = touch;
        let body = entry.hydrated.get_or_insert_with(empty_hydrated_body);
        if let Some(card) = find_tool_card_mut(body, &payload.tool_call_id) {
            card.status = ToolStatus::Finished {
                is_error: payload.is_error,
                duration_ms: payload.duration_ms,
            };
            if !payload.preview_text.is_empty() || card.preview_text.is_empty() {
                card.preview_text = payload.preview_text;
            }
            card.truncated = payload.truncated;
            card.body_ref = payload.body_ref;
        }
        if body
            .tool_card
            .as_ref()
            .is_some_and(|c| matches!(c.status, ToolStatus::Finished { .. }))
        {
            entry.is_live = false;
        }
        body.recompute_bytes();
        entry.rendered = None;
        let new_bytes = entry.cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
    }

    /// Authoritatively bind a live run item (`live_id`) to its persisted `entry_id` on `entry.link`.
    pub fn apply_entry_link(&mut self, payload: EntryLinkPayload) {
        if let Some(snap) = &mut self.snapshot {
            snap.snapshot_leaf_id = payload.snapshot_leaf_id.clone();
            snap.store_generation = payload.store_generation;
        }

        if let Some(live_id) = &payload.live_id
            && let Some(&idx) = self.live_id_to_index.get(live_id)
        {
            let old_id = self.entries[idx].id.clone();
            self.entries[idx].id = payload.entry_id.clone();
            self.entries[idx].parent_id = payload.parent_id;
            self.entries[idx].durability = Some(payload.durability);
            self.id_to_index.remove(&old_id);
            self.id_to_index.insert(payload.entry_id.clone(), idx);
            // Keep content-relative scroll anchor bound to the new authoritative entry_id!
            if let Some(anchor) = &mut self.anchor
                && anchor.entry_id == old_id
            {
                anchor.entry_id = payload.entry_id;
            }
        }
    }

    /// Mark all live entries settled when `run.settled` arrives.
    pub fn mark_live_settled(&mut self) {
        for entry in &mut self.entries {
            entry.is_live = false;
        }
    }

    /// Apply a segmented `body.part.result` payload to hydrate/extend an entry body.
    pub fn apply_body_part(&mut self, part: BodyPartResultPayload) {
        let Some(&idx) = self
            .id_to_index
            .get(&part.entry_id)
            .or_else(|| self.tool_id_to_index.get(&part.entry_id))
        else {
            return;
        };
        let touch = self.next_touch();
        let entry = &mut self.entries[idx];
        let old_bytes = entry.cached_bytes();
        entry.last_touch = touch;
        let body = entry.hydrated.get_or_insert_with(empty_hydrated_body);

        if let Some(text) = part.text {
            if let Some(card) = find_tool_card_mut(body, &part.entry_id) {
                let target = card.fetched_text.get_or_insert_with(String::new);
                if part.byte_offset == 0 {
                    target.clear();
                }
                target.push_str(&text);
                card.truncated = part.truncated;
            } else {
                let target = body.fetched_body.get_or_insert_with(String::new);
                if part.byte_offset == 0 {
                    target.clear();
                }
                target.push_str(&text);
                entry.truncated = part.truncated;
            }
        }
        body.recompute_bytes();
        entry.rendered = None;
        let new_bytes = entry.cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
    }

    /// Render entries as needed for `(width, tools_expanded, thinking_mode)`, enforce the
    /// unified byte budget by evicting offscreen LRU entries + derived rows together, and build
    /// the current viewport transcript view while preserving the content-relative scroll anchor.
    pub fn build_viewport(
        &mut self,
        width: u16,
        viewport_height: usize,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
        pinned_ids: &HashSet<String>,
    ) -> RenderedTranscriptView {
        let width = width.max(8);
        let width_changed = width != self.last_render_width;
        self.last_render_width = width;
        self.last_tools_expanded = tools_expanded;
        self.last_thinking_mode = thinking_mode;

        if self.entries.is_empty() {
            return RenderedTranscriptView {
                rows: Vec::new(),
                total_rows: 0,
                scroll_top: 0,
                visible_entry_range: 0..0,
                sticky_prompt: None,
                images: Vec::new(),
                clickable_cards: Vec::new(),
            };
        }

        // First ensure anchored entry (if any) is rendered at the new width so anchor stays rock-solid.
        if let Some(anchor) = self.anchor.clone()
            && let Some(&anchor_idx) = self.id_to_index.get(&anchor.entry_id)
        {
            self.ensure_entry_rendered(anchor_idx, width, theme, tools_expanded, thinking_mode);
            if width_changed {
                let max_off = self.entries[anchor_idx].row_count().saturating_sub(1);
                if let Some(a) = &mut self.anchor {
                    a.row_offset = a.row_offset.min(max_off);
                }
            }
        }

        // Lazily render ONLY the estimated visible + overscan window (and live tail entries) so
        // evicted offscreen entries keep their preserved `estimated_rows` without re-allocating.
        let count = self.entries.len();
        let (rough_starts, rough_total) = self.compute_entry_row_starts();
        let rough_top = self.resolve_scroll_top_with_starts(&rough_starts, rough_total, viewport_height);
        let rough_end = (rough_top + viewport_height).min(rough_total);
        let (rough_vis_start, rough_vis_end) = self.find_visible_entry_range(&rough_starts, rough_top, rough_end);
        let lazy_start = rough_vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let lazy_end = (rough_vis_end + DEFAULT_OVERSCAN_ENTRIES).min(count);
        for idx in lazy_start..lazy_end {
            self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
        }
        for idx in 0..count {
            if self.entries[idx].is_live {
                self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
            }
        }

        // Recompute exact row starts after lazy render; top up if height shifts exposed neighbors.
        let (mut entry_starts, mut total_rows) = self.compute_entry_row_starts();
        let mut scroll_top = self.resolve_scroll_top_with_starts(&entry_starts, total_rows, viewport_height);
        let mut view_end = (scroll_top + viewport_height).min(total_rows);
        let (mut vis_start, mut vis_end) = self.find_visible_entry_range(&entry_starts, scroll_top, view_end);

        let mut rendered_extra = false;
        let kitty_graphics = self.kitty_graphics;
        let cell_dims = self.cell_dims;
        for idx in vis_start..vis_end {
            if self.entries[idx].rendered.as_ref().is_none_or(|r| {
                !r.matches(width, tools_expanded, thinking_mode, kitty_graphics, cell_dims)
            }) {
                self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
                rendered_extra = true;
            }
        }
        if rendered_extra {
            (entry_starts, total_rows) = self.compute_entry_row_starts();
            scroll_top = self.resolve_scroll_top_with_starts(&entry_starts, total_rows, viewport_height);
            view_end = (scroll_top + viewport_height).min(total_rows);
            (vis_start, vis_end) = self.find_visible_entry_range(&entry_starts, scroll_top, view_end);
        }

        let touch = self.next_touch();
        let protected_start = vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let protected_end = (vis_end + DEFAULT_OVERSCAN_ENTRIES).min(count);
        for idx in protected_start..protected_end {
            self.entries[idx].last_touch = touch;
        }

        // Collect rendered rows, visible Kitty image placements, and clickable custom cards.
        let mut visible_rows = Vec::with_capacity(viewport_height);
        let mut visible_images = Vec::new();
        let mut clickable_cards = Vec::new();
        for (idx, &r_start) in entry_starts.iter().enumerate().take(vis_end).skip(vis_start) {
            if let Some(rendered) = &self.entries[idx].rendered {
                let first_vp_row = visible_rows.len();
                for (local_row, row) in rendered.rows.iter().enumerate() {
                    let abs_row = r_start + local_row;
                    if abs_row >= scroll_top && abs_row < view_end {
                        visible_rows.push(row.clone());
                    }
                }
                let end_vp_row = visible_rows.len();
                if end_vp_row > first_vp_row
                    && let EntryKind::Custom(ref custom_type) = self.entries[idx].kind
                    && custom_type == "goal-judge-summary"
                {
                    clickable_cards.push(ClickableTranscriptCard {
                        entry_id: self.entries[idx].id.clone(),
                        custom_type: custom_type.clone(),
                        start_row_in_viewport: first_vp_row,
                        end_row_in_viewport: end_vp_row,
                    });
                }
                for img in &rendered.images {
                    let abs_start_row = r_start + img.local_start_row;
                    let abs_end_row = abs_start_row + usize::from(img.cell_size.rows);
                    if abs_end_row > scroll_top && abs_start_row < view_end {
                        visible_images.push(ViewportImagePlacement {
                            image_id: img.image_id,
                            generation: img.generation,
                            abs_start_row,
                            cell_size: img.cell_size,
                            dims: img.dims,
                            png_bytes: Arc::clone(&img.png_bytes),
                        });
                    }
                }
            }
        }

        let sticky_prompt = self.find_sticky_prompt(&entry_starts, scroll_top);

        // Enforce unified ~32 MiB byte budget by evicting offscreen LRU entries + derived rows together!
        self.enforce_budget(protected_start..protected_end, pinned_ids);

        RenderedTranscriptView {
            rows: visible_rows,
            total_rows,
            scroll_top,
            visible_entry_range: vis_start..vis_end,
            sticky_prompt,
            images: visible_images,
            clickable_cards,
        }
    }

    /// Return IDs of dehydrated entries currently within `visible_range` that have a `body_ref`.
    pub fn dehydrated_entries_in_range(&self, range: Range<usize>) -> Vec<String> {
        let start = range.start.min(self.entries.len());
        let end = range.end.min(self.entries.len());
        self.entries[start..end]
            .iter()
            .filter(|e| e.is_dehydrated() && e.body_ref.is_some())
            .map(|e| e.id.clone())
            .collect()
    }

    /// Scroll transcript by signed delta (`delta < 0` scrolls up into history, `delta > 0` down).
    pub fn scroll_by(&mut self, delta: i32, viewport_height: usize) {
        let (starts, total_rows) = self.compute_entry_row_starts();
        let max_top = total_rows.saturating_sub(viewport_height);
        let current = self.resolve_scroll_top_with_starts(&starts, total_rows, viewport_height);
        let next = (current as i64 + i64::from(delta)).clamp(0, max_top as i64) as usize;
        self.set_scroll_top_from_starts(&starts, next, max_top);
    }

    /// Jump scroll position to a normalized ratio `0.0..=1.0` (used for scrollbar drag/click).
    pub fn jump_to_ratio(&mut self, ratio: f64, viewport_height: usize) {
        let (starts, total_rows) = self.compute_entry_row_starts();
        let max_top = total_rows.saturating_sub(viewport_height);
        let clamped = ratio.clamp(0.0, 1.0);
        let target = ((max_top as f64) * clamped).round() as usize;
        self.set_scroll_top_from_starts(&starts, target.min(max_top), max_top);
    }

    /// Re-engage `follow_tail` and jump to bottom.
    pub fn jump_to_bottom(&mut self) {
        self.follow_tail = true;
        self.anchor = None;
        self.unread_count = 0;
    }

    /// Returns `true` when scrolled near the top and `has_more_older` allows fetching older pages.
    pub fn should_prefetch_older(&self, viewport_height: usize) -> bool {
        if !self.has_more_older || self.older_cursor.is_none() || !self.can_request_more_pages() {
            return false;
        }
        let (starts, total_rows) = self.compute_entry_row_starts();
        let top = self.resolve_scroll_top_with_starts(&starts, total_rows, viewport_height);
        top <= viewport_height.max(12)
    }

    /// Resolve current scroll top row in rendered coordinates.
    pub fn current_scroll_top(&self, viewport_height: usize) -> usize {
        let (starts, total_rows) = self.compute_entry_row_starts();
        self.resolve_scroll_top_with_starts(&starts, total_rows, viewport_height)
    }

    /// Collect visible plain text for optional clean-quit exit dump.
    pub fn plain_transcript_dump(&self, max_lines: usize) -> String {
        let mut lines = Vec::new();
        for entry in &self.entries {
            if let Some(rendered) = &entry.rendered {
                for row in &rendered.rows {
                    lines.push(row.plain_text());
                }
            } else if let Some(body) = &entry.hydrated {
                for b in &body.blocks {
                    if b.block_kind != "thinking" || self.last_thinking_mode == ThinkingDisplayMode::Expanded {
                        lines.extend(b.text.lines().map(ToString::to_string));
                    }
                }
            }
        }
        let start = lines.len().saturating_sub(max_lines);
        lines[start..].join("\n")
    }

    /// Evict least-recently-used offscreen entries (dropping BOTH hydrated body AND rendered rows
    /// together so no slice ever pins giant buffers) until `cached_bytes <= max_budget_bytes`.
    pub fn enforce_budget(&mut self, protected: Range<usize>, pinned_ids: &HashSet<String>) {
        if self.cached_bytes <= self.max_budget_bytes {
            return;
        }
        let anchor_id = self.anchor.as_ref().map(|a| a.entry_id.as_str());
        let mut candidates: Vec<(u64, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(idx, e)| {
                !protected.contains(idx)
                    && !e.is_live
                    && anchor_id != Some(e.id.as_str())
                    && !pinned_ids.contains(&e.id)
                    && (e.hydrated.is_some() || e.rendered.is_some())
            })
            .map(|(idx, e)| (e.last_touch, idx))
            .collect();
        candidates.sort_unstable_by_key(|(touch, _)| *touch);

        for (_, idx) in candidates {
            if self.cached_bytes <= self.max_budget_bytes {
                break;
            }
            let entry = &mut self.entries[idx];
            if let Some(rendered) = &entry.rendered {
                entry.estimated_rows = rendered.rows.len().max(1);
            }
            let freed = entry.cached_bytes();
            entry.hydrated = None;
            entry.rendered = None;
            self.cached_bytes = self.cached_bytes.saturating_sub(freed);
            self.eviction_count = self.eviction_count.saturating_add(1);
        }
    }

    fn next_touch(&mut self) -> u64 {
        self.touch_clock = self.touch_clock.saturating_add(1);
        self.touch_clock
    }

    fn rebuild_indices(&mut self) {
        self.id_to_index.clear();
        self.live_id_to_index.clear();
        self.tool_id_to_index.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            self.id_to_index.insert(entry.id.clone(), idx);
            if let Some(lid) = &entry.live_id {
                self.live_id_to_index.insert(lid.clone(), idx);
            }
            if let Some(body) = &entry.hydrated {
                if let Some(card) = &body.tool_card {
                    self.tool_id_to_index.insert(card.tool_call_id.clone(), idx);
                }
                for child in &body.child_tools {
                    self.tool_id_to_index.insert(child.tool_call_id.clone(), idx);
                }
            }
        }
    }

    fn compute_entry_row_starts(&self) -> (Vec<usize>, usize) {
        let mut starts = Vec::with_capacity(self.entries.len());
        let mut cursor = 0usize;
        for entry in &self.entries {
            starts.push(cursor);
            cursor += entry.row_count();
        }
        (starts, cursor)
    }

    fn resolve_scroll_top_with_starts(
        &self,
        starts: &[usize],
        total_rows: usize,
        viewport_height: usize,
    ) -> usize {
        let max_top = total_rows.saturating_sub(viewport_height);
        if self.follow_tail {
            return max_top;
        }
        if let Some(anchor) = &self.anchor
            && let Some(&idx) = self.id_to_index.get(&anchor.entry_id)
            && let Some(&entry_start) = starts.get(idx)
        {
            let clamped_off = anchor.row_offset.min(self.entries[idx].row_count().saturating_sub(1));
            return (entry_start + clamped_off).min(max_top);
        }
        max_top
    }

    fn set_scroll_top_from_starts(&mut self, starts: &[usize], target_row: usize, max_top: usize) {
        if target_row >= max_top || self.entries.is_empty() {
            self.follow_tail = true;
            self.anchor = None;
            self.unread_count = 0;
            return;
        }
        self.follow_tail = false;
        // Binary search the entry containing `target_row`.
        let idx = match starts.binary_search(&target_row) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        if let Some(entry) = self.entries.get(idx) {
            let offset = target_row.saturating_sub(starts[idx]);
            self.anchor = Some(ScrollAnchor {
                entry_id: entry.id.clone(),
                row_offset: offset,
            });
        }
    }

    fn find_sticky_prompt(&self, starts: &[usize], scroll_top: usize) -> Option<String> {
        if scroll_top == 0 {
            return None;
        }
        for idx in (0..self.entries.len()).rev() {
            if starts[idx] < scroll_top
                && let Some(line) = self.entries[idx].first_user_line()
            {
                return Some(line);
            }
        }
        None
    }

    fn find_visible_entry_range(
        &self,
        entry_starts: &[usize],
        scroll_top: usize,
        view_end: usize,
    ) -> (usize, usize) {
        let count = self.entries.len();
        let mut vis_start = count;
        let mut vis_end = 0usize;
        for (idx, &r_start) in entry_starts.iter().enumerate().take(count) {
            let r_end = r_start + self.entries[idx].row_count();
            if r_end > scroll_top && r_start < view_end {
                vis_start = vis_start.min(idx);
                vis_end = vis_end.max(idx + 1);
            }
        }
        if vis_start >= vis_end {
            (count.saturating_sub(1), count)
        } else {
            (vis_start, vis_end)
        }
    }

    fn ensure_entry_rendered(
        &mut self,
        idx: usize,
        width: u16,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
    ) {
        let kitty_graphics = self.kitty_graphics;
        let cell_dims = self.cell_dims;
        let needs_render = self.entries[idx].rendered.as_ref().is_none_or(|r| {
            !r.matches(width, tools_expanded, thinking_mode, kitty_graphics, cell_dims)
        });
        if !needs_render {
            return;
        }
        let old_row_bytes = self.entries[idx].rendered.as_ref().map_or(0, |r| r.accounted_bytes);
        let (rows, images) = render_doc_entry(
            &self.entries[idx],
            usize::from(width),
            theme,
            tools_expanded,
            thinking_mode,
            kitty_graphics,
            cell_dims,
            self.home_dir.as_deref(),
            &mut self.streaming_md,
            &mut self.streaming_md_key,
        );
        let cache = RenderedEntryCache::new(
            width,
            tools_expanded,
            thinking_mode,
            kitty_graphics,
            cell_dims,
            rows,
            images,
        );
        let new_row_bytes = cache.accounted_bytes;
        // Preserve hydrated row estimate when rendering a temporary dehydrated stub.
        if self.entries[idx].hydrated.is_some() {
            self.entries[idx].estimated_rows = cache.rows.len().max(1);
        }
        self.entries[idx].rendered = Some(cache);
        self.cached_bytes = self.cached_bytes.saturating_sub(old_row_bytes) + new_row_bytes;
    }

    fn entry_from_history_item(&mut self, item: HistoryItem) -> DocEntry {
        let touch = self.next_touch();
        let kind = classify_entry_kind(&item);
        let hydrated = hydrate_from_history_item(&item, &kind, &mut self.image_ids);
        let estimated_rows = hydrated
            .as_ref()
            .map_or(1, |h| h.blocks.iter().map(|b| b.text.lines().count().max(1)).sum::<usize>().max(2));
        DocEntry {
            id: item.entry_id,
            live_id: None,
            parent_id: item.parent_id,
            kind,
            timestamp: item.timestamp,
            durability: Some(Durability::Written),
            raw_bytes: item.raw_bytes,
            oversized: item.oversized,
            truncated: item.truncated,
            body_ref: item.body_ref,
            last_touch: touch,
            estimated_rows,
            is_live: false,
            hydrated,
            rendered: None,
        }
    }
}

fn empty_hydrated_body() -> HydratedBody {
    HydratedBody {
        blocks: Vec::new(),
        images: Vec::new(),
        tool_card: None,
        child_tools: Vec::new(),
        bash_card: None,
        custom_payload: None,
        fetched_body: None,
        accounted_bytes: 64,
    }
}

fn find_tool_card_mut<'a>(body: &'a mut HydratedBody, tool_call_id: &str) -> Option<&'a mut ToolCardData> {
    if let Some(card) = &mut body.tool_card
        && card.tool_call_id == tool_call_id
    {
        return Some(card);
    }
    body.child_tools
        .iter_mut()
        .find(|c| c.tool_call_id == tool_call_id)
}

fn classify_entry_kind(item: &HistoryItem) -> EntryKind {
    match item.entry_type.as_str() {
        "compaction" => EntryKind::Compaction,
        "branch_summary" => EntryKind::BranchSummary,
        "custom" | "custom_message" => {
            EntryKind::Custom(item.custom_type.clone().unwrap_or_else(|| "custom".into()))
        }
        "message" => match item.role.as_deref() {
            Some("user") => EntryKind::User,
            Some("toolResult") => EntryKind::ToolResult,
            Some("assistant") => EntryKind::Assistant,
            _ => EntryKind::Assistant,
        },
        other => EntryKind::Custom(other.to_string()),
    }
}

fn hydrate_from_history_item(
    item: &HistoryItem,
    kind: &EntryKind,
    image_ids: &mut KittyIdAllocator,
) -> Option<HydratedBody> {
    let mut body = empty_hydrated_body();

    if *kind == EntryKind::ToolResult || item.tool_call_id.is_some() {
        let preview = extract_text_from_item(item);
        let tool_name = item
            .body
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(|m| m.get("toolName"))
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let is_error = item
            .body
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(|m| m.get("isError"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let args_summary = item
            .body
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(|m| m.get("details"))
            .and_then(|d| d.get("path").or_else(|| d.get("command")).or_else(|| d.get("summary")))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let language = args_summary.as_deref().and_then(infer_language_from_summary);
        let diff = extract_tool_diff(item.body.as_ref(), language.clone());
        let exit_code = item
            .body
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(|m| m.get("details"))
            .and_then(|d| d.get("exitCode"))
            .and_then(Value::as_i64)
            .map(|c| c as i32);
        body.tool_card = Some(ToolCardData {
            tool_call_id: item.tool_call_id.clone().unwrap_or_else(|| item.entry_id.clone()),
            parent_tool_call_id: item.parent_tool_call_id.clone(),
            tool_name,
            args_summary,
            status: ToolStatus::Finished {
                is_error,
                duration_ms: None,
            },
            preview_text: preview,
            diff,
            language,
            exit_code,
            total_lines: None,
            truncated: item.truncated,
            body_ref: item.body_ref.clone(),
            fetched_text: None,
        });
        body.recompute_bytes();
        return Some(body);
    }

    if let Some(val) = &item.body
        && let Some(msg) = val.get("message")
        && let Some(content) = msg.get("content")
    {
        if let Some(s) = content.as_str() {
            body.blocks.push(ContentBlock {
                part_id: "0".into(),
                block_kind: "text".into(),
                text: s.to_string(),
                next_byte_offset: s.len() as u64,
            });
        } else if let Some(arr) = content.as_array() {
            for (i, block) in arr.iter().enumerate() {
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("text");
                match btype {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            body.blocks.push(ContentBlock {
                                part_id: i.to_string(),
                                block_kind: "text".into(),
                                text: t.to_string(),
                                next_byte_offset: t.len() as u64,
                            });
                        }
                    }
                    "thinking" => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                            body.blocks.push(ContentBlock {
                                part_id: i.to_string(),
                                block_kind: "thinking".into(),
                                text: t.to_string(),
                                next_byte_offset: t.len() as u64,
                            });
                        }
                    }
                    "toolCall" => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                        let args_summary = block
                            .get("arguments")
                            .and_then(|a| {
                                a.get("path")
                                    .or_else(|| a.get("command"))
                                    .or_else(|| a.get("pattern"))
                                    .and_then(Value::as_str)
                            })
                            .map(ToString::to_string);
                        let language = args_summary.as_deref().and_then(infer_language_from_summary);
                        body.child_tools.push(ToolCardData {
                            tool_call_id: id.to_string(),
                            parent_tool_call_id: None,
                            tool_name: name.to_string(),
                            args_summary,
                            status: ToolStatus::Finished {
                                is_error: false,
                                duration_ms: None,
                            },
                            preview_text: String::new(),
                            diff: None,
                            language,
                            exit_code: None,
                            total_lines: None,
                            truncated: false,
                            body_ref: None,
                            fetched_text: None,
                        });
                    }
                    "image" => {
                        let mime = block
                            .get("mimeType")
                            .or_else(|| block.get("mime_type"))
                            .and_then(Value::as_str)
                            .unwrap_or("image/png")
                            .to_string();
                        let path = block.get("path").and_then(Value::as_str).map(ToString::to_string);
                        let raw = block
                            .get("data")
                            .and_then(Value::as_str)
                            .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok());
                        let id = image_ids.allocate();
                        body.images.push(EntryImage::from_raw(id, mime, path, raw.as_deref()));
                    }
                    _ => {}
                }
            }
        }
    }

    if body.blocks.is_empty() && body.tool_card.is_none() {
        let preview = extract_text_from_item(item);
        if !preview.is_empty() {
            body.blocks.push(ContentBlock {
                part_id: "0".into(),
                block_kind: "text".into(),
                text: preview.clone(),
                next_byte_offset: preview.len() as u64,
            });
        }
    }

    if matches!(kind, EntryKind::Custom(_)) {
        body.custom_payload = item.body.clone();
    }

    body.recompute_bytes();
    Some(body)
}

fn infer_language_from_summary(summary: &str) -> Option<String> {
    let token = summary.split_whitespace().next()?;
    let ext = token.rsplit('.').next()?;
    if ext == token {
        return None;
    }
    let lang = match ext.to_ascii_lowercase().as_str() {
        "rs" => "rs",
        "ts" | "mts" | "cts" | "tsx" => "ts",
        "js" | "mjs" | "cjs" | "jsx" => "js",
        "py" => "py",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" => "md",
        "sh" | "bash" => "sh",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "hpp" => "cpp",
        _ => return None,
    };
    Some(lang.to_string())
}

fn extract_tool_diff(body: Option<&Value>, language: Option<String>) -> Option<ToolDiffPayload> {
    let details = body?.get("message")?.get("details")?;
    if let Some(unified) = details.get("diff").and_then(Value::as_str)
        && !unified.trim().is_empty()
    {
        return Some(ToolDiffPayload::Unified {
            diff: unified.to_string(),
            language,
        });
    }
    if let (Some(old), Some(new)) = (
        details.get("oldText").or_else(|| details.get("old")).and_then(Value::as_str),
        details.get("newText").or_else(|| details.get("new")).and_then(Value::as_str),
    ) {
        return Some(ToolDiffPayload::BeforeAfter {
            old: old.to_string(),
            new: new.to_string(),
            language,
        });
    }
    None
}

fn extract_text_from_item(item: &HistoryItem) -> String {
    if let Some(preview) = &item.preview_text {
        return preview.clone();
    }
    if let Some(val) = &item.body {
        if let Some(summary) = val.get("summary").and_then(Value::as_str) {
            return summary.to_string();
        }
        if let Some(content) = val.get("content").and_then(Value::as_str) {
            return content.to_string();
        }
    }
    if item.oversized {
        format!("[oversized entry {} ({} bytes) — press Ctrl+O or load body]", item.entry_id, item.raw_bytes)
    } else {
        String::new()
    }
}

/// Render a `DocEntry` into `(Vec<StyledRow>, Vec<RenderedImagePlacement>)` using `StreamingMarkdown`
/// + `VisualMarkdownHooks` (LaTeX 2D + Mermaid), `CompactToolCard`/`CodemodeTreeCard`, and `ThinkingBlockCard`.
#[allow(clippy::too_many_arguments)]
fn render_doc_entry(
    entry: &DocEntry,
    width: usize,
    theme: &Theme,
    tools_expanded: bool,
    thinking_mode: ThinkingDisplayMode,
    kitty_graphics: bool,
    cell_dims: CellDimensions,
    home_dir: Option<&str>,
    streaming_md: &mut StreamingMarkdown,
    streaming_md_key: &mut Option<(String, String)>,
) -> (Vec<StyledRow>, Vec<RenderedImagePlacement>) {
    let width = width.max(8);
    let mut rows = Vec::new();
    let mut images = Vec::new();

    let Some(body) = &entry.hydrated else {
        let label = format!("⋯ [{} dehydrated, {} bytes]", entry.id, entry.raw_bytes);
        rows.push(StyledRow::decoration(
            vec![StyledSpan::new(label, theme.fg(ThemeToken::Dim))],
            RowBreakKind::BlockBoundary,
        ));
        return (rows, images);
    };

    match &entry.kind {
        EntryKind::User => {
            let bg = theme.color(ThemeToken::UserMessageBg);
            let fg_style = theme.fg(ThemeToken::UserMessageText).bg(bg);
            let prefix = vec![(
                StyledSpan::new("› ", theme.fg(ThemeToken::Accent).bg(bg).bold()),
                CopySpanKind::Decoration,
            )];
            let cont = vec![(
                StyledSpan::new("  ", fg_style),
                CopySpanKind::Decoration,
            )];
            let text = join_text_blocks(&body.blocks);
            let opts = WrapOptions {
                first_prefix: prefix,
                continuation_prefix: cont,
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: false,
            };
            rows.extend(wrap_spans(&[WrapInputSpan::content(text, fg_style)], width, &opts));
        }
        EntryKind::Assistant => {
            let md_opts = MarkdownOptions::default();
            for block in &body.blocks {
                if block.block_kind == "thinking" {
                    let card = ThinkingBlockCard::new(&block.text, None);
                    rows.extend(card.render_rows(width, theme, thinking_mode));
                } else if !block.text.is_empty() {
                    let hooks = VisualMarkdownHooks::enabled().with_streaming(entry.is_live);
                    if entry.is_live {
                        let key = (entry.id.clone(), block.part_id.clone());
                        if streaming_md_key.as_ref() != Some(&key) {
                            streaming_md.invalidate();
                            *streaming_md_key = Some(key);
                        }
                        rows.extend(streaming_md.render(&block.text, width, theme, &hooks, false));
                    } else {
                        let mut md = StreamingMarkdown::new(md_opts.clone());
                        rows.extend(md.render(&block.text, width, theme, &hooks, true));
                    }
                }
            }
            if !body.child_tools.is_empty() {
                rows.extend(render_tool_tree(&body.child_tools, width, theme, tools_expanded));
            }
        }
        EntryKind::ToolCall | EntryKind::ToolResult => {
            let mut flat = Vec::with_capacity(1 + body.child_tools.len());
            if let Some(card) = &body.tool_card {
                flat.push(card.clone());
            }
            flat.extend(body.child_tools.iter().cloned());
            rows.extend(render_tool_tree(&flat, width, theme, tools_expanded));
        }
        EntryKind::Bash => {
            if let Some(card) = &body.bash_card {
                let mut view_card = card.clone();
                if tools_expanded {
                    view_card.expanded = true;
                }
                rows.extend(view_card.render_rows(width, theme));
            }
        }
        EntryKind::Compaction | EntryKind::BranchSummary => {
            let title = if entry.kind == EntryKind::Compaction {
                "── Compaction Summary ──"
            } else {
                "── Branch Summary ──"
            };
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(title, theme.fg(ThemeToken::CustomMessageLabel).bold())],
                RowBreakKind::HardNewline,
            ));
            let text = join_text_blocks(&body.blocks);
            let opts = WrapOptions {
                first_prefix: vec![(
                    StyledSpan::new("  ", theme.fg(ThemeToken::Muted)),
                    CopySpanKind::Decoration,
                )],
                continuation_prefix: vec![(
                    StyledSpan::new("  ", theme.fg(ThemeToken::Muted)),
                    CopySpanKind::Decoration,
                )],
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: false,
            };
            rows.extend(wrap_spans(
                &[WrapInputSpan::content(text, theme.fg(ThemeToken::Muted))],
                width,
                &opts,
            ));
        }
        EntryKind::Custom(label) => {
            let header_text = if label == "goal-judge-summary" {
                "▸ Goal Judge Summary (click to inspect)".to_string()
            } else {
                format!("[{label}]")
            };
            let header_tok = if label == "goal-judge-summary" {
                ThemeToken::Accent
            } else {
                ThemeToken::CustomMessageLabel
            };
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(header_text, theme.fg(header_tok).bold())],
                RowBreakKind::HardNewline,
            ));
            let text = body
                .fetched_body
                .clone()
                .unwrap_or_else(|| join_text_blocks(&body.blocks));
            if !text.is_empty() {
                rows.extend(wrap_spans(
                    &[WrapInputSpan::content(text, theme.fg(ThemeToken::CustomMessageText))],
                    width,
                    &WrapOptions {
                        final_break: RowBreakKind::BlockBoundary,
                        ..WrapOptions::default()
                    },
                ));
            }
        }
        EntryKind::Notice => {
            let text = join_text_blocks(&body.blocks);
            rows.extend(wrap_spans(
                &[WrapInputSpan::content(text, theme.fg(ThemeToken::Warning))],
                width,
                &WrapOptions {
                    first_prefix: vec![(
                        StyledSpan::new("! ", theme.fg(ThemeToken::Warning).bold()),
                        CopySpanKind::Decoration,
                    )],
                    continuation_prefix: vec![(
                        StyledSpan::new("  ", theme.fg(ThemeToken::Warning)),
                        CopySpanKind::Decoration,
                    )],
                    final_break: RowBreakKind::BlockBoundary,
                    preserve_whitespace: false,
                },
            ));
        }
    }

    if let Some(extra) = &body.fetched_body
        && !extra.is_empty()
        && !matches!(entry.kind, EntryKind::Custom(_))
    {
        rows.extend(wrap_spans(
            &[WrapInputSpan::content(extra.clone(), theme.fg(ThemeToken::ToolOutput))],
            width,
            &WrapOptions {
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: true,
                ..WrapOptions::default()
            },
        ));
    }

    // Render attached inline images (Kitty graphics slots + placeholder rows, or OSC 8 fallback).
    for img in &body.images {
        if kitty_graphics
            && let (Some(png), Some(dims)) = (&img.png_bytes, img.dims)
        {
            let cell_size = calculate_image_cell_size(
                dims,
                width.min(u16::MAX as usize) as u16,
                Some(24),
                cell_dims,
                true,
            );
            let local_start_row = rows.len();
            images.push(RenderedImagePlacement {
                image_id: img.image_id,
                generation: img.generation,
                local_start_row,
                cell_size,
                dims,
                png_bytes: Arc::clone(png),
            });
            for _ in 0..usize::from(cell_size.rows.max(1)) {
                rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
            }
        } else {
            rows.push(image_fallback_row(
                &img.mime_type,
                img.dims,
                img.path.as_deref(),
                true,
                home_dir,
                theme,
            ));
        }
    }

    // Add a 1-row visual spacer between entries (pure decoration).
    rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::BlockBoundary));
    (rows, images)
}

fn to_compact_tool_card(card: &ToolCardData) -> CompactToolCard {
    let status = match &card.status {
        ToolStatus::ArgsReceived { .. } => ToolCardStatus::Pending,
        ToolStatus::Executing => ToolCardStatus::Running,
        ToolStatus::Finished { is_error: false, duration_ms } => ToolCardStatus::Succeeded {
            duration_ms: *duration_ms,
        },
        ToolStatus::Finished { is_error: true, duration_ms } => ToolCardStatus::Failed {
            duration_ms: *duration_ms,
            exit_code: card.exit_code,
        },
    };
    let args_summary = card.args_summary.clone().or_else(|| match &card.status {
        ToolStatus::ArgsReceived { args_summary } => args_summary.clone(),
        _ => None,
    });
    let output_preview = card
        .fetched_text
        .as_deref()
        .unwrap_or(&card.preview_text)
        .to_string();
    CompactToolCard {
        tool_call_id: card.tool_call_id.clone(),
        parent_tool_call_id: card.parent_tool_call_id.clone(),
        tool_name: card.tool_name.clone(),
        args_summary,
        status,
        output_preview,
        diff: card.diff.clone(),
        language: card.language.clone(),
        truncated: card.truncated,
        total_lines: card.total_lines,
        expanded_override: None,
    }
}

fn render_tool_tree(
    cards: &[ToolCardData],
    width: usize,
    theme: &Theme,
    expanded: bool,
) -> Vec<StyledRow> {
    if cards.is_empty() {
        return Vec::new();
    }
    let compact: Vec<CompactToolCard> = cards.iter().map(to_compact_tool_card).collect();
    let trees = CodemodeTreeCard::from_flat_calls(compact);
    let mut rows = Vec::new();
    for tree in trees {
        rows.extend(tree.render_rows(width, theme, expanded, ColorCapability::TrueColor));
    }
    rows
}

fn join_text_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if block.block_kind == "thinking" {
            continue;
        }
        if !out.is_empty() && !block.text.is_empty() {
            out.push('\n');
        }
        out.push_str(&block.text);
    }
    out
}

fn estimate_rows_bytes(rows: &[StyledRow]) -> usize {
    let mut total = std::mem::size_of_val(rows);
    for row in rows {
        total += row.soft_wrap_bridge.capacity();
        total += row.cells.capacity() * std::mem::size_of::<StyledSpan>();
        for span in &row.cells {
            total += span.text.capacity();
            if let Some(url) = &span.hyperlink {
                total += url.capacity();
            }
        }
        total += row.copy_spans.capacity() * std::mem::size_of::<CopySpan>();
        for cs in &row.copy_spans {
            match &cs.kind {
                CopySpanKind::LogicalRange { text, .. }
                | CopySpanKind::Literal(text)
                | CopySpanKind::Separator(text) => total += text.capacity(),
                CopySpanKind::Decoration => {}
            }
        }
    }
    total
}

/// Default initial `history.open` request parameters for the chat transcript.
pub fn default_history_open_view() -> HistoryViewKind {
    HistoryViewKind::Chat
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_protocol::{HistoryItem, SnapshotKey};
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

        let pinned = HashSet::new();
        let view = store.build_viewport(80, 12, &theme, false, ThinkingDisplayMode::Hidden, &pinned);
        assert!(store.eviction_count() > 0, "must evict offscreen entries under tight budget");
        assert!(
            store.cached_bytes() <= store.max_budget_bytes() + 16 * 1024,
            "cached bytes should stay bounded near viewport working set"
        );
        // Earliest offscreen entries must have BOTH hydrated body AND rendered rows dropped together.
        assert!(store.entries()[0].is_dehydrated());
        assert!(store.entries()[0].rendered.is_none());
        let evicted_est_rows = store.entries()[0].estimated_rows;
        let evictions_after_first = store.eviction_count();
        // Visible tail entries stay hydrated.
        let tail_idx = view.visible_entry_range.end - 1;
        assert!(!store.entries()[tail_idx].is_dehydrated());

        // Regression test (#55.1): repeated build_viewport() calls must NOT re-render evicted
        // offscreen entries, clobber their preserved estimated_rows, or thrash eviction_count!
        for _ in 0..5 {
            let _ = store.build_viewport(80, 12, &theme, false, ThinkingDisplayMode::Hidden, &pinned);
            assert!(store.entries()[0].is_dehydrated());
            assert!(store.entries()[0].rendered.is_none());
            assert_eq!(store.entries()[0].estimated_rows, evicted_est_rows);
            assert_eq!(store.eviction_count(), evictions_after_first);
        }
    }

    #[test]
    fn scroll_anchor_stays_stable_across_prepend_and_width_resize() {
        let theme = Theme::metis_default();
        let mut store = DocStore::default();
        let pinned = HashSet::new();

        // Load initial tail page: e050..e060.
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
        let _ = store.build_viewport(80, 10, &theme, false, ThinkingDisplayMode::Hidden, &pinned);
        // Scroll up to anchor on an interior entry.
        store.scroll_by(-12, 10);
        assert!(!store.follow_tail());
        let anchor_before = store.anchor().cloned().expect("must have content-relative anchor");
        let view_before = store.build_viewport(80, 10, &theme, false, ThinkingDisplayMode::Hidden, &pinned);
        let top_text_before = view_before.rows[0].plain_text();

        // Prepend 20 older entries (e030..e050).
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

        let view_after_prepend = store.build_viewport(80, 10, &theme, false, ThinkingDisplayMode::Hidden, &pinned);
        assert_eq!(store.anchor(), Some(&anchor_before));
        assert!(
            view_after_prepend.scroll_top > view_before.scroll_top,
            "absolute row index shifted down to compensate for prepended entries"
        );
        assert_eq!(
            view_after_prepend.rows[0].plain_text(),
            top_text_before,
            "visible top row must not jump after prepending older pages"
        );

        // Resize width from 80 -> 42: anchor stays pinned to the same entry_id!
        let _view_after_resize = store.build_viewport(42, 10, &theme, false, ThinkingDisplayMode::Hidden, &pinned);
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
        });
        assert!(store.get_entry("persisted-001").is_some());
        assert!(store.get_entry("live-msg-1").is_none());

        // Tool card lifecycle: args_received -> executing -> preview replacement -> nested child -> finished.
        store.apply_tool_started(ToolStartedPayload {
            run_id: "run-1".into(),
            live_id: "tc-parent".into(),
            tool_call_id: "tc-parent".into(),
            parent_tool_call_id: None,
            tool_name: "codemode".into(),
            phase: ToolPhase::ArgsReceived,
            args_summary: Some("script.ts".into()),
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
        });
        store.apply_tool_started(ToolStartedPayload {
            run_id: "run-1".into(),
            live_id: "tc-child".into(),
            tool_call_id: "tc-child".into(),
            parent_tool_call_id: Some("tc-parent".into()),
            tool_name: "read".into(),
            phase: ToolPhase::Executing,
            args_summary: None,
        });
        let parent = store.get_entry("tc-parent").expect("parent tool entry");
        let hydrated = parent.hydrated.as_ref().expect("hydrated");
        assert_eq!(
            hydrated.tool_card.as_ref().unwrap().preview_text,
            "replaced snapshot"
        );
        assert_eq!(hydrated.child_tools.len(), 1);
        assert_eq!(hydrated.child_tools[0].tool_name, "read");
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
}
