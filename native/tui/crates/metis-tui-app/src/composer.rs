use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedPaste {
    pub id: usize,
    pub lines: usize,
    pub content: Arc<str>,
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
pub struct ComposerHistoryEntry {
    pub text: String,
    pub images: Vec<PastedImageFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UndoSnapshot {
    buffer: String,
    cursor: usize,
    pastes: Vec<FoldedPaste>,
    attached_images: Vec<PastedImageFile>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnterOutcome {
    InsertedNewline,
    Submit(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteMenu {
    pub draft_rev: u64,
    pub coord_unit: CoordUnit,
    pub replace_start: u32,
    pub replace_end: u32,
    pub items: Vec<CompletionItem>,
    pub selected: usize,
    pub is_slash_command: bool,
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

    pub fn page_up(&mut self, page_size: usize) {
        if self.items.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(page_size.max(1));
    }

    pub fn page_down(&mut self, page_size: usize) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + page_size.max(1)).min(self.items.len() - 1);
    }

    pub fn scroll_by(&mut self, delta: i32) {
        if self.items.is_empty() || delta == 0 {
            return;
        }
        if delta < 0 {
            self.selected = self.selected.saturating_sub(1);
        } else {
            self.selected = (self.selected + 1).min(self.items.len() - 1);
        }
    }

    pub fn visible_item_rows(&self, max_visible: usize, max_rows: usize) -> usize {
        let cap = max_visible.clamp(3, 20);
        if self.items.len() > cap && max_rows >= 2 {
            cap.min(max_rows - 1)
        } else {
            cap.min(max_rows)
        }
        .max(1)
    }

    pub fn visible_range(&self, max_visible: usize) -> (usize, usize) {
        let cap = max_visible.max(1);
        if self.items.len() <= cap {
            return (0, self.items.len());
        }
        let start = self
            .selected
            .saturating_sub(cap / 2)
            .min(self.items.len() - cap);
        (start, (start + cap).min(self.items.len()))
    }

    pub fn selected_item(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }
}

pub fn utf8_byte_to_utf16_col(line: &str, byte_offset: usize) -> u32 {
    let mut clamped = byte_offset.min(line.len());
    while clamped > 0 && !line.is_char_boundary(clamped) {
        clamped -= 1;
    }
    line[..clamped].encode_utf16().count() as u32
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisualLineSpan {
    byte_start: usize,
    byte_end: usize,
}

#[derive(Debug, Clone)]
struct VisualLinesCache {
    draft_rev: u64,
    width: usize,
    lines: Arc<[String]>,
    spans: Arc<[VisualLineSpan]>,
    cursor_row: usize,
    cursor_col: usize,
}

#[derive(Debug, Clone)]
pub struct Composer {
    buffer: String,
    cursor: usize,
    selection_anchor: Option<usize>,
    pastes: Vec<FoldedPaste>,
    draft_rev: u64,
    preferred_col: Option<usize>,

    undo_stack: VecDeque<UndoSnapshot>,
    redo_stack: Vec<UndoSnapshot>,
    coalesce_kind: EditCoalesceKind,

    kill_ring: VecDeque<String>,
    last_action: LastAction,

    history: VecDeque<ComposerHistoryEntry>,
    history_cursor: Option<usize>,
    saved_draft: Option<UndoSnapshot>,
    attached_images: Vec<PastedImageFile>,
    visual_cache: RefCell<Option<VisualLinesCache>>,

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
            selection_anchor: None,
            pastes: Vec::new(),
            draft_rev: 1,
            preferred_col: None,
            undo_stack: VecDeque::new(),
            redo_stack: Vec::new(),
            coalesce_kind: EditCoalesceKind::None,
            kill_ring: VecDeque::new(),
            last_action: LastAction::Other,
            history: VecDeque::new(),
            history_cursor: None,
            saved_draft: None,
            attached_images: Vec::new(),
            visual_cache: RefCell::new(None),
            autocomplete: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.buffer
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection_range(&self) -> Option<Range<usize>> {
        let anchor = self.selection_anchor?;
        let a = snap_utf8_boundary(&self.buffer, anchor);
        let b = snap_utf8_boundary(&self.buffer, self.cursor);
        (a != b).then_some(a.min(b)..a.max(b))
    }

    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.expanded_selection_bounds()?;
        Some(self.expand_pastes_in(&self.buffer[start..end]))
    }

    pub fn clear_selection(&mut self) -> bool {
        self.selection_anchor.take().is_some()
    }

    pub fn set_cursor_at_byte(&mut self, byte_offset: usize) {
        self.selection_anchor = None;
        self.reset_cursor_move_state(true);
        let prev = self.cursor;
        self.cursor = snap_utf8_boundary(&self.buffer, byte_offset);
        self.snap_cursor_out_of_marker(self.cursor >= prev);
        self.finish_cursor_move(prev);
    }

    pub fn set_selection(&mut self, anchor: usize, cursor: usize) {
        let mut a = snap_utf8_boundary(&self.buffer, anchor);
        let mut b = snap_utf8_boundary(&self.buffer, cursor);
        for span in self.marker_spans() {
            if a > span.start && a < span.end {
                a = if a <= b { span.start } else { span.end };
            }
            if b > span.start && b < span.end {
                b = if b < a { span.start } else { span.end };
            }
        }
        let prev_cursor = self.cursor;
        let prev_anchor = self.selection_anchor;
        self.cursor = b;
        self.selection_anchor = (a != b).then_some(a);
        self.reset_cursor_move_state(true);
        if self.cursor != prev_cursor || self.selection_anchor != prev_anchor {
            self.autocomplete = None;
            self.bump_rev();
        }
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.expanded_selection_bounds() else {
            self.selection_anchor = None;
            return false;
        };
        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.remove_byte_range_in_place(start, end);
        self.preferred_col = None;
        self.history_cursor = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    fn expanded_selection_bounds(&self) -> Option<(usize, usize)> {
        let range = self.selection_range()?;
        let mut start = snap_utf8_boundary(&self.buffer, range.start);
        let mut end = snap_utf8_boundary(&self.buffer, range.end);
        for span in self.marker_spans() {
            if start > span.start && start < span.end {
                start = span.start;
            }
            if end > span.start && end < span.end {
                end = span.end;
            }
        }
        (start < end).then_some((start, end))
    }

    fn remove_byte_range_in_place(&mut self, start: usize, end: usize) {
        let removed_ids: Vec<usize> = self
            .marker_spans()
            .into_iter()
            .filter(|s| s.start < end && s.end > start)
            .map(|s| s.id)
            .collect();
        self.buffer.replace_range(start..end, "");
        self.cursor = start;
        self.selection_anchor = None;
        if !removed_ids.is_empty() {
            self.pastes.retain(|p| !removed_ids.contains(&p.id));
            self.renumber_pastes();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty() && self.attached_images.is_empty()
    }

    pub fn attached_images(&self) -> &[PastedImageFile] {
        &self.attached_images
    }

    pub fn attach_image(&mut self, image: PastedImageFile) {
        self.attached_images.push(image);
        self.history_cursor = None;
        self.bump_rev();
    }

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

    pub fn draft_rev(&self) -> u64 {
        self.draft_rev
    }

    pub fn pastes(&self) -> &[FoldedPaste] {
        &self.pastes
    }

    pub fn history(&self) -> &VecDeque<ComposerHistoryEntry> {
        &self.history
    }

    pub fn kill_ring(&self) -> &VecDeque<String> {
        &self.kill_ring
    }

    /// Expand all folded `[paste #N +L lines]` markers back into their full original text.
    pub fn expand_text(&self) -> String {
        self.expand_pastes_in(&self.buffer)
    }

    fn expand_pastes_in(&self, text: &str) -> String {
        let mut out = text.to_string();
        for paste in &self.pastes {
            let marker = paste.marker();
            if let Some(pos) = out.find(&marker) {
                out.replace_range(pos..pos + marker.len(), &paste.content);
            }
        }
        out
    }

    fn reset_transient_edit_state(&mut self) {
        self.selection_anchor = None;
        self.pastes.clear();
        self.preferred_col = None;
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.history_cursor = None;
        self.saved_draft = None;
        self.autocomplete = None;
        self.bump_rev();
    }

    pub fn set_text(&mut self, text: String) {
        self.push_undo_snapshot();
        self.buffer = text;
        self.cursor = self.buffer.len();
        self.reset_transient_edit_state();
    }

    pub fn restore_draft(&mut self, text: String, images: Vec<PastedImageFile>) {
        self.push_undo_snapshot();
        self.buffer = text;
        self.cursor = self.buffer.len();
        self.attached_images = images;
        self.reset_transient_edit_state();
    }

    /// Clear the draft and paste registry (records undo snapshot unless empty).
    pub fn clear(&mut self) {
        if self.buffer.is_empty() && self.pastes.is_empty() && self.attached_images.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.buffer.clear();
        self.cursor = 0;
        self.attached_images.clear();
        self.reset_transient_edit_state();
    }

    pub fn reset_after_submit(&mut self, submitted_text: &str) {
        self.reset_after_submit_with_images(submitted_text, Vec::new());
    }

    pub fn reset_after_submit_with_images(&mut self, submitted_text: &str, images: Vec<PastedImageFile>) {
        self.record_history_with_images(submitted_text, images);
        self.buffer.clear();
        self.cursor = 0;
        self.attached_images.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.reset_transient_edit_state();
    }

    pub fn insert_char(&mut self, ch: char) {
        let sel = self.expanded_selection_bounds();
        let next_kind = if ch.is_whitespace() {
            EditCoalesceKind::SpaceChar
        } else {
            EditCoalesceKind::WordChar
        };
        if sel.is_some() || self.coalesce_kind != next_kind || self.last_action != LastAction::Other {
            self.push_undo_snapshot();
        }
        if let Some((start, end)) = sel {
            self.remove_byte_range_in_place(start, end);
            self.autocomplete = None;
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

    pub fn insert_newline(&mut self) {
        self.push_undo_snapshot();
        if let Some((start, end)) = self.expanded_selection_bounds() {
            self.remove_byte_range_in_place(start, end);
        } else {
            self.selection_anchor = None;
        }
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
        let normalized: Cow<'_, str> = if raw.contains('\r') {
            Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            Cow::Borrowed(raw)
        };
        let line_count = normalized.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
        let char_count = if normalized.is_ascii() {
            normalized.len()
        } else {
            normalized.chars().count()
        };

        self.push_undo_snapshot();
        if let Some((start, end)) = self.expanded_selection_bounds() {
            self.remove_byte_range_in_place(start, end);
        } else {
            self.selection_anchor = None;
        }
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.snap_cursor_out_of_marker(true);

        if line_count > LARGE_PASTE_MAX_LINES || char_count > LARGE_PASTE_MAX_CHARS {
            let next_id = self.pastes.len() + 1;
            let entry = FoldedPaste {
                id: next_id,
                lines: line_count.max(1),
                content: Arc::from(normalized.as_ref()),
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
        if self.delete_selection() {
            return;
        }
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
        if self.delete_selection() {
            return;
        }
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

    fn reset_cursor_move_state(&mut self, clear_preferred_col: bool) {
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        if clear_preferred_col {
            self.preferred_col = None;
        }
    }

    fn finish_cursor_move(&mut self, prev_cursor: usize) {
        if self.cursor != prev_cursor {
            self.autocomplete = None;
            self.bump_rev();
        }
    }

    /// Move cursor left by one grapheme (jumping atomically over paste markers).
    pub fn move_left(&mut self) {
        self.reset_cursor_move_state(true);
        if let Some(range) = self.selection_range() {
            self.selection_anchor = None;
            let prev = self.cursor;
            self.cursor = range.start;
            self.finish_cursor_move(prev);
            return;
        }
        self.selection_anchor = None;
        if self.cursor == 0 {
            return;
        }
        let prev = self.cursor;
        if let Some(span) = self.marker_containing_or_ending_at(self.cursor) {
            self.cursor = span.start;
        } else {
            self.cursor = self.prev_grapheme_boundary(self.cursor);
        }
        self.finish_cursor_move(prev);
    }

    /// Move cursor right by one grapheme (jumping atomically over paste markers).
    pub fn move_right(&mut self) {
        self.reset_cursor_move_state(true);
        if let Some(range) = self.selection_range() {
            self.selection_anchor = None;
            let prev = self.cursor;
            self.cursor = range.end;
            self.finish_cursor_move(prev);
            return;
        }
        self.selection_anchor = None;
        if self.cursor >= self.buffer.len() {
            return;
        }
        let prev = self.cursor;
        if let Some(span) = self.marker_starting_at_or_containing(self.cursor) {
            self.cursor = span.end;
        } else {
            self.cursor = self.next_grapheme_boundary(self.cursor);
        }
        self.finish_cursor_move(prev);
    }

    pub fn move_line_start(&mut self) {
        self.selection_anchor = None;
        self.reset_cursor_move_state(true);
        let prev = self.cursor;
        self.cursor = self.current_line_start();
        self.finish_cursor_move(prev);
    }

    pub fn move_line_end(&mut self) {
        self.selection_anchor = None;
        self.reset_cursor_move_state(true);
        let prev = self.cursor;
        self.cursor = self.current_line_end();
        self.finish_cursor_move(prev);
    }

    pub fn move_word_left(&mut self) {
        self.selection_anchor = None;
        self.reset_cursor_move_state(true);
        let prev = self.cursor;
        self.cursor = self.find_prev_word_start(self.cursor);
        self.snap_cursor_out_of_marker(false);
        self.finish_cursor_move(prev);
    }

    pub fn move_word_right(&mut self) {
        self.selection_anchor = None;
        self.reset_cursor_move_state(true);
        let prev = self.cursor;
        self.cursor = self.find_next_word_end(self.cursor);
        self.snap_cursor_out_of_marker(true);
        self.finish_cursor_move(prev);
    }

    fn extend_selection_to(&mut self, target: usize, prefer_end: bool, clear_preferred_col: bool) {
        let anchor = self.selection_anchor.unwrap_or(self.cursor);
        self.reset_cursor_move_state(clear_preferred_col);
        let prev = self.cursor;
        self.cursor = snap_utf8_boundary(&self.buffer, target);
        self.snap_cursor_out_of_marker(prefer_end);
        self.selection_anchor = (anchor != self.cursor).then_some(anchor);
        self.finish_cursor_move(prev);
    }

    pub fn select_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let target = if let Some(span) = self.marker_containing_or_ending_at(self.cursor) {
            span.start
        } else {
            self.prev_grapheme_boundary(self.cursor)
        };
        self.extend_selection_to(target, false, true);
    }

    pub fn select_right(&mut self) {
        if self.cursor >= self.buffer.len() {
            return;
        }
        let target = if let Some(span) = self.marker_starting_at_or_containing(self.cursor) {
            span.end
        } else {
            self.next_grapheme_boundary(self.cursor)
        };
        self.extend_selection_to(target, true, true);
    }

    pub fn select_word_left(&mut self) {
        let target = self.find_prev_word_start(self.cursor);
        self.extend_selection_to(target, false, true);
    }

    pub fn select_word_right(&mut self) {
        let target = self.find_next_word_end(self.cursor);
        self.extend_selection_to(target, true, true);
    }

    pub fn select_line_start(&mut self) {
        let target = self.current_line_start();
        self.extend_selection_to(target, false, true);
    }

    pub fn select_line_end(&mut self) {
        let target = self.current_line_end();
        self.extend_selection_to(target, true, true);
    }

    pub fn select_up(&mut self) {
        let line_start = self.current_line_start();
        if line_start == 0 {
            self.extend_selection_to(0, false, false);
            return;
        }
        let col = self
            .preferred_col
            .unwrap_or_else(|| display_width(&self.buffer[line_start..self.cursor]));
        self.preferred_col = Some(col);
        let prev_end = line_start - 1;
        let prev_start = self.buffer[..prev_end].rfind('\n').map_or(0, |p| p + 1);
        let target = byte_offset_for_display_col(&self.buffer[prev_start..prev_end], col) + prev_start;
        self.extend_selection_to(target, false, false);
    }

    pub fn select_down(&mut self) {
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        if line_end >= self.buffer.len() {
            self.extend_selection_to(line_end, true, false);
            return;
        }
        let col = self
            .preferred_col
            .unwrap_or_else(|| display_width(&self.buffer[line_start..self.cursor]));
        self.preferred_col = Some(col);
        let next_start = line_end + 1;
        let next_end = self.buffer[next_start..]
            .find('\n')
            .map_or(self.buffer.len(), |off| next_start + off);
        let target = byte_offset_for_display_col(&self.buffer[next_start..next_end], col) + next_start;
        self.extend_selection_to(target, true, false);
    }

    /// Sticky-column vertical navigation UP (falls back to history navigation on first line).
    pub fn move_up(&mut self) -> bool {
        self.selection_anchor = None;
        self.reset_cursor_move_state(false);
        let line_start = self.current_line_start();
        if line_start == 0 {
            if self.buffer.is_empty() || self.history_cursor.is_some() || self.cursor == 0 {
                return self.history_prev();
            }
            let prev = self.cursor;
            self.cursor = 0;
            self.finish_cursor_move(prev);
            return true;
        }
        let prev = self.cursor;
        let col = self
            .preferred_col
            .unwrap_or_else(|| display_width(&self.buffer[line_start..self.cursor]));
        self.preferred_col = Some(col);
        let prev_end = line_start - 1;
        let prev_start = self.buffer[..prev_end].rfind('\n').map_or(0, |p| p + 1);
        self.cursor = byte_offset_for_display_col(&self.buffer[prev_start..prev_end], col) + prev_start;
        self.snap_cursor_out_of_marker(false);
        self.finish_cursor_move(prev);
        true
    }

    /// Sticky-column vertical navigation DOWN (falls back to history navigation on last line).
    pub fn move_down(&mut self) -> bool {
        self.selection_anchor = None;
        self.reset_cursor_move_state(false);
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        if line_end >= self.buffer.len() {
            if self.history_cursor.is_some() {
                return self.history_next();
            }
            if self.cursor < line_end {
                let prev = self.cursor;
                self.cursor = line_end;
                self.finish_cursor_move(prev);
                return true;
            }
            return false;
        }
        let prev = self.cursor;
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
        self.finish_cursor_move(prev);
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
        self.autocomplete = None;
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
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop_back() else {
            return false;
        };
        self.selection_anchor = None;
        self.redo_stack.push(self.snapshot());
        self.restore_snapshot(prev);
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.selection_anchor = None;
        self.undo_stack.push_back(self.snapshot());
        self.restore_snapshot(next);
        self.coalesce_kind = EditCoalesceKind::None;
        self.last_action = LastAction::Other;
        self.preferred_col = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    pub fn record_history(&mut self, text: &str) {
        self.record_history_with_images(text, Vec::new());
    }

    pub fn record_history_with_images(&mut self, text: &str, images: Vec<PastedImageFile>) {
        if text.trim().is_empty() && images.is_empty() {
            return;
        }
        if self
            .history
            .back()
            .is_some_and(|last| last.text == text && last.images == images)
        {
            return;
        }
        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.history.push_back(ComposerHistoryEntry {
            text: text.to_string(),
            images,
        });
    }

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
        let entry = &self.history[next_idx];
        self.buffer = entry.text.clone();
        self.cursor = self.buffer.len();
        self.selection_anchor = None;
        self.attached_images = entry.images.clone();
        self.pastes.clear();
        self.preferred_col = None;
        self.autocomplete = None;
        self.bump_rev();
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(cur) = self.history_cursor else {
            return false;
        };
        if cur + 1 < self.history.len() {
            let next_idx = cur + 1;
            self.history_cursor = Some(next_idx);
            let entry = &self.history[next_idx];
            self.buffer = entry.text.clone();
            self.cursor = self.buffer.len();
            self.attached_images = entry.images.clone();
            self.pastes.clear();
        } else {
            self.history_cursor = None;
            if let Some(saved) = self.saved_draft.take() {
                self.restore_snapshot(saved);
            } else {
                self.buffer.clear();
                self.cursor = 0;
                self.attached_images.clear();
                self.pastes.clear();
            }
        }
        self.preferred_col = None;
        self.selection_anchor = None;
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

    pub fn is_in_slash_command_name_context(&self) -> bool {
        let line_start = self.current_line_start();
        if line_start != 0 {
            return false;
        }
        let before = &self.buffer[..self.cursor];
        let trimmed = before.trim_start();
        trimmed.starts_with('/') && !trimmed.contains(char::is_whitespace)
    }

    pub fn detect_completion_query(&self, session_epoch: u64) -> Option<CompletionQueryPayload> {
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        let line = &self.buffer[line_start..line_end];
        let cursor_in_line = self.cursor.saturating_sub(line_start);
        let before = &line[..cursor_in_line];
        let utf16_cursor = utf8_byte_to_utf16_col(line, cursor_in_line);

        let make_query = |trigger: CompletionTrigger, prefix: String, limit: u32| CompletionQueryPayload {
            session_epoch,
            draft_rev: self.draft_rev,
            trigger,
            cursor: utf16_cursor,
            coord_unit: CoordUnit::Utf16CodeUnit,
            prefix,
            line_text: line.to_string(),
            limit,
        };

        if line_start == 0 {
            let trimmed = before.trim_start();
            if let Some(after_slash) = trimmed.strip_prefix('/') {
                let (trigger, prefix) = if let Some(space_pos) = after_slash.find(char::is_whitespace) {
                    let ws_len = after_slash[space_pos..].chars().next().map_or(1, char::len_utf8);
                    (
                        CompletionTrigger::Argument,
                        after_slash[space_pos + ws_len..].trim_start().to_string(),
                    )
                } else {
                    (CompletionTrigger::Slash, after_slash.to_string())
                };
                return Some(make_query(trigger, prefix, 200));
            }
        }

        let token_start = before
            .rfind(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '`'))
            .map_or(0, |ws| ws + before[ws..].chars().next().map_or(1, char::len_utf8));
        if let Some(at_pos) = before.rfind("@\"")
            && (at_pos == 0
                || before[..at_pos]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '\'' | '`')))
        {
            let rest = &before[at_pos + 2..];
            if !rest.contains('"') {
                return Some(make_query(CompletionTrigger::Mention, rest.to_string(), 20));
            }
        }
        if let Some(prefix) = before[token_start..].strip_prefix('@') {
            return Some(make_query(CompletionTrigger::Mention, prefix.to_string(), 20));
        }
        if let Some(prefix) = before[token_start..].strip_prefix('￥') {
            return Some(make_query(CompletionTrigger::Slash, prefix.to_string(), 200));
        }
        if line_start == 0
            && before.trim_start().starts_with('￥')
            && let Some(prefix) = before[token_start..].strip_prefix('/')
        {
            return Some(make_query(CompletionTrigger::Slash, prefix.to_string(), 200));
        }
        None
    }

    pub fn detect_tab_path_completion_query(&self, session_epoch: u64) -> Option<CompletionQueryPayload> {
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        let line = &self.buffer[line_start..line_end];
        let cursor_in_line = self.cursor.saturating_sub(line_start);
        let before = &line[..cursor_in_line];
        let utf16_cursor = utf8_byte_to_utf16_col(line, cursor_in_line);
        let token_start = before
            .rfind(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '`'))
            .map_or(0, |ws| ws + before[ws..].chars().next().map_or(1, char::len_utf8));
        let prefix = before[token_start..].to_string();
        if prefix.is_empty() && line.trim().is_empty() {
            return None;
        }
        Some(CompletionQueryPayload {
            session_epoch,
            draft_rev: self.draft_rev,
            trigger: CompletionTrigger::Path,
            cursor: utf16_cursor,
            coord_unit: CoordUnit::Utf16CodeUnit,
            prefix,
            line_text: line.to_string(),
            limit: 20,
        })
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
        let line_start = self.current_line_start();
        let before = &self.buffer[line_start..self.cursor];
        let is_slash_command = self.is_in_slash_command_name_context()
            && result
                .items
                .first()
                .is_none_or(|it| it.kind.as_deref() == Some("command") || it.kind.is_none());
        let selected = best_completion_match_index(&result.items, before, is_slash_command);
        self.autocomplete = Some(AutocompleteMenu {
            draft_rev: result.draft_rev,
            coord_unit: result.coord_unit,
            replace_start: result.replace_start,
            replace_end: result.replace_end,
            items: result.items,
            selected,
            is_slash_command,
        });
        true
    }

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
        let (lines, row, col) = self.visual_lines_and_cursor_arc(inner_width);
        (lines.to_vec(), row, col)
    }

    pub fn visual_lines_and_cursor_arc(&self, inner_width: usize) -> (Arc<[String]>, usize, usize) {
        let width = inner_width.max(1);
        if let Some(cached) = self.visual_cache.borrow().as_ref()
            && cached.draft_rev == self.draft_rev
            && cached.width == width
        {
            return (Arc::clone(&cached.lines), cached.cursor_row, cached.cursor_col);
        }

        let mut visual_lines = Vec::new();
        let mut visual_spans = Vec::new();
        let mut cursor_row = 0usize;
        let mut cursor_col = 0usize;
        let mut offset = 0usize;

        for (line_idx, logical) in self.buffer.split('\n').enumerate() {
            if line_idx > 0 {
                offset += 1;
            }
            let line_end = offset + logical.len();

            if logical.is_empty() {
                if self.cursor == offset {
                    cursor_row = visual_lines.len();
                    cursor_col = 0;
                }
                visual_lines.push(String::new());
                visual_spans.push(VisualLineSpan {
                    byte_start: offset,
                    byte_end: offset,
                });
                offset = line_end;
                continue;
            }

            if logical.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
                let base_row = visual_lines.len();
                let mut chunk_start = offset;
                for chunk in logical.as_bytes().chunks(width) {
                    let s = std::str::from_utf8(chunk).unwrap_or("");
                    let chunk_end = chunk_start + chunk.len();
                    visual_lines.push(s.to_string());
                    visual_spans.push(VisualLineSpan {
                        byte_start: chunk_start,
                        byte_end: chunk_end,
                    });
                    chunk_start = chunk_end;
                }
                if self.cursor >= offset && self.cursor <= line_end {
                    let rel = self.cursor - offset;
                    cursor_row = base_row + (rel / width);
                    cursor_col = rel % width;
                    if self.cursor == line_end && logical.len().is_multiple_of(width) {
                        visual_lines.push(String::new());
                        visual_spans.push(VisualLineSpan {
                            byte_start: line_end,
                            byte_end: line_end,
                        });
                    }
                }
                offset = line_end;
                continue;
            }

            let mut cur_line = String::new();
            let mut cur_w = 0usize;
            let mut local_off = offset;
            let mut row_start = offset;

            for g in logical.graphemes(true) {
                let gw = metis_tui_render::grapheme_width(g).max(1);
                if cur_w > 0 && cur_w + gw > width {
                    visual_lines.push(std::mem::take(&mut cur_line));
                    visual_spans.push(VisualLineSpan {
                        byte_start: row_start,
                        byte_end: local_off,
                    });
                    row_start = local_off;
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
                    visual_spans.push(VisualLineSpan {
                        byte_start: row_start,
                        byte_end: line_end,
                    });
                    row_start = line_end;
                    cursor_row = visual_lines.len();
                    cursor_col = 0;
                } else {
                    cursor_row = visual_lines.len();
                    cursor_col = cur_w;
                }
            }
            visual_lines.push(cur_line);
            visual_spans.push(VisualLineSpan {
                byte_start: row_start,
                byte_end: line_end,
            });
            offset = line_end;
        }

        if visual_lines.is_empty() {
            visual_lines.push(String::new());
            visual_spans.push(VisualLineSpan {
                byte_start: 0,
                byte_end: 0,
            });
        }
        let lines: Arc<[String]> = Arc::from(visual_lines);
        let spans: Arc<[VisualLineSpan]> = Arc::from(visual_spans);
        *self.visual_cache.borrow_mut() = Some(VisualLinesCache {
            draft_rev: self.draft_rev,
            width,
            lines: Arc::clone(&lines),
            spans,
            cursor_row,
            cursor_col,
        });
        (lines, cursor_row, cursor_col)
    }

    pub fn visual_scroll_y(&self, inner_width: usize, inner_height: usize) -> usize {
        let (_, cursor_row, _) = self.visual_lines_and_cursor_arc(inner_width);
        let visible_h = inner_height.max(1);
        if cursor_row >= visible_h {
            cursor_row + 1 - visible_h
        } else {
            0
        }
    }

    pub fn byte_offset_at_visual(&self, inner_width: usize, visual_row: usize, visual_col: usize) -> usize {
        let _ = self.visual_lines_and_cursor_arc(inner_width);
        let cache_ref = self.visual_cache.borrow();
        let Some(cached) = cache_ref.as_ref() else {
            return 0;
        };
        if cached.spans.is_empty() {
            return 0;
        }
        let clamped_row = visual_row.min(cached.spans.len() - 1);
        let span = cached.spans[clamped_row];
        let slice = &self.buffer[span.byte_start..span.byte_end];
        let mut cur_w = 0usize;
        let mut local_off = 0usize;
        for g in slice.graphemes(true) {
            let gw = metis_tui_render::grapheme_width(g).max(1);
            if visual_col < cur_w + gw {
                return span.byte_start + local_off;
            }
            cur_w += gw;
            local_off += g.len();
        }
        span.byte_end
    }

    pub fn word_range_at_byte(&self, byte_offset: usize) -> Range<usize> {
        let pos = snap_utf8_boundary(&self.buffer, byte_offset);
        for span in self.marker_spans() {
            if pos >= span.start && pos < span.end {
                return span.start..span.end;
            }
        }
        let line_start = self.buffer[..pos].rfind('\n').map_or(0, |p| p + 1);
        let line_end = self.buffer[pos..].find('\n').map_or(self.buffer.len(), |off| pos + off);
        if line_start == line_end {
            return pos..pos;
        }
        let probe = if pos >= line_end {
            self.prev_grapheme_boundary(line_end).max(line_start)
        } else {
            pos
        };
        let Some(ch) = self.buffer[probe..line_end].chars().next() else {
            return pos..pos;
        };
        let classify = |c: char| -> u8 {
            if c.is_alphanumeric() || c == '_' {
                1
            } else if c.is_whitespace() {
                2
            } else {
                3
            }
        };
        let cls = classify(ch);
        let mut start = probe;
        while start > line_start {
            let prev = self.prev_grapheme_boundary(start);
            if self.buffer[prev..start].chars().next().is_some_and(|c| classify(c) == cls) {
                start = prev;
            } else {
                break;
            }
        }
        let mut end = self.next_grapheme_boundary(probe).min(line_end);
        while end < line_end {
            let next = self.next_grapheme_boundary(end).min(line_end);
            if self.buffer[end..next].chars().next().is_some_and(|c| classify(c) == cls) {
                end = next;
            } else {
                break;
            }
        }
        start..end
    }

    pub fn line_range_at_byte(&self, byte_offset: usize) -> Range<usize> {
        let pos = snap_utf8_boundary(&self.buffer, byte_offset);
        let start = self.buffer[..pos].rfind('\n').map_or(0, |p| p + 1);
        let end = self.buffer[pos..].find('\n').map_or(self.buffer.len(), |off| pos + off);
        start..end
    }

    pub fn visual_selection_cols_for_row(&self, inner_width: usize, visual_row: usize) -> Option<(usize, usize)> {
        let (sel_start, sel_end) = self.expanded_selection_bounds()?;
        let _ = self.visual_lines_and_cursor_arc(inner_width);
        let cache_ref = self.visual_cache.borrow();
        let cached = cache_ref.as_ref()?;
        let span = *cached.spans.get(visual_row)?;
        let spans_newline = sel_start <= span.byte_end
            && sel_end > span.byte_end
            && self.buffer.as_bytes().get(span.byte_end) == Some(&b'\n');
        let ov_start = sel_start.max(span.byte_start);
        let ov_end = sel_end.min(span.byte_end);
        if ov_start >= ov_end && !spans_newline {
            return None;
        }
        let slice = &self.buffer[span.byte_start..span.byte_end];
        let col_start = display_width(&slice[..(ov_start - span.byte_start)]);
        let mut col_end = display_width(&slice[..(ov_end.max(ov_start) - span.byte_start)]);
        if spans_newline {
            col_end = (col_end + 1).min(inner_width.max(1));
        }
        (col_end > col_start).then_some((col_start, col_end))
    }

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

    fn renumber_pastes(&mut self) {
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

    fn kill_range(&mut self, mut start: usize, mut end: usize, forward: bool) {
        self.selection_anchor = None;
        self.push_undo_snapshot();
        self.coalesce_kind = EditCoalesceKind::None;
        if let Some(span) = self.marker_containing_or_ending_at(start)
            && start > span.start
            && start < span.end
        {
            start = span.start;
        }
        if let Some(span) = self.marker_starting_at_or_containing(end)
            && end > span.start
            && end < span.end
        {
            end = span.end;
        }
        let killed = self.expand_pastes_in(&self.buffer[start..end]);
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
        self.autocomplete = None;
        self.bump_rev();
    }

    fn snapshot(&self) -> UndoSnapshot {
        UndoSnapshot {
            buffer: self.buffer.clone(),
            cursor: self.cursor,
            pastes: self.pastes.clone(),
            attached_images: self.attached_images.clone(),
        }
    }

    fn restore_snapshot(&mut self, snap: UndoSnapshot) {
        self.buffer = snap.buffer;
        self.cursor = snap.cursor.min(self.buffer.len());
        self.pastes = snap.pastes;
        self.attached_images = snap.attached_images;
    }

    fn push_undo_snapshot(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_ENTRIES {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(self.snapshot());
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
        metis_tui_widgets::input::prev_grapheme_boundary(&self.buffer, pos)
    }

    fn next_grapheme_boundary(&self, pos: usize) -> usize {
        metis_tui_widgets::input::next_grapheme_boundary(&self.buffer, pos)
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

fn best_completion_match_index(items: &[CompletionItem], before: &str, is_slash_command: bool) -> usize {
    let prefix = if is_slash_command {
        before.trim_start().strip_prefix('/').unwrap_or("")
    } else if let Some(idx) = before.rfind(char::is_whitespace) {
        let ws_len = before[idx..].chars().next().map_or(1, char::len_utf8);
        &before[idx + ws_len..]
    } else {
        before
    };
    if prefix.is_empty() {
        return 0;
    }
    let mut first_prefix = None;
    for (i, item) in items.iter().enumerate() {
        let candidate = if is_slash_command {
            item.label.strip_prefix('/').unwrap_or(&item.label)
        } else {
            item.value.trim_end()
        };
        if candidate == prefix {
            return i;
        }
        if first_prefix.is_none() && candidate.starts_with(prefix) {
            first_prefix = Some(i);
        }
    }
    first_prefix.unwrap_or(0)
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

        c.move_left();
        c.move_left();
        c.backspace();
        assert_eq!(c.text(), " [paste #1 +1 lines]");
        assert_eq!(c.expand_text(), format!(" {big2}"));
    }

    #[test]
    fn fish_undo_emacs_kill_ring_yank_pop_and_backslash_enter() {
        let mut c = Composer::new();
        for ch in "hello world".chars() {
            c.insert_char(ch);
        }
        assert!(c.undo());
        assert_eq!(c.text(), "hello ");
        assert!(c.redo());
        assert_eq!(c.text(), "hello world");

        c.kill_word_backward();
        assert_eq!(c.text(), "hello ");
        c.move_line_start();
        c.kill_to_line_end();
        assert_eq!(c.text(), "");
        c.yank();
        assert_eq!(c.text(), "hello ");
        assert!(c.yank_pop());
        assert_eq!(c.text(), "world");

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
        assert_eq!(c.history().front().map(|e| e.text.as_str()), Some("prompt-16"));

        c.set_text("unsent".into());
        assert!(c.move_up());
        assert_eq!(c.text(), "unsent");
        assert_eq!(c.cursor(), 0);
        assert!(c.move_up());
        assert_eq!(c.text(), "prompt-115");
        assert!(c.move_up());
        assert_eq!(c.text(), "prompt-114");
        assert!(c.move_down());
        assert_eq!(c.text(), "prompt-115");
        assert!(c.move_down());
        assert_eq!(c.text(), "unsent");

        c.set_text("abcdef\nx\n123456".into());
        c.move_line_start();
        for _ in 0..4 {
            c.move_right();
        }
        assert!(c.move_up());
        assert!(c.move_up());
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
        assert_eq!(query.cursor, 13);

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

        c.set_text("/cmd\u{3000}arg".into());
        let slash_q = c.detect_completion_query(3).expect("detect slash argument after U+3000");
        assert_eq!(slash_q.trigger, CompletionTrigger::Argument);
        assert_eq!(slash_q.prefix, "arg");
    }

    #[test]
    fn cursor_movement_invalidates_pending_completion_and_never_replaces_wrong_line() {
        let mut c = Composer::new();
        c.set_text("first line intact\n@src/li".into());
        let query = c.detect_completion_query(1).expect("detect @mention on line 2");
        assert!(c.move_up());
        assert!(!c.apply_completion_result(CompletionResultPayload {
            draft_rev: query.draft_rev,
            coord_unit: CoordUnit::Utf16CodeUnit,
            replace_start: 0,
            replace_end: 7,
            items: vec![CompletionItem {
                value: "@src/lib.rs".into(),
                label: "src/lib.rs".into(),
                description: None,
                kind: None,
            }],
        }));
        assert!(!c.accept_completion());
        assert_eq!(c.text(), "first line intact\n@src/li");
    }

    #[test]
    fn visual_lines_cache_tracks_draft_rev_and_width() {
        let mut c = Composer::new();
        c.insert_paste("alpha beta gamma delta");
        let (lines_w10, row_w10, col_w10) = c.visual_lines_and_cursor_arc(10);
        let (lines_w10_again, row2, col2) = c.visual_lines_and_cursor_arc(10);
        assert!(Arc::ptr_eq(&lines_w10, &lines_w10_again));
        assert_eq!((row_w10, col_w10), (row2, col2));

        let (lines_w24, row_w24, _) = c.visual_lines_and_cursor(24);
        assert_eq!(lines_w24, vec!["alpha beta gamma delta".to_string()]);
        assert_eq!(row_w24, 0);

        c.insert_paste(" 中文测试");
        let (lines_after, _, _) = c.visual_lines_and_cursor_arc(10);
        assert!(!Arc::ptr_eq(&lines_w10, &lines_after));
        assert!(lines_after.iter().any(|l| l.contains("中文")));
    }
}
