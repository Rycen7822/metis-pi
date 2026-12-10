use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use metis_tui_render::{CellBuffer, Rect, RowBreakKind, StyledRow, Theme};
use metis_tui_widgets::{
    ExplorationMember, ThinkingDisplayMode, ToolCardStatus, is_exploration_tool_name,
};

use super::super::render::{EntryRenderCtx, render_doc_entry};
use super::super::{
    ClickableTranscriptCard, DEFAULT_OVERSCAN_ENTRIES, DocEntry, EntryKind, PreparedViewport,
    RenderedEntryCache, RenderedTranscriptView, ScrollAnchor, ViewportImagePlacement,
};
use super::DocStore;

impl DocStore {
    pub fn jump_to_prompt(&mut self, direction: i8, viewport_height: usize) -> Option<String> {
        let (max_top, target) = {
            let cache = self.ensure_row_starts();
            let starts = &cache.starts;
            let total_rows = cache.total_rows;
            let max_top = total_rows.saturating_sub(viewport_height);
            let current = self.resolve_scroll_top_with_starts(starts, total_rows, viewport_height);
            let is_jump_zone = |e: &DocEntry| -> bool {
                match e.kind {
                    EntryKind::User => true,
                    EntryKind::Assistant => e.hydrated.as_ref().is_none_or(|b| b.child_tools.is_empty()),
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
            (max_top, found)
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

    pub(super) fn has_sticky_prompt_impl(&self, viewport_height: usize) -> bool {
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

    pub(super) fn visible_window_snapshot(&self, viewport_height: usize) -> (usize, usize, usize, usize, usize) {
        let cache = self.ensure_row_starts();
        let top = self.resolve_scroll_top_with_starts(&cache.starts, cache.total_rows, viewport_height);
        let end = (top + viewport_height).min(cache.total_rows);
        let (vs, ve) = self.find_visible_entry_range(&cache.starts, top, end);
        (cache.total_rows, top, end, vs, ve)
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
        let (_, _, _, rough_vis_start, rough_vis_end) = self.visible_window_snapshot(viewport_height);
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

        let (_, _, _, mut vis_start, mut vis_end) = self.visible_window_snapshot(viewport_height);

        let max_passes = count.max(1);
        for _ in 0..max_passes {
            let mut rendered_extra = false;
            for idx in vis_start..vis_end {
                if self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode) {
                    rendered_extra = true;
                }
            }
            if !rendered_extra {
                break;
            }
            (_, _, _, vis_start, vis_end) = self.visible_window_snapshot(viewport_height);
        }

        let touch = self.next_touch();
        let protected_start = vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let protected_end = (vis_end + DEFAULT_OVERSCAN_ENTRIES).min(count);
        for idx in protected_start..protected_end {
            self.entries[idx].last_touch = touch;
        }

        self.enforce_budget(protected_start..protected_end);
        let (total_rows, scroll_top, view_end, vis_start, vis_end) =
            self.visible_window_snapshot(viewport_height);

        let (visible_images, clickable_cards, sticky_prompt_entry_id, sticky_prompt) = {
            let cache = self.ensure_row_starts();
            let mut visible_images = Vec::new();
            let mut clickable_cards = Vec::new();
            for (idx, &r_start) in cache.starts.iter().enumerate().take(vis_end).skip(vis_start) {
                let Some(rendered) = &self.entries[idx].rendered else {
                    continue;
                };
                let r_end = r_start + rendered.rows.len();
                let overlap_start = r_start.max(scroll_top);
                let overlap_end = r_end.min(view_end);
                let first_vp_row = overlap_start.saturating_sub(scroll_top);
                let end_vp_row = overlap_end.saturating_sub(scroll_top);
                if end_vp_row > first_vp_row {
                    match &self.entries[idx].kind {
                        EntryKind::Assistant if !rendered.thinking_runs.is_empty() => {
                            for tr in &rendered.thinking_runs {
                                let ov_start = (r_start + tr.local_start_row).max(scroll_top);
                                let ov_end = (r_start + tr.local_end_row).min(view_end);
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
                                EntryKind::Compaction
                                | EntryKind::BranchSummary
                                | EntryKind::Bash
                                | EntryKind::ToolCall
                                | EntryKind::ToolResult => Some("collapsible".into()),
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
            let (sticky_prompt_entry_id, sticky_prompt) = match self.find_sticky_prompt(&cache.starts, scroll_top) {
                Some((id, text)) => (Some(id), Some(text)),
                None => (None, None),
            };
            (visible_images, clickable_cards, sticky_prompt_entry_id, sticky_prompt)
        };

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

    pub fn ensure_all_entries_rendered(
        &mut self,
        width: u16,
        theme: &Theme,
        tools_expanded: bool,
        thinking_mode: ThinkingDisplayMode,
    ) {
        let count = self.entries.len();
        for idx in 0..count {
            self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode);
        }
        let _ = self.ensure_row_starts();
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
        let mut vis_start;
        let mut vis_end;
        loop {
            let (s, e) = {
                let cache = self.ensure_row_starts();
                self.find_visible_entry_range(&cache.starts, abs_start, target_end.min(cache.total_rows))
            };
            vis_start = s;
            vis_end = e;
            let mut changed = false;
            for idx in vis_start..vis_end {
                if self.ensure_entry_rendered(idx, width, theme, tools_expanded, thinking_mode) {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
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

    pub(super) fn resolve_scroll_top_with_starts(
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
            None => self.jump_to_bottom(),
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

    pub(super) fn find_visible_entry_range(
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
    ) -> bool {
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
            return false;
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
        true
    }
}
