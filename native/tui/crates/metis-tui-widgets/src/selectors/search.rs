use metis_tui_render::{
    CellBuffer, Rect, SearchMatch, StyledRow, Theme, ThemeToken, display_width, grapheme_width,
};
use unicode_segmentation::UnicodeSegmentation;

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

#[derive(Debug, Clone, Default)]
pub struct NormalizedSearchQuery {
    norm: String,
    chars: Vec<char>,
    is_ascii: bool,
    has_space: bool,
}

impl NormalizedSearchQuery {
    pub fn new(query: &str) -> Self {
        let norm = normalize_search_whitespace(query);
        let is_ascii = norm.is_ascii();
        let has_space = norm.contains(' ');
        let chars: Vec<char> = norm.chars().collect();
        Self {
            norm,
            chars,
            is_ascii,
            has_space,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn as_str(&self) -> &str {
        &self.norm
    }

    fn first_ascii_word(&self) -> &[u8] {
        let bytes = self.norm.as_bytes();
        match bytes.iter().position(|&b| b == b' ') {
            Some(pos) => &bytes[..pos],
            None => bytes,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchScratch {
    plain_buf: String,
    norm_chars: Vec<(char, usize, usize)>,
}

fn ascii_find_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() {
        return Some(0);
    }
    let nlen = needle_lower.len();
    if nlen > haystack.len() {
        return None;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let limit = haystack.len() - nlen;
    let mut i = 0usize;
    while i <= limit {
        let b = haystack[i];
        if (b == first || b == first_upper)
            && haystack[i + 1..i + nlen]
                .iter()
                .zip(&needle_lower[1..])
                .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn find_normalized_matches_with<'a, I>(
    rows: I,
    query: &NormalizedSearchQuery,
    scratch: &mut SearchScratch,
    out: &mut Vec<SearchMatch>,
) where
    I: IntoIterator<Item = &'a StyledRow>,
{
    out.clear();
    if query.is_empty() {
        return;
    }
    let q_chars = &query.chars;
    let first_word = if query.is_ascii { query.first_ascii_word() } else { b"" };

    for (row_idx, row) in rows.into_iter().enumerate() {
        if row.cells.is_empty() {
            continue;
        }
        let plain: &str = if row.cells.len() == 1 {
            row.cells[0].text.as_str()
        } else {
            scratch.plain_buf.clear();
            for span in &row.cells {
                scratch.plain_buf.push_str(&span.text);
            }
            scratch.plain_buf.as_str()
        };
        if plain.is_empty() {
            continue;
        }

        let plain_is_ascii = plain.is_ascii();
        if plain_is_ascii && !query.is_ascii {
            continue;
        }
        if plain_is_ascii && query.is_ascii && ascii_find_ci(plain.as_bytes(), first_word).is_none() {
            continue;
        }

        let printable_ascii = plain.bytes().all(|b| (0x20..=0x7E).contains(&b));
        if printable_ascii && query.is_ascii && !query.has_space {
            let h = plain.as_bytes();
            let q = query.norm.as_bytes();
            let mut pos = 0usize;
            while pos + q.len() <= h.len() {
                if let Some(rel) = ascii_find_ci(&h[pos..], q) {
                    let start_col = pos + rel;
                    let end_col = start_col + q.len();
                    out.push(SearchMatch {
                        row: row_idx,
                        col_start: start_col,
                        col_end: end_col,
                        is_current: false,
                    });
                    pos = end_col;
                } else {
                    break;
                }
            }
            continue;
        }

        scratch.norm_chars.clear();
        let mut prev_ws = false;
        if printable_ascii {
            for (col, &b) in plain.as_bytes().iter().enumerate() {
                if b == b' ' {
                    if !scratch.norm_chars.is_empty() && !prev_ws {
                        scratch.norm_chars.push((' ', col, col + 1));
                        prev_ws = true;
                    }
                } else {
                    prev_ws = false;
                    scratch.norm_chars.push((b.to_ascii_lowercase() as char, col, col + 1));
                }
            }
        } else {
            let mut col = 0usize;
            for g in plain.graphemes(true) {
                let w = grapheme_width(g);
                if g.chars().all(char::is_whitespace) {
                    if !scratch.norm_chars.is_empty() && !prev_ws {
                        scratch.norm_chars.push((' ', col, col + w.max(1)));
                        prev_ws = true;
                    }
                } else {
                    prev_ws = false;
                    for ch in g.chars() {
                        for lc in ch.to_lowercase() {
                            scratch.norm_chars.push((lc, col, col + w.max(1)));
                        }
                    }
                }
                col += w;
            }
        }
        if scratch.norm_chars.last().is_some_and(|(c, _, _)| *c == ' ') {
            scratch.norm_chars.pop();
        }
        if scratch.norm_chars.len() < q_chars.len() {
            continue;
        }
        let mut start = 0usize;
        while start + q_chars.len() <= scratch.norm_chars.len() {
            let matched = q_chars
                .iter()
                .enumerate()
                .all(|(k, &qc)| scratch.norm_chars[start + k].0 == qc);
            if matched {
                let col_start = scratch.norm_chars[start].1;
                let col_end = scratch.norm_chars[start + q_chars.len() - 1].2;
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
}

pub fn find_normalized_matches(rows: &[StyledRow], query: &str) -> Vec<SearchMatch> {
    let parsed = NormalizedSearchQuery::new(query);
    if parsed.is_empty() {
        return Vec::new();
    }
    let mut scratch = SearchScratch::default();
    let mut out = Vec::new();
    find_normalized_matches_with(rows.iter(), &parsed, &mut scratch, &mut out);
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
    scratch: SearchScratch,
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

    pub fn update_matches(&mut self, rows: &[StyledRow]) {
        self.update_matches_iter(rows.iter());
    }

    pub fn update_matches_iter<'a, I>(&mut self, rows: I)
    where
        I: IntoIterator<Item = &'a StyledRow>,
    {
        let parsed = NormalizedSearchQuery::new(self.query.text());
        find_normalized_matches_with(rows, &parsed, &mut self.scratch, &mut self.matches);
        if self.matches.is_empty() || self.current_index >= self.matches.len() {
            self.current_index = 0;
        }
        self.sync_current_flag();
    }

    pub fn handle_paste(&mut self, text: &str, rows: &[StyledRow]) -> SelectorOutcome<SearchOverlayAction> {
        self.handle_paste_iter(text, rows.iter())
    }

    pub fn handle_paste_iter<'a, I>(
        &mut self,
        text: &str,
        rows: I,
    ) -> SelectorOutcome<SearchOverlayAction>
    where
        I: IntoIterator<Item = &'a StyledRow>,
    {
        if !self.query.insert_str_nonempty(text) {
            return SelectorOutcome::Ignored;
        }
        self.update_matches_iter(rows);
        if let Some(m) = self.matches.get(self.current_index) {
            return SelectorOutcome::Action(SearchOverlayAction::JumpToRow {
                row: m.row,
                match_index: self.current_index,
            });
        }
        SelectorOutcome::Handled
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
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            return SelectorOutcome::Closed;
        }
        if (key.code == KeyCode::Enter && key.modifiers.shift)
            || key.code == KeyCode::BackTab
            || (key.code == KeyCode::Up && key.modifiers.is_empty())
            || (key.modifiers.ctrl && key.modifiers.shift && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G')))
        {
            return self.prev_match().map_or(SelectorOutcome::Handled, SelectorOutcome::Action);
        }
        if (matches!(key.code, KeyCode::Enter | KeyCode::Down) && key.modifiers.is_empty())
            || (key.is_ctrl('g') && !key.modifiers.shift)
        {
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
