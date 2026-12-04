//! Whitespace-normalized transcript search (`Ctrl+Shift+F` `SearchOverlay`).

use metis_tui_render::{CellBuffer, Rect, SearchMatch, StyledRow, Theme, ThemeToken, display_width};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{HitTarget, SelectorOutcome, hit_test, paint_clipped, wrap_step};

/// Collapse any contiguous whitespace sequence into a single ASCII space and lowercase.
pub fn normalize_search_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            in_ws = false;
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Find whitespace-normalized matches across rendered `StyledRow`s with exact column spans.
pub fn find_normalized_matches(rows: &[StyledRow], query: &str) -> Vec<SearchMatch> {
    let norm_query = normalize_search_whitespace(query);
    if norm_query.is_empty() {
        return Vec::new();
    }
    let q_chars: Vec<char> = norm_query.chars().collect();
    let mut out = Vec::new();

    for (row_idx, row) in rows.iter().enumerate() {
        let plain = row.plain_text();
        let mut norm_chars: Vec<(char, usize, usize)> = Vec::new();
        let mut col = 0usize;
        let mut prev_ws = false;
        for ch in plain.chars() {
            let mut b = [0u8; 4];
            let w = display_width(ch.encode_utf8(&mut b));
            if ch.is_whitespace() {
                if !norm_chars.is_empty() && !prev_ws {
                    norm_chars.push((' ', col, col + w.max(1)));
                    prev_ws = true;
                }
            } else {
                prev_ws = false;
                for lc in ch.to_lowercase() {
                    norm_chars.push((lc, col, col + w.max(1)));
                }
            }
            col += w;
        }
        if norm_chars.last().is_some_and(|(c, _, _)| *c == ' ') {
            norm_chars.pop();
        }
        if norm_chars.len() < q_chars.len() {
            continue;
        }
        let mut start = 0usize;
        while start + q_chars.len() <= norm_chars.len() {
            let matched = q_chars
                .iter()
                .enumerate()
                .all(|(k, &qc)| norm_chars[start + k].0 == qc);
            if matched {
                let col_start = norm_chars[start].1;
                let col_end = norm_chars[start + q_chars.len() - 1].2;
                out.push(SearchMatch {
                    row: row_idx,
                    col_start,
                    col_end,
                    is_current: false,
                });
                start += q_chars.len().max(1);
            } else {
                start += 1;
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchButton {
    Prev,
    Next,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchOverlayAction {
    JumpToRow { row: usize, match_index: usize },
}

#[derive(Debug, Clone, Default)]
pub struct SearchOverlay {
    pub query: TextField,
    pub matches: Vec<SearchMatch>,
    pub current_index: usize,
    buttons: Vec<HitTarget<SearchButton>>,
}

impl SearchOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        if area.is_empty() {
            Rect::default()
        } else {
            Rect::new(area.x, area.y, area.width, 1)
        }
    }

    /// Re-run whitespace-normalized search against `rows`.
    pub fn update_matches(&mut self, rows: &[StyledRow]) {
        self.matches = find_normalized_matches(rows, self.query.text());
        if self.matches.is_empty() || self.current_index >= self.matches.len() {
            self.current_index = 0;
        }
        self.sync_current_flag();
    }

    fn step_match(&mut self, delta: isize) -> Option<SearchOverlayAction> {
        if self.matches.is_empty() {
            return None;
        }
        self.current_index = wrap_step(self.current_index, self.matches.len(), delta);
        self.sync_current_flag();
        Some(SearchOverlayAction::JumpToRow {
            row: self.matches[self.current_index].row,
            match_index: self.current_index,
        })
    }

    pub fn next_match(&mut self) -> Option<SearchOverlayAction> {
        self.step_match(1)
    }

    pub fn prev_match(&mut self) -> Option<SearchOverlayAction> {
        self.step_match(-1)
    }

    fn sync_current_flag(&mut self) {
        for (i, m) in self.matches.iter_mut().enumerate() {
            m.is_current = i == self.current_index;
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        rows: &[StyledRow],
    ) -> SelectorOutcome<SearchOverlayAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        if (key.code == KeyCode::Enter && key.modifiers.shift)
            || (key.code == KeyCode::Up && key.modifiers.is_empty())
        {
            return self.prev_match().map_or(SelectorOutcome::Handled, SelectorOutcome::Action);
        }
        if matches!(key.code, KeyCode::Enter | KeyCode::Down) && key.modifiers.is_empty() {
            return self.next_match().map_or(SelectorOutcome::Handled, SelectorOutcome::Action);
        }
        if self.query.handle_key(key) {
            self.update_matches(rows);
            if let Some(m) = self.matches.get(self.current_index) {
                return SelectorOutcome::Action(SearchOverlayAction::JumpToRow {
                    row: m.row,
                    match_index: self.current_index,
                });
            }
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<SearchOverlayAction> {
        if event.kind != MouseKind::Click || !event.is_plain_left() {
            return SelectorOutcome::Ignored;
        }
        match hit_test(&self.buttons, event.x, event.y).copied() {
            Some(SearchButton::Prev) => self
                .prev_match()
                .map_or(SelectorOutcome::Handled, SelectorOutcome::Action),
            Some(SearchButton::Next) => self
                .next_match()
                .map_or(SelectorOutcome::Handled, SelectorOutcome::Action),
            Some(SearchButton::Close) => SelectorOutcome::Closed,
            None => SelectorOutcome::Ignored,
        }
    }

    pub fn button_targets(&self) -> &[HitTarget<SearchButton>] {
        &self.buttons
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.buttons.clear();
        let bar = self.modal_rect(area);
        if bar.is_empty() {
            return;
        }
        let bg = theme.color(ThemeToken::CustomMessageBg);
        let bar_s = theme.fg(ThemeToken::Text).bg(bg);
        let btn_s = theme.fg(ThemeToken::Accent).bg(bg).bold();
        let dim = theme.fg(ThemeToken::Dim).bg(bg);
        buf.fill_rect(bar, ' ', bar_s);

        let count_str = if self.matches.is_empty() {
            "0/0".to_string()
        } else {
            format!("{}/{}", self.current_index + 1, self.matches.len())
        };
        let controls = format!(" {count_str} [↑] [↓] [×]");
        let ctrl_w = display_width(&controls) as u16;
        let query_budget = bar.width.saturating_sub(ctrl_w + 1);
        let q_label = format!("Find: {}", self.query.display_text());
        paint_clipped(buf, bar.x, bar.y, query_budget, &q_label, bar_s);

        let mut cx = bar.right().saturating_sub(ctrl_w);
        cx = buf.write_str(cx, bar.y, bar.right(), &format!(" {count_str} "), dim, None);
        for (idx, (lbl, target)) in [
            ("[↑]", SearchButton::Prev),
            ("[↓]", SearchButton::Next),
            ("[×]", SearchButton::Close),
        ]
        .into_iter()
        .enumerate()
        {
            if idx > 0 {
                cx = buf.write_str(cx, bar.y, bar.right(), " ", dim, None);
            }
            if cx + 3 <= bar.right() {
                self.buttons.push(HitTarget::new(Rect::new(cx, bar.y, 3, 1), target));
                cx = buf.write_str(cx, bar.y, bar.right(), lbl, btn_s, None);
            }
        }
    }
}
