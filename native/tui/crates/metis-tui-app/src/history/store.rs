use std::cell::{Ref, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use metis_tui_protocol::{
    BlockDeltaPayload, BodyPartResultPayload, BodyRef, Durability, EntryLinkPayload, HistoryItem,
    HistoryPagePayload, Message, SnapshotKey, ToolFinishedPayload, ToolPhase, ToolPreviewPayload,
    ToolStartedPayload, WireEnvelope,
};
use metis_tui_render::{
    CellBuffer, ColorCapability, MarkdownOptions, Rect, RowBreakKind, StreamingMarkdown,
    StyledRow, Theme,
};
use metis_tui_visual::{CellDimensions, KittyIdAllocator};
use metis_tui_widgets::{
    BashExecutionCard, CompactToolCard, ExplorationMember, THINKING_PEEK_LINES,
    ThinkingDisplayMode, ToolCardStatus, ToolDiffPayload, is_exploration_tool_name,
};

use crate::appearance_config::{
    AppearanceConfig, ThinkingCompletedPolicy, ThinkingStreamingPolicy,
};

use super::hydrate::{classify_entry_kind, hydrate_from_history_item, infer_language_from_summary};
use super::render::{EntryRenderCtx, ThinkingRunRenderInput, join_text_blocks, render_doc_entry};
use super::{
    ClickableTranscriptCard, ContentBlock, DEFAULT_DOC_BUDGET_BYTES, DEFAULT_OVERSCAN_ENTRIES,
    DocEntry, EntryImage, EntryKind, HydratedBody, InflightPageRequest,
    MAX_CONCURRENT_PAGE_REQUESTS, PageApplyOutcome, PageDirection, PreparedViewport,
    RenderedEntryCache, RenderedTranscriptView, ScrollAnchor, ThinkingRunClock, ToolCardData,
    ViewportImagePlacement,
};

const MAX_PENDING_LIVE_BUFFER: usize = 512;
const MAX_REHYDRATE_BUFFER_BYTES: usize = 256 * 1024;
const MAX_IMAGE_REHYDRATE_BUFFER_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Default)]
struct RowStartsCache {
    starts: Vec<usize>,
    total_rows: usize,
    dirty: bool,
}

pub struct DocStore {
    max_budget_bytes: usize,
    cached_bytes: usize,
    touch_clock: u64,
    entries: Vec<DocEntry>,
    id_to_index: HashMap<String, usize>,
    live_id_to_index: HashMap<String, usize>,
    tool_id_to_index: HashMap<String, usize>,
    pending_child_tool_owner: HashMap<String, usize>,
    live_indices: Vec<usize>,
    row_starts_cache: RefCell<RowStartsCache>,

    snapshot: Option<SnapshotKey>,
    older_cursor: Option<String>,
    newer_cursor: Option<String>,
    has_more_older: bool,
    has_more_newer: bool,
    high_water_seq: u64,
    viewport_generation: u64,
    inflight_pages: HashMap<String, InflightPageRequest>,
    in_flight_body_reloads: HashSet<String>,
    in_flight_body_reqs: HashMap<String, String>,
    pending_body_chunks: HashMap<String, (u64, String)>,
    pending_queued_users: HashMap<String, (String, Vec<EntryImage>)>,
    unmatched_user_links: HashMap<String, (String, Option<String>, Durability)>,
    awaiting_initial_open: bool,
    pending_live_events: VecDeque<WireEnvelope>,

    follow_tail: bool,
    anchor: Option<ScrollAnchor>,
    unread_count: usize,
    last_render_width: u16,
    last_thinking_mode: ThinkingDisplayMode,
    eviction_count: u64,
    thinking_streaming_policy: ThinkingDisplayMode,
    thinking_completed_policy: ThinkingDisplayMode,
    thinking_rail: bool,
    thinking_peek_lines: usize,
    color_cap: ColorCapability,
    thinking_overrides: HashMap<(String, usize), ThinkingDisplayMode>,
    thinking_peek_scroll: HashMap<(String, usize), Option<usize>>,
    thinking_explicitly_hidden: bool,
    local_expanded_overrides: HashMap<String, bool>,

    streaming_md: StreamingMarkdown,
    streaming_md_key: Option<(String, String)>,
    image_ids: KittyIdAllocator,
    kitty_graphics: bool,
    show_images: bool,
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
            pending_child_tool_owner: HashMap::new(),
            live_indices: Vec::new(),
            row_starts_cache: RefCell::new(RowStartsCache::default()),
            snapshot: None,
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 0,
            viewport_generation: 1,
            inflight_pages: HashMap::new(),
            in_flight_body_reloads: HashSet::new(),
            in_flight_body_reqs: HashMap::new(),
            pending_body_chunks: HashMap::new(),
            pending_queued_users: HashMap::new(),
            unmatched_user_links: HashMap::new(),
            awaiting_initial_open: false,
            pending_live_events: VecDeque::new(),
            follow_tail: true,
            anchor: None,
            unread_count: 0,
            last_render_width: 80,
            last_thinking_mode: ThinkingDisplayMode::Hidden,
            eviction_count: 0,
            thinking_streaming_policy: ThinkingDisplayMode::Peek,
            thinking_completed_policy: ThinkingDisplayMode::Hidden,
            thinking_rail: true,
            thinking_peek_lines: THINKING_PEEK_LINES,
            color_cap: ColorCapability::TrueColor,
            thinking_overrides: HashMap::new(),
            thinking_peek_scroll: HashMap::new(),
            thinking_explicitly_hidden: false,
            local_expanded_overrides: HashMap::new(),
            streaming_md: StreamingMarkdown::new(MarkdownOptions::default()),
            streaming_md_key: None,
            image_ids: KittyIdAllocator::default(),
            kitty_graphics: false,
            show_images: true,
            cell_dims: CellDimensions::default(),
            home_dir,
        }
    }

    pub fn kitty_graphics(&self) -> bool {
        self.kitty_graphics
    }

    pub fn set_kitty_graphics(&mut self, enabled: bool) {
        if self.kitty_graphics != enabled {
            self.kitty_graphics = enabled;
            self.invalidate_image_renders();
        }
    }

    pub fn show_images(&self) -> bool {
        self.show_images
    }

    pub fn set_show_images(&mut self, enabled: bool) {
        if self.show_images != enabled {
            self.show_images = enabled;
            self.invalidate_image_renders();
        }
    }

    pub fn configure_appearance(&mut self, cfg: &AppearanceConfig, color_cap: ColorCapability) {
        self.thinking_streaming_policy = match cfg.thinking_streaming {
            ThinkingStreamingPolicy::Peek => ThinkingDisplayMode::Peek,
            ThinkingStreamingPolicy::Full => ThinkingDisplayMode::Expanded,
            ThinkingStreamingPolicy::Collapsed => ThinkingDisplayMode::Hidden,
        };
        self.thinking_completed_policy = match cfg.thinking_completed {
            ThinkingCompletedPolicy::Full => ThinkingDisplayMode::Expanded,
            ThinkingCompletedPolicy::Collapsed => ThinkingDisplayMode::Hidden,
        };
        self.thinking_rail = cfg.thinking_rail;
        self.thinking_peek_lines = cfg.thinking_peek_lines.max(1);
        self.color_cap = color_cap;
        self.invalidate_all_renders();
    }

    pub fn clear_thinking_overrides(&mut self) {
        if self.thinking_overrides.is_empty() && self.thinking_peek_scroll.is_empty() {
            return;
        }
        self.thinking_overrides.clear();
        self.thinking_peek_scroll.clear();
        self.invalidate_all_renders();
    }

    pub fn click_thinking_entry(&mut self, entry_id: &str, run_index: usize, right_click: bool) -> bool {
        let Some(&idx) = self.id_to_index.get(entry_id) else {
            return false;
        };
        let current = self.effective_thinking_mode_for_run(&self.entries[idx], run_index, self.last_thinking_mode);
        let next = if right_click {
            if current == ThinkingDisplayMode::Expanded {
                ThinkingDisplayMode::Hidden
            } else {
                ThinkingDisplayMode::Expanded
            }
        } else {
            match current {
                ThinkingDisplayMode::Hidden => ThinkingDisplayMode::Peek,
                ThinkingDisplayMode::Peek => ThinkingDisplayMode::Hidden,
                ThinkingDisplayMode::Expanded => ThinkingDisplayMode::Expanded,
            }
        };
        if next == current {
            return false;
        }
        let key = (entry_id.to_string(), run_index);
        self.thinking_overrides.insert(key.clone(), next);
        if next == ThinkingDisplayMode::Hidden {
            self.thinking_peek_scroll.remove(&key);
        }
        if let Some(rendered) = self.entries[idx].rendered.take() {
            self.cached_bytes = self.cached_bytes.saturating_sub(rendered.accounted_bytes);
        }
        self.invalidate_row_starts();
        true
    }

    pub fn scroll_thinking_peek(&mut self, entry_id: &str, run_index: usize, delta: i32) -> bool {
        if delta == 0 {
            return false;
        }
        let Some(&idx) = self.id_to_index.get(entry_id) else {
            return false;
        };
        let Some(rendered) = &self.entries[idx].rendered else {
            return false;
        };
        let Some(run_meta) = rendered.thinking_runs.iter().find(|r| r.run_index == run_index) else {
            return false;
        };
        if run_meta.mode != ThinkingDisplayMode::Peek || run_meta.body_rows <= self.thinking_peek_lines {
            return false;
        }
        let max_top = run_meta.body_rows.saturating_sub(self.thinking_peek_lines);
        let key = (entry_id.to_string(), run_index);
        let current = self
            .thinking_peek_scroll
            .get(&key)
            .copied()
            .flatten()
            .unwrap_or(max_top)
            .min(max_top);
        let next = (current as i64 + i64::from(delta)).clamp(0, max_top as i64) as usize;
        if next == current {
            return false;
        }
        let stored = if next >= max_top { None } else { Some(next) };
        self.thinking_peek_scroll.insert(key, stored);
        if let Some(old) = self.entries[idx].rendered.take() {
            self.cached_bytes = self.cached_bytes.saturating_sub(old.accounted_bytes);
        }
        self.invalidate_row_starts();
        true
    }

    pub fn has_active_thinking(&self) -> bool {
        self.live_indices.iter().any(|&idx| {
            self.entries
                .get(idx)
                .filter(|e| e.is_live && e.kind == EntryKind::Assistant)
                .and_then(|e| e.hydrated.as_ref())
                .is_some_and(|b| b.thinking_runs.iter().any(ThinkingRunClock::is_open))
        })
    }

    pub fn tick_active_thinking(&mut self, now: Instant) -> bool {
        let mut dirty = false;
        let live_snapshot = self.live_indices.clone();
        for idx in live_snapshot {
            let Some(entry) = self.entries.get(idx) else {
                continue;
            };
            if !entry.is_live || entry.kind != EntryKind::Assistant {
                continue;
            }
            let Some(body) = &entry.hydrated else {
                continue;
            };
            if !body.thinking_runs.iter().any(ThinkingRunClock::is_open) {
                continue;
            }
            let needs_redraw = match &entry.rendered {
                None => true,
                Some(rendered) => body.thinking_runs.iter().enumerate().any(|(run_idx, clock)| {
                    if !clock.is_open() {
                        return false;
                    }
                    let live_secs = clock.elapsed_ms(now).map(|ms| ms / 1000);
                    rendered
                        .thinking_runs
                        .iter()
                        .find(|r| r.run_index == run_idx)
                        .is_none_or(|r| !r.is_active || r.displayed_secs != live_secs)
                }),
            };
            if needs_redraw {
                if let Some(old) = self.entries[idx].rendered.take() {
                    self.cached_bytes = self.cached_bytes.saturating_sub(old.accounted_bytes);
                }
                dirty = true;
            }
        }
        if dirty {
            self.invalidate_row_starts();
        }
        dirty
    }

    pub fn close_active_thinking(&mut self, now: Instant) -> bool {
        let live_snapshot = self.live_indices.clone();
        let mut closed_any = false;
        for idx in live_snapshot {
            if self.close_thinking_runs_for_entry(idx, now) {
                closed_any = true;
            }
        }
        closed_any
    }

    fn close_thinking_runs_for_entry(&mut self, idx: usize, now: Instant) -> bool {
        let Some(entry) = self.entries.get_mut(idx) else {
            return false;
        };
        if entry.kind != EntryKind::Assistant {
            return false;
        }
        let entry_id = entry.id.clone();
        let Some(body) = entry.hydrated.as_mut() else {
            return false;
        };
        let mut closed_any = false;
        let mut fold_runs = Vec::new();
        for (run_idx, clock) in body.thinking_runs.iter_mut().enumerate() {
            if clock.close(now) {
                closed_any = true;
            }
            if clock.ended_at.is_some() && !clock.folded_on_end {
                clock.folded_on_end = true;
                fold_runs.push(run_idx);
            }
        }
        if !closed_any && fold_runs.is_empty() {
            return false;
        }
        for run_idx in fold_runs {
            let key = (entry_id.clone(), run_idx);
            self.thinking_overrides.remove(&key);
            self.thinking_peek_scroll.remove(&key);
        }
        if let Some(rendered) = self.entries[idx].rendered.take() {
            self.cached_bytes = self.cached_bytes.saturating_sub(rendered.accounted_bytes);
        }
        self.invalidate_row_starts();
        true
    }

    pub fn set_thinking_explicitly_hidden(&mut self, hidden: bool) {
        if self.thinking_explicitly_hidden != hidden {
            self.thinking_explicitly_hidden = hidden;
            self.invalidate_all_renders();
        }
    }

    pub fn effective_entry_expanded(&self, entry_id: &str, tools_expanded: bool) -> bool {
        self.local_expanded_overrides
            .get(entry_id)
            .copied()
            .unwrap_or(tools_expanded)
    }

    pub fn clear_local_expanded_overrides(&mut self) {
        if self.local_expanded_overrides.is_empty() {
            return;
        }
        self.local_expanded_overrides.clear();
        self.invalidate_all_renders();
    }

    pub fn toggle_entry_expanded(&mut self, entry_id: &str, tools_expanded: bool) -> bool {
        let Some(&idx) = self.id_to_index.get(entry_id) else {
            return false;
        };
        let next = !self.effective_entry_expanded(entry_id, tools_expanded);
        if next == tools_expanded {
            self.local_expanded_overrides.remove(entry_id);
        } else {
            self.local_expanded_overrides.insert(entry_id.to_string(), next);
        }
        if let Some(old) = self.entries[idx].rendered.take() {
            self.cached_bytes = self.cached_bytes.saturating_sub(old.accounted_bytes);
        }
        self.invalidate_row_starts();
        next
    }

    fn invalidate_image_renders(&mut self) {
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.hydrated.as_ref().is_some_and(|h| !h.images.is_empty())
                && let Some(rendered) = entry.rendered.take()
            {
                self.cached_bytes = self.cached_bytes.saturating_sub(rendered.accounted_bytes);
                changed = true;
            }
        }
        if changed {
            self.invalidate_row_starts();
        }
    }

    pub fn invalidate_all_renders(&mut self) {
        let mut changed = false;
        for entry in &mut self.entries {
            if let Some(rendered) = entry.rendered.take() {
                self.cached_bytes = self.cached_bytes.saturating_sub(rendered.accounted_bytes);
                changed = true;
            }
        }
        if changed {
            self.invalidate_row_starts();
        }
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

    pub fn user_prompt_texts(&self) -> Vec<String> {
        let mut out = Vec::new();
        for entry in &self.entries {
            if entry.kind != EntryKind::User {
                continue;
            }
            let Some(body) = entry.hydrated.as_ref() else {
                continue;
            };
            let text = body
                .blocks
                .iter()
                .filter(|blk| blk.block_kind == "text")
                .map(|blk| blk.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        out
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

    pub fn can_request_more_pages(&self) -> bool {
        self.inflight_pages.len() < MAX_CONCURRENT_PAGE_REQUESTS
    }

    pub fn reset_for_session(&mut self, snapshot: Option<SnapshotKey>) -> Vec<String> {
        let cancelled = self.reset_session_handoff(snapshot);
        self.entries.clear();
        self.id_to_index.clear();
        self.live_id_to_index.clear();
        self.tool_id_to_index.clear();
        self.pending_child_tool_owner.clear();
        self.live_indices.clear();
        {
            let cache = self.row_starts_cache.get_mut();
            cache.starts.clear();
            cache.total_rows = 0;
            cache.dirty = false;
        }
        self.cached_bytes = 0;
        self.older_cursor = None;
        self.newer_cursor = None;
        self.has_more_older = false;
        self.has_more_newer = false;
        self.follow_tail = true;
        self.anchor = None;
        self.unread_count = 0;
        self.thinking_overrides.clear();
        self.thinking_peek_scroll.clear();
        self.local_expanded_overrides.clear();
        self.streaming_md.invalidate();
        self.streaming_md_key = None;
        cancelled
    }

    pub fn prepare_seamless_reattach(&mut self, snapshot: SnapshotKey) -> Vec<String> {
        self.reset_session_handoff(Some(snapshot))
    }

    fn reset_session_handoff(&mut self, snapshot: Option<SnapshotKey>) -> Vec<String> {
        let mut cancelled = self.bump_viewport_generation();
        cancelled.extend(self.in_flight_body_reqs.drain().map(|(req_id, _)| req_id));
        self.in_flight_body_reloads.clear();
        self.pending_body_chunks.clear();
        self.pending_queued_users.clear();
        self.unmatched_user_links.clear();
        self.snapshot = snapshot;
        self.high_water_seq = 0;
        self.awaiting_initial_open = true;
        self.pending_live_events.clear();
        cancelled
    }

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
        stale_ids.extend(self.in_flight_body_reqs.drain().map(|(req_id, _)| req_id));
        self.in_flight_body_reloads.clear();
        self.pending_body_chunks.clear();
        stale_ids
    }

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

    pub fn buffer_live_event(&mut self, env: WireEnvelope) {
        if self.pending_live_events.len() >= MAX_PENDING_LIVE_BUFFER {
            self.pending_live_events.pop_front();
        }
        self.pending_live_events.push_back(env);
    }

    pub fn set_snapshot(&mut self, snapshot: SnapshotKey) {
        self.snapshot = Some(snapshot);
    }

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
                self.reconcile_tool_results_for_slice(0..self.entries.len());
                if !self.follow_tail
                    && self
                        .anchor
                        .as_ref()
                        .is_none_or(|a| !self.id_to_index.contains_key(&a.entry_id))
                {
                    self.follow_tail = true;
                    self.anchor = None;
                    self.unread_count = 0;
                }
                self.invalidate_row_starts();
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
                    let added = prepended.len();
                    prepended.append(&mut self.entries);
                    self.entries = prepended;
                    self.shift_indices_after_prepend(added);
                    self.reconcile_tool_results_for_slice(0..added);
                    self.invalidate_row_starts();
                }
            }
            PageDirection::After => {
                self.newer_cursor = page.newer_cursor;
                self.has_more_newer = page.has_more_newer;
                let start_idx = self.entries.len();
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
                    for idx in start_idx..self.entries.len() {
                        self.index_entry(idx);
                    }
                    self.reconcile_tool_results_for_slice(start_idx..self.entries.len());
                    self.invalidate_row_starts();
                }
            }
        }

        let drained_live_events = if direction == PageDirection::Initial {
            let hw = self.high_water_seq;
            let active_runs: HashSet<&str> = page.active_run_ids.iter().map(String::as_str).collect();
            let linked_in_page: HashSet<String> = self
                .pending_live_events
                .iter()
                .filter_map(|env| match &env.message {
                    Message::EntryLink(l) if self.id_to_index.contains_key(&l.entry_id) => l.live_id.clone(),
                    _ => None,
                })
                .collect();
            self.pending_live_events
                .drain(..)
                .filter(|env| {
                    if env.seq.is_none_or(|s| s > hw) {
                        return true;
                    }
                    match &env.message {
                        Message::BlockDelta(d) => {
                            !linked_in_page.contains(&d.live_id)
                                && !self.id_to_index.contains_key(&d.live_id)
                                && active_runs.contains(d.run_id.as_str())
                        }
                        Message::ToolStarted(t) => {
                            !self.tool_id_to_index.contains_key(&t.tool_call_id)
                                && !linked_in_page.contains(&t.live_id)
                                && active_runs.contains(t.run_id.as_str())
                        }
                        Message::ToolPreview(t) => {
                            !self.tool_id_to_index.contains_key(&t.tool_call_id)
                                && !linked_in_page.contains(&t.live_id)
                                && active_runs.contains(t.run_id.as_str())
                        }
                        Message::ToolFinished(t) => {
                            !self.tool_id_to_index.contains_key(&t.tool_call_id)
                                && !linked_in_page.contains(&t.live_id)
                                && active_runs.contains(t.run_id.as_str())
                        }
                        _ => false,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        PageApplyOutcome::Applied {
            added_entries,
            drained_live_events,
        }
    }

    pub fn push_local_entry(&mut self, id: String, kind: EntryKind, text: String, is_live: bool) {
        self.push_local_entry_with_images(id, kind, text, Vec::new(), is_live);
    }

    pub fn push_local_entry_with_images(
        &mut self,
        id: String,
        kind: EntryKind,
        text: String,
        images: Vec<EntryImage>,
        is_live: bool,
    ) {
        let matched_link = if kind == EntryKind::User && id.starts_with("local-") {
            self.unmatched_user_links.remove(&id)
        } else {
            None
        };
        let effective_id = matched_link
            .as_ref()
            .map_or_else(|| id.clone(), |(eid, _, _)| eid.clone());
        if self.id_to_index.contains_key(&effective_id) {
            return;
        }
        let mut body = HydratedBody::empty();
        body.blocks.push(ContentBlock {
            part_id: "0".into(),
            block_kind: "text".into(),
            text,
            next_byte_offset: 0,
        });
        body.images = images;
        body.recompute_bytes();
        let raw_bytes = body.accounted_bytes as u64;
        let idx = self.push_entry(effective_id, kind, is_live, raw_bytes, body);
        if let Some((_, parent_id, durability)) = matched_link {
            self.entries[idx].parent_id = parent_id;
            self.entries[idx].durability = Some(durability);
        }
        if !self.follow_tail {
            self.unread_count = self.unread_count.saturating_add(1);
        }
    }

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
        self.mutate_entry_body(idx, None, |_, body| body.images.push(img));
        Some(image_id)
    }

    pub fn apply_block_delta(&mut self, payload: BlockDeltaPayload) {
        self.apply_block_delta_with_live(payload, true);
    }

    pub fn apply_block_delta_with_live(&mut self, payload: BlockDeltaPayload, is_live: bool) {
        self.apply_block_delta_at(payload, is_live, Instant::now());
    }

    pub fn apply_block_delta_at(&mut self, payload: BlockDeltaPayload, is_live: bool, now: Instant) {
        let idx = if let Some(&i) = self
            .live_id_to_index
            .get(&payload.live_id)
            .or_else(|| self.id_to_index.get(&payload.live_id))
        {
            i
        } else {
            let mut body = HydratedBody::empty();
            body.recompute_bytes();
            let new_idx = self.push_entry(payload.live_id.clone(), EntryKind::Assistant, is_live, 0, body);
            if !self.follow_tail {
                self.unread_count = self.unread_count.saturating_add(1);
            }
            new_idx
        };

        if is_live {
            let live_snapshot = self.live_indices.clone();
            for other_idx in live_snapshot {
                if other_idx != idx {
                    self.close_thinking_runs_for_entry(other_idx, now);
                }
            }
        }

        let entry_id = self.entries[idx].id.clone();
        let is_non_empty_thinking_delta =
            payload.block_kind == "thinking" && !payload.delta.trim().is_empty();
        let mut fold_runs: Vec<usize> = Vec::new();
        self.mutate_entry_body(idx, Some(is_live), |entry, body| {
            let block = if let Some(b) = body
                .blocks
                .iter_mut()
                .find(|b| b.part_id == payload.part_id && b.block_kind == payload.block_kind)
            {
                b
            } else {
                body.blocks.push(ContentBlock {
                    part_id: payload.part_id,
                    block_kind: payload.block_kind,
                    text: String::new(),
                    next_byte_offset: 0,
                });
                body.blocks.last_mut().expect("just pushed block")
            };

            if payload.offset >= block.next_byte_offset || block.text.is_empty() {
                block.text.push_str(&payload.delta);
                block.next_byte_offset = payload.offset.saturating_add(payload.delta.len() as u64);
            }

            if entry.kind == EntryKind::Assistant {
                let slots = rendered_thinking_run_slots(&body.blocks);
                for (run_idx, ended_in_content) in slots {
                    while body.thinking_runs.len() <= run_idx {
                        body.thinking_runs.push(ThinkingRunClock::active(now));
                    }
                    let clock = &mut body.thinking_runs[run_idx];
                    if clock.started_at.is_none() {
                        clock.started_at = Some(now);
                    }
                    if ended_in_content || !is_live {
                        clock.close(now);
                        if !clock.folded_on_end {
                            clock.folded_on_end = true;
                            fold_runs.push(run_idx);
                        }
                    } else if is_non_empty_thinking_delta && clock.ended_at.is_some() {
                        clock.ended_at = None;
                        clock.duration_ms = None;
                        clock.folded_on_end = false;
                    }
                }
            }
        });
        for run_idx in fold_runs {
            let key = (entry_id.clone(), run_idx);
            self.thinking_overrides.remove(&key);
            self.thinking_peek_scroll.remove(&key);
        }
    }

    pub fn push_bash_entry(&mut self, id: String, command: String, exclude_from_context: bool) {
        if self.id_to_index.contains_key(&id) {
            return;
        }
        let mut body = HydratedBody::empty();
        body.bash_card = Some(BashExecutionCard::new(command, exclude_from_context));
        body.recompute_bytes();
        let raw_bytes = body.accounted_bytes as u64;
        self.push_entry(id, EntryKind::Bash, true, raw_bytes, body);
        self.jump_to_bottom();
    }

    pub fn append_bash_chunk(&mut self, id: &str, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let Some(&idx) = self.id_to_index.get(id).or_else(|| self.live_id_to_index.get(id)) else {
            return;
        };
        self.mutate_entry_body(idx, Some(true), |_, body| {
            if let Some(card) = &mut body.bash_card {
                card.output.push_str(chunk);
                if card.output.len() > 64 * 1024 {
                    let drop_to = card.output.len() - 64 * 1024;
                    let mut boundary = drop_to;
                    while boundary < card.output.len() && !card.output.is_char_boundary(boundary) {
                        boundary += 1;
                    }
                    card.output.drain(..boundary);
                }
            }
        });
    }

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
        self.mutate_entry_body(idx, Some(false), |_, body| {
            if let Some(card) = &mut body.bash_card {
                card.running = false;
                card.output = output;
                card.exit_code = exit_code;
                card.duration_ms = duration_ms;
            }
        });
    }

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

    pub fn jump_to_prompt(&mut self, direction: i8, viewport_height: usize) -> Option<String> {
        let (current, max_top, target) = {
            let cache = self.ensure_row_starts();
            let starts = &cache.starts;
            let total_rows = cache.total_rows;
            let max_top = total_rows.saturating_sub(viewport_height);
            let current = self.resolve_scroll_top_with_starts(starts, total_rows, viewport_height);
            let is_jump_zone = |e: &DocEntry| -> bool {
                match e.kind {
                    EntryKind::User => true,
                    EntryKind::Assistant => e
                        .hydrated
                        .as_ref()
                        .is_none_or(|b| b.child_tools.is_empty()),
                    _ => false,
                }
            };
            let found = if direction < 0 {
                self.entries
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(i, e)| is_jump_zone(e) && starts[*i] < current)
                    .map(|(i, _)| (i, starts[i]))
            } else {
                self.entries
                    .iter()
                    .enumerate()
                    .find(|(i, e)| is_jump_zone(e) && starts[*i] > current)
                    .map(|(i, _)| (i, starts[i]))
            };
            (current, max_top, found)
        };
        let _ = current;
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

    pub fn jump_to_viewport_row(&mut self, abs_row: usize, viewport_height: usize) {
        let target = {
            let cache = self.ensure_row_starts();
            let max_top = cache.total_rows.saturating_sub(viewport_height);
            self.compute_scroll_target(&cache.starts, abs_row.min(max_top), max_top)
        };
        self.apply_scroll_target(target);
    }

    pub fn iter_rendered_rows(&self) -> impl Iterator<Item = &StyledRow> {
        static EMPTY_ROW: OnceLock<StyledRow> = OnceLock::new();
        let empty = EMPTY_ROW
            .get_or_init(|| StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
        self.entries.iter().flat_map(move |entry| {
            let (slice, pad): (&[StyledRow], usize) = match &entry.rendered {
                Some(r) => (&r.rows, entry.row_count().saturating_sub(r.rows.len())),
                None => (&[], entry.row_count()),
            };
            slice.iter().chain(std::iter::repeat_n(empty, pad))
        })
    }

    pub fn apply_tool_started(&mut self, payload: ToolStartedPayload) {
        self.apply_tool_started_with_live(payload, true);
    }

    pub fn apply_tool_started_with_live(&mut self, payload: ToolStartedPayload, is_live: bool) {
        if is_live {
            self.close_active_thinking(Instant::now());
        }
        let args_summary = payload.args_summary.clone();
        let status = if !is_live {
            ToolCardStatus::Failed {
                duration_ms: None,
                exit_code: None,
            }
        } else {
            match payload.phase {
                ToolPhase::ArgsReceived => ToolCardStatus::Pending,
                ToolPhase::Executing | ToolPhase::Unknown(_) => ToolCardStatus::Running,
            }
        };
        let language = args_summary.as_deref().and_then(infer_language_from_summary);

        if let Some(parent_id) = &payload.parent_tool_call_id
            && let Some(&parent_idx) = self.tool_id_to_index.get(parent_id)
        {
            let tool_call_id = payload.tool_call_id.clone();
            let parent_id_owned = parent_id.clone();
            self.mutate_entry_body(parent_idx, None, |_, body| {
                if let Some(child) = body
                    .child_tools
                    .iter_mut()
                    .find(|c| c.card.tool_call_id == payload.tool_call_id)
                {
                    child.card.status = status;
                    if args_summary.is_some() {
                        child.card.args_summary = args_summary;
                    }
                    if language.is_some() {
                        child.card.language = language;
                    }
                    if !payload.tool_name.is_empty() {
                        child.card.tool_name = payload.tool_name;
                    }
                } else {
                    body.child_tools.push(ToolCardData {
                        card: CompactToolCard {
                            tool_call_id: payload.tool_call_id,
                            parent_tool_call_id: Some(parent_id_owned),
                            tool_name: payload.tool_name,
                            args_summary,
                            codemode_script: None,
                            status,
                            output_preview: String::new(),
                            diff: None,
                            language,
                            truncated: false,
                            total_lines: None,
                            expanded_override: None,
                            history_missing_result: false,
                            custom_rendered_lines: payload.rendered_lines,
                        },
                        body_ref: None,
                        fetched_text: None,
                    });
                }
            });
            self.tool_id_to_index.insert(tool_call_id, parent_idx);
            return;
        }

        if let Some(&idx) = self.tool_id_to_index.get(&payload.tool_call_id) {
            self.mutate_entry_body(idx, Some(is_live), |_, body| {
                if let Some(data) = &mut body.tool_card {
                    data.card.status = status;
                    if args_summary.is_some() {
                        data.card.args_summary = args_summary;
                    }
                    if language.is_some() {
                        data.card.language = language;
                    }
                    if payload.rendered_lines.is_some() {
                        data.card.custom_rendered_lines = payload.rendered_lines;
                    }
                }
            });
            return;
        }

        let tool_call_id = payload.tool_call_id.clone();
        let mut body = HydratedBody::empty();
        body.tool_card = Some(ToolCardData {
            card: CompactToolCard {
                tool_call_id: payload.tool_call_id,
                parent_tool_call_id: payload.parent_tool_call_id,
                tool_name: payload.tool_name,
                args_summary,
                codemode_script: None,
                status,
                output_preview: String::new(),
                diff: None,
                language,
                truncated: false,
                total_lines: None,
                expanded_override: None,
                history_missing_result: false,
                custom_rendered_lines: payload.rendered_lines,
            },
            body_ref: None,
            fetched_text: None,
        });
        body.recompute_bytes();
        let idx = self.push_entry(payload.live_id, EntryKind::ToolCall, is_live, 0, body);
        self.tool_id_to_index.insert(tool_call_id, idx);
        if !self.follow_tail {
            self.unread_count = self.unread_count.saturating_add(1);
        }
    }

    /// Strictly replaces preview text (`replace == true` by protocol contract).
    pub fn apply_tool_preview(&mut self, payload: ToolPreviewPayload) {
        let Some(&idx) = self
            .tool_id_to_index
            .get(&payload.tool_call_id)
            .or_else(|| self.live_id_to_index.get(&payload.live_id))
        else {
            return;
        };
        self.mutate_entry_body(idx, None, |_, body| {
            if let Some(data) = find_tool_card_mut(body, &payload.tool_call_id) {
                if data.card.kind() == metis_tui_widgets::KnownToolKind::Codemode {
                    if !payload.preview_text.is_empty()
                        && matches!(data.card.status, ToolCardStatus::Pending | ToolCardStatus::Running)
                        && !payload.preview_text.starts_with("Script completed")
                        && !payload.preview_text.starts_with("Script failed")
                    {
                        data.card.codemode_script = Some(payload.preview_text);
                    }
                    return;
                }
                data.card.output_preview = payload.preview_text;
                data.card.truncated = payload.truncated;
                data.body_ref = payload.body_ref.clone();
                if payload.rendered_lines.is_some() {
                    data.card.custom_rendered_lines = payload.rendered_lines;
                }
            }
        });
    }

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
                rendered_lines: None,
                rendered_width: None,
            });
        }
        let Some(&idx) = self.tool_id_to_index.get(&payload.tool_call_id) else {
            return;
        };
        let hydrated_images: Vec<EntryImage> = payload
            .images
            .into_iter()
            .map(|img| {
                let raw = img
                    .data
                    .as_deref()
                    .and_then(|b64| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok());
                let id = self.image_ids.allocate();
                EntryImage::from_raw(id, img.mime_type, img.path, raw.as_deref())
            })
            .collect();
        self.mutate_entry_body(idx, None, |entry, body| {
            if let Some(data) = find_tool_card_mut(body, &payload.tool_call_id) {
                let prev_exit = match data.card.status {
                    ToolCardStatus::Failed { exit_code, .. } => exit_code,
                    _ => None,
                };
                let duration_ms = payload.duration_ms.or_else(|| {
                    (data.card.kind() == metis_tui_widgets::KnownToolKind::Codemode)
                        .then(|| metis_tui_widgets::parse_codemode_wall_time_ms(&payload.preview_text))
                        .flatten()
                });
                data.card.status = if payload.is_error {
                    ToolCardStatus::Failed {
                        duration_ms,
                        exit_code: prev_exit,
                    }
                } else {
                    ToolCardStatus::Succeeded { duration_ms }
                };
                if !payload.preview_text.is_empty() || data.card.output_preview.is_empty() {
                    data.card.output_preview = payload.preview_text;
                }
                if let Some(diff_text) = payload.diff.filter(|d| !d.trim().is_empty()) {
                    data.card.diff = Some(ToolDiffPayload::Unified {
                        diff: diff_text,
                        language: data.card.language.clone(),
                    });
                }
                data.card.truncated = payload.truncated;
                data.body_ref = payload.body_ref.clone();
                if payload.rendered_lines.is_some() {
                    data.card.custom_rendered_lines = payload.rendered_lines;
                }
            }
            if !hydrated_images.is_empty() {
                let has_placeholder = hydrated_images.iter().any(|img| img.png_bytes.is_none());
                body.images.extend(hydrated_images);
                if has_placeholder && entry.body_ref.is_none() {
                    entry.body_ref = payload.body_ref.clone().or_else(|| {
                        Some(BodyRef {
                            entry_id: entry.id.clone(),
                            block_id: None,
                            total_bytes: 0,
                            mime_type: None,
                        })
                    });
                }
            }
            if body.tool_card.as_ref().is_some_and(|c| {
                matches!(
                    c.card.status,
                    ToolCardStatus::Succeeded { .. } | ToolCardStatus::Failed { .. }
                )
            }) {
                if let Some(body) = entry.hydrated.as_mut() {
                    if let Some(data) = body.tool_card.as_mut()
                        && matches!(data.card.status, ToolCardStatus::Pending | ToolCardStatus::Running)
                    {
                        data.card.status = ToolCardStatus::Failed {
                            duration_ms: None,
                            exit_code: None,
                        };
                    }
                    for child in &mut body.child_tools {
                        if matches!(child.card.status, ToolCardStatus::Pending | ToolCardStatus::Running) {
                            child.card.status = ToolCardStatus::Failed {
                                duration_ms: None,
                                exit_code: None,
                            };
                        }
                    }
                    if let Some(bash) = body.bash_card.as_mut() {
                        bash.running = false;
                    }
                }
                entry.is_live = false;
            }
        });
    }

    pub fn apply_entry_link(&mut self, payload: EntryLinkPayload) {
        let Some(live_id) = payload.live_id.as_deref() else {
            return;
        };

        if live_id.starts_with("local-") {
            if let Some(&idx) = self.id_to_index.get(live_id) {
                self.rebind_entry_id(idx, payload.entry_id, payload.parent_id, payload.durability);
            } else if let Some((text, images)) = self.pending_queued_users.remove(live_id) {
                self.push_linked_user_entry(payload.entry_id, payload.parent_id, payload.durability, text, images);
            } else if !self.id_to_index.contains_key(&payload.entry_id) {
                self.unmatched_user_links.insert(
                    live_id.to_string(),
                    (payload.entry_id, payload.parent_id, payload.durability),
                );
            }
            return;
        }

        if live_id.starts_with("external-user") || live_id.starts_with("external-custom:") {
            let kind = if let Some(custom_type) = live_id.strip_prefix("external-custom:") {
                EntryKind::Custom(custom_type.to_string())
            } else {
                EntryKind::User
            };
            if !self.id_to_index.contains_key(&payload.entry_id) {
                let touch = self.next_touch();
                let entry_id = payload.entry_id.clone();
                let idx = self.entries.len();
                self.id_to_index.insert(entry_id.clone(), idx);
                self.entries.push(DocEntry {
                    id: entry_id.clone(),
                    live_id: None,
                    parent_id: payload.parent_id,
                    kind,
                    timestamp: String::new(),
                    durability: Some(payload.durability),
                    raw_bytes: 0,
                    oversized: false,
                    truncated: false,
                    body_ref: Some(BodyRef {
                        entry_id,
                        block_id: None,
                        total_bytes: 0,
                        mime_type: None,
                    }),
                    image_rehydration_exhausted: false,
                    last_touch: touch,
                    estimated_rows: 2,
                    is_live: false,
                    cached_prompt_preview: None,
                    hydrated: None,
                    rendered: None,
                });
                if !self.follow_tail {
                    self.unread_count = self.unread_count.saturating_add(1);
                }
                self.invalidate_row_starts();
            }
            return;
        }

        if let Some(&idx) = self.live_id_to_index.get(live_id) {
            self.rebind_entry_id(idx, payload.entry_id, payload.parent_id, payload.durability);
            if self.entries[idx].kind == EntryKind::Assistant {
                self.close_thinking_runs_for_entry(idx, Instant::now());
            }
        }
    }

    fn rebind_entry_id(
        &mut self,
        idx: usize,
        entry_id: String,
        parent_id: Option<String>,
        durability: Durability,
    ) {
        let old_id = self.entries[idx].id.clone();
        self.entries[idx].id = entry_id.clone();
        self.entries[idx].parent_id = parent_id;
        self.entries[idx].durability = Some(durability);
        self.id_to_index.remove(&old_id);
        self.id_to_index.insert(entry_id.clone(), idx);
        if old_id != entry_id {
            self.in_flight_body_reloads.remove(&old_id);
            self.in_flight_body_reqs.retain(|_, eid| eid != &old_id);
            self.pending_body_chunks.remove(&old_id);
        }
        let old_overrides: Vec<(usize, ThinkingDisplayMode)> = self
            .thinking_overrides
            .iter()
            .filter_map(|((id, run), &mode)| (id == &old_id).then_some((*run, mode)))
            .collect();
        for (run, mode) in old_overrides {
            self.thinking_overrides.remove(&(old_id.clone(), run));
            self.thinking_overrides.insert((entry_id.clone(), run), mode);
        }
        let old_scrolls: Vec<(usize, Option<usize>)> = self
            .thinking_peek_scroll
            .iter()
            .filter_map(|((id, run), &top)| (id == &old_id).then_some((*run, top)))
            .collect();
        for (run, top) in old_scrolls {
            self.thinking_peek_scroll.remove(&(old_id.clone(), run));
            self.thinking_peek_scroll.insert((entry_id.clone(), run), top);
        }
        if let Some(exp) = self.local_expanded_overrides.remove(&old_id) {
            self.local_expanded_overrides.insert(entry_id.clone(), exp);
        }
        if let Some(bref) = &mut self.entries[idx].body_ref {
            bref.entry_id = entry_id.clone();
        }
        if let Some(anchor) = &mut self.anchor
            && anchor.entry_id == old_id
        {
            anchor.entry_id = entry_id;
        }
    }

    fn push_linked_user_entry(
        &mut self,
        entry_id: String,
        parent_id: Option<String>,
        durability: Durability,
        text: String,
        images: Vec<EntryImage>,
    ) {
        if self.id_to_index.contains_key(&entry_id) {
            return;
        }
        let mut body = HydratedBody::empty();
        body.blocks.push(ContentBlock {
            part_id: "0".into(),
            block_kind: "text".into(),
            text: text.clone(),
            next_byte_offset: text.len() as u64,
        });
        body.images = images;
        body.recompute_bytes();
        let raw_bytes = text.len() as u64;
        let idx = self.push_entry(entry_id, EntryKind::User, false, raw_bytes, body);
        self.entries[idx].parent_id = parent_id;
        self.entries[idx].durability = Some(durability);
    }

    pub fn queue_pending_user_prompt(&mut self, local_id: String, text: String, images: Vec<EntryImage>) {
        if let Some((entry_id, parent_id, durability)) = self.unmatched_user_links.remove(&local_id) {
            self.push_linked_user_entry(entry_id, parent_id, durability, text, images);
            return;
        }
        self.pending_queued_users.insert(local_id, (text, images));
    }

    pub fn mark_live_settled_with_outcome(
        &mut self,
        stop_reason: Option<String>,
        error_message: Option<String>,
        thinking_ms: Option<u64>,
    ) {
        let now = Instant::now();
        let mut settled_any = false;
        let last_live_assistant = self
            .entries
            .iter()
            .rposition(|entry| entry.is_live && entry.kind == EntryKind::Assistant);
        let mut fold_keys: Vec<(String, usize)> = Vec::new();
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            if entry.is_live {
                if entry.kind == EntryKind::Assistant
                    && let Some(body) = entry.hydrated.as_mut()
                {
                    if Some(idx) == last_live_assistant {
                        if let Some(reason) = stop_reason.clone() {
                            body.stop_reason = Some(reason);
                        }
                        if let Some(err) = error_message.clone() {
                            body.error_message = Some(err);
                        }
                    }
                    for (run_idx, clock) in body.thinking_runs.iter_mut().enumerate() {
                        clock.close(now);
                        if !clock.folded_on_end {
                            clock.folded_on_end = true;
                            fold_keys.push((entry.id.clone(), run_idx));
                        }
                    }
                    if Some(idx) == last_live_assistant
                        && let Some(ms) = thinking_ms
                        && body.thinking_runs.is_empty()
                    {
                        let slots = rendered_thinking_run_slots(&body.blocks);
                        for _ in slots {
                            body.thinking_runs.push(ThinkingRunClock {
                                started_at: None,
                                ended_at: Some(now),
                                duration_ms: Some(ms),
                                folded_on_end: true,
                            });
                        }
                    }
                }
                if let Some(body) = entry.hydrated.as_mut() {
                    if let Some(data) = body.tool_card.as_mut()
                        && matches!(data.card.status, ToolCardStatus::Pending | ToolCardStatus::Running)
                    {
                        data.card.status = ToolCardStatus::Failed {
                            duration_ms: None,
                            exit_code: None,
                        };
                    }
                    for child in &mut body.child_tools {
                        if matches!(child.card.status, ToolCardStatus::Pending | ToolCardStatus::Running) {
                            child.card.status = ToolCardStatus::Failed {
                                duration_ms: None,
                                exit_code: None,
                            };
                        }
                    }
                    if let Some(bash) = body.bash_card.as_mut() {
                        bash.running = false;
                    }
                }
                entry.is_live = false;
                if let Some(rendered) = entry.rendered.take() {
                    self.cached_bytes = self.cached_bytes.saturating_sub(rendered.accounted_bytes);
                }
                settled_any = true;
            }
        }
        for key in fold_keys {
            self.thinking_overrides.remove(&key);
            self.thinking_peek_scroll.remove(&key);
        }
        self.live_indices.clear();
        if settled_any {
            self.streaming_md.invalidate();
            self.streaming_md_key = None;
            self.invalidate_row_starts();
        }
    }

    pub fn apply_body_part(&mut self, part: BodyPartResultPayload) {
        self.apply_body_part_for_req(None, part);
    }

    pub fn apply_body_part_for_req(&mut self, req_id: Option<&str>, mut part: BodyPartResultPayload) {
        if let Some(rid) = req_id {
            if !self.in_flight_body_reqs.is_empty() && !self.in_flight_body_reqs.contains_key(rid) {
                return;
            }
            self.in_flight_body_reqs.remove(rid);
            if !self.in_flight_body_reqs.values().any(|eid| eid == &part.entry_id) {
                self.in_flight_body_reloads.remove(&part.entry_id);
            }
        } else {
            self.in_flight_body_reloads.remove(&part.entry_id);
            self.in_flight_body_reqs.retain(|_, eid| eid != &part.entry_id);
        }
        let Some(&idx) = self
            .id_to_index
            .get(&part.entry_id)
            .or_else(|| self.tool_id_to_index.get(&part.entry_id))
        else {
            return;
        };
        let was_dehydrated = self.entries[idx].hydrated.is_none();
        let needs_image_rehydrate = self.entries[idx].has_pending_image_rehydration();
        let max_buf_bytes = if needs_image_rehydrate {
            MAX_IMAGE_REHYDRATE_BUFFER_BYTES
        } else {
            MAX_REHYDRATE_BUFFER_BYTES
        };
        let needs_buffer = was_dehydrated
            || needs_image_rehydrate
            || self.pending_body_chunks.contains_key(&part.entry_id)
            || (part.byte_offset == 0
                && !part.eof
                && part.text.as_deref().is_some_and(|t| t.trim_start().starts_with('{')));
        if needs_buffer
            && let Some(chunk) = part.text.as_deref()
            && (!part.eof || self.pending_body_chunks.contains_key(&part.entry_id))
        {
            let (expected_off, buf) = self
                .pending_body_chunks
                .entry(part.entry_id.clone())
                .or_insert_with(|| (0, String::new()));
            if part.byte_offset == 0 {
                buf.clear();
                *expected_off = 0;
            } else if part.byte_offset != *expected_off {
                return;
            }
            let progressed = !chunk.is_empty();
            if progressed {
                buf.push_str(chunk);
                *expected_off = part.byte_offset.saturating_add(chunk.len() as u64);
            }
            if !part.eof && progressed && buf.len() < max_buf_bytes {
                return;
            }
            let (_, assembled) = self
                .pending_body_chunks
                .remove(&part.entry_id)
                .unwrap_or((0, String::new()));
            part.text = Some(assembled);
            part.byte_offset = 0;
        }
        if (was_dehydrated || needs_image_rehydrate)
            && part.byte_offset == 0
            && part.eof
            && let Some(raw) = part.text.as_deref()
            && let Some(val) = parse_json_object(raw)
        {
            let synthetic = synthetic_history_item(&self.entries[idx], val, part.truncated);
            let kind = self.entries[idx].kind.clone();
            if let Some(rehydrated) = hydrate_from_history_item(&synthetic, &kind, &mut self.image_ids) {
                let touch = self.next_touch();
                let entry = &mut self.entries[idx];
                let old_bytes = entry.cached_bytes();
                entry.last_touch = touch;
                entry.truncated = part.truncated;
                if was_dehydrated {
                    entry.hydrated = Some(rehydrated);
                } else if let Some(existing) = &mut entry.hydrated {
                    if !rehydrated.images.is_empty() {
                        existing.images = rehydrated.images;
                    }
                    existing.recompute_bytes();
                    entry.image_rehydration_exhausted = true;
                }
                entry.rendered = None;
                let new_bytes = entry.cached_bytes();
                self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
                if was_dehydrated {
                    self.index_hydrated_tools(idx);
                    self.reconcile_tool_results_for_slice(idx..idx + 1);
                }
                self.invalidate_row_starts();
                return;
            }
        }
        if needs_image_rehydrate && !was_dehydrated {
            self.entries[idx].image_rehydration_exhausted = true;
            return;
        }
        if was_dehydrated
            && part.byte_offset == 0
            && !part.eof
            && let Some(raw) = part.text.as_deref()
            && let Some(fallback_body) = hydrate_truncated_json_entry(&self.entries[idx], raw, part.total_bytes)
        {
            let touch = self.next_touch();
            let entry = &mut self.entries[idx];
            let old_bytes = entry.cached_bytes();
            entry.last_touch = touch;
            entry.truncated = true;
            entry.hydrated = Some(fallback_body);
            entry.rendered = None;
            let new_bytes = entry.cached_bytes();
            self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
            if matches!(self.entries[idx].kind, EntryKind::ToolResult | EntryKind::ToolCall) {
                self.reconcile_tool_result_with_assistant_call(idx);
            }
            self.invalidate_row_starts();
            return;
        }
        self.mutate_entry_body(idx, None, |entry, body| {
            let Some(text) = part.text else {
                return;
            };
            if was_dehydrated {
                if matches!(entry.kind, EntryKind::ToolCall | EntryKind::ToolResult) {
                    body.tool_card = Some(ToolCardData {
                        card: CompactToolCard {
                            tool_call_id: entry.id.clone(),
                            parent_tool_call_id: None,
                            tool_name: "tool".into(),
                            args_summary: None,
                            codemode_script: None,
                            status: ToolCardStatus::Succeeded { duration_ms: None },
                            output_preview: text,
                            diff: None,
                            language: None,
                            truncated: part.truncated,
                            total_lines: None,
                            expanded_override: None,
                            history_missing_result: false,
                            custom_rendered_lines: None,
                        },
                        body_ref: entry.body_ref.clone(),
                        fetched_text: None,
                    });
                } else {
                    let next_byte_offset = text.len() as u64;
                    body.blocks.push(ContentBlock {
                        part_id: "0".into(),
                        block_kind: "text".into(),
                        text,
                        next_byte_offset,
                    });
                }
                entry.truncated = part.truncated;
                return;
            }
            if let Some(data) = find_tool_card_mut(body, &part.entry_id) {
                let extracted = extract_tool_expansion_text(&text, part.byte_offset, part.eof, part.total_bytes);
                let target = data.fetched_text.get_or_insert_with(String::new);
                if part.byte_offset == 0 {
                    target.clear();
                }
                target.push_str(&extracted);
                data.card.truncated = part.truncated || !part.eof;
            } else if matches!(entry.kind, EntryKind::ToolCall | EntryKind::ToolResult)
                && let Some(data) = body.tool_card.as_mut()
            {
                let extracted = extract_tool_expansion_text(&text, part.byte_offset, part.eof, part.total_bytes);
                let target = data.fetched_text.get_or_insert_with(String::new);
                if part.byte_offset == 0 {
                    target.clear();
                }
                target.push_str(&extracted);
                data.card.truncated = part.truncated || !part.eof;
            } else if part.byte_offset > 0
                && body.fetched_body.is_none()
                && body.blocks.len() == 1
                && body.blocks[0].part_id == "0"
            {
                body.blocks[0].text.push_str(&text);
                body.blocks[0].next_byte_offset = body.blocks[0].text.len() as u64;
                entry.truncated = part.truncated;
            } else {
                let target = body.fetched_body.get_or_insert_with(String::new);
                if part.byte_offset == 0 {
                    target.clear();
                }
                target.push_str(&text);
                entry.truncated = part.truncated;
            }
        });
    }

    pub fn apply_loaded_turn_images(&mut self, local_id: &str, loaded: Vec<EntryImage>) -> bool {
        if loaded.is_empty() {
            return false;
        }
        if let Some((_, queued_images)) = self.pending_queued_users.get_mut(local_id) {
            let mut updated = false;
            for img in loaded {
                if let Some(slot) = queued_images.iter_mut().find(|q| q.image_id == img.image_id) {
                    *slot = img;
                    updated = true;
                }
            }
            return updated;
        }
        let target_idx = self.id_to_index.get(local_id).copied().or_else(|| {
            let ids: Vec<u32> = loaded.iter().map(|i| i.image_id).collect();
            self.entries.iter().position(|e| {
                e.hydrated
                    .as_ref()
                    .is_some_and(|h| h.images.iter().any(|img| ids.contains(&img.image_id)))
            })
        });
        let Some(idx) = target_idx else {
            return false;
        };
        if self.entries[idx].hydrated.is_none() {
            return false;
        }
        let mut updated = false;
        self.mutate_entry_body(idx, None, |_, body| {
            for img in loaded {
                if let Some(slot) = body.images.iter_mut().find(|i| i.image_id == img.image_id) {
                    let prev_gen = slot.generation;
                    *slot = img;
                    slot.generation = prev_gen.saturating_add(1);
                    updated = true;
                }
            }
        });
        updated
    }

    /// Read-only estimate of whether a sticky prompt header will be shown for `viewport_height`.
    pub fn has_sticky_prompt(&self, viewport_height: usize) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let cache = self.ensure_row_starts();
        let scroll_top = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
        self.find_sticky_prompt(&cache.starts, scroll_top).is_some()
    }

    pub fn is_at_document_top(&self, viewport_height: usize) -> bool {
        if self.entries.is_empty() {
            return true;
        }
        let cache = self.ensure_row_starts();
        self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height) == 0
    }

    pub fn build_viewport(
        &mut self,
        width: u16,
        viewport_height: usize,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
    ) -> RenderedTranscriptView {
        let prepared = self.prepare_viewport(width, viewport_height, theme, tools_expanded, thinking_mode);
        let mut rows = Vec::new();
        self.collect_prepared_rows(&prepared, &mut rows);
        RenderedTranscriptView {
            rows,
            total_rows: prepared.total_rows,
            scroll_top: prepared.scroll_top,
            visible_entry_range: prepared.visible_entry_range,
            sticky_prompt: prepared.sticky_prompt,
            sticky_prompt_entry_id: prepared.sticky_prompt_entry_id,
            images: prepared.images,
            clickable_cards: prepared.clickable_cards,
        }
    }

    pub fn prepare_viewport(
        &mut self,
        width: u16,
        viewport_height: usize,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
    ) -> PreparedViewport {
        let width = width.max(8);
        let width_changed = width != self.last_render_width;
        self.last_render_width = width;
        self.last_thinking_mode = thinking_mode;

        if self.entries.is_empty() {
            return PreparedViewport {
                total_rows: 0,
                scroll_top: 0,
                visible_entry_range: 0..0,
                sticky_prompt: None,
                sticky_prompt_entry_id: None,
                images: Vec::new(),
                clickable_cards: Vec::new(),
            };
        }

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

        let count = self.entries.len();
        let (rough_vis_start, rough_vis_end) = {
            let cache = self.ensure_row_starts();
            let rough_top = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
            let rough_end = (rough_top + viewport_height).min(cache.total_rows);
            self.find_visible_entry_range(&cache.starts, rough_top, rough_end)
        };
        let lazy_start = rough_vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let lazy_end = (rough_vis_end + DEFAULT_OVERSCAN_ENTRIES).min(count);
        for idx in lazy_start..lazy_end {
            self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
        }
        let live_snapshot: Vec<usize> = self.live_indices.clone();
        for idx in live_snapshot {
            if idx < count && self.entries[idx].is_live {
                self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
            }
        }

        let (mut total_rows, mut scroll_top, mut view_end, mut vis_start, mut vis_end) = {
            let cache = self.ensure_row_starts();
            let top = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
            let end = (top + viewport_height).min(cache.total_rows);
            let (vs, ve) = self.find_visible_entry_range(&cache.starts, top, end);
            (cache.total_rows, top, end, vs, ve)
        };

        let mut rendered_extra = false;
        let kitty_graphics = self.kitty_graphics && self.show_images;
        let cell_dims = self.cell_dims;
        let color_cap = self.color_cap;
        let now = Instant::now();
        for idx in vis_start..vis_end {
            let entry_is_live = self.entries[idx].is_live;
            let sep_before = self.preceding_entry_was_tool(idx);
            let (_, thinking_hash) = self.thinking_inputs_and_hash(&self.entries[idx], thinking_mode, now);
            let local_exp = self.effective_entry_expanded(&self.entries[idx].id, tools_expanded);
            let (_, _, exp_hash) = self.exploration_group_for(idx);
            if self.entries[idx].rendered.as_ref().is_none_or(|r| {
                !r.matches(
                    width,
                    tools_expanded,
                    thinking_hash,
                    kitty_graphics,
                    cell_dims,
                    entry_is_live,
                    sep_before,
                    local_exp,
                    exp_hash,
                    color_cap,
                )
            }) {
                self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
                rendered_extra = true;
            }
        }
        if rendered_extra {
            let cache = self.ensure_row_starts();
            total_rows = cache.total_rows;
            scroll_top = self.resolve_scroll_top_with_starts(&cache.starts, total_rows, viewport_height);
            view_end = (scroll_top + viewport_height).min(total_rows);
            (vis_start, vis_end) = self.find_visible_entry_range(&cache.starts, scroll_top, view_end);
        }

        let touch = self.next_touch();
        let protected_start = vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let protected_end = (vis_end + DEFAULT_OVERSCAN_ENTRIES).min(count);
        for idx in protected_start..protected_end {
            self.entries[idx].last_touch = touch;
        }

        let (visible_images, clickable_cards, sticky_prompt_entry_id, sticky_prompt) = {
            let cache = self.ensure_row_starts();
            let mut visible_images = Vec::new();
            let mut clickable_cards = Vec::new();
            let mut vp_row_cursor = 0usize;
            for (idx, &r_start) in cache.starts.iter().enumerate().take(vis_end).skip(vis_start) {
                if let Some(rendered) = &self.entries[idx].rendered {
                    let first_vp_row = vp_row_cursor;
                    let r_end = r_start + rendered.rows.len();
                    let overlap_start = r_start.max(scroll_top);
                    let overlap_end = r_end.min(view_end);
                    if overlap_end > overlap_start {
                        vp_row_cursor += overlap_end - overlap_start;
                    }
                    let end_vp_row = vp_row_cursor;
                    if end_vp_row > first_vp_row {
                        match &self.entries[idx].kind {
                            EntryKind::Assistant if !rendered.thinking_runs.is_empty() => {
                                for tr in &rendered.thinking_runs {
                                    let abs_start = r_start + tr.local_start_row;
                                    let abs_end = r_start + tr.local_end_row;
                                    let ov_start = abs_start.max(scroll_top);
                                    let ov_end = abs_end.min(view_end);
                                    if ov_end > ov_start {
                                        clickable_cards.push(ClickableTranscriptCard {
                                            entry_id: self.entries[idx].id.clone(),
                                            custom_type: "thinking".into(),
                                            run_index: tr.run_index,
                                            start_row_in_viewport: ov_start - scroll_top,
                                            end_row_in_viewport: ov_end - scroll_top,
                                        });
                                    }
                                }
                            }
                            _ => {
                                let card_type = match &self.entries[idx].kind {
                                    EntryKind::Custom(ct) if ct == "goal-judge-summary" => Some(ct.clone()),
                                    EntryKind::Custom(ct)
                                        if ct == "context-prune-summary" || ct == "metis-subagent-attention" =>
                                    {
                                        Some("collapsible".into())
                                    }
                                    EntryKind::User if self.entries[idx].is_skill_user_entry() => {
                                        Some("collapsible".into())
                                    }
                                    EntryKind::Compaction | EntryKind::BranchSummary | EntryKind::Bash => {
                                        Some("collapsible".into())
                                    }
                                    EntryKind::ToolCall | EntryKind::ToolResult => Some("collapsible".into()),
                                    _ => None,
                                };
                                if let Some(custom_type) = card_type {
                                    clickable_cards.push(ClickableTranscriptCard {
                                        entry_id: self.entries[idx].id.clone(),
                                        custom_type,
                                        run_index: 0,
                                        start_row_in_viewport: first_vp_row,
                                        end_row_in_viewport: end_vp_row,
                                    });
                                }
                            }
                        }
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
            let (sticky_prompt_entry_id, sticky_prompt) = match self.find_sticky_prompt(&cache.starts, scroll_top) {
                Some((id, text)) => (Some(id), Some(text)),
                None => (None, None),
            };
            (visible_images, clickable_cards, sticky_prompt_entry_id, sticky_prompt)
        };

        self.enforce_budget(protected_start..protected_end);

        PreparedViewport {
            total_rows,
            scroll_top,
            visible_entry_range: vis_start..vis_end,
            sticky_prompt,
            sticky_prompt_entry_id,
            images: visible_images,
            clickable_cards,
        }
    }

    pub fn paint_prepared_viewport(&self, view: &PreparedViewport, buf: &mut CellBuffer, area: Rect) {
        let clip = area.intersect(buf.bounds());
        if clip.is_empty() || self.entries.is_empty() {
            return;
        }
        let scroll_top = view.scroll_top;
        let view_end = scroll_top.saturating_add(usize::from(clip.height));
        let cache = self.ensure_row_starts();
        let vis_end = view.visible_entry_range.end.min(self.entries.len());
        let vis_start = view.visible_entry_range.start.min(vis_end);
        for idx in vis_start..vis_end {
            let Some(&r_start) = cache.starts.get(idx) else {
                break;
            };
            let Some(rendered) = &self.entries[idx].rendered else {
                continue;
            };
            for (local_row, row) in rendered.rows.iter().enumerate() {
                let abs_row = r_start + local_row;
                if abs_row < scroll_top {
                    continue;
                }
                if abs_row >= view_end {
                    break;
                }
                let y = clip.y + (abs_row - scroll_top) as u16;
                let mut col = clip.x;
                for span in &row.cells {
                    if col >= clip.right() {
                        break;
                    }
                    col = buf.write_str_sanitized(
                        col,
                        y,
                        clip.right(),
                        &span.text,
                        span.style,
                        span.hyperlink.as_deref(),
                    );
                }
            }
        }
    }

    pub fn collect_prepared_rows(&self, view: &PreparedViewport, out: &mut Vec<StyledRow>) {
        out.clear();
        if self.entries.is_empty() {
            return;
        }
        let scroll_top = view.scroll_top;
        let view_end = view.total_rows;
        let cache = self.ensure_row_starts();
        let vis_end = view.visible_entry_range.end.min(self.entries.len());
        let vis_start = view.visible_entry_range.start.min(vis_end);
        for idx in vis_start..vis_end {
            let Some(&r_start) = cache.starts.get(idx) else {
                break;
            };
            let Some(rendered) = &self.entries[idx].rendered else {
                continue;
            };
            for (local_row, row) in rendered.rows.iter().enumerate() {
                let abs_row = r_start + local_row;
                if abs_row >= scroll_top && abs_row < view_end {
                    out.push(row.clone());
                }
            }
        }
    }

    pub fn collect_rows_range(
        &mut self,
        abs_start: usize,
        abs_end_inclusive: usize,
        width: u16,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
    ) -> Vec<StyledRow> {
        if self.entries.is_empty() || abs_start > abs_end_inclusive {
            return Vec::new();
        }
        let target_end = abs_end_inclusive.saturating_add(1);
        let (vis_start, vis_end) = {
            let cache = self.ensure_row_starts();
            self.find_visible_entry_range(&cache.starts, abs_start, target_end.min(cache.total_rows))
        };
        for idx in vis_start..vis_end {
            self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
        }
        let cache = self.ensure_row_starts();
        let mut out = Vec::new();
        for idx in vis_start..vis_end {
            let Some(&r_start) = cache.starts.get(idx) else {
                break;
            };
            let Some(rendered) = &self.entries[idx].rendered else {
                continue;
            };
            for (local_row, row) in rendered.rows.iter().enumerate() {
                let abs_row = r_start + local_row;
                if abs_row >= abs_start && abs_row <= abs_end_inclusive {
                    out.push(row.clone());
                }
            }
        }
        out
    }

    pub fn collect_viewport_rows(
        &mut self,
        width: u16,
        viewport_height: usize,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
        out: &mut Vec<StyledRow>,
    ) {
        let prepared = self.prepare_viewport(width, viewport_height, theme, tools_expanded, thinking_mode);
        self.collect_prepared_rows(&prepared, out);
    }

    pub fn dehydrated_entries_in_range(&self, range: Range<usize>) -> Vec<String> {
        let start = range.start.min(self.entries.len());
        let end = range.end.min(self.entries.len());
        self.entries[start..end]
            .iter()
            .filter(|e| e.body_ref.is_some() && (e.is_dehydrated() || e.has_pending_image_rehydration()))
            .map(|e| e.id.clone())
            .collect()
    }

    pub fn take_needed_rehydrations(
        &mut self,
        viewport_height: usize,
        max_in_flight: usize,
    ) -> (Vec<(SnapshotKey, String)>, Vec<String>) {
        if self.entries.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return (Vec::new(), Vec::new());
        };
        let (vis_start, vis_end) = {
            let cache = self.ensure_row_starts();
            let top = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
            let end = (top + viewport_height).min(cache.total_rows);
            self.find_visible_entry_range(&cache.starts, top, end)
        };
        let scan_start = vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let scan_end = (vis_end + DEFAULT_OVERSCAN_ENTRIES).min(self.entries.len());
        let visible_ids: HashSet<&str> = self.entries[scan_start..scan_end]
            .iter()
            .map(|e| e.id.as_str())
            .collect();

        let mut cancelled_reqs = Vec::new();
        self.in_flight_body_reqs.retain(|req_id, eid| {
            if visible_ids.contains(eid.as_str()) {
                true
            } else {
                cancelled_reqs.push(req_id.clone());
                false
            }
        });
        self.in_flight_body_reloads
            .retain(|eid| visible_ids.contains(eid.as_str()));
        self.pending_body_chunks
            .retain(|eid, _| visible_ids.contains(eid.as_str()));

        let mut ordered = self.dehydrated_entries_in_range(vis_start..vis_end);
        let mut above = self.dehydrated_entries_in_range(scan_start..vis_start);
        above.reverse();
        ordered.extend(above);
        ordered.extend(self.dehydrated_entries_in_range(vis_end..scan_end));

        let mut needed = Vec::new();
        for entry_id in ordered {
            if self.in_flight_body_reloads.len() >= max_in_flight {
                break;
            }
            if self.in_flight_body_reloads.insert(entry_id.clone()) {
                needed.push((snapshot.clone(), entry_id));
            }
        }
        (needed, cancelled_reqs)
    }

    pub fn take_needed_tool_expansions_in_viewport(
        &mut self,
        viewport_height: usize,
        max_in_flight: usize,
    ) -> Vec<(SnapshotKey, String)> {
        if self.entries.is_empty() || self.in_flight_body_reloads.len() >= max_in_flight {
            return Vec::new();
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return Vec::new();
        };
        let (vis_start, vis_end) = {
            let cache = self.ensure_row_starts();
            let top = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
            let end = (top + viewport_height).min(cache.total_rows);
            self.find_visible_entry_range(&cache.starts, top, end)
        };
        let start = vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let end = (vis_end + DEFAULT_OVERSCAN_ENTRIES).min(self.entries.len());
        let mut needed = Vec::new();
        for entry in self.entries[start..end].iter().rev() {
            if self.in_flight_body_reloads.len() >= max_in_flight {
                break;
            }
            if entry.durability.is_none() {
                continue;
            }
            let Some(body) = &entry.hydrated else {
                continue;
            };
            let needs_fetch = body
                .tool_card
                .as_ref()
                .is_some_and(|d| d.card.truncated && d.fetched_text.is_none())
                || body
                    .child_tools
                    .iter()
                    .any(|d| d.card.truncated && d.fetched_text.is_none());
            if needs_fetch && self.in_flight_body_reloads.insert(entry.id.clone()) {
                needed.push((snapshot.clone(), entry.id.clone()));
            }
        }
        needed
    }

    pub fn register_body_request(&mut self, req_id: String, entry_id: String) {
        self.in_flight_body_reloads.insert(entry_id.clone());
        self.in_flight_body_reqs.insert(req_id, entry_id);
    }

    pub fn pending_body_chunk_offset(&self, entry_id: &str) -> Option<u64> {
        self.pending_body_chunks.get(entry_id).map(|(off, _)| *off)
    }

    pub fn fail_body_request(&mut self, req_id: &str) {
        if let Some(entry_id) = self.in_flight_body_reqs.remove(req_id) {
            self.in_flight_body_reloads.remove(&entry_id);
            self.pending_body_chunks.remove(&entry_id);
            if let Some(&idx) = self
                .id_to_index
                .get(&entry_id)
                .or_else(|| self.tool_id_to_index.get(&entry_id))
                && self.entries[idx].has_pending_image_rehydration()
            {
                self.entries[idx].image_rehydration_exhausted = true;
            }
        }
    }

    pub fn scroll_by(&mut self, delta: i32, viewport_height: usize) {
        let target = {
            let cache = self.ensure_row_starts();
            let max_top = cache.total_rows.saturating_sub(viewport_height);
            let current = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
            let next = (current as i64 + i64::from(delta)).clamp(0, max_top as i64) as usize;
            self.compute_scroll_target(&cache.starts, next, max_top)
        };
        self.apply_scroll_target(target);
    }

    pub fn jump_to_ratio(&mut self, ratio: f64, viewport_height: usize) {
        let target = {
            let cache = self.ensure_row_starts();
            let max_top = cache.total_rows.saturating_sub(viewport_height);
            let row = ((max_top as f64) * ratio.clamp(0.0, 1.0)).round() as usize;
            self.compute_scroll_target(&cache.starts, row.min(max_top), max_top)
        };
        self.apply_scroll_target(target);
    }

    pub fn jump_to_bottom(&mut self) {
        self.follow_tail = true;
        self.anchor = None;
        self.unread_count = 0;
    }

    pub fn should_prefetch_older(&self, viewport_height: usize) -> bool {
        if !self.has_more_older || self.older_cursor.is_none() || !self.can_request_more_pages() {
            return false;
        }
        let cache = self.ensure_row_starts();
        let top = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
        top <= viewport_height.max(12)
    }

    pub fn plain_transcript_dump(&self, max_lines: usize) -> String {
        if max_lines == 0 {
            return String::new();
        }
        let mut rev_lines = Vec::with_capacity(max_lines.min(512));
        'outer: for entry in self.entries.iter().rev() {
            if let Some(rendered) = &entry.rendered {
                for row in rendered.rows.iter().rev() {
                    rev_lines.push(row.plain_text());
                    if rev_lines.len() >= max_lines {
                        break 'outer;
                    }
                }
            } else if let Some(body) = &entry.hydrated {
                for b in body.blocks.iter().rev() {
                    if b.block_kind != "thinking" || self.last_thinking_mode == ThinkingDisplayMode::Expanded {
                        for line in b.text.lines().rev() {
                            rev_lines.push(line.to_string());
                            if rev_lines.len() >= max_lines {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        rev_lines.reverse();
        rev_lines.join("\n")
    }

    pub fn enforce_budget(&mut self, protected: Range<usize>) {
        if self.cached_bytes <= self.max_budget_bytes {
            return;
        }
        let target_bytes = (self.max_budget_bytes * 3) / 4;
        let anchor_id = self.anchor.as_ref().map(|a| a.entry_id.as_str());
        let mut candidates: Vec<(u64, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(idx, e)| {
                !protected.contains(idx)
                    && !e.is_live
                    && anchor_id != Some(e.id.as_str())
                    && (e.durability.is_some() || e.body_ref.is_some())
                    && (e.hydrated.is_some() || e.rendered.is_some())
            })
            .map(|(idx, e)| (e.last_touch, idx))
            .collect();
        candidates.sort_unstable_by_key(|(touch, _)| *touch);

        let mut evicted_any = false;
        for (_, idx) in candidates {
            if self.cached_bytes <= target_bytes {
                break;
            }
            let entry = &mut self.entries[idx];
            if let Some(rendered) = &entry.rendered {
                entry.estimated_rows = rendered.rows.len().max(1);
            }
            if entry.kind == EntryKind::Assistant
                && let Some(body) = &entry.hydrated
            {
                for child in &body.child_tools {
                    if self.pending_child_tool_owner.get(&child.card.tool_call_id) == Some(&idx) {
                        self.pending_child_tool_owner.remove(&child.card.tool_call_id);
                    }
                }
            }
            let freed = entry.cached_bytes();
            entry.hydrated = None;
            entry.rendered = None;
            if entry.body_ref.is_none() {
                entry.body_ref = Some(BodyRef {
                    entry_id: entry.id.clone(),
                    block_id: None,
                    total_bytes: entry.raw_bytes.max(freed as u64),
                    mime_type: None,
                });
            }
            self.cached_bytes = self.cached_bytes.saturating_sub(freed);
            self.eviction_count = self.eviction_count.saturating_add(1);
            evicted_any = true;
        }
        if evicted_any {
            self.invalidate_row_starts();
        }
    }

    fn mutate_entry_body(
        &mut self,
        idx: usize,
        mark_live: Option<bool>,
        mutate: impl FnOnce(&mut DocEntry, &mut HydratedBody),
    ) {
        let touch = self.next_touch();
        let entry = &mut self.entries[idx];
        let old_bytes = entry.cached_bytes();
        entry.last_touch = touch;
        if let Some(live) = mark_live {
            entry.is_live = live;
            if live && !self.live_indices.contains(&idx) {
                self.live_indices.push(idx);
            }
        }
        let mut body = entry.hydrated.take().unwrap_or_else(HydratedBody::empty);
        mutate(entry, &mut body);
        body.recompute_bytes();
        entry.hydrated = Some(body);
        entry.rendered = None;
        let new_bytes = entry.cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
        self.invalidate_row_starts();
    }

    fn push_entry(
        &mut self,
        id: String,
        kind: EntryKind,
        is_live: bool,
        raw_bytes: u64,
        body: HydratedBody,
    ) -> usize {
        let touch = self.next_touch();
        let timestamp = if kind == EntryKind::User {
            super::render::now_utc_iso_string()
        } else {
            String::new()
        };
        let cached_prompt_preview = if kind == EntryKind::User {
            let mut parts = Vec::new();
            for blk in &body.blocks {
                for line in blk.text.lines() {
                    let t = line.trim();
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
            (!parts.is_empty()).then(|| parts.join(" "))
        } else {
            None
        };
        let entry = DocEntry {
            id: id.clone(),
            live_id: if is_live { Some(id) } else { None },
            parent_id: self.entries.last().map(|e| e.id.clone()),
            kind,
            timestamp,
            durability: None,
            raw_bytes,
            oversized: false,
            truncated: false,
            body_ref: None,
            image_rehydration_exhausted: false,
            last_touch: touch,
            estimated_rows: 2,
            is_live,
            cached_prompt_preview,
            hydrated: Some(body),
            rendered: None,
        };
        let entry_rows = entry.row_count();
        self.cached_bytes += entry.cached_bytes();
        let idx = self.entries.len();
        self.id_to_index.insert(entry.id.clone(), idx);
        if let Some(lid) = &entry.live_id {
            self.live_id_to_index.insert(lid.clone(), idx);
        }
        if is_live {
            self.live_indices.push(idx);
        }
        {
            let cache = self.row_starts_cache.get_mut();
            if !cache.dirty && cache.starts.len() == self.entries.len() {
                cache.starts.push(cache.total_rows);
                cache.total_rows += entry_rows;
            } else {
                cache.dirty = true;
            }
        }
        self.entries.push(entry);
        idx
    }

    fn next_touch(&mut self) -> u64 {
        self.touch_clock = self.touch_clock.saturating_add(1);
        self.touch_clock
    }

    fn reconcile_tool_results_for_slice(&mut self, range: Range<usize>) {
        for idx in range {
            match self.entries[idx].kind {
                EntryKind::Assistant => self.reconcile_assistant_child_tools(idx),
                EntryKind::ToolResult | EntryKind::ToolCall => {
                    self.reconcile_tool_result_with_assistant_call(idx);
                }
                _ => {}
            }
        }
    }

    fn reconcile_assistant_child_tools(&mut self, assistant_idx: usize) {
        let Some(child_ids): Option<Vec<String>> = self
            .entries
            .get(assistant_idx)
            .and_then(|e| e.hydrated.as_ref())
            .filter(|b| !b.child_tools.is_empty())
            .map(|b| b.child_tools.iter().map(|c| c.card.tool_call_id.clone()).collect())
        else {
            return;
        };
        for tool_call_id in child_ids {
            if let Some(&result_idx) = self.tool_id_to_index.get(&tool_call_id)
                && result_idx > assistant_idx
                && matches!(
                    self.entries[result_idx].kind,
                    EntryKind::ToolResult | EntryKind::ToolCall
                )
            {
                self.reconcile_tool_result_with_assistant_call(result_idx);
            }
        }
    }

    fn reconcile_tool_result_with_assistant_call(&mut self, result_idx: usize) {
        let Some(tool_call_id) = self
            .entries
            .get(result_idx)
            .and_then(|e| e.hydrated.as_ref())
            .and_then(|b| b.tool_card.as_ref())
            .map(|c| c.card.tool_call_id.clone())
        else {
            return;
        };
        if tool_call_id.is_empty() {
            return;
        }
        let Some(&a_idx) = self.pending_child_tool_owner.get(&tool_call_id) else {
            return;
        };
        if a_idx >= result_idx || self.entries.get(a_idx).is_none_or(|e| e.kind != EntryKind::Assistant) {
            return;
        }
        let Some(child_pos) = self.entries[a_idx]
            .hydrated
            .as_ref()
            .and_then(|b| b.child_tools.iter().position(|c| c.card.tool_call_id == tool_call_id))
        else {
            self.pending_child_tool_owner.remove(&tool_call_id);
            return;
        };
        self.pending_child_tool_owner.remove(&tool_call_id);
        let old_a_bytes = self.entries[a_idx].cached_bytes();
        let removed = self.entries[a_idx]
            .hydrated
            .as_mut()
            .map(|b| {
                let item = b.child_tools.remove(child_pos);
                b.recompute_bytes();
                item
            });
        self.entries[a_idx].rendered = None;
        let new_a_bytes = self.entries[a_idx].cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_a_bytes) + new_a_bytes;

        let Some(call_data) = removed else {
            return;
        };
        let old_r_bytes = self.entries[result_idx].cached_bytes();
        if let Some(body) = self.entries[result_idx].hydrated.as_mut() {
            if let Some(card) = body.tool_card.as_mut() {
                if card.card.tool_name == "tool" && !call_data.card.tool_name.is_empty() {
                    card.card.tool_name = call_data.card.tool_name;
                }
                if card.card.args_summary.is_none() {
                    card.card.args_summary = call_data.card.args_summary;
                }
                if card.card.codemode_script.is_none() {
                    card.card.codemode_script = call_data.card.codemode_script;
                }
                if card.card.language.is_none() {
                    card.card.language = call_data.card.language;
                }
                if let Some(lang) = card.card.language.as_ref()
                    && let Some(diff) = card.card.diff.as_mut()
                {
                    match diff {
                        metis_tui_widgets::ToolDiffPayload::Unified { language, .. }
                        | metis_tui_widgets::ToolDiffPayload::BeforeAfter { language, .. } => {
                            if language.is_none() {
                                *language = Some(lang.clone());
                            }
                        }
                    }
                }
            }
            body.recompute_bytes();
        }
        self.entries[result_idx].rendered = None;
        let new_r_bytes = self.entries[result_idx].cached_bytes();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_r_bytes) + new_r_bytes;
        self.invalidate_row_starts();
    }

    fn shift_indices_after_prepend(&mut self, added: usize) {
        for idx in self.id_to_index.values_mut() {
            *idx += added;
        }
        for idx in self.live_id_to_index.values_mut() {
            *idx += added;
        }
        for idx in self.tool_id_to_index.values_mut() {
            *idx += added;
        }
        for idx in self.pending_child_tool_owner.values_mut() {
            *idx += added;
        }
        for idx in &mut self.live_indices {
            *idx += added;
        }
        for idx in 0..added {
            self.index_entry(idx);
        }
    }

    fn index_hydrated_tools(&mut self, idx: usize) {
        let entry = &self.entries[idx];
        let Some(body) = &entry.hydrated else {
            return;
        };
        let is_assistant = entry.kind == EntryKind::Assistant;
        if let Some(data) = &body.tool_card {
            upsert_max_index(&mut self.tool_id_to_index, &data.card.tool_call_id, idx);
        }
        for child in &body.child_tools {
            upsert_max_index(&mut self.tool_id_to_index, &child.card.tool_call_id, idx);
            if is_assistant && !child.card.tool_call_id.is_empty() {
                upsert_max_index(&mut self.pending_child_tool_owner, &child.card.tool_call_id, idx);
            }
        }
    }

    fn index_entry(&mut self, idx: usize) {
        let entry = &self.entries[idx];
        self.id_to_index.insert(entry.id.clone(), idx);
        if let Some(lid) = &entry.live_id {
            self.live_id_to_index.insert(lid.clone(), idx);
        }
        if entry.is_live {
            self.live_indices.push(idx);
        }
        self.index_hydrated_tools(idx);
    }

    fn rebuild_indices(&mut self) {
        self.id_to_index.clear();
        self.live_id_to_index.clear();
        self.tool_id_to_index.clear();
        self.pending_child_tool_owner.clear();
        self.live_indices.clear();
        for idx in 0..self.entries.len() {
            self.index_entry(idx);
        }
    }

    fn invalidate_row_starts(&mut self) {
        self.row_starts_cache.get_mut().dirty = true;
    }

    fn ensure_row_starts(&self) -> Ref<'_, RowStartsCache> {
        if self.row_starts_cache.borrow().dirty {
            let mut cache = self.row_starts_cache.borrow_mut();
            if cache.dirty {
                cache.starts.clear();
                cache.starts.reserve(self.entries.len());
                let mut cursor = 0usize;
                for entry in &self.entries {
                    cache.starts.push(cursor);
                    cursor += entry.row_count();
                }
                cache.total_rows = cursor;
                cache.dirty = false;
            }
        }
        self.row_starts_cache.borrow()
    }

    pub fn custom_renderable_entry_ids(&self, include_unrendered_candidates: bool) -> Vec<String> {
        let mut out = Vec::new();
        for entry in &self.entries {
            if entry.is_live {
                continue;
            }
            if let Some(body) = &entry.hydrated {
                let has_custom = body.custom_rendered_lines.is_some()
                    || body
                        .tool_card
                        .as_ref()
                        .is_some_and(|c| c.card.custom_rendered_lines.is_some());
                if has_custom {
                    out.push(entry.id.clone());
                    continue;
                }
            }
            if include_unrendered_candidates {
                match &entry.kind {
                    EntryKind::ToolResult => {
                        if let Some(card) = entry.hydrated.as_ref().and_then(|b| b.tool_card.as_ref()) {
                            let lower = card.card.tool_name.to_ascii_lowercase();
                            if !matches!(
                                lower.as_str(),
                                "read"
                                    | "edit"
                                    | "write"
                                    | "bash"
                                    | "exec_command"
                                    | "write_stdin"
                                    | "find"
                                    | "grep"
                                    | "ls"
                                    | "codemode"
                            ) {
                                out.push(entry.id.clone());
                            }
                        }
                    }
                    EntryKind::Custom(ct)
                        if ct != "metis-pi:interaction-summary:v1" && ct != "metis-turn-summary" =>
                    {
                        out.push(entry.id.clone());
                    }
                    _ => {}
                }
            }
        }
        out
    }

    pub fn apply_custom_rendered_map(&mut self, rendered: &HashMap<String, Vec<String>>) {
        for (entry_id, lines) in rendered {
            let Some(&idx) = self.id_to_index.get(entry_id) else {
                continue;
            };
            let lines_owned = lines.clone();
            self.mutate_entry_body(idx, None, |entry, body| {
                if matches!(entry.kind, EntryKind::ToolResult | EntryKind::ToolCall) {
                    if let Some(card) = &mut body.tool_card {
                        card.card.custom_rendered_lines = Some(lines_owned);
                    }
                } else if matches!(entry.kind, EntryKind::Custom(_)) {
                    body.custom_rendered_lines = Some(lines_owned);
                }
            });
        }
    }

    fn update_row_start_for_entry(&mut self, idx: usize, old_rows: usize, new_rows: usize) {
        if old_rows == new_rows {
            return;
        }
        let cache = self.row_starts_cache.get_mut();
        if !cache.dirty {
            if cache.starts.len() != self.entries.len() {
                cache.dirty = true;
            } else {
                let delta = new_rows as isize - old_rows as isize;
                for s in &mut cache.starts[idx + 1..] {
                    *s = s.saturating_add_signed(delta);
                }
                cache.total_rows = cache.total_rows.saturating_add_signed(delta);
            }
        }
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

    fn compute_scroll_target(&self, starts: &[usize], target_row: usize, max_top: usize) -> Option<ScrollAnchor> {
        if target_row >= max_top || self.entries.is_empty() {
            return None;
        }
        let idx = match starts.binary_search(&target_row) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        self.entries.get(idx).map(|entry| ScrollAnchor {
            entry_id: entry.id.clone(),
            row_offset: target_row.saturating_sub(starts[idx]),
        })
    }

    fn apply_scroll_target(&mut self, target: Option<ScrollAnchor>) {
        match target {
            None => {
                self.follow_tail = true;
                self.anchor = None;
                self.unread_count = 0;
            }
            Some(anchor) => {
                self.follow_tail = false;
                self.anchor = Some(anchor);
            }
        }
    }

    pub fn jump_to_entry_top(&mut self, entry_id: &str) -> bool {
        if !self.entries.iter().any(|e| e.id == entry_id) {
            return false;
        }
        self.follow_tail = false;
        self.anchor = Some(ScrollAnchor {
            entry_id: entry_id.to_string(),
            row_offset: 0,
        });
        true
    }

    fn find_sticky_prompt(&self, starts: &[usize], scroll_top: usize) -> Option<(String, String)> {
        if scroll_top == 0 {
            return None;
        }
        let limit = starts.partition_point(|&s| s < scroll_top);
        for idx in (0..limit).rev() {
            if let Some(line) = self.entries[idx].first_user_line() {
                return Some((self.entries[idx].id.clone(), line));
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
        if count == 0 || scroll_top >= view_end {
            return (count.saturating_sub(1), count);
        }
        let vis_start = entry_starts.partition_point(|&s| s <= scroll_top).saturating_sub(1);
        let vis_end = entry_starts.partition_point(|&s| s < view_end);
        if vis_start >= vis_end {
            (count.saturating_sub(1), count)
        } else {
            (vis_start, vis_end)
        }
    }

    fn preceding_entry_was_tool(&self, idx: usize) -> bool {
        if idx == 0 || self.entries[idx].kind != EntryKind::Assistant {
            return false;
        }
        for prev_idx in (0..idx).rev() {
            let prev = &self.entries[prev_idx];
            match &prev.kind {
                EntryKind::ToolCall | EntryKind::ToolResult => return true,
                EntryKind::Assistant => {
                    if let Some(body) = &prev.hydrated {
                        let has_text = body.blocks.iter().any(|b| b.block_kind != "thinking" && !b.text.is_empty());
                        if !body.child_tools.is_empty() {
                            return true;
                        }
                        if has_text {
                            return false;
                        }
                    }
                }
                EntryKind::User | EntryKind::Compaction | EntryKind::BranchSummary => return false,
                _ => {}
            }
        }
        false
    }

    fn effective_thinking_mode_for_run(
        &self,
        entry: &DocEntry,
        run_index: usize,
        global_mode: ThinkingDisplayMode,
    ) -> ThinkingDisplayMode {
        if let Some(&override_mode) = self.thinking_overrides.get(&(entry.id.clone(), run_index)) {
            return override_mode;
        }
        if global_mode != ThinkingDisplayMode::Hidden {
            return global_mode;
        }
        if self.thinking_explicitly_hidden {
            return ThinkingDisplayMode::Hidden;
        }
        let actively_thinking = entry.is_live
            && entry
                .hydrated
                .as_ref()
                .and_then(|h| h.thinking_runs.get(run_index))
                .is_some_and(ThinkingRunClock::is_open);
        if actively_thinking {
            self.thinking_streaming_policy
        } else {
            self.thinking_completed_policy
        }
    }

    fn thinking_inputs_and_hash(
        &self,
        entry: &DocEntry,
        global_mode: ThinkingDisplayMode,
        now: Instant,
    ) -> (Vec<ThinkingRunRenderInput>, u64) {
        let mut hash = 0xcbf29ce484222325u64;
        let mix = |h: &mut u64, v: u64| {
            *h = (*h ^ v).wrapping_mul(0x100000001b3);
        };
        mix(&mut hash, self.thinking_rail as u64);
        mix(&mut hash, self.thinking_peek_lines as u64);
        mix(&mut hash, thinking_mode_tag(global_mode));

        if entry.kind != EntryKind::Assistant {
            return (Vec::new(), hash);
        }
        let Some(body) = &entry.hydrated else {
            return (Vec::new(), hash);
        };
        let slots = rendered_thinking_run_slots(&body.blocks);
        if slots.is_empty() {
            return (Vec::new(), hash);
        }
        let mut inputs = Vec::with_capacity(slots.len());
        for (run_idx, _) in slots {
            let clock = body.thinking_runs.get(run_idx);
            let is_active = entry.is_live && clock.is_some_and(ThinkingRunClock::is_open);
            let duration_ms = clock.and_then(|c| c.elapsed_ms(now));
            let mode = self.effective_thinking_mode_for_run(entry, run_idx, global_mode);
            let peek_scroll_top = self
                .thinking_peek_scroll
                .get(&(entry.id.clone(), run_idx))
                .copied()
                .flatten();
            mix(&mut hash, run_idx as u64);
            mix(&mut hash, thinking_mode_tag(mode));
            mix(&mut hash, is_active as u64);
            mix(&mut hash, duration_ms.map_or(u64::MAX, |ms| ms / 1000));
            mix(&mut hash, peek_scroll_top.map_or(u64::MAX, |t| t as u64));
            inputs.push(ThinkingRunRenderInput {
                mode,
                duration_ms,
                is_active,
                peek_scroll_top,
            });
        }
        (inputs, hash)
    }

    fn is_empty_assistant_placeholder(&self, idx: usize) -> bool {
        let entry = &self.entries[idx];
        if entry.kind != EntryKind::Assistant {
            return false;
        }
        let Some(body) = &entry.hydrated else {
            return false;
        };
        let has_text = body.blocks.iter().any(|b| b.block_kind != "thinking" && !b.text.is_empty());
        let has_thinking = body.blocks.iter().any(|b| b.block_kind == "thinking" && !b.text.is_empty());
        let has_stop = matches!(body.stop_reason.as_deref(), Some("length" | "aborted" | "error"));
        !has_text
            && !has_thinking
            && body.child_tools.is_empty()
            && body.images.is_empty()
            && body.fetched_body.as_deref().is_none_or(str::is_empty)
            && !has_stop
    }

    fn is_exploration_entry(&self, idx: usize) -> bool {
        let entry = &self.entries[idx];
        if !matches!(entry.kind, EntryKind::ToolCall | EntryKind::ToolResult) {
            return false;
        }
        let Some(body) = &entry.hydrated else {
            return false;
        };
        if !body.child_tools.is_empty() {
            return false;
        }
        if self.kitty_graphics
            && self.show_images
            && body.images.iter().any(|img| img.png_bytes.is_some())
        {
            return false;
        }
        body.tool_card
            .as_ref()
            .is_some_and(|t| is_exploration_tool_name(&t.card.tool_name, t.card.args_summary.as_deref()))
    }

    fn exploration_group_for(&self, idx: usize) -> (bool, Option<Vec<ExplorationMember>>, u64) {
        if !self.is_exploration_entry(idx) {
            return (false, None, 0);
        }
        let mut prev = idx;
        while prev > 0 {
            prev -= 1;
            if self.is_empty_assistant_placeholder(prev) {
                continue;
            }
            if self.is_exploration_entry(prev) {
                return (true, None, 1);
            }
            break;
        }
        let mut members = Vec::new();
        let mut hash = 0xcbf29ce484222325u64;
        let mut cur = idx;
        while cur < self.entries.len() {
            if self.is_empty_assistant_placeholder(cur) {
                cur += 1;
                continue;
            }
            if !self.is_exploration_entry(cur) {
                break;
            }
            if let Some(body) = &self.entries[cur].hydrated
                && let Some(data) = &body.tool_card
            {
                let card = data.to_render_card();
                let img_count = body.images.len();
                for &b in card.tool_call_id.as_bytes() {
                    hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
                let st_tag = match card.status {
                    ToolCardStatus::Pending => 1u64,
                    ToolCardStatus::Running => 2,
                    ToolCardStatus::Succeeded { .. } => 3,
                    ToolCardStatus::Failed { .. } => 4,
                };
                hash = (hash ^ st_tag ^ (card.output_preview.len() as u64) ^ (img_count as u64))
                    .wrapping_mul(0x100000001b3);
                members.push(ExplorationMember {
                    tool_call_id: card.tool_call_id,
                    tool_name: card.tool_name,
                    args_summary: card.args_summary,
                    status: card.status,
                    output_preview: card.output_preview,
                    image_count: img_count,
                });
            }
            cur += 1;
        }
        (false, Some(members), hash.max(2))
    }

    fn ensure_entry_rendered(
        &mut self,
        idx: usize,
        width: u16,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
    ) {
        let kitty_graphics = self.kitty_graphics && self.show_images;
        let cell_dims = self.cell_dims;
        let color_cap = self.color_cap;
        let entry_is_live = self.entries[idx].is_live;
        let separator_before = self.preceding_entry_was_tool(idx);
        let now = Instant::now();
        let (thinking_run_inputs, thinking_state_hash) =
            self.thinking_inputs_and_hash(&self.entries[idx], thinking_mode, now);
        let effective_expanded = self.effective_entry_expanded(&self.entries[idx].id, tools_expanded);
        let (absorbed_by_exploration, exploration_members, exploration_hash) = self.exploration_group_for(idx);
        let needs_render = self.entries[idx].rendered.as_ref().is_none_or(|r| {
            !r.matches(
                width,
                tools_expanded,
                thinking_state_hash,
                kitty_graphics,
                cell_dims,
                entry_is_live,
                separator_before,
                effective_expanded,
                exploration_hash,
                color_cap,
            )
        });
        if !needs_render {
            return;
        }
        let old_rows = self.entries[idx].row_count();
        let old_row_bytes = self.entries[idx].rendered.as_ref().map_or(0, |r| r.accounted_bytes);
        let ctx = EntryRenderCtx {
            width: usize::from(width),
            theme,
            effective_expanded,
            thinking_mode,
            thinking_rail: self.thinking_rail,
            thinking_peek_lines: self.thinking_peek_lines,
            thinking_run_inputs: &thinking_run_inputs,
            color_cap,
            kitty_graphics,
            cell_dims,
            home_dir: self.home_dir.as_deref(),
            separator_before,
            exploration_members,
            absorbed_by_exploration,
        };
        let (rows, images, thinking_runs) = render_doc_entry(
            &self.entries[idx],
            &ctx,
            &mut self.streaming_md,
            &mut self.streaming_md_key,
        );
        let cache = RenderedEntryCache::new(
            width,
            tools_expanded,
            thinking_state_hash,
            kitty_graphics,
            cell_dims,
            entry_is_live,
            separator_before,
            effective_expanded,
            exploration_hash,
            color_cap,
            thinking_runs,
            rows,
            images,
        );
        let new_row_bytes = cache.accounted_bytes;
        if self.entries[idx].hydrated.is_some() {
            self.entries[idx].estimated_rows = cache.rows.len();
        }
        self.entries[idx].rendered = Some(cache);
        let new_rows = self.entries[idx].row_count();
        self.cached_bytes = self.cached_bytes.saturating_sub(old_row_bytes) + new_row_bytes;
        self.update_row_start_for_entry(idx, old_rows, new_rows);
    }

    fn entry_from_history_item(&mut self, item: HistoryItem) -> DocEntry {
        let touch = self.next_touch();
        let kind = classify_entry_kind(&item);
        let hydrated = hydrate_from_history_item(&item, &kind, &mut self.image_ids);
        let estimated_rows = hydrated
            .as_ref()
            .map_or(1, |h| h.blocks.iter().map(|b| b.text.lines().count().max(1)).sum::<usize>().max(2));
        let cached_prompt_preview = if kind == EntryKind::User {
            hydrated.as_ref().and_then(|h| {
                let mut parts = Vec::new();
                for blk in &h.blocks {
                    for line in blk.text.lines() {
                        let t = line.trim();
                        if !t.is_empty() {
                            parts.push(t);
                        }
                    }
                }
                (!parts.is_empty()).then(|| parts.join(" "))
            })
        } else {
            None
        };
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
            image_rehydration_exhausted: false,
            last_touch: touch,
            estimated_rows,
            is_live: false,
            cached_prompt_preview,
            hydrated,
            rendered: None,
        }
    }
}

fn parse_json_object(raw: &str) -> Option<serde_json::Value> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    val.is_object().then_some(val)
}

fn extract_json_string_field_values(raw: &str, key: &str, max_items: usize) -> Vec<String> {
    let needle = format!("\"{key}\"");
    let mut out = Vec::new();
    let mut rest = raw;
    while out.len() < max_items
        && let Some(pos) = rest.find(&needle)
    {
        rest = &rest[pos + needle.len()..];
        let after_ws = rest.trim_start();
        let Some(after_colon) = after_ws.strip_prefix(':') else {
            continue;
        };
        let after_colon = after_colon.trim_start();
        if !after_colon.starts_with('"') {
            continue;
        }
        let bytes = after_colon.as_bytes();
        let mut end = 1usize;
        let mut escaped = false;
        let mut closed = false;
        while end < bytes.len() {
            if escaped {
                escaped = false;
            } else if bytes[end] == b'\\' {
                escaped = true;
            } else if bytes[end] == b'"' {
                closed = true;
                break;
            }
            end += 1;
        }
        if closed {
            if let Ok(decoded) = serde_json::from_str::<String>(&after_colon[..=end])
                && !decoded.trim().is_empty()
            {
                out.push(decoded);
            }
            rest = &after_colon[end + 1..];
        } else {
            let mut end_idx = after_colon.len().min(4096);
            while end_idx > 1 && !after_colon.is_char_boundary(end_idx) {
                end_idx -= 1;
            }
            let truncated_slice = &after_colon[1..end_idx];
            let cleaned = truncated_slice
                .replace("\\n", "\n")
                .replace("\\t", "\t")
                .replace("\\\"", "\"");
            if !cleaned.trim().is_empty() {
                out.push(cleaned);
            }
            break;
        }
    }
    out
}

fn extract_tool_expansion_text(raw: &str, byte_offset: u64, eof: bool, total_bytes: u64) -> String {
    if byte_offset != 0 {
        return raw.to_string();
    }
    if eof {
        return parse_json_object(raw)
            .and_then(|v| extract_tool_output_text(&v))
            .unwrap_or_else(|| raw.to_string());
    }
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return raw.to_string();
    }
    let total_kib = total_bytes.max(raw.len() as u64).div_ceil(1024);
    let notice = format!("[output truncated — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]");
    let texts = extract_json_string_field_values(trimmed, "text", 16);
    if texts.is_empty() {
        notice
    } else {
        format!("{}\n{notice}", texts.join("\n"))
    }
}

fn hydrate_truncated_json_entry(entry: &DocEntry, raw: &str, total_bytes: u64) -> Option<HydratedBody> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let total_kib = total_bytes.max(raw.len() as u64).div_ceil(1024);
    let has_image = trimmed.contains("\"type\":\"image\"")
        || trimmed.contains("\"type\": \"image\"")
        || trimmed.contains("\"mimeType\":\"image/")
        || trimmed.contains("\"mimeType\": \"image/");
    let texts = extract_json_string_field_values(trimmed, "text", 8);
    let mut body = HydratedBody::empty();

    if matches!(entry.kind, EntryKind::Bash) {
        let command = extract_json_string_field_values(trimmed, "command", 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        let output = extract_json_string_field_values(trimmed, "output", 1)
            .into_iter()
            .next()
            .unwrap_or_else(|| {
                format!("[output truncated — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]")
            });
        let exclude = trimmed.contains("\"excludeFromContext\":true")
            || trimmed.contains("\"excludeFromContext\": true");
        let mut card = BashExecutionCard::new(command, exclude);
        card.running = false;
        card.output = output;
        body.bash_card = Some(card);
        body.recompute_bytes();
        return Some(body);
    }

    if matches!(entry.kind, EntryKind::ToolCall | EntryKind::ToolResult) {
        let tool_name = extract_json_string_field_values(trimmed, "toolName", 1)
            .into_iter()
            .next()
            .unwrap_or_else(|| "tool".into());
        let is_error = trimmed.contains("\"isError\":true") || trimmed.contains("\"isError\": true");
        let preview = if !texts.is_empty() {
            texts.join("\n")
        } else {
            format!("[output truncated — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]")
        };
        body.tool_card = Some(ToolCardData {
            card: CompactToolCard {
                tool_call_id: entry.id.clone(),
                parent_tool_call_id: None,
                tool_name,
                args_summary: None,
                codemode_script: None,
                status: if is_error {
                    ToolCardStatus::Failed {
                        duration_ms: None,
                        exit_code: None,
                    }
                } else {
                    ToolCardStatus::Succeeded { duration_ms: None }
                },
                output_preview: preview,
                diff: None,
                language: None,
                truncated: true,
                total_lines: None,
                expanded_override: None,
                history_missing_result: false,
                custom_rendered_lines: None,
            },
            body_ref: entry.body_ref.clone(),
            fetched_text: None,
        });
        body.recompute_bytes();
        return Some(body);
    }

    let mut parts = texts;
    if has_image {
        parts.push(format!(
            "[image attachment omitted — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]"
        ));
    }
    let combined = if parts.is_empty() {
        format!("[entry truncated — exceeds 256 KiB inline preview ({total_kib} KiB total)]")
    } else {
        parts.join("\n")
    };
    let next_byte_offset = combined.len() as u64;
    body.blocks.push(ContentBlock {
        part_id: "0".into(),
        block_kind: "text".into(),
        text: combined,
        next_byte_offset,
    });
    body.recompute_bytes();
    Some(body)
}

fn synthetic_history_item(
    entry: &DocEntry,
    body: serde_json::Value,
    truncated: bool,
) -> HistoryItem {
    let msg = body.get("message");
    let role = msg
        .and_then(|m| m.get("role"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string)
        .or_else(|| match entry.kind {
            EntryKind::User => Some("user".into()),
            EntryKind::Assistant => Some("assistant".into()),
            EntryKind::ToolResult => Some("toolResult".into()),
            _ => None,
        });
    let tool_call_id = msg
        .and_then(|m| m.get("toolCallId"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    let parent_tool_call_id = msg
        .and_then(|m| m.get("parentToolCallId"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    let entry_type = body
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(match &entry.kind {
            EntryKind::Compaction => "compaction",
            EntryKind::BranchSummary => "branch_summary",
            EntryKind::Custom(_) => "custom",
            _ => "message",
        })
        .to_string();
    let custom_type = match &entry.kind {
        EntryKind::Custom(name) => Some(name.clone()),
        _ => body
            .get("customType")
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string),
    };
    HistoryItem {
        entry_id: entry.id.clone(),
        parent_id: entry.parent_id.clone(),
        entry_type,
        role,
        timestamp: entry.timestamp.clone(),
        custom_type,
        tool_call_id,
        parent_tool_call_id,
        group_key: None,
        preview_text: None,
        body: Some(body),
        truncated,
        oversized: entry.oversized,
        raw_bytes: entry.raw_bytes,
        body_ref: entry.body_ref.clone(),
    }
}

fn extract_tool_output_text(val: &serde_json::Value) -> Option<String> {
    let content = val.get("message")?.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let arr = content.as_array()?;
    let parts: Vec<&str> = arr
        .iter()
        .filter_map(|b| b.get("text").and_then(serde_json::Value::as_str))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn find_tool_card_mut<'a>(body: &'a mut HydratedBody, tool_call_id: &str) -> Option<&'a mut ToolCardData> {
    if let Some(data) = &mut body.tool_card
        && data.card.tool_call_id == tool_call_id
    {
        return Some(data);
    }
    body.child_tools
        .iter_mut()
        .find(|c| c.card.tool_call_id == tool_call_id)
}

fn upsert_max_index(map: &mut HashMap<String, usize>, key: &str, idx: usize) {
    if let Some(cur) = map.get_mut(key) {
        *cur = (*cur).max(idx);
    } else {
        map.insert(key.to_string(), idx);
    }
}

fn rendered_thinking_run_slots(blocks: &[ContentBlock]) -> Vec<(usize, bool)> {
    let mut slots = Vec::new();
    let mut ordinal = 0usize;
    let mut i = 0usize;
    while i < blocks.len() {
        if blocks[i].block_kind != "thinking" {
            i += 1;
            continue;
        }
        let mut non_empty = false;
        while i < blocks.len() && blocks[i].block_kind == "thinking" {
            if !blocks[i].text.trim().is_empty() {
                non_empty = true;
            }
            i += 1;
        }
        let ended_in_content = i < blocks.len();
        if non_empty {
            slots.push((ordinal, ended_in_content));
            ordinal += 1;
        }
    }
    slots
}

const fn thinking_mode_tag(mode: ThinkingDisplayMode) -> u64 {
    match mode {
        ThinkingDisplayMode::Hidden => 1,
        ThinkingDisplayMode::Peek => 2,
        ThinkingDisplayMode::Expanded => 3,
    }
}
