mod live;
mod rehydrate;
mod thinking;
mod viewport;

use std::cell::{Ref, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Range;

use metis_tui_protocol::{
    BodyRef, Durability, HistoryItem, HistoryPagePayload, Message, SnapshotKey, ToolPreviewPayload,
    WireEnvelope,
};
use metis_tui_render::{ColorCapability, MarkdownOptions, StreamingMarkdown};
use metis_tui_visual::{CellDimensions, KittyIdAllocator};
use metis_tui_widgets::{
    CodemodeExpansionState, KnownToolKind, THINKING_PEEK_LINES, ThinkingDisplayMode, ToolCardStatus,
    ToolDiffPayload,
};

use crate::appearance_config::{
    AppearanceConfig, ThinkingCompletedPolicy, ThinkingStreamingPolicy,
};

use super::hydrate::{classify_entry_kind, hydrate_from_history_item};
use super::{
    DEFAULT_DOC_BUDGET_BYTES, DocEntry, EntryKind, HydratedBody, InflightPageRequest,
    MAX_CONCURRENT_PAGE_REQUESTS, PageApplyOutcome, PageDirection, ScrollAnchor, ToolCardData,
};

const MAX_PENDING_LIVE_BUFFER: usize = 512;

#[derive(Debug, Default)]
struct RowStartsCache {
    starts: Vec<usize>,
    total_rows: usize,
    dirty: bool,
}

const MAX_RECONCILED_TOOL_META: usize = 2048;

#[derive(Debug, Clone)]
struct ReconciledToolMeta {
    tool_name: String,
    args_summary: Option<String>,
    tool_summary: Option<String>,
    codemode_script: Option<String>,
    language: Option<String>,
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
    reconciled_tool_meta: HashMap<String, ReconciledToolMeta>,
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
    pending_queued_users: HashMap<String, (String, Vec<super::EntryImage>)>,
    unmatched_user_links: HashMap<String, (String, Option<String>, Durability, Option<String>)>,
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
    codemode_expansions: HashMap<String, CodemodeExpansionState>,
    exploration_member_overrides: HashMap<String, HashMap<String, bool>>,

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
            reconciled_tool_meta: HashMap::new(),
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
            codemode_expansions: HashMap::new(),
            exploration_member_overrides: HashMap::new(),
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

    pub fn effective_entry_expanded(&self, entry_id: &str, tools_expanded: bool) -> bool {
        self.local_expanded_overrides
            .get(entry_id)
            .copied()
            .unwrap_or(tools_expanded)
    }

    pub fn clear_local_expanded_overrides(&mut self) {
        if self.local_expanded_overrides.is_empty()
            && self.codemode_expansions.is_empty()
            && self.exploration_member_overrides.is_empty()
        {
            return;
        }
        self.local_expanded_overrides.clear();
        self.codemode_expansions.clear();
        self.exploration_member_overrides.clear();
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
        self.drop_rendered_at(idx);
        next
    }

    pub fn toggle_exploration_member(
        &mut self,
        entry_id: &str,
        member_id: &str,
        tools_expanded: bool,
    ) -> bool {
        let Some(&idx) = self.id_to_index.get(entry_id) else {
            return false;
        };
        let base = self.effective_entry_expanded(entry_id, tools_expanded);
        let map = self
            .exploration_member_overrides
            .entry(entry_id.to_string())
            .or_default();
        let current = map.get(member_id).copied().unwrap_or(base);
        let next = !current;
        if next == base {
            map.remove(member_id);
        } else {
            map.insert(member_id.to_string(), next);
        }
        if map.is_empty() {
            self.exploration_member_overrides.remove(entry_id);
        }
        self.drop_rendered_at(idx);
        next
    }

    pub fn toggle_codemode_script(&mut self, entry_id: &str, tools_expanded: bool) -> bool {
        self.mutate_codemode_expansion(entry_id, tools_expanded, |state, base| {
            let next = !state.script_expanded(base);
            state.script = (next != base).then_some(next);
            next
        })
    }

    pub fn toggle_codemode_output(&mut self, entry_id: &str, tools_expanded: bool) -> bool {
        self.mutate_codemode_expansion(entry_id, tools_expanded, |state, base| {
            let next = !state.output_expanded(base);
            state.output = (next != base).then_some(next);
            next
        })
    }

    pub fn toggle_codemode_earlier_calls(&mut self, entry_id: &str, tools_expanded: bool) -> bool {
        self.mutate_codemode_expansion(entry_id, tools_expanded, |state, base| {
            let next = !state.all_calls_expanded(base);
            state.all_calls = (next != base).then_some(next);
            next
        })
    }

    pub fn toggle_codemode_child(
        &mut self,
        entry_id: &str,
        child_id: &str,
        tools_expanded: bool,
    ) -> bool {
        self.mutate_codemode_expansion(entry_id, tools_expanded, |state, base| {
            let next = !state.child_expanded(child_id, base);
            if next == base {
                state.children.remove(child_id);
            } else {
                state.children.insert(child_id.to_string(), next);
            }
            next
        })
    }

    fn mutate_codemode_expansion(
        &mut self,
        entry_id: &str,
        tools_expanded: bool,
        mutate: impl FnOnce(&mut CodemodeExpansionState, bool) -> bool,
    ) -> bool {
        let Some(&idx) = self.id_to_index.get(entry_id) else {
            return false;
        };
        let base = self.effective_entry_expanded(entry_id, tools_expanded);
        let state = self.codemode_expansions.entry(entry_id.to_string()).or_default();
        let next = mutate(state, base);
        if state.is_empty() {
            self.codemode_expansions.remove(entry_id);
        }
        self.drop_rendered_at(idx);
        next
    }

    pub(super) fn sub_expansion_hash(&self, entry_id: &str) -> u64 {
        let cm = self.codemode_expansions.get(entry_id);
        let em = self.exploration_member_overrides.get(entry_id);
        if cm.is_none() && em.is_none() {
            return 0;
        }
        let mut h = 0xcbf29ce484222325u64;
        let mix_bool_map = |acc: &mut u64, map: &HashMap<String, bool>| {
            let mut entries: Vec<(&str, bool)> = map.iter().map(|(k, &v)| (k.as_str(), v)).collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in entries {
                for &b in k.as_bytes() {
                    *acc = (*acc ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
                *acc = (*acc ^ 0xff).wrapping_mul(0x100000001b3);
                *acc = (*acc ^ u64::from(v)).wrapping_mul(0x100000001b3);
            }
        };
        if let Some(state) = cm {
            h = (h ^ 1).wrapping_mul(0x100000001b3);
            for flag in [state.script, state.output, state.all_calls] {
                let tag = match flag {
                    None => 0u64,
                    Some(false) => 1,
                    Some(true) => 2,
                };
                h = (h ^ tag).wrapping_mul(0x100000001b3);
            }
            mix_bool_map(&mut h, &state.children);
        }
        if let Some(map) = em {
            h = (h ^ 2).wrapping_mul(0x100000001b3);
            mix_bool_map(&mut h, map);
        }
        h.max(1)
    }

    fn drop_rendered_at(&mut self, idx: usize) {
        if let Some(rendered) = self.entries[idx].rendered.take() {
            self.cached_bytes = self.cached_bytes.saturating_sub(rendered.accounted_bytes);
        }
        self.invalidate_row_starts();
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
        self.reconciled_tool_meta.clear();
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
        self.codemode_expansions.clear();
        self.exploration_member_overrides.clear();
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
                let same_session = self
                    .snapshot
                    .as_ref()
                    .is_some_and(|cur| cur.session_id == page.snapshot.session_id);
                let mut surviving_live: Vec<DocEntry> = Vec::new();
                let mut preserved_by_id: HashMap<String, DocEntry> = HashMap::new();
                let mut preserved_by_tool_id: HashMap<String, String> = HashMap::new();
                for entry in self.entries.drain(..) {
                    if entry.is_live && entry.durability.is_none() {
                        surviving_live.push(entry);
                    } else if same_session && entry.hydrated.is_some() {
                        if let Some(tc_id) = entry_tool_call_id(&entry) {
                            preserved_by_tool_id.insert(tc_id.to_string(), entry.id.clone());
                        }
                        preserved_by_id.insert(entry.id.clone(), entry);
                    }
                }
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
                    let mut entry = self.entry_from_history_item(item);
                    if same_session {
                        let prev = preserved_by_id.remove(&entry.id).or_else(|| {
                            let key = preserved_by_tool_id.remove(entry_tool_call_id(&entry)?)?;
                            preserved_by_id.remove(&key)
                        });
                        if let Some(prev) = prev {
                            merge_preserved_live_display(prev, &mut entry);
                        }
                    }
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
                    self.jump_to_bottom();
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

    /// Strictly replaces preview text (`replace == true` by protocol contract).
    pub fn apply_tool_preview(&mut self, payload: ToolPreviewPayload) {
        self.apply_tool_preview_impl(payload);
    }

    /// Read-only estimate of whether a sticky prompt header will be shown for `viewport_height`.
    pub fn has_sticky_prompt(&self, viewport_height: usize) -> bool {
        self.has_sticky_prompt_impl(viewport_height)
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
                entry.estimated_rows = rendered.rows.len();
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
        let cached_prompt_preview = (kind == EntryKind::User).then(|| extract_prompt_preview(&body)).flatten();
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
        let meta = if let Some(&a_idx) = self.pending_child_tool_owner.get(&tool_call_id)
            && a_idx < result_idx
            && self.entries.get(a_idx).is_some_and(|e| e.kind == EntryKind::Assistant)
        {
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
            let removed = self.entries[a_idx].hydrated.as_mut().map(|b| {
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
            let meta = ReconciledToolMeta {
                tool_name: call_data.card.tool_name,
                args_summary: call_data.card.args_summary,
                tool_summary: call_data.card.tool_summary,
                codemode_script: call_data.card.codemode_script,
                language: call_data.card.language,
            };
            if self.reconciled_tool_meta.len() >= MAX_RECONCILED_TOOL_META
                && !self.reconciled_tool_meta.contains_key(&tool_call_id)
                && let Some(evict_key) = self.reconciled_tool_meta.keys().next().cloned()
            {
                self.reconciled_tool_meta.remove(&evict_key);
            }
            self.reconciled_tool_meta.insert(tool_call_id.clone(), meta.clone());
            meta
        } else if let Some(cached) = self.reconciled_tool_meta.get(&tool_call_id).cloned() {
            cached
        } else {
            return;
        };
        let old_r_bytes = self.entries[result_idx].cached_bytes();
        if let Some(body) = self.entries[result_idx].hydrated.as_mut() {
            if let Some(card) = body.tool_card.as_mut() {
                if card.card.tool_name == "tool" && !meta.tool_name.is_empty() {
                    card.card.tool_name = meta.tool_name;
                }
                if card.card.args_summary.is_none() {
                    card.card.args_summary = meta.args_summary;
                }
                if card.card.tool_summary.is_none() {
                    card.card.tool_summary = meta.tool_summary;
                }
                if card.card.codemode_script.is_none() {
                    card.card.codemode_script = meta.codemode_script;
                }
                if card.card.language.is_none() {
                    card.card.language = meta.language;
                }
                if let Some(lang) = card.card.language.as_ref()
                    && let Some(diff) = card.card.diff.as_mut()
                {
                    match diff {
                        ToolDiffPayload::Unified { language, .. }
                        | ToolDiffPayload::BeforeAfter { language, .. } => {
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
        for idx in self.id_to_index.values_mut() { *idx += added; }
        for idx in self.live_id_to_index.values_mut() { *idx += added; }
        for idx in self.tool_id_to_index.values_mut() { *idx += added; }
        for idx in self.pending_child_tool_owner.values_mut() { *idx += added; }
        for idx in &mut self.live_indices { *idx += added; }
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
        self.reconciled_tool_meta.clear();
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

    fn entry_from_history_item(&mut self, item: HistoryItem) -> DocEntry {
        let touch = self.next_touch();
        let kind = classify_entry_kind(&item);
        let hydrated = hydrate_from_history_item(&item, &kind, &mut self.image_ids);
        let estimated_rows = hydrated
            .as_ref()
            .map_or(1, |h| h.blocks.iter().map(|b| b.text.lines().count().max(1)).sum::<usize>().max(2));
        let cached_prompt_preview = (kind == EntryKind::User)
            .then(|| hydrated.as_ref().and_then(extract_prompt_preview))
            .flatten();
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

pub(super) fn extract_prompt_preview(body: &HydratedBody) -> Option<String> {
    let raw = body
        .blocks
        .iter()
        .map(|blk| blk.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if let Some((skill_title, _, remainder)) = super::render::parse_skill_blocks(&raw) {
        let rest: Vec<&str> = remainder.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        return Some(if rest.is_empty() {
            format!("[skill] {skill_title}")
        } else {
            format!("[skill] {skill_title} · {}", rest.join(" "))
        });
    }
    let parts: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn find_tool_card_mut<'a>(
    body: &'a mut HydratedBody,
    tool_call_id: &str,
) -> Option<&'a mut super::ToolCardData> {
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

fn entry_tool_call_id(entry: &DocEntry) -> Option<&str> {
    entry
        .hydrated
        .as_ref()
        .and_then(|b| b.tool_card.as_ref())
        .map(|c| c.card.tool_call_id.as_str())
        .filter(|id| !id.is_empty())
}

fn entry_kinds_compatible(a: &EntryKind, b: &EntryKind) -> bool {
    a == b
        || matches!(
            (a, b),
            (
                EntryKind::ToolCall | EntryKind::ToolResult,
                EntryKind::ToolCall | EntryKind::ToolResult
            )
        )
}

fn merge_tool_card_display(old: ToolCardData, new: &mut ToolCardData, is_child: bool) {
    new.card.codemode_script = new.card.codemode_script.take().or(old.card.codemode_script);
    if new.card.codemode_groups.is_empty() && !old.card.codemode_groups.is_empty() {
        new.card.codemode_groups = old.card.codemode_groups;
    }
    new.card.diff = new.card.diff.take().or(old.card.diff);
    let restored_missing = new.card.history_missing_result && !old.card.history_missing_result;
    if !new.card.status.is_error() {
        new.card.background |= old.card.background;
    }
    if restored_missing || (new.card.output_preview.is_empty() && !old.card.output_preview.is_empty()) {
        new.card.output_preview = old.card.output_preview;
        new.card.truncated = old.card.truncated;
        new.card.total_lines = old.card.total_lines;
        if !old.card.history_missing_result {
            new.card.history_missing_result = false;
        }
    }
    if restored_missing {
        new.card.args_summary = old.card.args_summary.or(new.card.args_summary.take());
        new.card.language = old.card.language.or(new.card.language.take());
    } else {
        new.card.args_summary = new.card.args_summary.take().or(old.card.args_summary);
        new.card.language = new.card.language.take().or(old.card.language);
    }
    new.card.tool_summary = new.card.tool_summary.take().or(old.card.tool_summary);
    if new.card.diff.is_some() && !old.card.history_missing_result {
        new.card.history_missing_result = false;
    }
    match (&mut new.card.status, old.card.status) {
        (ToolCardStatus::Succeeded { duration_ms }, ToolCardStatus::Succeeded { duration_ms: old_dur }) => {
            *duration_ms = (*duration_ms).or(old_dur);
        }
        (
            ToolCardStatus::Failed { duration_ms, exit_code },
            ToolCardStatus::Failed { duration_ms: old_dur, exit_code: old_code },
        ) => {
            *duration_ms = (*duration_ms).or(old_dur);
            *exit_code = (*exit_code).or(old_code);
        }
        _ => {}
    }
    new.fetched_text = new.fetched_text.take().or(old.fetched_text);
    if is_child {
        new.card.custom_rendered_lines = new.card.custom_rendered_lines.take().or(old.card.custom_rendered_lines);
    }
}

fn merge_preserved_live_display(prev: DocEntry, next: &mut DocEntry) {
    if !entry_kinds_compatible(&prev.kind, &next.kind) {
        return;
    }
    let Some(old_body) = prev.hydrated else {
        return;
    };
    let Some(new_body) = next.hydrated.as_mut() else {
        next.hydrated = Some(old_body);
        next.image_rehydration_exhausted = prev.image_rehydration_exhausted;
        return;
    };
    if next.kind == EntryKind::Assistant
        && prev.kind == EntryKind::Assistant
        && new_body.thinking_runs.is_empty()
        && !old_body.thinking_runs.is_empty()
    {
        new_body.thinking_runs = old_body.thinking_runs;
    }
    if let (Some(old_card), Some(new_card)) = (old_body.tool_card, new_body.tool_card.as_mut())
        && old_card.card.tool_call_id == new_card.card.tool_call_id
    {
        merge_tool_card_display(old_card, new_card, false);
    }
    if !old_body.child_tools.is_empty() {
        if new_body.child_tools.is_empty()
            && new_body
                .tool_card
                .as_ref()
                .is_some_and(|c| c.card.kind() == KnownToolKind::Codemode)
        {
            new_body.child_tools = old_body.child_tools;
        } else if !new_body.child_tools.is_empty() {
            let mut old_children: HashMap<String, ToolCardData> = old_body
                .child_tools
                .into_iter()
                .map(|c| (c.card.tool_call_id.clone(), c))
                .collect();
            for new_child in &mut new_body.child_tools {
                if let Some(old_child) = old_children.remove(&new_child.card.tool_call_id) {
                    merge_tool_card_display(old_child, new_child, true);
                }
            }
        }
    }
    if !old_body.images.is_empty()
        && old_body.images.len() == new_body.images.len()
        && new_body.images.iter().any(|img| img.png_bytes.is_none())
        && old_body.images.iter().all(|img| img.png_bytes.is_some())
    {
        new_body.images = old_body.images;
        next.image_rehydration_exhausted = prev.image_rehydration_exhausted;
    }
    new_body.recompute_bytes();
}
