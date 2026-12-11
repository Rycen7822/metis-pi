use std::time::Instant;

use metis_tui_widgets::ThinkingDisplayMode;

use super::super::render::ThinkingRunRenderInput;
use super::super::{ContentBlock, DocEntry, EntryKind, ThinkingRunClock};
use super::DocStore;

impl DocStore {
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
        self.drop_rendered_at(idx);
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
        self.drop_rendered_at(idx);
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

    pub(super) fn close_thinking_runs_for_entry(&mut self, idx: usize, now: Instant) -> bool {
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
        self.drop_rendered_at(idx);
        true
    }

    pub fn set_thinking_explicitly_hidden(&mut self, hidden: bool) {
        if self.thinking_explicitly_hidden != hidden {
            self.thinking_explicitly_hidden = hidden;
            self.invalidate_all_renders();
        }
    }

    pub fn hide_active_thinking_runs(&mut self) {
        let mut changed = false;
        for &idx in &self.live_indices {
            let Some(entry) = self.entries.get(idx).filter(|e| e.kind == EntryKind::Assistant && e.is_live) else {
                continue;
            };
            let Some(body) = &entry.hydrated else {
                continue;
            };
            for (run_idx, clock) in body.thinking_runs.iter().enumerate() {
                if clock.is_open() {
                    self.thinking_overrides
                        .insert((entry.id.clone(), run_idx), ThinkingDisplayMode::Hidden);
                    changed = true;
                }
            }
        }
        if changed {
            self.invalidate_all_renders();
        }
    }

    pub fn set_thinking_policies(
        &mut self,
        streaming: ThinkingDisplayMode,
        completed: ThinkingDisplayMode,
    ) {
        if self.thinking_streaming_policy != streaming || self.thinking_completed_policy != completed {
            self.thinking_streaming_policy = streaming;
            self.thinking_completed_policy = completed;
            self.invalidate_all_renders();
        }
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
        if global_mode == ThinkingDisplayMode::Expanded {
            return ThinkingDisplayMode::Expanded;
        }
        if global_mode == ThinkingDisplayMode::Hidden && self.thinking_explicitly_hidden {
            return ThinkingDisplayMode::Hidden;
        }
        let actively_thinking = entry.is_live
            && entry
                .hydrated
                .as_ref()
                .and_then(|h| h.thinking_runs.get(run_index))
                .is_some_and(ThinkingRunClock::is_open);
        if actively_thinking {
            if global_mode == ThinkingDisplayMode::Peek {
                ThinkingDisplayMode::Peek
            } else {
                self.thinking_streaming_policy
            }
        } else {
            self.thinking_completed_policy
        }
    }

    pub(super) fn thinking_inputs_and_hash(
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
}

pub(super) fn rendered_thinking_run_slots(blocks: &[ContentBlock]) -> Vec<(usize, bool)> {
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
