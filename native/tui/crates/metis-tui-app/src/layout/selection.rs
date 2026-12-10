use std::time::{Duration, Instant};

use metis_tui_render::{
    SelectionExtractor, SelectionPoint, SelectionRange, StyledRow, grapheme_width,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::composer::is_cjk_char;

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionDragMode {
    #[default]
    Char,
    Word,
    Line,
}

#[derive(Debug, Default)]
pub struct MouseSelectionState {
    pub dragging: bool,
    pub dragging_scrollbar: bool,
    pub scrollbar_grab_offset: Option<usize>,
    pub scrollbar_hovered: bool,
    pub scrollbar_visible_until: Option<Instant>,
    pub dragging_composer: bool,
    pub composer_anchor_byte: Option<usize>,
    pub drag_mode: SelectionDragMode,
    pub was_multi_click: bool,
    pub auto_scroll_dir: i8,
    pub auto_scroll_col: usize,
    anchor: Option<SelectionPoint>,
    anchor_span: Option<SelectionRange>,
    pub active_range: Option<SelectionRange>,
    last_click: Option<(Instant, u16, usize, u8)>,
    last_composer_click: Option<(Instant, u16, u16, u8)>,
    last_auth_click: Option<(Instant, u16, u16, u8)>,
}

impl MouseSelectionState {
    pub fn clear(&mut self) {
        self.dragging = false;
        self.dragging_scrollbar = false;
        self.scrollbar_grab_offset = None;
        self.dragging_composer = false;
        self.composer_anchor_byte = None;
        self.drag_mode = SelectionDragMode::Char;
        self.was_multi_click = false;
        self.auto_scroll_dir = 0;
        self.anchor = None;
        self.anchor_span = None;
        self.active_range = None;
    }

    pub fn shift_rows(&mut self, delta: usize) {
        if delta == 0 {
            return;
        }
        if let Some(p) = &mut self.anchor {
            p.row = p.row.saturating_add(delta);
        }
        if let Some(r) = &mut self.anchor_span {
            r.start.row = r.start.row.saturating_add(delta);
            r.end.row = r.end.row.saturating_add(delta);
        }
        if let Some(r) = &mut self.active_range {
            r.start.row = r.start.row.saturating_add(delta);
            r.end.row = r.end.row.saturating_add(delta);
        }
    }

    pub fn reveal_scrollbar(&mut self, now: Instant) {
        self.scrollbar_visible_until = Some(now + Duration::from_millis(1000));
    }

    pub fn scrollbar_remaining(&self, now: Instant) -> Option<Duration> {
        let until = self.scrollbar_visible_until?;
        if self.dragging_scrollbar || self.scrollbar_hovered {
            return None;
        }
        Some(until.saturating_duration_since(now).max(Duration::from_millis(16)))
    }

    pub fn expire_scrollbar(&mut self, now: Instant) -> bool {
        if self.dragging_scrollbar || self.scrollbar_hovered {
            return false;
        }
        if let Some(until) = self.scrollbar_visible_until
            && now >= until
        {
            self.scrollbar_visible_until = None;
            return true;
        }
        false
    }

    pub fn is_scrollbar_auto_visible(&self, now: Instant) -> bool {
        self.dragging_scrollbar
            || self.scrollbar_hovered
            || self.scrollbar_visible_until.is_some_and(|until| now < until)
    }

    pub fn next_composer_click_count(&mut self, x: u16, y: u16, now: Instant) -> u8 {
        next_point_click_count(&mut self.last_composer_click, x, y, 0, now)
    }

    pub fn next_auth_click_count(&mut self, x: u16, y: u16, now: Instant) -> u8 {
        next_point_click_count(&mut self.last_auth_click, x, y, 2, now)
    }

    pub fn has_selection(&self) -> bool {
        self.active_range.is_some()
    }

    pub fn on_transcript_press(
        &mut self,
        col: usize,
        local_row: usize,
        scroll_top: usize,
        rows: &[StyledRow],
        now: Instant,
    ) {
        let abs_row = scroll_top + local_row;
        let click_count = match self.last_click {
            Some((at, lx, l_abs_row, count))
                if now.duration_since(at) <= MULTI_CLICK_WINDOW
                    && l_abs_row == abs_row
                    && usize::from(lx).abs_diff(col) <= 2 =>
            {
                (count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some((now, col as u16, abs_row, click_count));
        self.auto_scroll_dir = 0;
        self.dragging = true;

        match click_count {
            2 => {
                self.drag_mode = SelectionDragMode::Word;
                self.was_multi_click = true;
                let span = word_range_at(rows, local_row, col).map(|r| {
                    SelectionRange::new(abs_row, r.start.col, abs_row, r.end.col)
                });
                self.anchor = Some(SelectionPoint { row: abs_row, col });
                self.anchor_span = span;
                self.active_range = span;
            }
            3 => {
                self.drag_mode = SelectionDragMode::Line;
                self.was_multi_click = true;
                let span = rows
                    .get(local_row)
                    .map(|r| SelectionRange::new(abs_row, 0, abs_row, r.display_width().max(1)));
                self.anchor = Some(SelectionPoint { row: abs_row, col: 0 });
                self.anchor_span = span;
                self.active_range = span;
            }
            _ => {
                self.drag_mode = SelectionDragMode::Char;
                self.was_multi_click = false;
                self.anchor = Some(SelectionPoint { row: abs_row, col });
                self.anchor_span = None;
                self.active_range = None;
            }
        }
    }

    pub fn on_transcript_drag(
        &mut self,
        col: usize,
        local_row: usize,
        scroll_top: usize,
        rows: &[StyledRow],
    ) {
        if !self.dragging {
            return;
        }
        let abs_row = scroll_top + local_row;
        match self.drag_mode {
            SelectionDragMode::Char => {
                if let Some(anchor) = self.anchor {
                    let end = SelectionPoint { row: abs_row, col };
                    if anchor != end {
                        self.active_range = Some(SelectionRange { start: anchor, end });
                    }
                }
            }
            SelectionDragMode::Word => {
                let Some(a_span) = self.anchor_span else {
                    return;
                };
                let cur_span = word_range_at(rows, local_row, col)
                    .map(|r| SelectionRange::new(abs_row, r.start.col, abs_row, r.end.col))
                    .unwrap_or_else(|| SelectionRange::new(abs_row, col, abs_row, col + 1));
                self.active_range = Some(union_selection_ranges(a_span, cur_span));
            }
            SelectionDragMode::Line => {
                let Some(a_span) = self.anchor_span else {
                    return;
                };
                let cur_w = rows.get(local_row).map_or(1, |r| r.display_width().max(1));
                let cur_span = SelectionRange::new(abs_row, 0, abs_row, cur_w);
                self.active_range = Some(union_selection_ranges(a_span, cur_span));
            }
        }
    }

    pub fn on_release(&mut self) {
        self.dragging = false;
        self.dragging_scrollbar = false;
        self.scrollbar_grab_offset = None;
        self.dragging_composer = false;
        self.composer_anchor_byte = None;
        self.auto_scroll_dir = 0;
    }

    pub fn extract_text_from_abs_rows(&self, abs_start_row: usize, rows: &[StyledRow]) -> Option<String> {
        let range = self.active_range?;
        let (s, e) = range.normalized();
        if s.row < abs_start_row {
            return None;
        }
        let local_range = SelectionRange {
            start: SelectionPoint {
                row: s.row - abs_start_row,
                col: s.col,
            },
            end: SelectionPoint {
                row: e.row - abs_start_row,
                col: e.col,
            },
        };
        SelectionExtractor::extract(rows, local_range)
    }
}

fn next_point_click_count(
    slot: &mut Option<(Instant, u16, u16, u8)>,
    x: u16,
    y: u16,
    max_dx: u16,
    now: Instant,
) -> u8 {
    let count = match *slot {
        Some((at, lx, ly, prev))
            if now.duration_since(at) <= MULTI_CLICK_WINDOW && lx.abs_diff(x) <= max_dx && ly == y =>
        {
            (prev % 3) + 1
        }
        _ => 1,
    };
    *slot = Some((now, x, y, count));
    count
}

fn union_selection_ranges(a_span: SelectionRange, cur_span: SelectionRange) -> SelectionRange {
    let (a_s, a_e) = a_span.normalized();
    let (c_s, c_e) = cur_span.normalized();
    SelectionRange {
        start: if c_s <= a_s { c_s } else { a_s },
        end: if c_e >= a_e { c_e } else { a_e },
    }
}

fn word_range_at(rows: &[StyledRow], row: usize, col: usize) -> Option<SelectionRange> {
    let plain = rows.get(row)?.plain_text();
    let mut cols: Vec<(usize, usize, char)> = Vec::new();
    let mut cur_col = 0usize;
    for g in plain.graphemes(true) {
        let w = grapheme_width(g);
        if w == 0 {
            continue;
        }
        let ch = g.chars().next().unwrap_or(' ');
        cols.push((cur_col, cur_col + w, ch));
        cur_col += w;
    }
    let idx = cols.iter().position(|(s, e, _)| col >= *s && col < *e)?;
    let target = cols[idx].2;
    if is_cjk_char(target) {
        return Some(SelectionRange::new(row, cols[idx].0, row, cols[idx].1));
    }
    let is_word = |c: char| {
        !is_cjk_char(c)
            && (c.is_alphanumeric() || matches!(c, '_' | '/' | '-' | '+' | '\\' | '~' | '.'))
    };
    if !is_word(target) {
        return Some(SelectionRange::new(row, cols[idx].0, row, cols[idx].1));
    }
    let mut start = idx;
    while start > 0 && is_word(cols[start - 1].2) {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < cols.len() && is_word(cols[end + 1].2) {
        end += 1;
    }
    Some(SelectionRange::new(row, cols[start].0, row, cols[end].1))
}

pub fn scrollbar_thumb_metrics(
    total_rows: usize,
    scroll_top: usize,
    viewport_h: usize,
    track_h: usize,
) -> (usize, usize) {
    if track_h == 0 {
        return (0, 0);
    }
    let effective_total = total_rows.max(viewport_h).max(1);
    let min_thumb = 2.min(track_h);
    let thumb_h = ((viewport_h * track_h) + effective_total / 2)
        .checked_div(effective_total)
        .unwrap_or(min_thumb)
        .clamp(min_thumb, track_h);
    let max_scroll = total_rows.saturating_sub(viewport_h);
    let max_thumb_top = track_h.saturating_sub(thumb_h);
    let thumb_top = if max_scroll == 0 {
        max_thumb_top
    } else {
        ((scroll_top * max_thumb_top) + max_scroll / 2) / max_scroll
    }
    .min(max_thumb_top);
    (thumb_top, thumb_h)
}
