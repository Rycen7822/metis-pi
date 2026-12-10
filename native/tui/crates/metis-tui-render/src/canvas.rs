use crate::provenance::{SelectionRange, StyledRow};
use crate::text::{
    GlyphPresenter, SanitizeMode, grapheme_width, normalize_terminal_output, sanitize_osc8_url,
    sanitize_untrusted,
};
use crate::theme::{Color, ColorCapability, Modifiers, Style};
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::hash::{Hash, Hasher};
use std::ops::Deref;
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

const INLINE_GRAPHEME_CAP: usize = 20;

#[derive(Clone)]
pub struct GraphemeStr(GraphemeRepr);

impl Eq for GraphemeStr {}

#[derive(Clone)]
enum GraphemeRepr {
    Inline { buf: [u8; INLINE_GRAPHEME_CAP], len: u8 },
    Heap(Box<str>),
}

impl GraphemeStr {
    pub const fn empty() -> Self {
        Self(GraphemeRepr::Inline {
            buf: [0u8; INLINE_GRAPHEME_CAP],
            len: 0,
        })
    }

    pub const fn space() -> Self {
        let mut buf = [0u8; INLINE_GRAPHEME_CAP];
        buf[0] = b' ';
        Self(GraphemeRepr::Inline { buf, len: 1 })
    }

    #[inline]
    fn from_ascii_byte(b: u8) -> Self {
        let mut buf = [0u8; INLINE_GRAPHEME_CAP];
        buf[0] = b;
        Self(GraphemeRepr::Inline { buf, len: 1 })
    }

    #[inline]
    pub fn from_str_slice(s: &str) -> Self {
        let len = s.len();
        if len <= INLINE_GRAPHEME_CAP {
            let mut buf = [0u8; INLINE_GRAPHEME_CAP];
            buf[..len].copy_from_slice(s.as_bytes());
            Self(GraphemeRepr::Inline { buf, len: len as u8 })
        } else {
            Self(GraphemeRepr::Heap(Box::from(s)))
        }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            GraphemeRepr::Inline { buf, len } => {
                let n = usize::from(*len).min(INLINE_GRAPHEME_CAP);
                std::str::from_utf8(&buf[..n]).unwrap_or("")
            }
            GraphemeRepr::Heap(s) => s,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }
}

impl Default for GraphemeStr {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl Deref for GraphemeStr {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for GraphemeStr {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for GraphemeStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<str> for GraphemeStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for GraphemeStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for GraphemeStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<GraphemeStr> for str {
    #[inline]
    fn eq(&self, other: &GraphemeStr) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<GraphemeStr> for &str {
    #[inline]
    fn eq(&self, other: &GraphemeStr) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<GraphemeStr> for String {
    #[inline]
    fn eq(&self, other: &GraphemeStr) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Hash for GraphemeStr {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Display for GraphemeStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for GraphemeStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&str> for GraphemeStr {
    #[inline]
    fn from(s: &str) -> Self {
        Self::from_str_slice(s)
    }
}

impl From<String> for GraphemeStr {
    #[inline]
    fn from(s: String) -> Self {
        if s.len() <= INLINE_GRAPHEME_CAP {
            Self::from_str_slice(&s)
        } else {
            Self(GraphemeRepr::Heap(s.into_boxed_str()))
        }
    }
}

impl From<&String> for GraphemeStr {
    #[inline]
    fn from(s: &String) -> Self {
        Self::from_str_slice(s.as_str())
    }
}

impl From<char> for GraphemeStr {
    #[inline]
    fn from(ch: char) -> Self {
        let mut buf = [0u8; 4];
        Self::from_str_slice(ch.encode_utf8(&mut buf))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// Grapheme cluster displayed at this cell, or empty string for wide continuation cells.
    pub grapheme: GraphemeStr,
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
            grapheme: GraphemeStr::space(),
            width: 1,
            fg: Color::Default,
            bg: Color::Default,
            modifiers: Modifiers::EMPTY,
            hyperlink_id: 0,
        }
    }

    pub fn continuation(style: Style, hyperlink_id: u32) -> Self {
        Self {
            grapheme: GraphemeStr::empty(),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionHighlight {
    /// Toggle `Modifiers::REVERSE` on selected cells.
    ReverseVideo,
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
        self.clear_reuse();
    }

    pub fn clear_reuse(&mut self) {
        for cell in &mut self.cells {
            *cell = Cell::blank();
        }
        self.hyperlinks.clear();
        self.kitty_slots.clear();
    }

    pub fn fill_rect(&mut self, area: Rect, ch: char, style: Style) {
        let clip = area.intersect(self.bounds());
        let mut buf = [0u8; 4];
        let grapheme = ch.encode_utf8(&mut buf);
        for y in clip.y..clip.bottom() {
            for x in clip.x..clip.right() {
                self.set_cell(x, y, grapheme, 1, style, 0);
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
        self.set_cell_grapheme(
            x,
            y,
            GraphemeStr::from_str_slice(grapheme),
            width,
            style,
            hyperlink_id,
        );
    }

    fn set_cell_grapheme(
        &mut self,
        x: u16,
        y: u16,
        grapheme: GraphemeStr,
        width: u8,
        style: Style,
        hyperlink_id: u32,
    ) {
        if x >= self.width || y >= self.height {
            return;
        }
        let width = width.clamp(1, 2);

        if width == 2 && x + 1 >= self.width {
            self.clear_wide_overlap(x, y);
            let idx = self.idx(x, y);
            self.cells[idx] = Cell {
                grapheme: GraphemeStr::space(),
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
            grapheme,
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

    fn clear_wide_overlap(&mut self, x: u16, y: u16) {
        let idx = self.idx(x, y);
        let existing_width = self.cells[idx].width;
        if existing_width == 0 && x > 0 {
            let lead_idx = self.idx(x - 1, y);
            if self.cells[lead_idx].width == 2 {
                self.cells[lead_idx].grapheme = GraphemeStr::space();
                self.cells[lead_idx].width = 1;
            }
        } else if existing_width == 2 && x + 1 < self.width {
            let cont_idx = self.idx(x + 1, y);
            if self.cells[cont_idx].width == 0 {
                self.cells[cont_idx].grapheme = GraphemeStr::space();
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
        self.write_str_inner((x, y), max_right, text, style, hyperlink, true)
    }

    pub fn write_str_sanitized(
        &mut self,
        x: u16,
        y: u16,
        max_right: u16,
        text: &str,
        style: Style,
        hyperlink: Option<&str>,
    ) -> u16 {
        self.write_str_inner((x, y), max_right, text, style, hyperlink, false)
    }

    fn write_str_inner(
        &mut self,
        (x, y): (u16, u16),
        max_right: u16,
        text: &str,
        style: Style,
        hyperlink: Option<&str>,
        sanitize: bool,
    ) -> u16 {
        if y >= self.height || x >= max_right || x >= self.width || text.is_empty() {
            return x;
        }
        let limit = max_right.min(self.width);
        let link_id = hyperlink.map_or(0, |u| self.hyperlinks.intern(u));
        if text.as_bytes().iter().all(|&b| (0x20..=0x7E).contains(&b)) {
            let mut col = x;
            let avail = usize::from(limit - x);
            for &b in &text.as_bytes()[..text.len().min(avail)] {
                self.set_cell_grapheme(
                    col,
                    y,
                    GraphemeStr::from_ascii_byte(b),
                    1,
                    style,
                    link_id,
                );
                col += 1;
            }
            return col;
        }

        let sanitized = if sanitize {
            sanitize_untrusted(text, SanitizeMode::Multiline)
        } else {
            std::borrow::Cow::Borrowed(text)
        };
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
                col = self.write_str_sanitized(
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
        if from > 0 && self.cells[self.idx(from, y)].width == 0 {
            from -= 1;
        }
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
                    self.set_cell(x, y, " ", 1, style, link_id);
                    x += 1;
                } else if src.width == 2 {
                    if x + 1 < effective.right() {
                        self.set_cell(x, y, &src.grapheme, 2, style, link_id);
                        x += 2;
                    } else {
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

    fn row_slice(&self, y: u16) -> &[Cell] {
        let start = usize::from(y) * usize::from(self.width);
        &self.cells[start..start + usize::from(self.width)]
    }
}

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

#[derive(Clone, Debug, Default)]
pub struct DiffEmitter {
    opts: DiffOptions,
}

struct EmitState<'a, 'out> {
    out: &'out mut String,
    cursor_x: Option<u16>,
    cursor_y: Option<u16>,
    style: Style,
    active_link: Option<&'a str>,
    cap: ColorCapability,
    osc8_term: &'static str,
}

impl<'a, 'out> EmitState<'a, 'out> {
    fn new(out: &'out mut String, cap: ColorCapability, bel: bool) -> Self {
        Self {
            out,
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
        const MOD_SGR: [(Modifiers, u8, u8); 6] = [
            (Modifiers::ITALIC, 3, 23),
            (Modifiers::UNDERLINE, 4, 24),
            (Modifiers::BLINK, 5, 25),
            (Modifiers::REVERSE, 7, 27),
            (Modifiers::HIDDEN, 8, 28),
            (Modifiers::STRIKETHROUGH, 9, 29),
        ];

        let target = target.downgrade(self.cap);
        if target == self.style {
            return;
        }
        if target == Style::new() {
            self.out.push_str("\x1b[0m");
            self.style = target;
            return;
        }

        let old = self.style;
        let removed = old.modifiers.difference(target.modifiers);
        let added = target.modifiers.difference(old.modifiers);
        let mut started = false;
        let mut push_num = |out: &mut String, code: u8| {
            out.push_str(if started { ";" } else { "\x1b[" });
            started = true;
            let _ = write!(out, "{code}");
        };

        if removed.contains(Modifiers::BOLD) || removed.contains(Modifiers::DIM) {
            push_num(self.out, 22);
            // Re-enable whichever of bold/dim should remain on after 22 turns both off.
            if target.modifiers.contains(Modifiers::BOLD) {
                push_num(self.out, 1);
            }
            if target.modifiers.contains(Modifiers::DIM) {
                push_num(self.out, 2);
            }
        } else {
            if added.contains(Modifiers::BOLD) {
                push_num(self.out, 1);
            }
            if added.contains(Modifiers::DIM) {
                push_num(self.out, 2);
            }
        }
        for (flag, on_code, off_code) in MOD_SGR {
            if removed.contains(flag) {
                push_num(self.out, off_code);
            } else if added.contains(flag) {
                push_num(self.out, on_code);
            }
        }

        if old.fg != target.fg {
            write_sgr_color(self.out, &mut started, target.fg, false);
        }
        if old.bg != target.bg {
            write_sgr_color(self.out, &mut started, target.bg, true);
        }
        if started {
            self.out.push('m');
        }
        self.style = target;
    }

    fn finish(mut self) {
        self.close_link();
        self.reset_style();
    }
}

fn write_sgr_color(out: &mut String, started: &mut bool, color: Color, is_bg: bool) {
    out.push_str(if *started { ";" } else { "\x1b[" });
    *started = true;
    match color {
        Color::Default => out.push_str(if is_bg { "49" } else { "39" }),
        Color::Ansi16(idx) => {
            let base = match (is_bg, idx) {
                (false, 0..=7) => 30 + idx,
                (false, 8..=15) => 90 + (idx - 8),
                (true, 0..=7) => 40 + idx,
                (true, 8..=15) => 100 + (idx - 8),
                (false, _) => 39,
                (true, _) => 49,
            };
            let _ = write!(out, "{base}");
        }
        Color::Indexed256(idx) => {
            let _ = write!(out, "{};5;{idx}", if is_bg { 48 } else { 38 });
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, "{};2;{r};{g};{b}", if is_bg { 48 } else { 38 });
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
        let mut out = String::with_capacity(4096);
        self.emit_internal(prev, next, &mut out);
        out
    }

    pub fn emit_into(
        &self,
        prev: &CellBuffer,
        next: &CellBuffer,
        full_redraw: bool,
        out: &mut String,
    ) {
        out.clear();
        self.emit_append_into(prev, next, full_redraw, out);
    }

    pub fn emit_append_into(
        &self,
        prev: &CellBuffer,
        next: &CellBuffer,
        full_redraw: bool,
        out: &mut String,
    ) {
        let prev_opt = if full_redraw { None } else { Some(prev) };
        self.emit_internal(prev_opt, next, out);
    }

    fn emit_internal(&self, prev: Option<&CellBuffer>, next: &CellBuffer, out: &mut String) {
        let full_redraw = prev.is_none_or(|p| p.width != next.width || p.height != next.height);
        let prev_same_size = if full_redraw { None } else { prev };

        let kitty_redraw = self.needs_kitty_three_pass(prev_same_size, next, full_redraw);
        let mut st = EmitState::new(out, self.opts.color_cap, self.opts.osc8_bel_terminator);

        if kitty_redraw {
            let dirty_rows: Vec<bool> = (0..next.height)
                .map(|y| {
                    full_redraw
                        || self.row_covered_by_kitty(prev_same_size, next, y)
                        || self.row_differs(prev_same_size, next, y)
                })
                .collect();

            st.out.push_str(KITTY_DELETE_PLACEMENTS);
            for (y, &dirty) in dirty_rows.iter().enumerate() {
                if dirty {
                    st.move_to(0, y as u16);
                    st.reset_style();
                    st.out.push_str("\x1b[2K");
                }
            }

            for (y, &dirty) in dirty_rows.iter().enumerate() {
                if dirty {
                    self.emit_row(&mut st, None, next, y as u16, true);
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
            st.finish();
            return;
        }

        if full_redraw {
            st.out.push_str("\x1b[0m\x1b[2J");
        }

        for y in 0..next.height {
            self.emit_row(&mut st, prev_same_size, next, y, full_redraw);
        }

        st.finish();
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

    fn emit_row<'a, 'out>(
        &self,
        st: &mut EmitState<'a, 'out>,
        prev: Option<&CellBuffer>,
        next: &'a CellBuffer,
        y: u16,
        already_blank: bool,
    ) {
        let n_row = next.row_slice(y);
        let p_row = prev.map(|p| p.row_slice(y));
        let width = n_row.len();

        let clear_start = if self.opts.apple_terminal_safe_erase {
            let mut end = width;
            while end > 0 && n_row[end - 1].is_unstyled_default_blank() {
                end -= 1;
            }
            end
        } else {
            width
        };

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
        && a.fg == b.fg
        && a.bg == b.bg
        && a.modifiers == b.modifiers
        && a.grapheme == b.grapheme
        && ((a.hyperlink_id == 0 && b.hyperlink_id == 0)
            || p_buf.hyperlinks.get(a.hyperlink_id) == n_buf.hyperlinks.get(b.hyperlink_id))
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

        let mut frame2 = frame1.clone();
        frame2.clear();
        frame2.write_str(0, 0, 20, "Hello", Style::new().fg(Color::Rgb(58, 150, 221)), None);
        frame2.write_str(0, 1, 20, "OK", Style::new().bold(), None);

        let diff = emitter.emit(Some(&frame1), &frame2);
        assert!(!diff.contains("\x1b[2J"));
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
        buf.write_str(0, 0, 10, "a漢b", Style::new(), None);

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
        base.write_str(0, 0, 8, "漢字漢字", Style::new(), None);

        let mut overlay = CellBuffer::new(4, 1);
        overlay.write_str(0, 0, 4, "POP!", Style::new().bg(Color::Rgb(20, 20, 40)), None);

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
        assert_eq!(next_col, 7);
        assert_eq!(buf.get(0, 0).unwrap().grapheme, "h");
        assert_eq!(buf.get(1, 0).unwrap().grapheme, "i");
        assert_eq!(buf.get(2, 0).unwrap().grapheme, " ");
        assert_eq!(buf.get(5, 0).unwrap().grapheme, "o");
        assert_eq!(buf.get(6, 0).unwrap().grapheme, "k");

        let cluster = "a\u{0301}\u{093E}\u{093E}";
        assert_eq!(crate::text::grapheme_width(cluster), 3);
        let end_col = buf.write_str(0, 1, 20, cluster, Style::new(), None);
        assert_eq!(end_col, 3);
        assert_eq!(buf.get(0, 1).unwrap().grapheme, "a\u{0301}");
        assert_eq!(buf.get(1, 1).unwrap().grapheme, "\u{093E}");
        assert_eq!(buf.get(2, 1).unwrap().grapheme, "\u{093E}");
    }

    #[test]
    fn grapheme_str_clear_reuse_write_str_sanitized_and_emit_into_work() {
        let emitter = DiffEmitter::default();
        let mut prev = CellBuffer::new(16, 2);
        let mut next = CellBuffer::new(16, 2);
        next.write_str_sanitized(0, 0, 16, "Hello ASCII!", Style::new(), None);
        let long_zwj = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        assert!(long_zwj.len() > INLINE_GRAPHEME_CAP);
        next.write_str_sanitized(0, 1, 16, long_zwj, Style::new(), None);
        assert_eq!(next.get(0, 1).unwrap().grapheme.as_str(), long_zwj);

        let mut ansi_buf = String::new();
        emitter.emit_into(&prev, &next, true, &mut ansi_buf);
        assert_eq!(ansi_buf, emitter.emit(None, &next));

        prev.clear_reuse();
        prev.write_str(0, 0, 16, "Hello ASCII!", Style::new(), None);
        emitter.emit_into(&prev, &next, false, &mut ansi_buf);
        assert_eq!(ansi_buf, emitter.emit(Some(&prev), &next));
    }
}
