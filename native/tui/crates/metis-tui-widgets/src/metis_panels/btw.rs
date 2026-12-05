use metis_tui_render::{
    CellBuffer, Rect, RowBreakKind, SanitizeMode, StyledRow, Theme, ThemeToken, WrapInputSpan,
    WrapOptions, sanitize_untrusted, wrap_spans,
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
}

#[derive(Debug, Clone)]
pub struct BtwPanel {
    pub access: BtwAccess,
    pub status: String,
    pub rows: Vec<StyledRow>,
    pub scroll: usize,
    pub draft: TextField,
    pub tools_expanded: bool,
    pub thinking_visible: bool,
    last_wrapped_len: usize,
    hits: Vec<HitTarget<BtwHit>>,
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
            rows: Vec::new(),
            scroll: 0,
            draft: TextField::single_line(),
            tools_expanded: false,
            thinking_visible: false,
            last_wrapped_len: 0,
            hits: Vec::new(),
        }
    }

    /// Compute the canonical 90%x70% centered modal rectangle inside `viewport`.
    pub fn modal_rect(viewport: Rect) -> Rect {
        centered_percent_rect(viewport, 90, 70)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<BtwAction> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('d') {
            return SelectorOutcome::Action(BtwAction::Close);
        }
        if key.is_alt('p') {
            self.access = self.access.toggle();
            return SelectorOutcome::Action(BtwAction::ToggleAccess(self.access));
        }
        if key.is_ctrl('r') {
            return SelectorOutcome::Action(BtwAction::Reset);
        }
        if key.is_ctrl('h') {
            return SelectorOutcome::Action(BtwAction::Handoff);
        }
        if key.is_ctrl('o') {
            self.tools_expanded = !self.tools_expanded;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('t') {
            self.thinking_visible = !self.thinking_visible;
            return SelectorOutcome::Handled;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(6);
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageDown => {
                    let max_rows = self.last_wrapped_len.max(self.rows.len());
                    self.scroll = self.scroll.saturating_add(6).min(max_rows);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter => {
                    let prompt = self.draft.text().trim().to_string();
                    if prompt.is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    self.draft.clear();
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
                None => SelectorOutcome::Ignored,
            };
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> Rect {
        self.hits.clear();
        let modal = Self::modal_rect(area);
        let inner = draw_panel_box(buf, modal, "BTW side chat", None, theme);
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
        let wrapped = wrap_btw_rows(&self.rows, usize::from(transcript_rect.width));
        self.last_wrapped_len = wrapped.len();
        let max_scroll = wrapped.len().saturating_sub(usize::from(transcript_h));
        self.scroll = self.scroll.min(max_scroll);
        let scroll = self.scroll;
        if wrapped.is_empty() {
            paint_clipped(buf, transcript_rect.x, transcript_rect.y, transcript_rect.width, "Ask a side question…", dim);
        } else {
            buf.paint_rows(&wrapped, transcript_rect, scroll);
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
            "{} · Alt+P access · Ctrl+R reset · Ctrl+H handoff · Esc close",
            sanitize_untrusted(&self.status, SanitizeMode::SingleLine)
        );
        paint_clipped(buf, inner.x, footer_y, inner.width, &hint, dim);
        modal
    }
}

fn wrap_btw_rows(rows: &[StyledRow], width: usize) -> Vec<StyledRow> {
    let wrap_w = width.max(1);
    let opts = WrapOptions {
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: true,
        ..WrapOptions::default()
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if row.cells.is_empty() {
            out.push(row.clone());
            continue;
        }
        let inputs: Vec<WrapInputSpan> = row
            .cells
            .iter()
            .map(|s| WrapInputSpan::content(s.text.clone(), s.style))
            .collect();
        out.extend(wrap_spans(&inputs, wrap_w, &opts));
    }
    out
}
