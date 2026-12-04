//! Multi-line `Composer` with grapheme cursor, word navigation, large-paste folding + atomic
//! backspace renumbering, fish-style undo stack, Emacs kill ring, 100-entry history, sticky
//! column vertical navigation, `\`+Enter newlines, and `/` + `@` autocomplete UTF-16 bridge.

use std::collections::VecDeque;

use metis_tui_protocol::{
    AttachmentRef, CompletionItem, CompletionQueryPayload, CompletionResultPayload,
    CompletionTrigger, CoordUnit,
};
use metis_tui_render::display_width;
use metis_tui_visual::PastedImageFile;
use unicode_segmentation::UnicodeSegmentation;

pub const LARGE_PASTE_MAX_LINES: usize = 10;
pub const LARGE_PASTE_MAX_CHARS: usize = 1000;
pub const MAX_HISTORY_ENTRIES: usize = 100;
pub const MAX_KILL_RING_ENTRIES: usize = 32;
const MAX_UNDO_ENTRIES: usize = 200;

/// Stored original payload behind a folded `[paste #N +L lines]` marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedPaste {
    pub id: usize,
    pub lines: usize,
    pub content: String,
}

impl FoldedPaste {
    pub fn marker(&self) -> String {
        format!("[paste #{} +{} lines]", self.id, self.lines)
    }
}

/// Byte span of a paste marker inside `Composer::buffer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkerSpan {
    pub start: usize,
    pub end: usize,
    pub id: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UndoSnapshot {
    buffer: String,
    cursor: usize,
    pastes: Vec<FoldedPaste>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditCoalesceKind {
    None,
    WordChar,
    SpaceChar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastAction {
    Other,
    KillForward,
    KillBackward,
    Yank { start: usize, end: usize, ring_index: usize },
}

/// Result of pressing plain `Enter` in the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnterOutcome {
    InsertedNewline,
    Submit(String),
}

/// Active `/` or `@` autocomplete popup menu bound to `draft_rev`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteMenu {
    pub draft_rev: u64,
    pub coord_unit: CoordUnit,
    pub replace_start: u32,
    pub replace_end: u32,
    pub items: Vec<CompletionItem>,
    pub selected: usize,
}

impl AutocompleteMenu {
    pub fn move_up(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
    }

    pub fn move_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
    }

    pub fn selected_item(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }
}

/// Convert a UTF-8 byte offset within `line` into a UTF-16 code unit column (matching JS strings).
pub fn utf8_byte_to_utf16_col(line: &str, byte_offset: usize) -> u32 {
    let mut clamped = byte_offset.min(line.len());
    while clamped > 0 && !line.is_char_boundary(clamped) {
        clamped -= 1;
    }
    line[..clamped].encode_utf16().count() as u32
}

/// Convert a UTF-16 code unit column within `line` back into a valid UTF-8 byte offset.
pub fn utf16_col_to_utf8_byte(line: &str, utf16_col: u32) -> usize {
    let mut units = 0u32;
    for (byte_idx, ch) in line.char_indices() {
        if units >= utf16_col {
            return byte_idx;
        }
        units += ch.len_utf16() as u32;
    }
    line.len()
}

/// Pure multi-line prompt composer with Emacs kill ring, fish-style undo, paste folding, and history.
#[derive(Debug, Clone)]
pub struct Composer {
    buffer: String,
    cursor: usize,
    pastes: Vec<FoldedPaste>,
    draft_rev: u64,
    preferred_col: Option<usize>,

    undo_stack: Vec<UndoSnapshot>,
    redo_stack: Vec<UndoSnapshot>,
    coalesce_kind: EditCoalesceKind,

    kill_ring: VecDeque<String>,
    last_action: LastAction,

    history: VecDeque<String>,
    history_cursor: Option<usize>,
    saved_draft: Option<UndoSnapshot>,
    attached_images: Vec<PastedImageFile>,

    pub autocomplete: Option<AutocompleteMenu>,
}

impl Default for Composer {
    fn default() -> Self {
        Self::new()
    }
}

impl Composer {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            cursor: 0,
            pastes: Vec::new(),
            draft_rev: 1,
            preferred_col: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            coalesce_kind: EditCoalesceKind::None,
            kill_ring: VecDeque::new(),
            last_action: LastAction::Other,
            history: VecDeque::new(),
            history_cursor: None,
            saved_draft: None,
            attached_images: Vec::new(),
            autocomplete: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.buffer
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty() && self.attached_images.is_empty()
    }

    pub fn attached_images(&self) -> &[PastedImageFile] {
        &self.attached_images
    }

    pub fn attach_image(&mut self, image: PastedImageFile) {
        self.attached_images.push(image);
        self.bump_rev();
    }

    pub fn clear_attached_images(&mut self) {
        if !self.attached_images.is_empty() {
            self.attached_images.clear();
            self.bump_rev();
        }
    }

    /// Build protocol `AttachmentRef`s for all currently attached pasted images.
    pub fn build_attachment_refs(&self) -> Vec<AttachmentRef> {
        self.attached_images
            .iter()
            .enumerate()
            .map(|(idx, img)| AttachmentRef {
                id: format!("paste-img-{}", idx + 1),
                mime_type: "image/png".to_string(),
                byte_len: img.byte_len as u64,
                blob_id: None,
                path: Some(img.path.display().to_string()),
            })
            .collect()
    }

    /// Take attached pasted images upon accepted submission.
    pub fn take_attached_images(&mut self) -> Vec<PastedImageFile> {
        std::mem::take(&mut self.attached_images)
    }

    pub fn draft_rev(&self) -> u64 {
        self.draft_rev
    }

    pub fn pastes(&self) -> &[FoldedPaste] {
        &self.pastes
    }

    pub fn history(&self) -> &VecDeque<String> {
        &self.history
    }

    pub fn kill_ring(&self) -> &VecDeque<String> {
        &self.kill_ring
    }

    /// Expand all folded `[paste #N +L lines]` markers back into their full original text.
    pub fn expand_text(&self) -> String {
        let mut out = self.buffer.clone();
        for paste in &self.pastes {
            let marker = paste.marker();
            if let Some(pos) = out.find(&marker) {
                out.replace_range(pos..pos + marker.len(), &paste.content);
            }
        }
        out
    }

    /// Replace the entire draft (e.g. after external `$EDITOR` or host `editor.set_text`).
    pub fn set_text(&mut self, text: String) {
        self.push_undo_snapshot();
        self.buffer = text;
        self.cursor = self.buffer.len();
        self.pastes.clear();
        self.preferred_col = None;
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.history_cursor = None;
        self.saved_draft = None;
        self.autocomplete = None;
        self.bump_rev();
    }

    /// Clear the draft and paste registry (records undo snapshot unless empty).
    pub fn clear(&mut self) {
        if self.buffer.is_empty() && self.pastes.is_empty() && self.attached_images.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.buffer.clear();
        self.cursor = 0;
        self.pastes.clear();
        self.attached_images.clear();
        self.preferred_col = None;
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.history_cursor = None;
        self.saved_draft = None;
        self.autocomplete = None;
        self.bump_rev();
    }

    /// Clear the draft after submitting without pushing an undo frame.
    pub fn reset_after_submit(&mut self, submitted_text: &str) {
        self.record_history(submitted_text);
        self.buffer.clear();
        self.cursor = 0;
        self.pastes.clear();
        self.attached_images.clear();
        self.preferred_col = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.history_cursor = None;
        self.saved_draft = None;
        self.autocomplete = None;
        self.bump_rev();
    }

    /// Insert a single typed character or grapheme (coalesced in fish-style undo).
    pub fn insert_char(&mut self, ch: char) {
        let next_kind = if ch.is_whitespace() {
            EditCoalesceKind::SpaceChar
        } else {
            EditCoalesceKind::WordChar
        };
        if self.coalesce_kind != next_kind || self.last_action != LastAction::Other {
            self.push_undo_snapshot();
        }
        self.coalesce_kind = next_kind;
        self.last_action = LastAction::Other;
        self.snap_cursor_out_of_marker(true);
        self.buffer.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.preferred_col = None;
        self.history_cursor = None;
        self.bump_rev();
    }

    /// Insert an explicit newline (`Shift+Enter`, `Alt+Enter`, `Ctrl+J`).
    pub fn insert_newline(&mut self) {
        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.snap_cursor_out_of_marker(true);
        self.buffer.insert(self.cursor, '\n');
        self.cursor += 1;
        self.preferred_col = None;
        self.history_cursor = None;
        self.autocomplete = None;
        self.bump_rev();
    }

    /// Handle plain `Enter`: if preceded by `\` (outside a paste marker), replaces `\` with `\n`;
    /// otherwise returns `EnterOutcome::Submit(expanded_text)`.
    pub fn handle_enter(&mut self) -> EnterOutcome {
        if self.cursor > 0
            && self.buffer.as_bytes()[self.cursor - 1] == b'\\'
            && self.marker_containing_or_ending_at(self.cursor).is_none()
        {
            self.push_undo_snapshot();
            self.coalesce_kind = EditCoalesceKind::None;
            self.last_action = LastAction::Other;
            self.buffer.replace_range(self.cursor - 1..self.cursor, "\n");
            self.preferred_col = None;
            self.autocomplete = None;
            self.bump_rev();
            return EnterOutcome::InsertedNewline;
        }
        EnterOutcome::Submit(self.expand_text())
    }

    /// Insert pasted text; folds payloads exceeding 10 lines or 1000 chars into `[paste #N +L lines]`.
    pub fn insert_paste(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        let line_count = normalized.split('\n').count();
        let char_count = normalized.chars().count();

        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.snap_cursor_out_of_marker(true);

        if line_count > LARGE_PASTE_MAX_LINES || char_count > LARGE_PASTE_MAX_CHARS {
            let next_id = self.pastes.len() + 1;
            let entry = FoldedPaste {
                id: next_id,
                lines: line_count.max(1),
                content: normalized,
            };
            let marker = entry.marker();
            self.pastes.push(entry);
            self.buffer.insert_str(self.cursor, &marker);
            self.cursor += marker.len();
            self.renumber_pastes();
        } else {
            self.buffer.insert_str(self.cursor, &normalized);
            self.cursor += normalized.len();
        }

        self.preferred_col = None;
        self.history_cursor = None;
        self.autocomplete = None;
        self.bump_rev();
    }

    /// Delete one grapheme (or an entire atomic `[paste #N +L lines]` marker) before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;

        if let Some(span) = self.marker_containing_or_ending_at(self.cursor) {
            self.buffer.replace_range(span.start..span.end, "");
            self.cursor = span.start;
            self.pastes.retain(|p| p.id != span.id);
            self.renumber_pastes();
        } else {
            let prev = self.prev_grapheme_boundary(self.cursor);
            self.buffer.replace_range(prev..self.cursor, "");
            self.cursor = prev;
        }
        self.preferred_col = None;
        self.bump_rev();
    }

    /// Delete one grapheme (or an entire atomic paste marker) at/after the cursor.
    pub fn delete_forward(&mut self) {
        if self.cursor >= self.buffer.len() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;

        if let Some(span) = self.marker_starting_at_or_containing(self.cursor) {
            self.buffer.replace_range(span.start..span.end, "");
            self.cursor = span.start;
            self.pastes.retain(|p| p.id != span.id);
            self.renumber_pastes();
        } else {
            let next = self.next_grapheme_boundary(self.cursor);
            self.buffer.replace_range(self.cursor..next, "");
        }
        self.preferred_col = None;
        self.bump_rev();
    }

    /// Move cursor left by one grapheme (jumping atomically over paste markers).
    pub fn move_left(&mut self) {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        if self.cursor == 0 {
            return;
        }
        if let Some(span) = self.marker_containing_or_ending_at(self.cursor) {
            self.cursor = span.start;
        } else {
            self.cursor = self.prev_grapheme_boundary(self.cursor);
        }
    }

    /// Move cursor right by one grapheme (jumping atomically over paste markers).
    pub fn move_right(&mut self) {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        if self.cursor >= self.buffer.len() {
            return;
        }
        if let Some(span) = self.marker_starting_at_or_containing(self.cursor) {
            self.cursor = span.end;
        } else {
            self.cursor = self.next_grapheme_boundary(self.cursor);
        }
    }

    /// Move cursor to start of current logical line (`Ctrl+A` / `Home`).
    pub fn move_line_start(&mut self) {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.cursor = self.current_line_start();
    }

    /// Move cursor to end of current logical line (`Ctrl+E` / `End`).
    pub fn move_line_end(&mut self) {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.cursor = self.current_line_end();
    }

    /// Move cursor backward by one word (`Alt+B` / `Ctrl+Left`).
    pub fn move_word_left(&mut self) {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.cursor = self.find_prev_word_start(self.cursor);
        self.snap_cursor_out_of_marker(false);
    }

    /// Move cursor forward by one word (`Alt+F` / `Ctrl+Right`).
    pub fn move_word_right(&mut self) {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.cursor = self.find_next_word_end(self.cursor);
        self.snap_cursor_out_of_marker(true);
    }

    /// Sticky-column vertical navigation UP (falls back to history navigation on first line).
    pub fn move_up(&mut self) -> bool {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        let line_start = self.current_line_start();
        if line_start == 0 {
            return self.history_prev();
        }
        let col = self
            .preferred_col
            .unwrap_or_else(|| display_width(&self.buffer[line_start..self.cursor]));
        self.preferred_col = Some(col);
        let prev_end = line_start - 1;
        let prev_start = self.buffer[..prev_end].rfind('\n').map_or(0, |p| p + 1);
        self.cursor = byte_offset_for_display_col(&self.buffer[prev_start..prev_end], col) + prev_start;
        self.snap_cursor_out_of_marker(false);
        true
    }

    /// Sticky-column vertical navigation DOWN (falls back to history navigation on last line).
    pub fn move_down(&mut self) -> bool {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        if line_end >= self.buffer.len() {
            return self.history_next();
        }
        let col = self
            .preferred_col
            .unwrap_or_else(|| display_width(&self.buffer[line_start..self.cursor]));
        self.preferred_col = Some(col);
        let next_start = line_end + 1;
        let next_end = self.buffer[next_start..]
            .find('\n')
            .map_or(self.buffer.len(), |off| next_start + off);
        self.cursor = byte_offset_for_display_col(&self.buffer[next_start..next_end], col) + next_start;
        self.snap_cursor_out_of_marker(true);
        true
    }

    /// Emacs `Ctrl+K`: kill from cursor to end of line (or kill newline if at EOL).
    pub fn kill_to_line_end(&mut self) {
        if self.cursor >= self.buffer.len() {
            return;
        }
        let line_end = self.current_line_end();
        let end = if line_end == self.cursor && line_end < self.buffer.len() {
            line_end + 1
        } else {
            line_end
        };
        if end == self.cursor {
            return;
        }
        self.kill_range(self.cursor, end, true);
    }

    /// Emacs `Ctrl+U`: kill from start of line to cursor (or kill previous newline if at SOL).
    pub fn kill_to_line_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let line_start = self.current_line_start();
        let start = if line_start == self.cursor {
            line_start.saturating_sub(1)
        } else {
            line_start
        };
        if start == self.cursor {
            return;
        }
        self.kill_range(start, self.cursor, false);
    }

    /// Emacs `Ctrl+W` / `Alt+Backspace`: kill previous word into kill ring.
    pub fn kill_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let mut start = self.find_prev_word_start(self.cursor);
        if let Some(span) = self.marker_containing_or_ending_at(self.cursor)
            && span.start < start
        {
            start = span.start;
        }
        if start < self.cursor {
            self.kill_range(start, self.cursor, false);
        }
    }

    /// Emacs `Alt+D`: kill next word into kill ring.
    pub fn kill_word_forward(&mut self) {
        if self.cursor >= self.buffer.len() {
            return;
        }
        let mut end = self.find_next_word_end(self.cursor);
        if let Some(span) = self.marker_starting_at_or_containing(self.cursor)
            && span.end > end
        {
            end = span.end;
        }
        if end > self.cursor {
            self.kill_range(self.cursor, end, true);
        }
    }

    /// Emacs `Ctrl+Y`: yank most recent kill-ring entry at cursor.
    pub fn yank(&mut self) {
        let Some(text) = self.kill_ring.front().cloned() else {
            return;
        };
        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        self.snap_cursor_out_of_marker(true);
        let start = self.cursor;
        self.buffer.insert_str(start, &text);
        self.cursor = start + text.len();
        self.last_action = LastAction::Yank {
            start,
            end: self.cursor,
            ring_index: 0,
        };
        self.preferred_col = None;
        self.bump_rev();
    }

    /// Emacs `Alt+Y`: immediately after `yank`/`yank_pop`, cycle to the next older kill-ring item.
    pub fn yank_pop(&mut self) -> bool {
        let LastAction::Yank { start, end, ring_index } = self.last_action else {
            return false;
        };
        if self.kill_ring.len() <= 1 || end > self.buffer.len() || start > end {
            return false;
        }
        let next_idx = (ring_index + 1) % self.kill_ring.len();
        let replacement = self.kill_ring[next_idx].clone();
        self.push_undo_snapshot();
        self.buffer.replace_range(start..end, &replacement);
        self.cursor = start + replacement.len();
        self.last_action = LastAction::Yank {
            start,
            end: self.cursor,
            ring_index: next_idx,
        };
        self.preferred_col = None;
        self.bump_rev();
        true
    }

    /// Fish-style undo (`Ctrl+_` / `Ctrl+-`).
    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(self.snapshot());
        self.restore_snapshot(prev);
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    /// Redo the last undone edit.
    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(self.snapshot());
        self.restore_snapshot(next);
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    /// Record a submitted prompt into the bounded 100-entry history ring.
    pub fn record_history(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.back().is_some_and(|last| last == text) {
            return;
        }
        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.history.push_back(text.to_string());
    }

    /// Navigate to an older prompt in history.
    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next_idx = match self.history_cursor {
            None => {
                self.saved_draft = Some(self.snapshot());
                self.history.len() - 1
            }
            Some(0) => return false,
            Some(i) => i - 1,
        };
        self.history_cursor = Some(next_idx);
        self.buffer = self.history[next_idx].clone();
        self.cursor = self.buffer.len();
        self.pastes.clear();
        self.preferred_col = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    /// Navigate forward in history back toward the live draft.
    pub fn history_next(&mut self) -> bool {
        let Some(cur) = self.history_cursor else {
            return false;
        };
        if cur + 1 < self.history.len() {
            let next_idx = cur + 1;
            self.history_cursor = Some(next_idx);
            self.buffer = self.history[next_idx].clone();
            self.cursor = self.buffer.len();
            self.pastes.clear();
        } else {
            self.history_cursor = None;
            if let Some(saved) = self.saved_draft.take() {
                self.restore_snapshot(saved);
            } else {
                self.buffer.clear();
                self.cursor = 0;
                self.pastes.clear();
            }
        }
        self.preferred_col = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    /// Remove `[start_byte..cursor]` immediately preceding the cursor (used by `PasteBurst` retro-grab).
    pub fn remove_before_cursor(&mut self, start_byte: usize) {
        let clamped = snap_utf8_boundary(&self.buffer, start_byte.min(self.cursor));
        if clamped < self.cursor {
            self.buffer.replace_range(clamped..self.cursor, "");
            self.cursor = clamped;
            self.renumber_pastes();
            self.preferred_col = None;
            self.bump_rev();
        }
    }

    /// Build a `CompletionQueryPayload` if the cursor sits on a `/` command or `@mention` trigger.
    pub fn detect_completion_query(&self, session_epoch: u64) -> Option<CompletionQueryPayload> {
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        let line = &self.buffer[line_start..line_end];
        let cursor_in_line = self.cursor.saturating_sub(line_start);
        let before = &line[..cursor_in_line];
        let utf16_cursor = utf8_byte_to_utf16_col(line, cursor_in_line);

        // Leading `/` slash command on line 0.
        if line_start == 0 && before.starts_with('/') {
            let (trigger, prefix) = if let Some(space_pos) = before.find(char::is_whitespace) {
                let ws_len = before[space_pos..].chars().next().map_or(1, char::len_utf8);
                (
                    CompletionTrigger::Argument,
                    before[space_pos + ws_len..].trim_start().to_string(),
                )
            } else {
                (CompletionTrigger::Slash, before[1..].to_string())
            };
            return Some(CompletionQueryPayload {
                session_epoch,
                draft_rev: self.draft_rev,
                trigger,
                cursor: utf16_cursor,
                coord_unit: CoordUnit::Utf16CodeUnit,
                prefix,
                line_text: line.to_string(),
                limit: 20,
            });
        }

        // `@mention` token immediately before cursor.
        let token_start = before
            .rfind(char::is_whitespace)
            .map_or(0, |ws| ws + before[ws..].chars().next().map_or(1, char::len_utf8));
        let token = &before[token_start..];
        if let Some(prefix) = token.strip_prefix('@') {
            return Some(CompletionQueryPayload {
                session_epoch,
                draft_rev: self.draft_rev,
                trigger: CompletionTrigger::Mention,
                cursor: utf16_cursor,
                coord_unit: CoordUnit::Utf16CodeUnit,
                prefix: prefix.to_string(),
                line_text: line.to_string(),
                limit: 20,
            });
        }

        None
    }

    /// Apply a host `completion.result` strictly checking `draft_rev` to reject stale results.
    pub fn apply_completion_result(&mut self, result: CompletionResultPayload) -> bool {
        if result.draft_rev != self.draft_rev {
            return false;
        }
        if result.items.is_empty() {
            self.autocomplete = None;
            return true;
        }
        self.autocomplete = Some(AutocompleteMenu {
            draft_rev: result.draft_rev,
            coord_unit: result.coord_unit,
            replace_start: result.replace_start,
            replace_end: result.replace_end,
            items: result.items,
            selected: 0,
        });
        true
    }

    /// Accept the currently selected autocomplete item, translating UTF-16 or UTF-8 column bounds.
    pub fn accept_completion(&mut self) -> bool {
        let Some(menu) = self.autocomplete.take() else {
            return false;
        };
        if menu.draft_rev != self.draft_rev {
            return false;
        }
        let Some(item) = menu.selected_item() else {
            return false;
        };
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        let line = &self.buffer[line_start..line_end];

        let (rel_start, rel_end) = match menu.coord_unit {
            CoordUnit::Utf16CodeUnit => (
                utf16_col_to_utf8_byte(line, menu.replace_start),
                utf16_col_to_utf8_byte(line, menu.replace_end),
            ),
            CoordUnit::Utf8Byte | CoordUnit::Unknown(_) => (
                snap_utf8_boundary(line, menu.replace_start as usize),
                snap_utf8_boundary(line, menu.replace_end as usize),
            ),
        };
        let abs_start = line_start + rel_start.min(rel_end);
        let abs_end = line_start + rel_end.max(rel_start);

        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.buffer.replace_range(abs_start..abs_end, &item.value);
        self.cursor = abs_start + item.value.len();
        self.preferred_col = None;
        self.bump_rev();
        true
    }

    /// Compute `(row, visual_col)` of the cursor for rendering inside a viewport of `inner_width`.
    pub fn visual_lines_and_cursor(&self, inner_width: usize) -> (Vec<String>, usize, usize) {
        let width = inner_width.max(1);
        let mut visual_lines = Vec::new();
        let mut cursor_row = 0usize;
        let mut cursor_col = 0usize;
        let mut offset = 0usize;

        for (line_idx, logical) in self.buffer.split('\n').enumerate() {
            if line_idx > 0 {
                offset += 1; // '\n'
            }
            let line_end = offset + logical.len();
            let mut cur_line = String::new();
            let mut cur_w = 0usize;
            let mut local_off = offset;

            if logical.is_empty() {
                if self.cursor == offset {
                    cursor_row = visual_lines.len();
                    cursor_col = 0;
                }
                visual_lines.push(String::new());
                offset = line_end;
                continue;
            }

            for g in logical.graphemes(true) {
                let gw = metis_tui_render::grapheme_width(g).max(1);
                if cur_w > 0 && cur_w + gw > width {
                    visual_lines.push(std::mem::take(&mut cur_line));
                    cur_w = 0;
                }
                if self.cursor == local_off {
                    cursor_row = visual_lines.len();
                    cursor_col = cur_w;
                }
                cur_line.push_str(g);
                cur_w += gw;
                local_off += g.len();
            }

            if self.cursor == line_end {
                if cur_w >= width {
                    visual_lines.push(std::mem::take(&mut cur_line));
                    cursor_row = visual_lines.len();
                    cursor_col = 0;
                } else {
                    cursor_row = visual_lines.len();
                    cursor_col = cur_w;
                }
            }
            visual_lines.push(cur_line);
            offset = line_end;
        }

        if visual_lines.is_empty() {
            visual_lines.push(String::new());
        }
        (visual_lines, cursor_row, cursor_col)
    }

    /// Locate all active paste marker byte spans in `self.buffer`.
    pub fn marker_spans(&self) -> Vec<MarkerSpan> {
        let mut spans = Vec::new();
        let mut search_from = 0usize;
        for paste in &self.pastes {
            let marker = paste.marker();
            if let Some(rel) = self.buffer[search_from..].find(&marker) {
                let start = search_from + rel;
                let end = start + marker.len();
                spans.push(MarkerSpan {
                    start,
                    end,
                    id: paste.id,
                });
                search_from = end;
            }
        }
        spans
    }

    fn marker_containing_or_ending_at(&self, pos: usize) -> Option<MarkerSpan> {
        self.marker_spans()
            .into_iter()
            .find(|s| pos > s.start && pos <= s.end)
    }

    fn marker_starting_at_or_containing(&self, pos: usize) -> Option<MarkerSpan> {
        self.marker_spans()
            .into_iter()
            .find(|s| pos >= s.start && pos < s.end)
    }

    fn snap_cursor_out_of_marker(&mut self, prefer_end: bool) {
        if let Some(span) = self
            .marker_spans()
            .into_iter()
            .find(|s| self.cursor > s.start && self.cursor < s.end)
        {
            self.cursor = if prefer_end { span.end } else { span.start };
        }
    }

    /// Renumber surviving paste markers sequentially `#1, #2, ...` in buffer order, keeping cursor aligned.
    fn renumber_pastes(&mut self) {
        // Order stored pastes by their current appearance in the buffer.
        let mut positioned: Vec<(usize, usize, FoldedPaste)> = Vec::new();
        for paste in self.pastes.drain(..) {
            let marker = paste.marker();
            if let Some(pos) = self.buffer.find(&marker) {
                positioned.push((pos, marker.len(), paste));
            }
        }
        positioned.sort_by_key(|(pos, _, _)| *pos);

        let mut rebuilt = String::with_capacity(self.buffer.len());
        let mut old_pos = 0usize;
        let mut new_cursor = self.cursor;
        let mut cursor_mapped = false;

        for (new_idx, (start, old_len, mut paste)) in positioned.into_iter().enumerate() {
            if start < old_pos {
                continue;
            }
            if !cursor_mapped && self.cursor <= start {
                new_cursor = rebuilt.len() + (self.cursor - old_pos);
                cursor_mapped = true;
            }
            rebuilt.push_str(&self.buffer[old_pos..start]);
            paste.id = new_idx + 1;
            let new_marker = paste.marker();
            let new_marker_start = rebuilt.len();
            rebuilt.push_str(&new_marker);
            let old_end = start + old_len;
            if !cursor_mapped && self.cursor <= old_end {
                new_cursor = new_marker_start + new_marker.len();
                cursor_mapped = true;
            }
            old_pos = old_end;
            self.pastes.push(paste);
        }
        if !cursor_mapped {
            new_cursor = rebuilt.len() + self.cursor.saturating_sub(old_pos);
        }
        rebuilt.push_str(&self.buffer[old_pos..]);
        self.buffer = rebuilt;
        self.cursor = new_cursor.min(self.buffer.len());
    }

    fn kill_range(&mut self, start: usize, end: usize, forward: bool) {
        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        let killed = self.buffer[start..end].to_string();
        self.buffer.replace_range(start..end, "");
        self.cursor = start;
        self.renumber_pastes();

        let consecutive = matches!(
            (self.last_action, forward),
            (LastAction::KillForward, true) | (LastAction::KillBackward, false)
        );
        if consecutive && let Some(front) = self.kill_ring.front_mut() {
            if forward {
                front.push_str(&killed);
            } else {
                front.insert_str(0, &killed);
            }
        } else {
            if self.kill_ring.len() >= MAX_KILL_RING_ENTRIES {
                self.kill_ring.pop_back();
            }
            self.kill_ring.push_front(killed);
        }
        self.last_action = if forward {
            LastAction::KillForward
        } else {
            LastAction::KillBackward
        };
        self.preferred_col = None;
        self.bump_rev();
    }

    fn snapshot(&self) -> UndoSnapshot {
        UndoSnapshot {
            buffer: self.buffer.clone(),
            cursor: self.cursor,
            pastes: self.pastes.clone(),
        }
    }

    fn restore_snapshot(&mut self, snap: UndoSnapshot) {
        self.buffer = snap.buffer;
        self.cursor = snap.cursor.min(self.buffer.len());
        self.pastes = snap.pastes;
    }

    fn push_undo_snapshot(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_ENTRIES {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.snapshot());
        self.redo_stack.clear();
    }

    fn bump_rev(&mut self) {
        self.draft_rev = self.draft_rev.saturating_add(1);
    }

    fn current_line_start(&self) -> usize {
        self.buffer[..self.cursor].rfind('\n').map_or(0, |p| p + 1)
    }

    fn current_line_end(&self) -> usize {
        self.buffer[self.cursor..]
            .find('\n')
            .map_or(self.buffer.len(), |off| self.cursor + off)
    }

    fn prev_grapheme_boundary(&self, pos: usize) -> usize {
        self.buffer[..pos]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    fn next_grapheme_boundary(&self, pos: usize) -> usize {
        self.buffer[pos..]
            .grapheme_indices(true)
            .nth(1)
            .map_or(self.buffer.len(), |(off, _)| pos + off)
    }

    fn find_prev_word_start(&self, pos: usize) -> usize {
        let slice = &self.buffer[..pos];
        let mut iter = slice.char_indices().rev().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if is_word_char(ch) {
                break;
            }
            iter.next();
        }
        let mut start = pos;
        while let Some(&(idx, ch)) = iter.peek() {
            if !is_word_char(ch) {
                break;
            }
            start = idx;
            iter.next();
        }
        if start == pos {
            // Only non-word characters preceded cursor: jump to start of that run.
            slice
                .char_indices()
                .rev()
                .take_while(|&(_, ch)| !is_word_char(ch))
                .last()
                .map_or(0, |(idx, _)| idx)
        } else {
            start
        }
    }

    fn find_next_word_end(&self, pos: usize) -> usize {
        let slice = &self.buffer[pos..];
        let mut iter = slice.char_indices().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if is_word_char(ch) {
                break;
            }
            iter.next();
        }
        while let Some(&(off, ch)) = iter.peek() {
            if !is_word_char(ch) {
                return pos + off;
            }
            iter.next();
        }
        self.buffer.len()
    }
}

fn snap_utf8_boundary(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn byte_offset_for_display_col(line: &str, target_col: usize) -> usize {
    let mut col = 0usize;
    for (idx, g) in line.grapheme_indices(true) {
        if col >= target_col {
            return idx;
        }
        col += metis_tui_render::grapheme_width(g).max(1);
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_paste_folds_renumbers_on_backspace_and_expands_on_submit() {
        let mut c = Composer::new();
        let big1 = (1..=12).map(|i| format!("line-{i}")).collect::<Vec<_>>().join("\n");
        let big2 = "X".repeat(1200);
        c.insert_paste(&big1);
        c.insert_char(' ');
        c.insert_paste(&big2);

        assert_eq!(c.text(), "[paste #1 +12 lines] [paste #2 +1 lines]");
        assert_eq!(c.expand_text(), format!("{big1} {big2}"));

        // Move left across marker #2 atomically, then delete marker #1 -> marker #2 renumbers to #1!
        c.move_left(); // jumps to start of [paste #2 +1 lines]
        c.move_left(); // before space
        c.backspace(); // atomically deletes [paste #1 +12 lines] and renumbers remaining marker!
        assert_eq!(c.text(), " [paste #1 +1 lines]");
        assert_eq!(c.expand_text(), format!(" {big2}"));
    }

    #[test]
    fn fish_undo_emacs_kill_ring_yank_pop_and_backslash_enter() {
        let mut c = Composer::new();
        for ch in "hello world".chars() {
            c.insert_char(ch);
        }
        // Undo coalesced word "world".
        assert!(c.undo());
        assert_eq!(c.text(), "hello ");
        assert!(c.redo());
        assert_eq!(c.text(), "hello world");

        // Kill word backward ("world"), move to start, kill to line end ("hello "), then yank + yank_pop.
        c.kill_word_backward();
        assert_eq!(c.text(), "hello ");
        c.move_line_start();
        c.kill_to_line_end();
        assert_eq!(c.text(), "");
        c.yank();
        assert_eq!(c.text(), "hello ");
        assert!(c.yank_pop());
        assert_eq!(c.text(), "world");

        // Backslash + Enter inserts newline instead of submitting.
        c.insert_char('\\');
        assert_eq!(c.handle_enter(), EnterOutcome::InsertedNewline);
        assert_eq!(c.text(), "world\n");
        assert_eq!(c.handle_enter(), EnterOutcome::Submit("world\n".into()));
    }

    #[test]
    fn history_caps_at_100_and_preserves_unsent_draft_and_sticky_col() {
        let mut c = Composer::new();
        for i in 1..=115 {
            c.record_history(&format!("prompt-{i}"));
        }
        assert_eq!(c.history().len(), 100);
        assert_eq!(c.history().front().map(String::as_str), Some("prompt-16"));

        c.set_text("unsent".into());
        assert!(c.move_up());
        assert_eq!(c.text(), "prompt-115");
        assert!(c.move_up());
        assert_eq!(c.text(), "prompt-114");
        assert!(c.move_down());
        assert_eq!(c.text(), "prompt-115");
        assert!(c.move_down());
        assert_eq!(c.text(), "unsent");

        // Sticky column across short middle line.
        c.set_text("abcdef\nx\n123456".into());
        c.move_line_start();
        for _ in 0..4 {
            c.move_right();
        }
        assert!(c.move_up()); // moves onto "x" (col 1)
        assert!(c.move_up()); // restores sticky col 4 on "abcdef" -> index 4 ('e')
        assert_eq!(c.cursor(), 4);
    }

    #[test]
    fn autocomplete_utf16_conversion_handles_emoji_surrogates_and_rejects_stale_rev() {
        let mut c = Composer::new();
        c.set_text("hi 😀 @src/li".into());
        let query = c.detect_completion_query(3).expect("detect @mention");
        assert_eq!(query.trigger, CompletionTrigger::Mention);
        assert_eq!(query.coord_unit, CoordUnit::Utf16CodeUnit);
        assert_eq!(query.prefix, "src/li");
        // "hi " (3) + "😀" (2 UTF-16 units) + " @src/li" (8) = 13 UTF-16 units.
        assert_eq!(query.cursor, 13);

        // Stale draft_rev must be ignored.
        assert!(!c.apply_completion_result(CompletionResultPayload {
            draft_rev: query.draft_rev - 1,
            coord_unit: CoordUnit::Utf16CodeUnit,
            replace_start: 6,
            replace_end: 13,
            items: vec![CompletionItem {
                value: "@src/lib.rs".into(),
                label: "src/lib.rs".into(),
                description: None,
                kind: None,
            }],
        }));
        assert!(c.autocomplete.is_none());

        // Matching draft_rev applies and replaces exact UTF-16 span.
        assert!(c.apply_completion_result(CompletionResultPayload {
            draft_rev: query.draft_rev,
            coord_unit: CoordUnit::Utf16CodeUnit,
            replace_start: 6,
            replace_end: 13,
            items: vec![CompletionItem {
                value: "@src/lib.rs".into(),
                label: "src/lib.rs".into(),
                description: None,
                kind: None,
            }],
        }));
        assert!(c.accept_completion());
        assert_eq!(c.text(), "hi 😀 @src/lib.rs");

        // Regression test (#55.2): multi-byte whitespace (U+3000) after `/` must never panic!
        c.set_text("/cmd\u{3000}arg".into());
        let slash_q = c.detect_completion_query(3).expect("detect slash argument after U+3000");
        assert_eq!(slash_q.trigger, CompletionTrigger::Argument);
        assert_eq!(slash_q.prefix, "arg");
    }
}
