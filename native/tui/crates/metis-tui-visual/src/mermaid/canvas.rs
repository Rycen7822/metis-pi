use metis_tui_render::{display_width, grapheme_width};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CellRole {
    #[default]
    Space,
    Border,
    SubgraphBorder,
    Text,
    Edge,
    EdgeLabel,
    Title,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineStyle {
    #[default]
    Solid,
    Dashed,
    Thick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameStyle {
    pub rounded: bool,
    pub line: LineStyle,
    pub role: CellRole,
}

impl FrameStyle {
    pub const fn border(rounded: bool) -> Self {
        Self {
            rounded,
            line: LineStyle::Solid,
            role: CellRole::Border,
        }
    }

    pub const fn subgraph(line: LineStyle) -> Self {
        Self {
            rounded: false,
            line,
            role: CellRole::SubgraphBorder,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeShape {
    #[default]
    Rect,
    Rounded,
    Stadium,
    Subroutine,
    Cylinder,
    Circle,
    Diamond,
    Hexagon,
    Parallelogram,
    Asymmetric,
    StartEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrowHead {
    Up,
    Down,
    Left,
    Right,
    Circle,
    Cross,
    OpenUp,
    OpenDown,
    OpenLeft,
    OpenRight,
}

const DIR_UP: u8 = 1 << 0;
const DIR_RIGHT: u8 = 1 << 1;
const DIR_DOWN: u8 = 1 << 2;
const DIR_LEFT: u8 = 1 << 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellWidth {
    Continuation,
    Normal,
    WideLead,
}

impl CellWidth {
    const fn columns(self) -> usize {
        match self {
            Self::Continuation => 0,
            Self::Normal => 1,
            Self::WideLead => 2,
        }
    }
}

const CELL_GRAPHEME_INLINE_CAP: usize = 8;

#[derive(Clone, Debug)]
enum CellGrapheme {
    Inline { buf: [u8; CELL_GRAPHEME_INLINE_CAP], len: u8 },
    Heap(Box<str>),
}

impl CellGrapheme {
    const fn empty() -> Self {
        Self::Inline {
            buf: [0u8; CELL_GRAPHEME_INLINE_CAP],
            len: 0,
        }
    }

    const fn space() -> Self {
        let mut buf = [0u8; CELL_GRAPHEME_INLINE_CAP];
        buf[0] = b' ';
        Self::Inline { buf, len: 1 }
    }

    #[inline]
    fn from_char(ch: char) -> Self {
        let mut buf = [0u8; CELL_GRAPHEME_INLINE_CAP];
        let encoded = ch.encode_utf8(&mut buf);
        let len = encoded.len() as u8;
        Self::Inline { buf, len }
    }

    #[inline]
    fn from_str(s: &str) -> Self {
        let len = s.len();
        if len <= CELL_GRAPHEME_INLINE_CAP {
            let mut buf = [0u8; CELL_GRAPHEME_INLINE_CAP];
            buf[..len].copy_from_slice(s.as_bytes());
            Self::Inline { buf, len: len as u8 }
        } else {
            Self::Heap(Box::from(s))
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Inline { buf, len } => {
                let n = usize::from(*len).min(CELL_GRAPHEME_INLINE_CAP);
                std::str::from_utf8(&buf[..n]).unwrap_or("")
            }
            Self::Heap(s) => s,
        }
    }
}

#[derive(Clone, Debug)]
struct CanvasCell {
    grapheme: CellGrapheme,
    width: CellWidth,
    role: CellRole,
    line_mask: u8,
    line_style: LineStyle,
    rounded: bool,
}

impl Default for CanvasCell {
    fn default() -> Self {
        Self {
            grapheme: CellGrapheme::space(),
            width: CellWidth::Normal,
            role: CellRole::Space,
            line_mask: 0,
            line_style: LineStyle::Solid,
            rounded: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MermaidArt {
    pub width: usize,
    pub height: usize,
    pub plain: Vec<String>,
    pub styled: Vec<Vec<(String, CellRole)>>,
    pub warnings: Vec<String>,
    pub kind: super::DiagramKind,
}

#[derive(Clone, Debug)]
pub struct DiagramCanvas {
    width: usize,
    height: usize,
    use_ascii: bool,
    cells: Vec<CanvasCell>,
}

impl DiagramCanvas {
    pub fn new(width: usize, height: usize, use_ascii: bool) -> Self {
        Self {
            width,
            height,
            use_ascii,
            cells: vec![CanvasCell::default(); width * height],
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn use_ascii(&self) -> bool {
        self.use_ascii
    }

    pub fn ensure_size(&mut self, min_w: usize, min_h: usize) {
        let new_w = self.width.max(min_w);
        let new_h = self.height.max(min_h);
        if new_w == self.width && new_h == self.height {
            return;
        }
        let mut next = vec![CanvasCell::default(); new_w * new_h];
        for y in 0..self.height {
            for x in 0..self.width {
                next[y * new_w + x] = self.cells[y * self.width + x].clone();
            }
        }
        self.width = new_w;
        self.height = new_h;
        self.cells = next;
    }

    fn idx(&self, x: usize, y: usize) -> usize {
        y * self.width + x
    }

    fn clear_wide_overlap(&mut self, x: usize, y: usize) {
        if x >= self.width || y >= self.height {
            return;
        }
        let idx = self.idx(x, y);
        let w = self.cells[idx].width;
        if w == CellWidth::Continuation && x > 0 {
            let lead = self.idx(x - 1, y);
            if self.cells[lead].width == CellWidth::WideLead {
                self.cells[lead] = CanvasCell::default();
            }
        } else if w == CellWidth::WideLead && x + 1 < self.width {
            let cont = self.idx(x + 1, y);
            if self.cells[cont].width == CellWidth::Continuation {
                self.cells[cont] = CanvasCell::default();
            }
        }
    }

    pub fn set_char(&mut self, x: usize, y: usize, ch: char, role: CellRole) {
        self.ensure_size(x + 1, y + 1);
        self.clear_wide_overlap(x, y);
        let idx = self.idx(x, y);
        self.cells[idx] = CanvasCell {
            grapheme: CellGrapheme::from_char(ch),
            width: CellWidth::Normal,
            role,
            line_mask: char_to_mask(ch),
            line_style: LineStyle::Solid,
            rounded: matches!(ch, '╭' | '╮' | '╰' | '╯'),
        };
    }

    pub fn merge_line(&mut self, x: usize, y: usize, mask: u8, style: LineStyle, role: CellRole, rounded: bool) {
        self.ensure_size(x + 1, y + 1);
        let idx = self.idx(x, y);
        if matches!(self.cells[idx].role, CellRole::Text | CellRole::Title | CellRole::EdgeLabel)
            && role == CellRole::Edge
        {
            return;
        }
        if self.cells[idx].width != CellWidth::Normal {
            self.clear_wide_overlap(x, y);
        }
        let combined_mask = self.cells[idx].line_mask | mask;
        let effective_style = if self.cells[idx].line_mask != 0 && self.cells[idx].line_style == LineStyle::Solid {
            LineStyle::Solid
        } else {
            style
        };
        let keep_rounded = (self.cells[idx].rounded || rounded) && combined_mask.count_ones() <= 2;
        let ch = mask_to_char(combined_mask, effective_style, self.use_ascii, keep_rounded);
        let next_role = if self.cells[idx].role == CellRole::Border && role == CellRole::Edge {
            CellRole::Border
        } else {
            role
        };
        self.cells[idx] = CanvasCell {
            grapheme: CellGrapheme::from_char(ch),
            width: CellWidth::Normal,
            role: next_role,
            line_mask: combined_mask,
            line_style: effective_style,
            rounded: keep_rounded,
        };
    }

    /// Draw a horizontal segment from `x1` to `x2` (inclusive) at row `y`.
    pub fn draw_hline(&mut self, x1: usize, x2: usize, y: usize, style: LineStyle, role: CellRole) {
        let (lo, hi) = if x1 <= x2 { (x1, x2) } else { (x2, x1) };
        if lo == hi {
            self.merge_line(lo, y, DIR_LEFT | DIR_RIGHT, style, role, false);
            return;
        }
        for x in lo..=hi {
            let mut m = 0u8;
            if x > lo {
                m |= DIR_LEFT;
            }
            if x < hi {
                m |= DIR_RIGHT;
            }
            self.merge_line(x, y, m, style, role, false);
        }
    }

    /// Draw a vertical segment from `y1` to `y2` (inclusive) at column `x`.
    pub fn draw_vline(&mut self, x: usize, y1: usize, y2: usize, style: LineStyle, role: CellRole) {
        let (lo, hi) = if y1 <= y2 { (y1, y2) } else { (y2, y1) };
        if lo == hi {
            self.merge_line(x, lo, DIR_UP | DIR_DOWN, style, role, false);
            return;
        }
        for y in lo..=hi {
            let mut m = 0u8;
            if y > lo {
                m |= DIR_UP;
            }
            if y < hi {
                m |= DIR_DOWN;
            }
            self.merge_line(x, y, m, style, role, false);
        }
    }

    pub fn draw_polyline(
        &mut self,
        points: &[(usize, usize)],
        style: LineStyle,
        role: CellRole,
        start_arrow: Option<ArrowHead>,
        end_arrow: Option<ArrowHead>,
    ) {
        if points.len() < 2 {
            return;
        }
        for pair in points.windows(2) {
            let (x1, y1) = pair[0];
            let (x2, y2) = pair[1];
            if x1 == x2 && y1 == y2 {
                continue;
            }
            if y1 == y2 {
                self.draw_hline(x1, x2, y1, style, role);
            } else if x1 == x2 {
                self.draw_vline(x1, y1, y2, style, role);
            } else {
                self.draw_hline(x1, x2, y1, style, role);
                self.draw_vline(x2, y1, y2, style, role);
            }
        }
        if let Some(head) = start_arrow
            && let Some(&(sx, sy)) = points.first()
        {
            self.set_char(sx, sy, arrow_char(head, self.use_ascii), role);
        }
        if let Some(head) = end_arrow
            && let Some(&(ex, ey)) = points.last()
        {
            self.set_char(ex, ey, arrow_char(head, self.use_ascii), role);
        }
    }

    pub fn draw_text(&mut self, x: usize, y: usize, text: &str, role: CellRole) {
        let mut col = x;
        for g in text.graphemes(true) {
            let w = grapheme_width(g);
            if w == 0 {
                continue;
            }
            let cell_w = if w >= 2 { CellWidth::WideLead } else { CellWidth::Normal };
            let cols = cell_w.columns();
            self.ensure_size(col + cols, y + 1);
            self.clear_wide_overlap(col, y);
            if cell_w == CellWidth::WideLead {
                self.clear_wide_overlap(col + 1, y);
            }
            let idx = self.idx(col, y);
            self.cells[idx] = CanvasCell {
                grapheme: CellGrapheme::from_str(g),
                width: cell_w,
                role,
                line_mask: 0,
                line_style: LineStyle::Solid,
                rounded: false,
            };
            if cell_w == CellWidth::WideLead {
                let cont = self.idx(col + 1, y);
                self.cells[cont] = CanvasCell {
                    grapheme: CellGrapheme::empty(),
                    width: CellWidth::Continuation,
                    role,
                    line_mask: 0,
                    line_style: LineStyle::Solid,
                    rounded: false,
                };
            }
            col += cols;
        }
    }

    /// Draw text centered inside `[x, x + span_w)` at row `y`.
    pub fn draw_text_centered(&mut self, x: usize, y: usize, span_w: usize, text: &str, role: CellRole) {
        let w = display_width(text);
        let pad = span_w.saturating_sub(w) / 2;
        self.draw_text(x + pad, y, text, role);
    }

    /// Place an edge label near `(cx, cy)` without overwriting borders, arrowheads, or prior labels.
    pub fn draw_edge_label(&mut self, cx: usize, cy: usize, label: &str) {
        let clean = label.trim();
        if clean.is_empty() {
            return;
        }
        let w = display_width(clean);
        let half = w / 2;
        let base_x = cx.saturating_sub(half);
        let candidates: [(isize, isize); 7] = [(0, 0), (0, -1), (0, 1), (2, 0), (-2, 0), (0, -2), (0, 2)];
        for (dx, dy) in candidates {
            let tx = (base_x as isize + dx).max(0) as usize;
            let ty = (cy as isize + dy).max(0) as usize;
            if self.label_slot_clear(tx, ty, w) {
                self.draw_text(tx, ty, clean, CellRole::EdgeLabel);
                return;
            }
        }
        self.draw_text(base_x, cy, clean, CellRole::EdgeLabel);
    }

    fn label_slot_clear(&self, x: usize, y: usize, w: usize) -> bool {
        if y >= self.height {
            return true;
        }
        for col in x..x + w {
            if col >= self.width {
                continue;
            }
            let cell = &self.cells[self.idx(col, y)];
            if matches!(
                cell.role,
                CellRole::Border | CellRole::Text | CellRole::Title | CellRole::EdgeLabel
            ) {
                return false;
            }
            if matches!(
                cell.grapheme.as_str(),
                "►" | "◄" | "▲" | "▼" | ">" | "<" | "^" | "v"
            ) {
                return false;
            }
        }
        true
    }

    pub fn draw_frame(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        frame: FrameStyle,
        title: Option<&str>,
    ) {
        if w < 2 || h < 2 {
            return;
        }
        let FrameStyle { rounded, line: style, role } = frame;
        let x2 = x + w - 1;
        let y2 = y + h - 1;
        self.ensure_size(x2 + 1, y2 + 1);
        for col in (x + 1)..x2 {
            self.merge_line(col, y, DIR_LEFT | DIR_RIGHT, style, role, false);
            self.merge_line(col, y2, DIR_LEFT | DIR_RIGHT, style, role, false);
        }
        for row in (y + 1)..y2 {
            self.merge_line(x, row, DIR_UP | DIR_DOWN, style, role, false);
            self.merge_line(x2, row, DIR_UP | DIR_DOWN, style, role, false);
        }
        self.merge_line(x, y, DIR_RIGHT | DIR_DOWN, style, role, rounded);
        self.merge_line(x2, y, DIR_LEFT | DIR_DOWN, style, role, rounded);
        self.merge_line(x, y2, DIR_RIGHT | DIR_UP, style, role, rounded);
        self.merge_line(x2, y2, DIR_LEFT | DIR_UP, style, role, rounded);

        if let Some(t) = title
            && !t.is_empty()
            && w > 4
        {
            let title_text = format!(" {t} ");
            let tw = display_width(&title_text);
            if tw + 2 <= w {
                self.draw_text(x + 2, y, &title_text, CellRole::Title);
            }
        }
    }

    pub fn draw_node(&mut self, x: usize, y: usize, w: usize, h: usize, shape: NodeShape, lines: &[String]) {
        if w < 3 || h < 3 {
            return;
        }
        let x2 = x + w - 1;
        let y2 = y + h - 1;
        let mid_y = y + h / 2;
        let rounded = matches!(
            shape,
            NodeShape::StartEnd | NodeShape::Rounded | NodeShape::Circle | NodeShape::Stadium | NodeShape::Cylinder
        );
        self.draw_frame(x, y, w, h, FrameStyle::border(rounded), None);

        match shape {
            NodeShape::StartEnd => {
                let marker = if self.use_ascii { "(*)" } else { "◉" };
                self.draw_text_centered(x + 1, mid_y, w - 2, marker, CellRole::Title);
                return;
            }
            NodeShape::Rect | NodeShape::Rounded | NodeShape::Circle => {}
            NodeShape::Stadium => {
                self.set_char(x, mid_y, '(', CellRole::Border);
                self.set_char(x2, mid_y, ')', CellRole::Border);
            }
            NodeShape::Subroutine => {
                let (l, r) = if self.use_ascii { ('|', '|') } else { ('╟', '╢') };
                for row in (y + 1)..y2 {
                    self.set_char(x, row, l, CellRole::Border);
                    self.set_char(x2, row, r, CellRole::Border);
                }
            }
            NodeShape::Cylinder => {
                let (l, r) = if self.use_ascii { ('[', ']') } else { ('╞', '╡') };
                self.set_char(x, mid_y, l, CellRole::Border);
                self.set_char(x2, mid_y, r, CellRole::Border);
            }
            NodeShape::Diamond | NodeShape::Hexagon => {
                let (tl, tr, bl, br) = if self.use_ascii {
                    ('/', '\\', '\\', '/')
                } else {
                    ('╱', '╲', '╲', '╱')
                };
                self.set_char(x, y, tl, CellRole::Border);
                self.set_char(x2, y, tr, CellRole::Border);
                self.set_char(x, y2, bl, CellRole::Border);
                self.set_char(x2, y2, br, CellRole::Border);
                if shape == NodeShape::Diamond {
                    let (ml, mr) = if self.use_ascii { ('<', '>') } else { ('⟨', '⟩') };
                    self.set_char(x, mid_y, ml, CellRole::Border);
                    self.set_char(x2, mid_y, mr, CellRole::Border);
                }
            }
            NodeShape::Parallelogram => {
                let slash = if self.use_ascii { '/' } else { '╱' };
                self.set_char(x, y, slash, CellRole::Border);
                self.set_char(x2, y2, slash, CellRole::Border);
            }
            NodeShape::Asymmetric => {
                let flag = if self.use_ascii { '>' } else { '⟩' };
                self.set_char(x, mid_y, flag, CellRole::Border);
            }
        }

        let inner_h = h.saturating_sub(2);
        let start_y = y + 1 + inner_h.saturating_sub(lines.len()) / 2;
        for (i, line) in lines.iter().enumerate() {
            if start_y + i < y2 {
                self.draw_text_centered(x + 1, start_y + i, w - 2, line, CellRole::Text);
            }
        }
    }

    pub fn to_art(&self, kind: super::DiagramKind, warnings: Vec<String>) -> MermaidArt {
        let mut last_non_empty_row = None;
        for y in (0..self.height).rev() {
            let row = &self.cells[y * self.width..(y + 1) * self.width];
            if row
                .iter()
                .any(|c| c.width != CellWidth::Continuation && c.grapheme.as_str() != " ")
            {
                last_non_empty_row = Some(y);
                break;
            }
        }
        let Some(max_y) = last_non_empty_row else {
            return MermaidArt {
                width: 0,
                height: 0,
                plain: Vec::new(),
                styled: Vec::new(),
                warnings,
                kind,
            };
        };

        let mut plain = Vec::with_capacity(max_y + 1);
        let mut styled = Vec::with_capacity(max_y + 1);
        let mut max_w = 0usize;

        for y in 0..=max_y {
            let row = &self.cells[y * self.width..(y + 1) * self.width];
            let mut end_x = self.width;
            while end_x > 0 {
                let c = &row[end_x - 1];
                if c.width == CellWidth::Normal && c.grapheme.as_str() == " " {
                    end_x -= 1;
                } else {
                    break;
                }
            }
            let mut plain_line = String::new();
            let mut spans: Vec<(String, CellRole)> = Vec::new();
            let mut line_w = 0usize;
            for c in &row[..end_x] {
                if c.width == CellWidth::Continuation {
                    continue;
                }
                let g = c.grapheme.as_str();
                plain_line.push_str(g);
                line_w += c.width.columns();
                if let Some(last) = spans.last_mut()
                    && last.1 == c.role
                {
                    last.0.push_str(g);
                } else {
                    spans.push((g.to_string(), c.role));
                }
            }
            max_w = max_w.max(line_w);
            plain.push(plain_line);
            styled.push(spans);
        }

        MermaidArt {
            width: max_w,
            height: plain.len(),
            plain,
            styled,
            warnings,
            kind,
        }
    }
}

fn char_to_mask(ch: char) -> u8 {
    match ch {
        '─' | '┄' | '═' | '-' => DIR_LEFT | DIR_RIGHT,
        '│' | '┆' | '║' | '|' => DIR_UP | DIR_DOWN,
        '┌' | '╭' | '╔' => DIR_RIGHT | DIR_DOWN,
        '┐' | '╮' | '╗' => DIR_LEFT | DIR_DOWN,
        '└' | '╰' | '╚' => DIR_RIGHT | DIR_UP,
        '┘' | '╯' | '╝' => DIR_LEFT | DIR_UP,
        '├' | '╠' => DIR_UP | DIR_DOWN | DIR_RIGHT,
        '┤' | '╣' => DIR_UP | DIR_DOWN | DIR_LEFT,
        '┬' | '╦' => DIR_LEFT | DIR_RIGHT | DIR_DOWN,
        '┴' | '╩' => DIR_LEFT | DIR_RIGHT | DIR_UP,
        '┼' | '╬' | '+' => DIR_UP | DIR_RIGHT | DIR_DOWN | DIR_LEFT,
        _ => 0,
    }
}

fn mask_to_char(mask: u8, style: LineStyle, use_ascii: bool, rounded: bool) -> char {
    if use_ascii {
        return match mask {
            m if m == (DIR_LEFT | DIR_RIGHT) || m == DIR_LEFT || m == DIR_RIGHT => {
                if style == LineStyle::Dashed { '.' } else { '-' }
            }
            m if m == (DIR_UP | DIR_DOWN) || m == DIR_UP || m == DIR_DOWN => {
                if style == LineStyle::Dashed { ':' } else { '|' }
            }
            0 => ' ',
            _ => '+',
        };
    }
    match mask {
        0 => ' ',
        m if m == DIR_LEFT || m == DIR_RIGHT || m == (DIR_LEFT | DIR_RIGHT) => match style {
            LineStyle::Solid => '─',
            LineStyle::Dashed => '┄',
            LineStyle::Thick => '═',
        },
        m if m == DIR_UP || m == DIR_DOWN || m == (DIR_UP | DIR_DOWN) => match style {
            LineStyle::Solid => '│',
            LineStyle::Dashed => '┆',
            LineStyle::Thick => '║',
        },
        m if m == (DIR_RIGHT | DIR_DOWN) => {
            if rounded { '╭' } else if style == LineStyle::Thick { '╔' } else { '┌' }
        }
        m if m == (DIR_LEFT | DIR_DOWN) => {
            if rounded { '╮' } else if style == LineStyle::Thick { '╗' } else { '┐' }
        }
        m if m == (DIR_RIGHT | DIR_UP) => {
            if rounded { '╰' } else if style == LineStyle::Thick { '╚' } else { '└' }
        }
        m if m == (DIR_LEFT | DIR_UP) => {
            if rounded { '╯' } else if style == LineStyle::Thick { '╝' } else { '┘' }
        }
        m if m == (DIR_UP | DIR_DOWN | DIR_RIGHT) => '├',
        m if m == (DIR_UP | DIR_DOWN | DIR_LEFT) => '┤',
        m if m == (DIR_LEFT | DIR_RIGHT | DIR_DOWN) => '┬',
        m if m == (DIR_LEFT | DIR_RIGHT | DIR_UP) => '┴',
        _ => '┼',
    }
}

fn arrow_char(head: ArrowHead, use_ascii: bool) -> char {
    if use_ascii {
        return match head {
            ArrowHead::Up | ArrowHead::OpenUp => '^',
            ArrowHead::Down | ArrowHead::OpenDown => 'v',
            ArrowHead::Left | ArrowHead::OpenLeft => '<',
            ArrowHead::Right | ArrowHead::OpenRight => '>',
            ArrowHead::Circle => 'o',
            ArrowHead::Cross => 'x',
        };
    }
    match head {
        ArrowHead::Up => '▲',
        ArrowHead::Down => '▼',
        ArrowHead::Left => '◄',
        ArrowHead::Right => '►',
        ArrowHead::OpenUp => '△',
        ArrowHead::OpenDown => '▽',
        ArrowHead::OpenLeft => '◁',
        ArrowHead::OpenRight => '▷',
        ArrowHead::Circle => '○',
        ArrowHead::Cross => '×',
    }
}

/// Normalize a Mermaid label (strip quotes, convert `<br>` and `\n`, decode common entities).
pub fn normalize_label(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    let mut s = unquoted
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("<BR>", "\n")
        .replace("\\n", "\n")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("#quot;", "\"")
        .replace("#lt;", "<")
        .replace("#gt;", ">");
    if s.contains('\t') {
        s = s.replace('\t', " ");
    }
    let lines: Vec<String> = s
        .split('\n')
        .map(|l| l.trim().to_string())
        .collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}
