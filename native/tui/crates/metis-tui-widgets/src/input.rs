use std::fmt;

use metis_tui_render::display_width;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl KeyModifiers {
    pub const NONE: Self = Self { ctrl: false, alt: false, shift: false };
    pub const CTRL: Self = Self { ctrl: true, alt: false, shift: false };
    pub const ALT: Self = Self { ctrl: false, alt: true, shift: false };
    pub const SHIFT: Self = Self { ctrl: false, alt: false, shift: true };
    pub const CTRL_SHIFT: Self = Self { ctrl: true, alt: false, shift: true };

    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    Char(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

impl KeyEvent {
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    pub const fn named(code: KeyCode) -> Self {
        Self { code, modifiers: KeyModifiers::NONE }
    }

    pub const fn char(ch: char) -> Self {
        Self { code: KeyCode::Char(ch), modifiers: KeyModifiers::NONE }
    }

    pub const fn ctrl(ch: char) -> Self {
        Self { code: KeyCode::Char(ch), modifiers: KeyModifiers::CTRL }
    }

    pub const fn alt(ch: char) -> Self {
        Self { code: KeyCode::Char(ch), modifiers: KeyModifiers::ALT }
    }

    pub const fn shift(ch: char) -> Self {
        Self { code: KeyCode::Char(ch), modifiers: KeyModifiers::SHIFT }
    }

    pub const fn ctrl_shift(ch: char) -> Self {
        Self { code: KeyCode::Char(ch), modifiers: KeyModifiers::CTRL_SHIFT }
    }

    /// True if `Ctrl+<ch>` (without Alt/Shift), case-insensitive for ASCII letters.
    pub fn is_ctrl(&self, ch: char) -> bool {
        self.modifiers.ctrl
            && !self.modifiers.alt
            && !self.modifiers.shift
            && matches!(self.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&ch))
    }

    /// True if `Ctrl+Shift+<ch>` (without Alt), case-insensitive for ASCII letters.
    pub fn is_ctrl_shift(&self, ch: char) -> bool {
        self.modifiers.ctrl
            && self.modifiers.shift
            && !self.modifiers.alt
            && matches!(self.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&ch))
    }

    /// True if `Alt+<ch>` (without Ctrl/Shift), case-insensitive for ASCII letters.
    pub fn is_alt(&self, ch: char) -> bool {
        self.modifiers.alt
            && !self.modifiers.ctrl
            && !self.modifiers.shift
            && matches!(self.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&ch))
    }

    /// True if shifted letter `Shift+<ch>` or uppercase `Char(<CH>)` without Ctrl/Alt.
    pub fn is_shift_char(&self, ch: char) -> bool {
        if self.modifiers.ctrl || self.modifiers.alt {
            return false;
        }
        match self.code {
            KeyCode::Char(c) if self.modifiers.shift => c.eq_ignore_ascii_case(&ch),
            KeyCode::Char(c) => ch.is_ascii_alphabetic() && c == ch.to_ascii_uppercase(),
            _ => false,
        }
    }

    pub fn is_plain_char(&self, ch: char) -> bool {
        !self.modifiers.ctrl
            && !self.modifiers.alt
            && !self.modifiers.shift
            && self.code == KeyCode::Char(ch)
    }

    /// Extract a printable character suitable for text entry (no Ctrl/Alt modifiers).
    pub fn printable_char(&self) -> Option<char> {
        if self.modifiers.ctrl || self.modifiers.alt {
            return None;
        }
        match self.code {
            KeyCode::Char(c) if !c.is_control() => Some(c),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseKind {
    Press,
    Release,
    Click,
    Drag,
    Move,
    WheelUp,
    WheelDown,
}

/// 0-based terminal cell mouse event routed to widgets and panels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub button: MouseButton,
    pub x: u16,
    pub y: u16,
    pub modifiers: KeyModifiers,
}

impl MouseEvent {
    pub const fn new(kind: MouseKind, button: MouseButton, x: u16, y: u16) -> Self {
        Self { kind, button, x, y, modifiers: KeyModifiers::NONE }
    }

    pub const fn left_click(x: u16, y: u16) -> Self {
        Self::new(MouseKind::Click, MouseButton::Left, x, y)
    }

    pub const fn left_press(x: u16, y: u16) -> Self {
        Self::new(MouseKind::Press, MouseButton::Left, x, y)
    }

    pub const fn left_release(x: u16, y: u16) -> Self {
        Self::new(MouseKind::Release, MouseButton::Left, x, y)
    }

    pub const fn wheel_up(x: u16, y: u16) -> Self {
        Self::new(MouseKind::WheelUp, MouseButton::None, x, y)
    }

    pub const fn wheel_down(x: u16, y: u16) -> Self {
        Self::new(MouseKind::WheelDown, MouseButton::None, x, y)
    }

    pub const fn is_plain_left(&self) -> bool {
        matches!(self.button, MouseButton::Left) && self.modifiers.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineEditEvent {
    Continue,
    Cancelled,
    Submitted(String),
}

/// Reusable grapheme-safe single-line or multi-line input field.
///
/// When `secret` is true, `Debug` output redacts contents, `display_text()` masks
/// characters as `•`, and `Drop` zeroes the heap buffer before freeing.
#[derive(Clone, Default)]
pub struct TextField {
    value: String,
    cursor: usize,
    secret: bool,
    multiline: bool,
}

impl fmt::Debug for TextField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.secret {
            f.debug_struct("TextField")
                .field("value", &"[REDACTED]")
                .field("len", &self.value.len())
                .field("cursor", &self.cursor)
                .field("secret", &true)
                .finish()
        } else {
            f.debug_struct("TextField")
                .field("value", &self.value)
                .field("cursor", &self.cursor)
                .field("multiline", &self.multiline)
                .finish()
        }
    }
}

pub fn prev_grapheme_boundary(text: &str, pos: usize) -> usize {
    text[..pos]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

pub fn next_grapheme_boundary(text: &str, pos: usize) -> usize {
    if pos >= text.len() {
        return text.len();
    }
    match text[pos..].graphemes(true).next() {
        Some(g) => pos + g.len(),
        None => text.len(),
    }
}

impl Drop for TextField {
    fn drop(&mut self) {
        if self.secret {
            self.wipe();
        }
    }
}

impl TextField {
    pub fn single_line() -> Self {
        Self::default()
    }

    pub fn multiline() -> Self {
        Self { value: String::new(), cursor: 0, secret: false, multiline: true }
    }

    pub fn secret() -> Self {
        Self { value: String::new(), cursor: 0, secret: true, multiline: false }
    }

    pub fn text(&self) -> &str {
        &self.value
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    pub fn cursor_byte(&self) -> usize {
        self.cursor
    }

    /// Display text safe for rendering (masks secrets as `•`).
    pub fn display_text(&self) -> String {
        if self.secret {
            "•".repeat(self.value.graphemes(true).count())
        } else {
            self.value.clone()
        }
    }

    pub fn cursor_display_col(&self) -> usize {
        let prefix = &self.value[..self.cursor.min(self.value.len())];
        if self.secret {
            prefix.graphemes(true).count()
        } else {
            display_width(prefix)
        }
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        if self.secret {
            self.wipe();
        }
        self.value = text.into();
        self.cursor = self.value.len();
    }

    pub fn clear(&mut self) {
        if self.secret {
            self.wipe();
        } else {
            self.value.clear();
        }
        self.cursor = 0;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.value)
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch.is_control() && !(self.multiline && ch == '\n') {
            return;
        }
        self.snap_cursor();
        self.value.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str) {
        let _ = self.insert_str_nonempty(s);
    }

    pub fn insert_str_nonempty(&mut self, s: &str) -> bool {
        if s.is_empty() {
            return false;
        }
        self.snap_cursor();
        let all_allowed = if self.multiline {
            s.bytes().all(|b| (0x20..=0x7E).contains(&b) || b == b'\n')
                || (!s.is_ascii() && s.chars().all(|c| !c.is_control() || c == '\n'))
        } else {
            s.bytes().all(|b| (0x20..=0x7E).contains(&b))
                || (!s.is_ascii() && s.chars().all(|c| !c.is_control()))
        };
        if all_allowed {
            self.value.insert_str(self.cursor, s);
            self.cursor += s.len();
            return true;
        }
        let mut cleaned = String::with_capacity(s.len());
        for c in s.chars() {
            if !c.is_control() || (self.multiline && c == '\n') {
                cleaned.push(c);
            }
        }
        if cleaned.is_empty() {
            return false;
        }
        self.value.insert_str(self.cursor, &cleaned);
        self.cursor += cleaned.len();
        true
    }

    pub fn backspace(&mut self) -> bool {
        self.snap_cursor();
        if self.cursor == 0 {
            return false;
        }
        let prev = self.prev_grapheme_boundary(self.cursor);
        self.value.drain(prev..self.cursor);
        self.cursor = prev;
        true
    }

    pub fn delete(&mut self) -> bool {
        self.snap_cursor();
        if self.cursor >= self.value.len() {
            return false;
        }
        let next = self.next_grapheme_boundary(self.cursor);
        self.value.drain(self.cursor..next);
        true
    }

    pub fn delete_word_backward(&mut self) -> bool {
        self.snap_cursor();
        if self.cursor == 0 {
            return false;
        }
        let before = &self.value[..self.cursor];
        let mut idx = before.trim_end_matches(|c: char| c.is_whitespace()).len();
        while idx > 0 {
            let prev = self.prev_grapheme_boundary(idx);
            let seg = &self.value[prev..idx];
            if seg.chars().all(char::is_whitespace) {
                break;
            }
            idx = prev;
        }
        self.value.drain(idx..self.cursor);
        self.cursor = idx;
        true
    }

    pub fn move_left(&mut self) {
        self.snap_cursor();
        self.cursor = self.prev_grapheme_boundary(self.cursor);
    }

    pub fn move_right(&mut self) {
        self.snap_cursor();
        self.cursor = self.next_grapheme_boundary(self.cursor);
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.value.len();
    }

    pub fn move_word_left(&mut self) {
        self.snap_cursor();
        let bytes = self.value.as_bytes();
        let mut p = self.cursor;
        while p > 0 && bytes[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        while p > 0 && !bytes[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        while p > 0 && !self.value.is_char_boundary(p) {
            p -= 1;
        }
        self.cursor = p;
    }

    pub fn move_word_right(&mut self) {
        self.snap_cursor();
        let bytes = self.value.as_bytes();
        let len = bytes.len();
        let mut p = self.cursor;
        while p < len && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        while p < len && !bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        while p < len && !self.value.is_char_boundary(p) {
            p += 1;
        }
        self.cursor = p;
    }

    pub fn delete_word_forward(&mut self) {
        self.snap_cursor();
        let start = self.cursor;
        self.move_word_right();
        let end = self.cursor;
        if end > start {
            self.value.drain(start..end);
            self.cursor = start;
        }
    }

    /// Handle standard text editing keys. Returns `true` if the event was consumed.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.is_ctrl('a') || (key.code == KeyCode::Home && key.modifiers.is_empty()) {
            self.move_home();
            return true;
        }
        if key.is_ctrl('e') || (key.code == KeyCode::End && key.modifiers.is_empty()) {
            self.move_end();
            return true;
        }
        if key.is_ctrl('b') {
            self.move_left();
            return true;
        }
        if key.is_ctrl('f') {
            self.move_right();
            return true;
        }
        if key.is_ctrl('d') {
            self.delete();
            return true;
        }
        if key.is_alt('b') || ((key.modifiers.ctrl || key.modifiers.alt) && key.code == KeyCode::Left) {
            self.move_word_left();
            return true;
        }
        if key.is_alt('f') || ((key.modifiers.ctrl || key.modifiers.alt) && key.code == KeyCode::Right) {
            self.move_word_right();
            return true;
        }
        if key.is_ctrl('u') {
            self.snap_cursor();
            self.value.drain(..self.cursor);
            self.cursor = 0;
            return true;
        }
        if key.is_ctrl('k') {
            self.snap_cursor();
            self.value.truncate(self.cursor);
            return true;
        }
        if key.is_ctrl('w') || (key.modifiers.alt && key.code == KeyCode::Backspace) {
            self.delete_word_backward();
            return true;
        }
        if key.is_alt('d') || (key.modifiers.alt && key.code == KeyCode::Delete) {
            self.delete_word_forward();
            return true;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Left => {
                    self.move_left();
                    return true;
                }
                KeyCode::Right => {
                    self.move_right();
                    return true;
                }
                KeyCode::Backspace => {
                    self.backspace();
                    return true;
                }
                KeyCode::Delete => {
                    self.delete();
                    return true;
                }
                KeyCode::Enter if self.multiline => {
                    self.insert_char('\n');
                    return true;
                }
                _ => {}
            }
        }
        if self.multiline && key.code == KeyCode::Enter && (key.modifiers.shift || key.modifiers.alt) {
            self.insert_char('\n');
            return true;
        }
        if let Some(ch) = key.printable_char() {
            self.insert_char(ch);
            return true;
        }
        false
    }

    /// Handle standard single-line inline-edit flow: unmodified `Esc` or `Ctrl+C` clears & cancels,
    /// unmodified `Enter` takes & trims the value, other keys forward to `handle_key`.
    pub fn handle_inline_edit_key(&mut self, key: KeyEvent) -> InlineEditEvent {
        if key.is_ctrl('c') {
            self.clear();
            return InlineEditEvent::Cancelled;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Esc => {
                    self.clear();
                    return InlineEditEvent::Cancelled;
                }
                KeyCode::Enter => {
                    let text = self.take().trim().to_string();
                    return InlineEditEvent::Submitted(text);
                }
                _ => {}
            }
        }
        let _ = self.handle_key(key);
        InlineEditEvent::Continue
    }

    fn snap_cursor(&mut self) {
        let mut c = self.cursor.min(self.value.len());
        while c > 0 && !self.value.is_char_boundary(c) {
            c -= 1;
        }
        self.cursor = c;
    }

    fn prev_grapheme_boundary(&self, pos: usize) -> usize {
        prev_grapheme_boundary(&self.value, pos)
    }

    fn next_grapheme_boundary(&self, pos: usize) -> usize {
        next_grapheme_boundary(&self.value, pos)
    }

    fn wipe(&mut self) {
        // SAFETY: ASCII NUL bytes (0x00) form valid UTF-8 before clearing the backing buffer.
        unsafe {
            for b in self.value.as_bytes_mut() {
                *b = 0;
            }
        }
        self.value.clear();
    }
}
