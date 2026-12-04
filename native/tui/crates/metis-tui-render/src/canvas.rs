//! Cell buffer, double-buffered minimal ANSI diff emitter, OSC 8 hyperlink
//! preservation, Apple Terminal safe trailing-blank erasure, 3-pass Kitty
//! graphics slot hooks, selection/search highlight passes, and clipped overlays.

use crate::provenance::{SelectionRange, StyledRow};
use crate::text::{
    GlyphPresenter, SanitizeMode, grapheme_width, normalize_terminal_output, sanitize_osc8_url,
    sanitize_untrusted,
};
use crate::theme::{Color, ColorCapability, Modifiers, Style};
use std::collections::HashMap;
use std::fmt::Write as _;
use unicode_segmentation::UnicodeSegmentation;

/// Kitty graphics placement-only clear sequence (preserves uploaded image IDs).
pub const KITTY_DELETE_PLACEMENTS: &str = "\x1b_Ga=d,d=a,q=2\x1b\\";

/// Axis-aligned rectangle in terminal cell coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn right(self) -> u16 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(self) -> u16 {
        self.y.saturating_add(self.height)
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn intersect(self, other: Self) -> Self {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        Self::new(x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))
    }

    pub const fn contains(self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// Intern table for OSC 8 hyperlink URLs (`0` means no hyperlink).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HyperlinkTable {
    urls: Vec<String>,
    by_url: HashMap<String, u32>,
}

impl HyperlinkTable {
    /// Intern a URL (sanitized against control/escape injection) and return its non-zero ID.
    /// Returns `0` if the sanitized URL is empty.
    pub fn intern(&mut self, url: &str) -> u32 {
        let clean = sanitize_osc8_url(url);
        if clean.is_empty() {
            return 0;
        }
        if let Some(&id) = self.by_url.get(&clean) {
            return id;
        }
        let id = (self.urls.len() + 1) as u32;
        self.urls.push(clean.clone());
        self.by_url.insert(clean, id);
        id
    }

    /// Look up URL by interned ID (`0` returns `None`).
    pub fn get(&self, id: u32) -> Option<&str> {
        id.checked_sub(1).and_then(|idx| self.urls.get(idx as usize)).map(String::as_str)
    }

    pub fn clear(&mut self) {
        self.urls.clear();
        self.by_url.clear();
    }
}

/// A Kitty graphics placement slot rendered in Pass 3 after clears and text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KittyImageSlot {
    pub image_id: u32,
    pub area: Rect,
    /// Pre-formatted Kitty graphics APC sequence (e.g. `\x1b_Ga=p,i=1,...\x1b\\`).
    pub sequence: String,
}

/// A single terminal grid cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// Grapheme cluster displayed at this cell, or empty string for wide continuation cells.
    pub grapheme: String,
    /// Visual width: `1` normal, `2` wide lead cell, `0` wide continuation cell.
    pub width: u8,
    pub fg: Color,
    pub bg: Color,
    pub modifiers: Modifiers,
    pub hyperlink_id: u32,
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank()
    }
}

impl Cell {
    pub fn blank() -> Self {
        Self {
            grapheme: " ".to_string(),
            width: 1,
            fg: Color::Default,
            bg: Color::Default,
            modifiers: Modifiers::EMPTY,
            hyperlink_id: 0,
        }
    }

    pub fn continuation(style: Style, hyperlink_id: u32) -> Self {
        Self {
            grapheme: String::new(),
            width: 0,
            fg: style.fg,
            bg: style.bg,
            modifiers: style.modifiers,
            hyperlink_id,
        }
    }

    pub const fn style(&self) -> Style {
        Style {
            fg: self.fg,
            bg: self.bg,
            modifiers: self.modifiers,
        }
    }

    /// True if this cell is an unstyled space with default background and no hyperlink.
    /// Only runs of such cells at the right edge of a row may be erased with `EL 0`
    /// to stay safe on Apple Terminal.
    pub fn is_unstyled_default_blank(&self) -> bool {
        self.width == 1
            && self.grapheme == " "
            && self.bg == Color::Default
            && self.modifiers.is_empty()
            && self.hyperlink_id == 0
    }
}

/// Selection highlight rendering mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionHighlight {
    /// Toggle `Modifiers::REVERSE` on selected cells.
    ReverseVideo,
    /// Paint theme background (e.g. `ThemeToken::SelectedBg`) with optional fg override.
    ThemeBg { bg: Color, fg: Option<Color> },
}

/// A highlighted transcript search match in buffer coordinates relative to an area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub row: usize,
    pub col_start: usize,
    pub col_end: usize,
    pub is_current: bool,
}

/// 2D terminal cell grid (`width` x `height`) with hyperlink table and Kitty image slots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellBuffer {
    width: u16,
    height: u16,
    cells: Vec<Cell>,
    hyperlinks: HyperlinkTable,
    kitty_slots: Vec<KittyImageSlot>,
}

impl CellBuffer {
    pub fn new(width: u16, height: u16) -> Self {
        let len = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            cells: vec![Cell::blank(); len],
            hyperlinks: HyperlinkTable::default(),
            kitty_slots: Vec::new(),
        }
    }

    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn height(&self) -> u16 {
        self.height
    }

    pub const fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    pub fn hyperlinks(&self) -> &HyperlinkTable {
        &self.hyperlinks
    }

    pub fn hyperlinks_mut(&mut self) -> &mut HyperlinkTable {
        &mut self.hyperlinks
    }

    pub fn kitty_slots(&self) -> &[KittyImageSlot] {
        &self.kitty_slots
    }

    pub fn add_kitty_slot(&mut self, slot: KittyImageSlot) {
        self.kitty_slots.push(slot);
    }

    pub fn clear(&mut self) {
        for cell in &mut self.cells {
            *cell = Cell::blank();
        }
        self.hyperlinks.clear();
        self.kitty_slots.clear();
    }

    pub fn fill_rect(&mut self, area: Rect, ch: char, style: Style) {
        let clip = area.intersect(self.bounds());
        let grapheme = ch.to_string();
        for y in clip.y..clip.bottom() {
            for x in clip.x..clip.right() {
                self.set_cell(x, y, &grapheme, 1, style, 0);
            }
        }
    }

    #[inline]
    fn idx(&self, x: u16, y: u16) -> usize {
        usize::from(y) * usize::from(self.width) + usize::from(x)
    }

    pub fn get(&self, x: u16, y: u16) -> Option<&Cell> {
        if x < self.width && y < self.height {
            Some(&self.cells[self.idx(x, y)])
        } else {
            None
        }
    }

    /// Write a single grapheme cell at `(x, y)` while keeping wide-char pairs intact.
    pub fn set_cell(
        &mut self,
        x: u16,
        y: u16,
        grapheme: &str,
        width: u8,
        style: Style,
        hyperlink_id: u32,
    ) {
        if x >= self.width || y >= self.height {
            return;
        }
        let width = width.clamp(1, 2);

        // If a wide character does not fit at the right edge, paint a styled space instead.
        if width == 2 && x + 1 >= self.width {
            self.clear_wide_overlap(x, y);
            let idx = self.idx(x, y);
            self.cells[idx] = Cell {
                grapheme: " ".to_string(),
                width: 1,
                fg: style.fg,
                bg: style.bg,
                modifiers: style.modifiers,
                hyperlink_id,
            };
            return;
        }

        self.clear_wide_overlap(x, y);
        if width == 2 {
            self.clear_wide_overlap(x + 1, y);
        }

        let idx = self.idx(x, y);
        self.cells[idx] = Cell {
            grapheme: grapheme.to_string(),
            width,
            fg: style.fg,
            bg: style.bg,
            modifiers: style.modifiers,
            hyperlink_id,
        };
        if width == 2 {
            let cont_idx = self.idx(x + 1, y);
            self.cells[cont_idx] = Cell::continuation(style, hyperlink_id);
        }
    }

    /// Clean up any orphaned lead or continuation cell before overwriting `(x, y)`.
    fn clear_wide_overlap(&mut self, x: u16, y: u16) {
        let idx = self.idx(x, y);
        let existing_width = self.cells[idx].width;
        if existing_width == 0 && x > 0 {
            let lead_idx = self.idx(x - 1, y);
            if self.cells[lead_idx].width == 2 {
                self.cells[lead_idx].grapheme = " ".to_string();
                self.cells[lead_idx].width = 1;
            }
        } else if existing_width == 2 && x + 1 < self.width {
            let cont_idx = self.idx(x + 1, y);
            if self.cells[cont_idx].width == 0 {
                self.cells[cont_idx].grapheme = " ".to_string();
                self.cells[cont_idx].width = 1;
            }
        }
    }

    /// Write plain text starting at `(x, y)` clipped to `[x, max_right)`. Returns next column.
    pub fn write_str(
        &mut self,
        x: u16,
        y: u16,
        max_right: u16,
        text: &str,
        style: Style,
        hyperlink: Option<&str>,
    ) -> u16 {
        if y >= self.height || x >= max_right || x >= self.width {
            return x;
        }
        let limit = max_right.min(self.width);
        let link_id = hyperlink.map_or(0, |u| self.hyperlinks.intern(u));
        let sanitized = sanitize_untrusted(text, SanitizeMode::Multiline);
        let normalized = normalize_terminal_output(&sanitized);
        let mut col = x;

        for g in normalized.graphemes(true) {
            let w = grapheme_width(g);
            if w == 0 {
                continue;
            }
            if w > 2 {
                // Split multi-cell clusters per spacing unit while attaching zero-width
                // combining marks onto the preceding cell instead of turning them into cells.
                let mut pending = String::new();
                let mut pending_w: u8 = 0;
                for ch in g.chars() {
                    let mut buf = [0u8; 4];
                    let ch_str = ch.encode_utf8(&mut buf);
                    let cw = grapheme_width(ch_str);
                    if cw == 0 {
                        if pending_w > 0 {
                            pending.push(ch);
                        }
                        continue;
                    }
                    if pending_w > 0 {
                        if col.saturating_add(u16::from(pending_w)) > limit {
                            return col;
                        }
                        self.set_cell(col, y, &pending, pending_w, style, link_id);
                        col += u16::from(pending_w);
                        pending.clear();
                    }
                    pending.push(ch);
                    pending_w = cw.min(2) as u8;
                }
                if pending_w > 0 {
                    if col.saturating_add(u16::from(pending_w)) > limit {
                        return col;
                    }
                    self.set_cell(col, y, &pending, pending_w, style, link_id);
                    col += u16::from(pending_w);
                }
                continue;
            }
            let w16 = w as u16;
            if col.saturating_add(w16) > limit {
                break;
            }
            self.set_cell(col, y, g, w as u8, style, link_id);
            col += w16;
        }
        col
    }

    /// Paint a slice of `StyledRow`s into `area` starting from `scroll_y`.
    pub fn paint_rows(&mut self, rows: &[StyledRow], area: Rect, scroll_y: usize) {
        let clip = area.intersect(self.bounds());
        if clip.is_empty() {
            return;
        }
        for dy in 0..clip.height {
            let row_idx = scroll_y + usize::from(dy);
            let Some(row) = rows.get(row_idx) else {
                break;
            };
            let mut col = clip.x;
            let y = clip.y + dy;
            for span in &row.cells {
                if col >= clip.right() {
                    break;
                }
                col = self.write_str(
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

    /// Apply a selection highlight overlay over `area`, preserving wide-char alignment
    /// so both lead and continuation cells of any touched wide grapheme share styling.
    pub fn apply_selection_highlight(
        &mut self,
        range: SelectionRange,
        area: Rect,
        mode: SelectionHighlight,
    ) {
        let clip = area.intersect(self.bounds());
        if clip.is_empty() {
            return;
        }
        for dy in 0..clip.height {
            let local_row = usize::from(dy);
            let Some((sel_start, sel_end)) = range.columns_for_row(local_row) else {
                continue;
            };
            let y = clip.y + dy;
            let col_start = sel_start.min(usize::from(clip.width)) as u16;
            let col_end = sel_end.min(usize::from(clip.width)) as u16;
            if col_start >= col_end {
                continue;
            }
            self.apply_row_highlight(y, clip.x + col_start, clip.x + col_end, |cell| match mode {
                SelectionHighlight::ReverseVideo => {
                    if cell.modifiers.contains(Modifiers::REVERSE) {
                        cell.modifiers = cell.modifiers.difference(Modifiers::REVERSE);
                    } else {
                        cell.modifiers = cell.modifiers.union(Modifiers::REVERSE);
                    }
                }
                SelectionHighlight::ThemeBg { bg, fg } => {
                    cell.bg = bg;
                    if let Some(fg_color) = fg {
                        cell.fg = fg_color;
                    }
                }
            });
        }
    }

    /// Apply search match highlights inside `area`, preserving wide-char alignment.
    pub fn apply_search_highlights(
        &mut self,
        matches: &[SearchMatch],
        area: Rect,
        match_style: Style,
        current_style: Style,
    ) {
        let clip = area.intersect(self.bounds());
        if clip.is_empty() {
            return;
        }
        for m in matches {
            if m.row >= usize::from(clip.height) {
                continue;
            }
            let y = clip.y + m.row as u16;
            let start = m.col_start.min(usize::from(clip.width)) as u16;
            let end = m.col_end.min(usize::from(clip.width)) as u16;
            if start >= end {
                continue;
            }
            let style = if m.is_current { current_style } else { match_style };
            self.apply_row_highlight(y, clip.x + start, clip.x + end, |cell| {
                if style.bg != Color::Default {
                    cell.bg = style.bg;
                }
                if style.fg != Color::Default {
                    cell.fg = style.fg;
                }
                cell.modifiers = cell.modifiers.union(style.modifiers);
            });
        }
    }

    fn apply_row_highlight(&mut self, y: u16, x_start: u16, x_end: u16, mut f: impl FnMut(&mut Cell)) {
        if y >= self.height || x_start >= x_end {
            return;
        }
        let mut from = x_start.min(self.width);
        let mut to = x_end.min(self.width);
        // Snap left edge onto lead cell if starting on a wide continuation cell.
        if from > 0 && self.cells[self.idx(from, y)].width == 0 {
            from -= 1;
        }
        // Snap right edge past continuation cell if ending right after a wide lead cell.
        if to < self.width && to > 0 && self.cells[self.idx(to - 1, y)].width == 2 {
            to += 1;
        }
        for x in from..to {
            let idx = self.idx(x, y);
            f(&mut self.cells[idx]);
        }
    }

    /// Composite `overlay` positioned at `dest` into `self`, clipped strictly to `clip`,
    /// preserving wide-character alignment at clip boundaries and remapping hyperlinks.
    pub fn composite(&mut self, overlay: &CellBuffer, dest: Rect, clip: Rect) {
        let effective = dest.intersect(clip).intersect(self.bounds());
        if effective.is_empty() {
            return;
        }
        for y in effective.y..effective.bottom() {
            let src_y = y - dest.y;
            if src_y >= overlay.height {
                continue;
            }
            let mut x = effective.x;
            while x < effective.right() {
                let src_x = x - dest.x;
                if src_x >= overlay.width {
                    break;
                }
                let src = &overlay.cells[overlay.idx(src_x, src_y)];
                let link_id = overlay
                    .hyperlinks
                    .get(src.hyperlink_id)
                    .map_or(0, |url| self.hyperlinks.intern(url));
                let style = src.style();

                if src.width == 0 {
                    // Clipped mid-wide-char on left edge of overlay: emit styled space.
                    self.set_cell(x, y, " ", 1, style, link_id);
                    x += 1;
                } else if src.width == 2 {
                    if x + 1 < effective.right() {
                        self.set_cell(x, y, &src.grapheme, 2, style, link_id);
                        x += 2;
                    } else {
                        // Wide char would cross right clip boundary: emit styled space.
                        self.set_cell(x, y, " ", 1, style, link_id);
                        x += 1;
                    }
                } else {
                    self.set_cell(x, y, &src.grapheme, 1, style, link_id);
                    x += 1;
                }
            }
        }
    }

    /// Row slice helper for `DiffEmitter`.
    fn row_slice(&self, y: u16) -> &[Cell] {
        let start = usize::from(y) * usize::from(self.width);
        &self.cells[start..start + usize::from(self.width)]
    }
}

/// Configuration for `DiffEmitter`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffOptions {
    pub color_cap: ColorCapability,
    pub glyph_presenter: GlyphPresenter,
    /// When `true` (default), only use `EL 0` (`\x1b[K`) on unstyled default-bg tails
    /// so Apple Terminal never drops styled backgrounds on subsequent clears.
    pub apple_terminal_safe_erase: bool,
    /// Terminate OSC 8 sequences with BEL (`\x07`) instead of ST (`\x1b\\`).
    pub osc8_bel_terminator: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            color_cap: ColorCapability::TrueColor,
            glyph_presenter: GlyphPresenter::default(),
            apple_terminal_safe_erase: true,
            osc8_bel_terminator: false,
        }
    }
}

/// Double-buffered minimal ANSI diff emitter.
#[derive(Clone, Debug, Default)]
pub struct DiffEmitter {
    opts: DiffOptions,
}

struct EmitState<'a> {
    out: String,
    cursor_x: Option<u16>,
    cursor_y: Option<u16>,
    style: Style,
    active_link: Option<&'a str>,
    cap: ColorCapability,
    osc8_term: &'static str,
}

impl<'a> EmitState<'a> {
    fn new(cap: ColorCapability, bel: bool) -> Self {
        Self {
            out: String::with_capacity(4096),
            cursor_x: None,
            cursor_y: None,
            style: Style::new(),
            active_link: None,
            cap,
            osc8_term: if bel { "\x07" } else { "\x1b\\" },
        }
    }

    fn close_link(&mut self) {
        if self.active_link.take().is_some() {
            self.out.push_str("\x1b]8;;");
            self.out.push_str(self.osc8_term);
        }
    }

    fn set_link(&mut self, url: Option<&'a str>) {
        if self.active_link == url {
            return;
        }
        match url {
            Some(u) => {
                self.out.push_str("\x1b]8;;");
                self.out.push_str(u);
                self.out.push_str(self.osc8_term);
                self.active_link = Some(u);
            }
            None => self.close_link(),
        }
    }

    fn move_to(&mut self, x: u16, y: u16) {
        if self.cursor_x == Some(x) && self.cursor_y == Some(y) {
            return;
        }
        // Close hyperlink across discontinuous cursor jumps so links don't bridge skipped cells.
        self.close_link();
        let _ = write!(self.out, "\x1b[{};{}H", y + 1, x + 1);
        self.cursor_x = Some(x);
        self.cursor_y = Some(y);
    }

    fn reset_style(&mut self) {
        if self.style != Style::new() {
            self.out.push_str("\x1b[0m");
            self.style = Style::new();
        }
    }

    fn apply_style(&mut self, target: Style) {
        let target = target.downgrade(self.cap);
        if target == self.style {
            return;
        }
        if target == Style::new() {
            self.out.push_str("\x1b[0m");
            self.style = target;
            return;
        }

        let mut codes: Vec<String> = Vec::new();
        let old = self.style;

        // If any modifiers were removed, emit specific off-codes or full reset.
        let removed = old.modifiers.difference(target.modifiers);
        let added = target.modifiers.difference(old.modifiers);

        if removed.contains(Modifiers::BOLD) || removed.contains(Modifiers::DIM) {
            codes.push("22".to_string());
            // Re-enable whichever of bold/dim should remain on after 22 turns both off.
            if target.modifiers.contains(Modifiers::BOLD) {
                codes.push("1".to_string());
            }
            if target.modifiers.contains(Modifiers::DIM) {
                codes.push("2".to_string());
            }
        } else {
            if added.contains(Modifiers::BOLD) {
                codes.push("1".to_string());
            }
            if added.contains(Modifiers::DIM) {
                codes.push("2".to_string());
            }
        }
        if removed.contains(Modifiers::ITALIC) {
            codes.push("23".to_string());
        } else if added.contains(Modifiers::ITALIC) {
            codes.push("3".to_string());
        }
        if removed.contains(Modifiers::UNDERLINE) {
            codes.push("24".to_string());
        } else if added.contains(Modifiers::UNDERLINE) {
            codes.push("4".to_string());
        }
        if removed.contains(Modifiers::BLINK) {
            codes.push("25".to_string());
        } else if added.contains(Modifiers::BLINK) {
            codes.push("5".to_string());
        }
        if removed.contains(Modifiers::REVERSE) {
            codes.push("27".to_string());
        } else if added.contains(Modifiers::REVERSE) {
            codes.push("7".to_string());
        }
        if removed.contains(Modifiers::HIDDEN) {
            codes.push("28".to_string());
        } else if added.contains(Modifiers::HIDDEN) {
            codes.push("8".to_string());
        }
        if removed.contains(Modifiers::STRIKETHROUGH) {
            codes.push("29".to_string());
        } else if added.contains(Modifiers::STRIKETHROUGH) {
            codes.push("9".to_string());
        }

        if old.fg != target.fg {
            push_sgr_color(&mut codes, target.fg, false);
        }
        if old.bg != target.bg {
            push_sgr_color(&mut codes, target.bg, true);
        }

        if !codes.is_empty() {
            self.out.push_str("\x1b[");
            self.out.push_str(&codes.join(";"));
            self.out.push('m');
        }
        self.style = target;
    }

    fn finish(mut self) -> String {
        self.close_link();
        self.reset_style();
        self.out
    }
}

fn push_sgr_color(codes: &mut Vec<String>, color: Color, is_bg: bool) {
    match color {
        Color::Default => codes.push(if is_bg { "49" } else { "39" }.to_string()),
        Color::Ansi16(idx) => {
            let base = match (is_bg, idx) {
                (false, 0..=7) => 30 + idx,
                (false, 8..=15) => 90 + (idx - 8),
                (true, 0..=7) => 40 + idx,
                (true, 8..=15) => 100 + (idx - 8),
                (false, _) => 39,
                (true, _) => 49,
            };
            codes.push(base.to_string());
        }
        Color::Indexed256(idx) => {
            codes.push(format!("{};5;{idx}", if is_bg { 48 } else { 38 }));
        }
        Color::Rgb(r, g, b) => {
            codes.push(format!("{};2;{r};{g};{b}", if is_bg { 48 } else { 38 }));
        }
    }
}

impl DiffEmitter {
    pub fn new(opts: DiffOptions) -> Self {
        Self { opts }
    }

    /// Emit minimal ANSI sequences transforming `prev` into `next`.
    ///
    /// When `prev` is `None` or dimensions changed, performs a full redraw.
    /// When Kitty image slots are active or changed, uses the 3-pass ordering
    /// (Pass 1: delete placements & clear affected rows -> Pass 2: text -> Pass 3: Kitty slots last).
    pub fn emit(&self, prev: Option<&CellBuffer>, next: &CellBuffer) -> String {
        let full_redraw = prev.is_none_or(|p| p.width != next.width || p.height != next.height);
        let prev_same_size = if full_redraw { None } else { prev };

        let kitty_redraw = self.needs_kitty_three_pass(prev_same_size, next, full_redraw);
        let mut st = EmitState::new(self.opts.color_cap, self.opts.osc8_bel_terminator);

        if kitty_redraw {
            // Pass 1: Clear Kitty placements and clear affected rows cleanly.
            st.out.push_str(KITTY_DELETE_PLACEMENTS);
            if full_redraw {
                for y in 0..next.height {
                    st.move_to(0, y);
                    st.reset_style();
                    st.out.push_str("\x1b[2K");
                }
            } else {
                for y in 0..next.height {
                    if self.row_covered_by_kitty(prev_same_size, next, y)
                        || self.row_differs(prev_same_size, next, y)
                    {
                        st.move_to(0, y);
                        st.reset_style();
                        st.out.push_str("\x1b[2K");
                    }
                }
            }

            // Pass 2: Emit text cells on every row that was cleared or changed.
            for y in 0..next.height {
                let row_cleared = full_redraw
                    || self.row_covered_by_kitty(prev_same_size, next, y)
                    || self.row_differs(prev_same_size, next, y);
                if row_cleared {
                    self.emit_row(&mut st, None, next, y, true);
                }
            }

            // Pass 3: Emit Kitty image placements LAST so cell writes never erase them.
            st.close_link();
            st.reset_style();
            for slot in &next.kitty_slots {
                if slot.area.x < next.width && slot.area.y < next.height {
                    st.move_to(slot.area.x, slot.area.y);
                    st.out.push_str(&slot.sequence);
                    st.cursor_x = None;
                    st.cursor_y = None;
                }
            }
            return st.finish();
        }

        if full_redraw {
            st.out.push_str("\x1b[0m\x1b[2J");
        }

        for y in 0..next.height {
            self.emit_row(&mut st, prev_same_size, next, y, full_redraw);
        }

        st.finish()
    }

    fn needs_kitty_three_pass(
        &self,
        prev: Option<&CellBuffer>,
        next: &CellBuffer,
        full_redraw: bool,
    ) -> bool {
        let has_next_kitty = !next.kitty_slots.is_empty();
        let has_prev_kitty = prev.is_some_and(|p| !p.kitty_slots.is_empty());
        if !has_next_kitty && !has_prev_kitty {
            return false;
        }
        if full_redraw || prev.is_none_or(|p| p.kitty_slots != next.kitty_slots) {
            return true;
        }
        // If any row covered by an active Kitty image changed, redraw via 3-pass.
        for slot in &next.kitty_slots {
            for y in slot.area.y..slot.area.bottom().min(next.height) {
                if self.row_differs(prev, next, y) {
                    return true;
                }
            }
        }
        false
    }

    fn row_covered_by_kitty(&self, prev: Option<&CellBuffer>, next: &CellBuffer, y: u16) -> bool {
        let in_slots = |slots: &[KittyImageSlot]| {
            slots.iter().any(|s| y >= s.area.y && y < s.area.bottom())
        };
        in_slots(&next.kitty_slots) || prev.is_some_and(|p| in_slots(&p.kitty_slots))
    }

    fn row_differs(&self, prev: Option<&CellBuffer>, next: &CellBuffer, y: u16) -> bool {
        let Some(p) = prev else {
            return true;
        };
        let p_row = p.row_slice(y);
        let n_row = next.row_slice(y);
        for (pc, nc) in p_row.iter().zip(n_row.iter()) {
            if !cells_equal(p, pc, next, nc) {
                return true;
            }
        }
        false
    }

    fn emit_row<'a>(
        &self,
        st: &mut EmitState<'a>,
        prev: Option<&CellBuffer>,
        next: &'a CellBuffer,
        y: u16,
        already_blank: bool,
    ) {
        let n_row = next.row_slice(y);
        let p_row = prev.map(|p| p.row_slice(y));
        let width = n_row.len();

        // Compute trailing unstyled default-bg blank start (Apple Terminal safe EL boundary).
        let clear_start = if self.opts.apple_terminal_safe_erase {
            let mut end = width;
            while end > 0 && n_row[end - 1].is_unstyled_default_blank() {
                end -= 1;
            }
            end
        } else {
            width
        };

        // Emit differing cells before `clear_start`.
        let mut x = 0usize;
        if already_blank {
            while x < clear_start && n_row[x].is_unstyled_default_blank() {
                x += 1;
            }
        }
        while x < clear_start {
            let nc = &n_row[x];
            if nc.width == 0 {
                x += 1;
                continue;
            }
            let w = usize::from(nc.width.max(1));

            let unchanged = if let Some(pr) = p_row {
                let p_buf = prev.unwrap();
                let mut same = cells_equal(p_buf, &pr[x], next, nc);
                if same && w == 2 && x + 1 < width {
                    same = cells_equal(p_buf, &pr[x + 1], next, &n_row[x + 1]);
                }
                // If previous row had a wide char whose continuation sat at `x`, repaint.
                if same && pr[x].width == 0 {
                    same = false;
                }
                same
            } else if already_blank && nc.is_unstyled_default_blank() {
                // Only jump over long blank runs (>= 8 cells) where CUP saves bytes.
                let run = n_row[x..clear_start]
                    .iter()
                    .take_while(|c| c.is_unstyled_default_blank())
                    .count();
                if run >= 8 {
                    x += run;
                    continue;
                }
                false
            } else {
                false
            };

            if unchanged {
                x += w;
                continue;
            }

            st.move_to(x as u16, y);
            st.apply_style(nc.style());
            st.set_link(next.hyperlinks.get(nc.hyperlink_id));

            let presented = self.opts.glyph_presenter.present_grapheme(&nc.grapheme);
            st.out.push_str(&presented);
            st.cursor_x = Some((x + w) as u16);
            st.cursor_y = Some(y);
            x += w;
        }

        // Erase trailing unstyled default-bg tail via EL 0 only when needed.
        if clear_start < width && !already_blank {
            let needs_clear = match (prev, p_row) {
                (Some(p_buf), Some(pr)) => {
                    let tail_changed = (clear_start..width)
                        .any(|col| !cells_equal(p_buf, &pr[col], next, &n_row[col]));
                    let wide_overlaps = clear_start > 0 && pr[clear_start - 1].width == 2;
                    tail_changed || wide_overlaps
                }
                _ => false,
            };
            if needs_clear {
                st.move_to(clear_start as u16, y);
                st.close_link();
                st.reset_style();
                st.out.push_str("\x1b[K");
            }
        }
    }
}

fn cells_equal(p_buf: &CellBuffer, a: &Cell, n_buf: &CellBuffer, b: &Cell) -> bool {
    a.width == b.width
        && a.grapheme == b.grapheme
        && a.fg == b.fg
        && a.bg == b.bg
        && a.modifiers == b.modifiers
        && p_buf.hyperlinks.get(a.hyperlink_id) == n_buf.hyperlinks.get(b.hyperlink_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::{CopySpanKind, RowBreakKind, StyledSpan};

    fn parse_with_vt100(width: u16, height: u16, ansi: &str) -> vt100::Parser {
        let mut parser = vt100::Parser::new(height, width, 0);
        parser.process(ansi.as_bytes());
        parser
    }

    #[test]
    fn diff_emitter_updates_changed_cells_and_matches_vt100() {
        let emitter = DiffEmitter::default();
        let mut frame1 = CellBuffer::new(20, 4);
        frame1.write_str(0, 0, 20, "Hello world!", Style::new().fg(Color::Rgb(58, 150, 221)), None);
        frame1.write_str(0, 1, 20, "漢字テスト", Style::new().bold(), None);

        let full = emitter.emit(None, &frame1);
        let mut vt = parse_with_vt100(20, 4, &full);
        assert_eq!(vt.screen().contents().lines().next().unwrap_or(""), "Hello world!");
        assert_eq!(vt.screen().contents().lines().nth(1).unwrap_or(""), "漢字テスト");

        // Incremental update: shorten line 0 and replace CJK with shorter ASCII.
        let mut frame2 = frame1.clone();
        frame2.clear();
        frame2.write_str(0, 0, 20, "Hello", Style::new().fg(Color::Rgb(58, 150, 221)), None);
        frame2.write_str(0, 1, 20, "OK", Style::new().bold(), None);

        let diff = emitter.emit(Some(&frame1), &frame2);
        // Must NOT re-emit full screen clear (\x1b[2J) on incremental diff.
        assert!(!diff.contains("\x1b[2J"));
        // Unstyled trailing blanks on row 0 and row 1 should use EL (\x1b[K).
        assert!(diff.contains("\x1b[K"));
        vt.process(diff.as_bytes());
        assert_eq!(vt.screen().contents().lines().next().unwrap_or(""), "Hello");
        assert_eq!(vt.screen().contents().lines().nth(1).unwrap_or(""), "OK");
    }

    #[test]
    fn apple_terminal_safe_erase_never_uses_el_on_styled_bg_tails() {
        let emitter = DiffEmitter::default();
        let mut frame1 = CellBuffer::new(10, 1);
        frame1.write_str(0, 0, 10, "old text!!", Style::new(), None);

        let mut frame2 = CellBuffer::new(10, 1);
        let bg_style = Style::new().bg(Color::Rgb(41, 41, 41));
        frame2.fill_rect(Rect::new(0, 0, 10, 1), ' ', bg_style);
        frame2.write_str(0, 0, 10, "hi", bg_style, None);

        let diff = emitter.emit(Some(&frame1), &frame2);
        // Trailing cells have non-default bg, so EL (\x1b[K) must NOT be emitted.
        assert!(!diff.contains("\x1b[K"), "EL must not erase styled bg tail: {diff:?}");

        let mut vt = parse_with_vt100(10, 1, &emitter.emit(None, &frame1));
        vt.process(diff.as_bytes());
        assert_eq!(vt.screen().cell(0, 9).unwrap().bgcolor(), vt100::Color::Rgb(41, 41, 41));
    }

    #[test]
    fn osc8_hyperlinks_preserved_across_wrapped_rows_and_closed_cleanly() {
        let emitter = DiffEmitter::default();
        let rows = vec![
            StyledRow::from_parts(
                vec![(
                    StyledSpan::with_hyperlink("click", Style::new().underline(), "https://example.com/a"),
                    CopySpanKind::Literal("click".to_string()),
                )],
                RowBreakKind::SoftWrap,
            ),
            StyledRow::from_parts(
                vec![(
                    StyledSpan::with_hyperlink("here", Style::new().underline(), "https://example.com/a"),
                    CopySpanKind::Literal("here".to_string()),
                )],
                RowBreakKind::HardNewline,
            ),
        ];

        let mut buf = CellBuffer::new(10, 2);
        buf.paint_rows(&rows, buf.bounds(), 0);
        let out = emitter.emit(None, &buf);
        // Opened on row 0, closed before cursor jump to row 1, reopened on row 1, closed at end.
        assert_eq!(out.matches("\x1b]8;;https://example.com/a\x1b\\").count(), 2);
        assert_eq!(out.matches("\x1b]8;;\x1b\\").count(), 2);
    }

    #[test]
    fn kitty_three_pass_draws_clears_then_text_then_images_last() {
        let emitter = DiffEmitter::default();
        let mut buf = CellBuffer::new(20, 4);
        buf.write_str(0, 0, 20, "Caption above", Style::new(), None);
        buf.write_str(0, 3, 20, "Caption below", Style::new(), None);
        let kitty_seq = "\x1b_Ga=p,i=7,c=10,r=2,q=2\x1b\\";
        buf.add_kitty_slot(KittyImageSlot {
            image_id: 7,
            area: Rect::new(2, 1, 10, 2),
            sequence: kitty_seq.to_string(),
        });

        let out = emitter.emit(None, &buf);
        let del_pos = out.find(KITTY_DELETE_PLACEMENTS).expect("delete placements first");
        let clear_pos = out.find("\x1b[2K").expect("row clears in pass 1");
        let text1_pos = out.find("Caption above").expect("text in pass 2");
        let text2_pos = out.find("Caption below").expect("text in pass 2");
        let img_pos = out.find(kitty_seq).expect("kitty placement in pass 3");

        assert!(del_pos < clear_pos);
        assert!(clear_pos < text1_pos);
        assert!(text1_pos < text2_pos);
        assert!(text2_pos < img_pos);
    }

    #[test]
    fn selection_and_search_highlights_preserve_wide_char_alignment() {
        let mut buf = CellBuffer::new(10, 1);
        buf.write_str(0, 0, 10, "a漢b", Style::new(), None); // a=0, 漢=1..3, b=3

        // Select starting on the continuation half (col 2) of '漢': must snap to col 1..3.
        let sel_bg = Color::Rgb(0x30, 0x30, 0x30);
        buf.apply_selection_highlight(
            SelectionRange::new(0, 2, 0, 3),
            buf.bounds(),
            SelectionHighlight::ThemeBg {
                bg: sel_bg,
                fg: None,
            },
        );
        assert_eq!(buf.get(0, 0).unwrap().bg, Color::Default);
        assert_eq!(buf.get(1, 0).unwrap().bg, sel_bg);
        assert_eq!(buf.get(2, 0).unwrap().bg, sel_bg);
        assert_eq!(buf.get(1, 0).unwrap().grapheme, "漢");
        assert_eq!(buf.get(1, 0).unwrap().width, 2);
        assert_eq!(buf.get(2, 0).unwrap().width, 0);

        // Search highlight ending on the lead half (col 2) snaps to include continuation too.
        let match_bg = Color::Rgb(0x55, 0x44, 0x11);
        buf.apply_search_highlights(
            &[SearchMatch {
                row: 0,
                col_start: 1,
                col_end: 2,
                is_current: true,
            }],
            buf.bounds(),
            Style::new(),
            Style::new().bg(match_bg).bold(),
        );
        assert_eq!(buf.get(1, 0).unwrap().bg, match_bg);
        assert_eq!(buf.get(2, 0).unwrap().bg, match_bg);
        assert!(buf.get(1, 0).unwrap().modifiers.contains(Modifiers::BOLD));
    }

    #[test]
    fn overlay_compositing_clips_and_repairs_split_wide_chars() {
        let mut base = CellBuffer::new(8, 2);
        base.write_str(0, 0, 8, "漢字漢字", Style::new(), None); // 0..2, 2..4, 4..6, 6..8

        let mut overlay = CellBuffer::new(4, 1);
        overlay.write_str(0, 0, 4, "POP!", Style::new().bg(Color::Rgb(20, 20, 40)), None);

        // Composite at x=1..5 clipped to x=1..4 -> writes "POP" over cols 1,2,3!
        // Col 0 (left half of first 漢) must be repaired to space; col 3 overwrote right half of 字 (2..4).
        base.composite(&overlay, Rect::new(1, 0, 4, 1), Rect::new(1, 0, 3, 2));
        assert_eq!(base.get(0, 0).unwrap().grapheme, " ");
        assert_eq!(base.get(0, 0).unwrap().width, 1);
        assert_eq!(base.get(1, 0).unwrap().grapheme, "P");
        assert_eq!(base.get(2, 0).unwrap().grapheme, "O");
        assert_eq!(base.get(3, 0).unwrap().grapheme, "P");
        assert_eq!(base.get(4, 0).unwrap().grapheme, "漢");
        assert_eq!(base.get(4, 0).unwrap().width, 2);
    }

    #[test]
    fn write_str_sanitizes_escapes_and_handles_multi_cell_clusters_with_combining_marks() {
        let mut buf = CellBuffer::new(20, 2);
        let next_col = buf.write_str(0, 0, 20, "\x1b[31mhi\x1b]0;evil\x07\tok", Style::new(), None);
        assert_eq!(next_col, 7); // "hi" (2) + tab (3) + "ok" (2)
        assert_eq!(buf.get(0, 0).unwrap().grapheme, "h");
        assert_eq!(buf.get(1, 0).unwrap().grapheme, "i");
        assert_eq!(buf.get(2, 0).unwrap().grapheme, " ");
        assert_eq!(buf.get(5, 0).unwrap().grapheme, "o");
        assert_eq!(buf.get(6, 0).unwrap().grapheme, "k");

        // Multi-cell cluster (width 3): base 'a' + combining acute + two spacing marks U+093E.
        // Combining acute must stay attached to 'a' (width 1), not consume an extra column.
        let cluster = "a\u{0301}\u{093E}\u{093E}";
        assert_eq!(crate::text::grapheme_width(cluster), 3);
        let end_col = buf.write_str(0, 1, 20, cluster, Style::new(), None);
        assert_eq!(end_col, 3);
        assert_eq!(buf.get(0, 1).unwrap().grapheme, "a\u{0301}");
        assert_eq!(buf.get(1, 1).unwrap().grapheme, "\u{093E}");
        assert_eq!(buf.get(2, 1).unwrap().grapheme, "\u{093E}");
    }
}
