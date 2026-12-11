use std::collections::HashMap;

use metis_tui_render::{
    CellBuffer, Rect, SanitizeMode, StyledRow, Theme, ThemeToken, sanitize_untrusted,
};

use super::{
    PanelRowToggle, overrides_fingerprint, project_tagged_panel_rows, push_panel_toggle_hits,
    rows_fingerprint, toggle_bool_override,
};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    HitTarget, SelectorOutcome, centered_percent_rect, draw_panel_box, handle_wheel_scroll,
    hit_test, paint_clipped, paint_hit_bar, paint_scrollbar,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BtwAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

impl BtwAccess {
    pub const fn toggle(self) -> Self {
        match self {
            Self::ReadOnly => Self::ReadWrite,
            Self::ReadWrite => Self::ReadOnly,
        }
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Self::ReadOnly => "[read-only]",
            Self::ReadWrite => "[read-write]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtwAction {
    Submit(String),
    Abort,
    ToggleAccess(BtwAccess),
    Reset,
    Handoff,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtwHit {
    ToggleAccess,
    Reset,
    Handoff,
    Close,
    ToggleThinking(usize),
    ToggleTool(usize),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BtwRowKind {
    #[default]
    Normal,
    Thinking,
    ToolSummary,
    ToolDetail,
}

#[derive(Debug, Clone)]
struct BtwWrappedCache {
    width: usize,
    rows_len: usize,
    hash_a: u64,
    hash_b: u64,
    thinking_visible: bool,
    tools_expanded: bool,
    overrides_hash: u64,
    wrapped: Vec<StyledRow>,
    toggles: Vec<Option<PanelRowToggle>>,
}

#[derive(Debug, Clone)]
pub struct BtwPanel {
    pub access: BtwAccess,
    pub status: String,
    pub model: Option<String>,
    pub busy: bool,
    pub rows: Vec<StyledRow>,
    pub row_kinds: Vec<BtwRowKind>,
    pub scroll: usize,
    pub auto_scroll: bool,
    pub draft: TextField,
    pub tools_expanded: bool,
    pub thinking_visible: bool,
    thinking_overrides: HashMap<usize, bool>,
    tool_overrides: HashMap<usize, bool>,
    last_wrapped_len: usize,
    hits: Vec<HitTarget<BtwHit>>,
    wrapped_cache: Option<BtwWrappedCache>,
}

impl Default for BtwPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl BtwPanel {
    pub fn new() -> Self {
        Self {
            access: BtwAccess::ReadOnly,
            status: "idle".to_string(),
            model: None,
            busy: false,
            rows: Vec::new(),
            row_kinds: Vec::new(),
            scroll: 0,
            auto_scroll: true,
            draft: TextField::single_line(),
            tools_expanded: false,
            thinking_visible: false,
            thinking_overrides: HashMap::new(),
            tool_overrides: HashMap::new(),
            last_wrapped_len: 0,
            hits: Vec::new(),
            wrapped_cache: None,
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        self.draft.insert_str_nonempty(text)
    }

    pub fn push_tagged_row(&mut self, row: StyledRow, kind: BtwRowKind) {
        self.rows.push(row);
        self.row_kinds.push(kind);
    }

    pub fn set_tagged_rows(&mut self, tagged: Vec<(StyledRow, BtwRowKind)>) {
        (self.rows, self.row_kinds) = tagged.into_iter().unzip();
        self.wrapped_cache = None;
    }

    pub fn pop_row(&mut self) -> Option<StyledRow> {
        if self.row_kinds.len() == self.rows.len() {
            self.row_kinds.pop();
        }
        self.rows.pop()
    }

    pub fn truncate_rows(&mut self, len: usize) {
        self.rows.truncate(len);
        self.row_kinds.truncate(len);
    }

    /// Compute the canonical 90%x70% centered modal rectangle inside `viewport`.
    pub fn modal_rect(viewport: Rect) -> Rect {
        centered_percent_rect(viewport, 90, 70)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<BtwAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if self.busy {
                return SelectorOutcome::Action(BtwAction::Abort);
            }
            return SelectorOutcome::Action(BtwAction::Close);
        }
        if key.is_ctrl('d') {
            return SelectorOutcome::Action(BtwAction::Close);
        }
        if key.is_alt('p') {
            self.access = self.access.toggle();
            return SelectorOutcome::Action(BtwAction::ToggleAccess(self.access));
        }
        if key.is_ctrl('r') {
            self.auto_scroll = true;
            return SelectorOutcome::Action(BtwAction::Reset);
        }
        if key.is_ctrl('h') || key.is_alt('h') {
            return SelectorOutcome::Action(BtwAction::Handoff);
        }
        if key.is_ctrl('o') {
            self.tools_expanded = !self.tools_expanded;
            self.tool_overrides.clear();
            self.wrapped_cache = None;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('t') {
            self.thinking_visible = !self.thinking_visible;
            self.thinking_overrides.clear();
            self.wrapped_cache = None;
            return SelectorOutcome::Handled;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.scroll = self.scroll.saturating_sub(1);
                    self.auto_scroll = false;
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down => {
                    let max_rows = self.last_wrapped_len.max(self.rows.len());
                    self.scroll = self.scroll.saturating_add(1).min(max_rows);
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(6);
                    self.auto_scroll = false;
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageDown => {
                    let max_rows = self.last_wrapped_len.max(self.rows.len());
                    self.scroll = self.scroll.saturating_add(6).min(max_rows);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter => {
                    if self.busy {
                        return SelectorOutcome::Handled;
                    }
                    let prompt = self.draft.text().trim().to_string();
                    if prompt.is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    self.draft.clear();
                    self.auto_scroll = true;
                    return SelectorOutcome::Action(BtwAction::Submit(prompt));
                }
                _ => {}
            }
        }
        if self.draft.handle_key(key) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<BtwAction> {
        let max_rows = self.last_wrapped_len.max(self.rows.len());
        if handle_wheel_scroll(event, &mut self.scroll, max_rows, 3) {
            if event.kind == MouseKind::WheelUp {
                self.auto_scroll = false;
            }
            return SelectorOutcome::Handled;
        }
        if event.kind == MouseKind::Click && event.is_plain_left() {
            return match hit_test(&self.hits, event.x, event.y).copied() {
                Some(BtwHit::ToggleAccess) => {
                    self.access = self.access.toggle();
                    SelectorOutcome::Action(BtwAction::ToggleAccess(self.access))
                }
                Some(BtwHit::Reset) => SelectorOutcome::Action(BtwAction::Reset),
                Some(BtwHit::Handoff) => SelectorOutcome::Action(BtwAction::Handoff),
                Some(BtwHit::Close) => SelectorOutcome::Action(BtwAction::Close),
                Some(BtwHit::ToggleThinking(idx)) => {
                    toggle_bool_override(&mut self.thinking_overrides, idx, self.thinking_visible);
                    self.wrapped_cache = None;
                    SelectorOutcome::Handled
                }
                Some(BtwHit::ToggleTool(idx)) => {
                    toggle_bool_override(&mut self.tool_overrides, idx, self.tools_expanded);
                    self.wrapped_cache = None;
                    SelectorOutcome::Handled
                }
                None => SelectorOutcome::Ignored,
            };
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> Rect {
        self.hits.clear();
        let modal = Self::modal_rect(area);
        let badge = self.model.as_deref().filter(|m| !m.is_empty());
        let inner = draw_panel_box(buf, modal, "BTW side chat", badge, theme);
        if inner.is_empty() {
            return modal;
        }

        let dim = theme.fg(ThemeToken::Dim);
        let text_s = theme.fg(ThemeToken::Text);
        let accent = theme.fg(ThemeToken::Accent).bold();
        let access_s = match self.access {
            BtwAccess::ReadOnly => theme.fg(ThemeToken::Success).bold(),
            BtwAccess::ReadWrite => theme.fg(ThemeToken::Warning).bold(),
        };

        paint_hit_bar(
            buf,
            inner.x,
            inner.y,
            inner.right(),
            &[
                (self.access.badge(), access_s, BtwHit::ToggleAccess),
                ("[Reset]", accent, BtwHit::Reset),
                ("[Handoff]", accent, BtwHit::Handoff),
                ("[X]", accent, BtwHit::Close),
            ],
            &mut self.hits,
        );

        if inner.height < 3 {
            return modal;
        }

        let transcript_h = inner.height.saturating_sub(3).max(1);
        let transcript_rect = Rect::new(inner.x, inner.y + 1, inner.width.saturating_sub(1).max(1), transcript_h);
        let wrap_w = usize::from(transcript_rect.width);
        let (rows_len, hash_a, hash_b) = rows_fingerprint(&self.rows);
        let overrides_hash = overrides_fingerprint(&self.thinking_overrides, &self.tool_overrides);
        let cache_hit = self.wrapped_cache.as_ref().is_some_and(|c| {
            c.width == wrap_w
                && c.rows_len == rows_len
                && c.hash_a == hash_a
                && c.hash_b == hash_b
                && c.thinking_visible == self.thinking_visible
                && c.tools_expanded == self.tools_expanded
                && c.overrides_hash == overrides_hash
        });
        if !cache_hit {
            let (wrapped, toggles) = project_tagged_panel_rows(
                &self.rows,
                &self.row_kinds,
                wrap_w,
                theme,
                self.thinking_visible,
                self.tools_expanded,
                &self.thinking_overrides,
                &self.tool_overrides,
            );
            self.wrapped_cache = Some(BtwWrappedCache {
                width: wrap_w,
                rows_len,
                hash_a,
                hash_b,
                thinking_visible: self.thinking_visible,
                tools_expanded: self.tools_expanded,
                overrides_hash,
                wrapped,
                toggles,
            });
        }
        let wrapped = self.wrapped_cache.as_ref().map_or(&[][..], |c| c.wrapped.as_slice());
        let toggles = self.wrapped_cache.as_ref().map_or(&[][..], |c| c.toggles.as_slice());
        self.last_wrapped_len = wrapped.len();
        let max_scroll = wrapped.len().saturating_sub(usize::from(transcript_h));
        if self.auto_scroll {
            self.scroll = max_scroll;
        } else if self.scroll >= max_scroll {
            self.scroll = max_scroll;
            self.auto_scroll = true;
        }
        let scroll = self.scroll;
        if wrapped.is_empty() {
            paint_clipped(buf, transcript_rect.x, transcript_rect.y, transcript_rect.width, "Ask a side question…", dim);
        } else {
            buf.paint_rows(wrapped, transcript_rect, scroll);
            push_panel_toggle_hits(transcript_rect, scroll, toggles, &mut self.hits, |t| match t {
                PanelRowToggle::Thinking(id) => BtwHit::ToggleThinking(id),
                PanelRowToggle::Tool(id) => BtwHit::ToggleTool(id),
            });
            paint_scrollbar(
                buf,
                Rect::new(inner.x, inner.y + 1, inner.width, transcript_h),
                wrapped.len(),
                usize::from(transcript_h),
                scroll,
                theme,
            );
        }

        let prompt_y = inner.bottom().saturating_sub(2);
        let prompt_line = format!("› {}", self.draft.display_text());
        paint_clipped(buf, inner.x, prompt_y, inner.width, &prompt_line, text_s);

        let footer_y = inner.bottom().saturating_sub(1);
        let hint = format!(
            "{} · Alt+P access · Ctrl+O tools · Ctrl+T thinking · Ctrl+R reset · Ctrl+H handoff · Esc close",
            sanitize_untrusted(&self.status, SanitizeMode::SingleLine)
        );
        paint_clipped(buf, inner.x, footer_y, inner.width, &hint, dim);
        modal
    }
}
