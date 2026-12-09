use crate::text::{display_width, grapheme_width, is_cjk_breakable, slice_by_column};
use crate::theme::Style;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledSpan {
    pub text: String,
    pub style: Style,
    pub hyperlink: Option<String>,
}

impl StyledSpan {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
            hyperlink: None,
        }
    }

    pub fn with_hyperlink(text: impl Into<String>, style: Style, url: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style,
            hyperlink: Some(url.into()),
        }
    }

    pub fn display_width(&self) -> usize {
        display_width(&self.text)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowBreakKind {
    /// Row wrapped visually within the same logical line (join without `\n`).
    SoftWrap,
    /// Row ended at an explicit logical newline (emit `\n`).
    HardNewline,
    /// Row ended at a structural block boundary (emit `\n` between blocks).
    BlockBoundary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopySpanKind {
    LogicalRange {
        text: String,
        byte_start: usize,
        byte_end: usize,
    },
    /// Literal copyable text (e.g. list marker, link text, rendered symbol).
    Literal(String),
    /// Inline separator (e.g. `\t` between GFM table cells) emitted ONLY when
    /// copyable content is selected on BOTH sides of it on the same row.
    /// Selecting a separator alone behaves like `Decoration` and yields `None`.
    Separator(String),
    /// Non-copyable chrome (borders, gutters, rails, margins, timestamps, hidden thinking).
    Decoration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopySpan {
    pub col_start: usize,
    pub col_end: usize,
    pub kind: CopySpanKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TableRowCopyMeta {
    pub is_continuation: bool,
    pub header_delimiters: Vec<&'static str>,
    pub cell_bridges: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledRow {
    pub cells: Vec<StyledSpan>,
    pub copy_spans: Vec<CopySpan>,
    pub line_break: RowBreakKind,
    /// Whitespace consumed at the end of this row when `line_break == SoftWrap`.
    /// Reinserted only when selection continues onto the next row.
    pub soft_wrap_bridge: String,
    pub table_row: Option<Box<TableRowCopyMeta>>,
}

impl StyledRow {
    pub fn decoration(cells: Vec<StyledSpan>, line_break: RowBreakKind) -> Self {
        let width: usize = cells.iter().map(StyledSpan::display_width).sum();
        let copy_spans = if width > 0 {
            vec![CopySpan {
                col_start: 0,
                col_end: width,
                kind: CopySpanKind::Decoration,
            }]
        } else {
            Vec::new()
        };
        Self {
            cells,
            copy_spans,
            line_break,
            soft_wrap_bridge: String::new(),
            table_row: None,
        }
    }

    pub fn empty_logical(line_break: RowBreakKind) -> Self {
        Self {
            cells: Vec::new(),
            copy_spans: vec![CopySpan {
                col_start: 0,
                col_end: 0,
                kind: CopySpanKind::LogicalRange {
                    text: String::new(),
                    byte_start: 0,
                    byte_end: 0,
                },
            }],
            line_break,
            soft_wrap_bridge: String::new(),
            table_row: None,
        }
    }

    pub fn from_parts(parts: Vec<(StyledSpan, CopySpanKind)>, line_break: RowBreakKind) -> Self {
        let mut cells = Vec::with_capacity(parts.len());
        let mut copy_spans = Vec::with_capacity(parts.len());
        let mut col = 0;
        push_segments(parts.into_iter(), &mut cells, &mut copy_spans, &mut col);
        Self {
            cells,
            copy_spans,
            line_break,
            soft_wrap_bridge: String::new(),
            table_row: None,
        }
    }

    pub fn display_width(&self) -> usize {
        self.cells.iter().map(StyledSpan::display_width).sum()
    }

    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for span in &self.cells {
            out.push_str(&span.text);
        }
        out
    }

    /// Prepend decorative or copyable prefix spans to this row, shifting existing `copy_spans`.
    pub fn prepend(&mut self, prefixes: &[(StyledSpan, CopySpanKind)]) {
        if prefixes.is_empty() {
            return;
        }
        let orig_cells = self.cells.len();
        let orig_copy = self.copy_spans.len();
        let extra_cells = prefixes.iter().filter(|(s, _)| !s.text.is_empty()).count();
        self.cells.reserve(extra_cells);
        self.copy_spans.reserve(prefixes.len());

        let mut shift = 0usize;
        for (span, kind) in prefixes {
            let w = span.display_width();
            self.copy_spans.push(CopySpan {
                col_start: shift,
                col_end: shift + w,
                kind: kind.clone(),
            });
            shift += w;
            if !span.text.is_empty() {
                self.cells.push(span.clone());
            }
        }
        for cs in &mut self.copy_spans[..orig_copy] {
            cs.col_start += shift;
            cs.col_end += shift;
        }
        let added_cells = self.cells.len() - orig_cells;
        self.cells.rotate_right(added_cells);
        self.copy_spans.rotate_right(prefixes.len());
    }

    pub fn append(&mut self, suffixes: &[(StyledSpan, CopySpanKind)]) {
        let mut col = self.display_width();
        push_segments(suffixes.iter().cloned(), &mut self.cells, &mut self.copy_spans, &mut col);
    }
}

fn push_segments(
    parts: impl Iterator<Item = (StyledSpan, CopySpanKind)>,
    cells: &mut Vec<StyledSpan>,
    copy_spans: &mut Vec<CopySpan>,
    col: &mut usize,
) {
    for (span, kind) in parts {
        let w = span.display_width();
        copy_spans.push(CopySpan {
            col_start: *col,
            col_end: *col + w,
            kind,
        });
        *col += w;
        if !span.text.is_empty() {
            cells.push(span);
        }
    }
}

/// Clip a sequence of styled spans to `max_width` terminal columns without splitting graphemes.
pub fn clip_styled_spans(spans: &[StyledSpan], max_width: usize) -> Vec<StyledSpan> {
    let mut out = Vec::with_capacity(spans.len());
    let mut remaining = max_width;
    for span in spans {
        if remaining == 0 {
            break;
        }
        let w = span.display_width();
        if w <= remaining {
            out.push(span.clone());
            remaining -= w;
        } else {
            let clipped = crate::text::truncate_to_width(&span.text, remaining, "");
            if !clipped.is_empty() {
                out.push(StyledSpan {
                    text: clipped,
                    style: span.style,
                    hyperlink: span.hyperlink.clone(),
                });
            }
            break;
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrapInputSpan {
    pub span: StyledSpan,
    pub is_decoration: bool,
    /// Optional explicit logical byte start offset for `LogicalRange` provenance.
    pub source_offset: Option<usize>,
}

impl WrapInputSpan {
    pub fn content(text: impl Into<String>, style: Style) -> Self {
        Self {
            span: StyledSpan::new(text, style),
            is_decoration: false,
            source_offset: None,
        }
    }

    pub fn link(text: impl Into<String>, style: Style, url: impl Into<String>) -> Self {
        Self {
            span: StyledSpan::with_hyperlink(text, style, url),
            is_decoration: false,
            source_offset: None,
        }
    }

    pub fn decoration(text: impl Into<String>, style: Style) -> Self {
        Self {
            span: StyledSpan::new(text, style),
            is_decoration: true,
            source_offset: None,
        }
    }

    pub fn with_source_offset(mut self, offset: usize) -> Self {
        self.source_offset = Some(offset);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrapOptions {
    pub first_prefix: Vec<(StyledSpan, CopySpanKind)>,
    pub continuation_prefix: Vec<(StyledSpan, CopySpanKind)>,
    pub final_break: RowBreakKind,
    /// When `true` (code/diff lines), wrap strictly by column width without
    /// collapsing whitespace or word-trimming leading indentation.
    pub preserve_whitespace: bool,
}

impl Default for WrapOptions {
    fn default() -> Self {
        Self {
            first_prefix: Vec::new(),
            continuation_prefix: Vec::new(),
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: false,
        }
    }
}

#[derive(Clone, Copy)]
struct Atom<'a> {
    grapheme: &'a str,
    width: usize,
    style: Style,
    hyperlink: Option<&'a str>,
    is_decoration: bool,
    byte_start: usize,
    byte_end: usize,
}

struct Token {
    range: std::ops::Range<usize>,
    width: usize,
    is_space: bool,
}

struct RowAccumulator<'a, 'o> {
    opts: &'o WrapOptions,
    first_avail: usize,
    cont_avail: usize,
    rows: Vec<StyledRow>,
    cur: Vec<Atom<'a>>,
    cur_w: usize,
    is_first: bool,
}

impl<'a, 'o> RowAccumulator<'a, 'o> {
    fn new(max_width: usize, opts: &'o WrapOptions) -> Self {
        Self {
            opts,
            first_avail: max_width.saturating_sub(prefix_width(&opts.first_prefix)).max(1),
            cont_avail: max_width.saturating_sub(prefix_width(&opts.continuation_prefix)).max(1),
            rows: Vec::new(),
            cur: Vec::new(),
            cur_w: 0,
            is_first: true,
        }
    }

    fn avail(&self) -> usize {
        if self.is_first { self.first_avail } else { self.cont_avail }
    }

    fn flush(&mut self, line_break: RowBreakKind, bridge: String) {
        let mut row = build_row_from_atoms(&self.cur, line_break, bridge);
        row.prepend(if self.is_first {
            &self.opts.first_prefix
        } else {
            &self.opts.continuation_prefix
        });
        self.rows.push(row);
        self.cur.clear();
        self.cur_w = 0;
        self.is_first = false;
    }

    fn push_atom(&mut self, atom: Atom<'a>) {
        if self.cur_w > 0 && self.cur_w + atom.width > self.avail() {
            self.flush(RowBreakKind::SoftWrap, String::new());
        }
        self.cur_w += atom.width;
        self.cur.push(atom);
    }
}

/// Wrap styled spans into `Vec<StyledRow>` within `max_width` terminal columns,
/// preserving styles, OSC 8 hyperlinks, CJK break rules, grapheme boundaries,
/// and exact `CopySpan` provenance.
pub fn wrap_spans(spans: &[WrapInputSpan], max_width: usize, opts: &WrapOptions) -> Vec<StyledRow> {
    let max_width = max_width.max(1);
    let mut rows = if !spans.iter().any(|s| s.span.text.contains('\n')) {
        if opts.preserve_whitespace {
            wrap_preformatted_line(spans, max_width, opts, opts.final_break)
        } else {
            wrap_prose_line(spans, max_width, opts, opts.final_break)
        }
    } else {
        let logical_lines = split_input_by_newlines(spans);
        let mut out = Vec::with_capacity(logical_lines.len());
        let total_lines = logical_lines.len();

        for (line_idx, line_spans) in logical_lines.into_iter().enumerate() {
            let is_last_line = line_idx + 1 == total_lines;
            let line_end_break = if is_last_line {
                opts.final_break
            } else {
                RowBreakKind::HardNewline
            };

            let mut line_rows = if opts.preserve_whitespace {
                wrap_preformatted_line(&line_spans, max_width, opts, line_end_break)
            } else {
                wrap_prose_line(&line_spans, max_width, opts, line_end_break)
            };
            out.append(&mut line_rows);
        }
        out
    };

    if rows.is_empty() {
        let mut row = StyledRow::empty_logical(opts.final_break);
        row.prepend(&opts.first_prefix);
        rows.push(row);
    }

    rows
}

fn split_input_by_newlines(spans: &[WrapInputSpan]) -> Vec<Vec<WrapInputSpan>> {
    let mut lines: Vec<Vec<WrapInputSpan>> = vec![Vec::new()];
    for item in spans {
        if !item.span.text.contains('\n') {
            lines.last_mut().unwrap().push(item.clone());
            continue;
        }
        let mut offset = item.source_offset.unwrap_or(0);
        for (part_idx, part) in item.span.text.split('\n').enumerate() {
            if part_idx > 0 {
                lines.push(Vec::new());
            }
            if !part.is_empty() {
                lines.last_mut().unwrap().push(WrapInputSpan {
                    span: StyledSpan {
                        text: part.to_string(),
                        style: item.span.style,
                        hyperlink: item.span.hyperlink.clone(),
                    },
                    is_decoration: item.is_decoration,
                    source_offset: item.source_offset.map(|_| offset),
                });
            }
            offset += part.len() + 1;
        }
    }
    lines
}

fn spans_to_atoms(spans: &[WrapInputSpan]) -> Vec<Atom<'_>> {
    let total_bytes: usize = spans.iter().map(|s| s.span.text.len()).sum();
    let mut atoms = Vec::with_capacity(total_bytes);
    let mut synthetic_offset = 0usize;
    for item in spans {
        let mut offset = item.source_offset.unwrap_or(synthetic_offset);
        let hyperlink = item.span.hyperlink.as_deref();
        let text = item.span.text.as_str();
        if text.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
            for idx in 0..text.len() {
                atoms.push(Atom {
                    grapheme: &text[idx..idx + 1],
                    width: 1,
                    style: item.span.style,
                    hyperlink,
                    is_decoration: item.is_decoration,
                    byte_start: offset,
                    byte_end: offset + 1,
                });
                offset += 1;
            }
        } else {
            for g in text.graphemes(true) {
                let len = g.len();
                atoms.push(Atom {
                    grapheme: g,
                    width: grapheme_width(g),
                    style: item.span.style,
                    hyperlink,
                    is_decoration: item.is_decoration,
                    byte_start: offset,
                    byte_end: offset + len,
                });
                offset += len;
            }
        }
        synthetic_offset = offset;
    }
    atoms
}

fn prefix_width(prefix: &[(StyledSpan, CopySpanKind)]) -> usize {
    prefix.iter().map(|(s, _)| s.display_width()).sum()
}

fn empty_prefixed_row(opts: &WrapOptions, end_break: RowBreakKind) -> Vec<StyledRow> {
    let mut row = StyledRow::empty_logical(end_break);
    row.prepend(&opts.first_prefix);
    vec![row]
}

fn wrap_preformatted_line(
    line_spans: &[WrapInputSpan],
    max_width: usize,
    opts: &WrapOptions,
    end_break: RowBreakKind,
) -> Vec<StyledRow> {
    let atoms = spans_to_atoms(line_spans);
    if atoms.is_empty() {
        return empty_prefixed_row(opts, end_break);
    }
    let mut acc = RowAccumulator::new(max_width, opts);
    for atom in atoms {
        acc.push_atom(atom);
    }
    acc.flush(end_break, String::new());
    acc.rows
}

fn wrap_prose_line(
    line_spans: &[WrapInputSpan],
    max_width: usize,
    opts: &WrapOptions,
    end_break: RowBreakKind,
) -> Vec<StyledRow> {
    let atoms = spans_to_atoms(line_spans);
    if atoms.is_empty() {
        return empty_prefixed_row(opts, end_break);
    }

    let tokens = tokenize_atoms(&atoms);
    let mut acc = RowAccumulator::new(max_width, opts);

    for token in tokens {
        let avail = acc.avail();
        let slice = &atoms[token.range];

        if !token.is_space && token.width > avail {
            if !acc.cur.is_empty() {
                let bridge = pop_trailing_spaces(&mut acc.cur, &mut acc.cur_w);
                acc.flush(RowBreakKind::SoftWrap, bridge);
            }
            for &atom in slice {
                acc.push_atom(atom);
            }
            continue;
        }

        if acc.cur_w > 0 && acc.cur_w + token.width > avail {
            let mut bridge = pop_trailing_spaces(&mut acc.cur, &mut acc.cur_w);
            if token.is_space {
                for a in slice {
                    bridge.push_str(a.grapheme);
                }
                acc.flush(RowBreakKind::SoftWrap, bridge);
                continue;
            }
            acc.flush(RowBreakKind::SoftWrap, bridge);
            acc.cur_w = token.width;
            acc.cur.extend_from_slice(slice);
            continue;
        }

        acc.cur_w += token.width;
        acc.cur.extend_from_slice(slice);
    }

    if !acc.cur.is_empty() || acc.rows.is_empty() {
        acc.flush(end_break, String::new());
    } else if let Some(last) = acc.rows.last_mut() {
        last.line_break = end_break;
        last.soft_wrap_bridge.clear();
    }
    acc.rows
}

fn pop_trailing_spaces(atoms: &mut Vec<Atom<'_>>, cur_w: &mut usize) -> String {
    let mut count = 0usize;
    while let Some(last) = atoms.last() {
        if !last.is_decoration && last.grapheme == " " {
            let a = atoms.pop().unwrap();
            *cur_w = cur_w.saturating_sub(a.width);
            count += 1;
        } else {
            break;
        }
    }
    " ".repeat(count)
}

fn is_cjk_no_line_start(cluster: &str) -> bool {
    let Some(ch) = cluster.chars().next() else {
        return false;
    };
    matches!(
        ch,
        '、' | '。'
            | '，'
            | '；'
            | '：'
            | '？'
            | '！'
            | '）'
            | '】'
            | '》'
            | '」'
            | '』'
            | '〉'
            | '〕'
            | '］'
            | '｝'
            | '”'
            | '’'
            | '…'
            | '—'
            | '·'
            | '％'
    )
}

fn tokenize_atoms(atoms: &[Atom<'_>]) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut cur_start = 0usize;
    let mut cur_w = 0usize;
    let mut cur_space: Option<bool> = None;

    for (idx, atom) in atoms.iter().enumerate() {
        let is_space = atom.grapheme == " ";
        if !is_space && is_cjk_no_line_start(atom.grapheme) {
            if idx == cur_start
                && let Some(prev) = tokens.last_mut()
                && !prev.is_space
            {
                prev.range.end = idx + 1;
                prev.width += atom.width;
                cur_start = idx + 1;
                cur_w = 0;
                cur_space = None;
                continue;
            }
            if cur_space == Some(false) && idx > cur_start {
                tokens.push(Token {
                    range: cur_start..idx + 1,
                    width: cur_w + atom.width,
                    is_space: false,
                });
                cur_start = idx + 1;
                cur_w = 0;
                cur_space = None;
                continue;
            }
        }
        if !is_space && is_cjk_breakable(atom.grapheme) {
            if idx > cur_start {
                tokens.push(Token {
                    range: cur_start..idx,
                    width: cur_w,
                    is_space: cur_space.unwrap_or(false),
                });
            }
            tokens.push(Token {
                range: idx..idx + 1,
                width: atom.width,
                is_space: false,
            });
            cur_start = idx + 1;
            cur_w = 0;
            cur_space = None;
            continue;
        }
        if cur_space.is_some_and(|s| s != is_space) && idx > cur_start {
            tokens.push(Token {
                range: cur_start..idx,
                width: cur_w,
                is_space: cur_space.unwrap_or(false),
            });
            cur_start = idx;
            cur_w = 0;
        }
        cur_space = Some(is_space);
        cur_w += atom.width;
    }
    if atoms.len() > cur_start {
        tokens.push(Token {
            range: cur_start..atoms.len(),
            width: cur_w,
            is_space: cur_space.unwrap_or(false),
        });
    }
    tokens
}

fn build_row_from_atoms(atoms: &[Atom<'_>], line_break: RowBreakKind, soft_wrap_bridge: String) -> StyledRow {
    let mut cells: Vec<StyledSpan> = Vec::new();
    let mut copy_spans: Vec<CopySpan> = Vec::new();

    let mut i = 0usize;
    while i < atoms.len() {
        let style = atoms[i].style;
        let hyperlink = atoms[i].hyperlink;
        let mut byte_len = atoms[i].grapheme.len();
        let mut j = i + 1;
        while j < atoms.len() && atoms[j].style == style && atoms[j].hyperlink == hyperlink {
            byte_len += atoms[j].grapheme.len();
            j += 1;
        }
        let mut text = String::with_capacity(byte_len);
        for a in &atoms[i..j] {
            text.push_str(a.grapheme);
        }
        cells.push(StyledSpan {
            text,
            style,
            hyperlink: hyperlink.map(str::to_string),
        });
        i = j;
    }

    let mut col = 0usize;
    let mut i = 0usize;
    while i < atoms.len() {
        let col_start = col;
        if atoms[i].is_decoration {
            while i < atoms.len() && atoms[i].is_decoration {
                col += atoms[i].width;
                i += 1;
            }
            copy_spans.push(CopySpan {
                col_start,
                col_end: col,
                kind: CopySpanKind::Decoration,
            });
        } else {
            let start_idx = i;
            let byte_start = atoms[i].byte_start;
            let mut byte_len = 0usize;
            let mut byte_end = byte_start;
            while i < atoms.len() && !atoms[i].is_decoration {
                col += atoms[i].width;
                byte_len += atoms[i].grapheme.len();
                byte_end = atoms[i].byte_end;
                i += 1;
            }
            let mut text = String::with_capacity(byte_len);
            for a in &atoms[start_idx..i] {
                text.push_str(a.grapheme);
            }
            copy_spans.push(CopySpan {
                col_start,
                col_end: col,
                kind: CopySpanKind::LogicalRange {
                    text,
                    byte_start,
                    byte_end,
                },
            });
        }
    }

    StyledRow {
        cells,
        copy_spans,
        line_break,
        soft_wrap_bridge,
        table_row: None,
    }
}

/// A terminal-cell coordinate `(row, col)` in rendered `StyledRow` space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SelectionPoint {
    pub row: usize,
    pub col: usize,
}

/// A half-open visual selection range `[start, end)` over `&[StyledRow]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SelectionRange {
    pub start: SelectionPoint,
    pub end: SelectionPoint,
}

impl SelectionRange {
    pub const fn new(start_row: usize, start_col: usize, end_row: usize, end_col: usize) -> Self {
        Self {
            start: SelectionPoint {
                row: start_row,
                col: start_col,
            },
            end: SelectionPoint {
                row: end_row,
                col: end_col,
            },
        }
    }

    /// Return `(min_point, max_point)` normalized so `start <= end`.
    pub fn normalized(self) -> (SelectionPoint, SelectionPoint) {
        if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    /// Return the selected column bounds `[col_start, col_end)` for `row`, or `None` if outside.
    pub fn columns_for_row(self, row: usize) -> Option<(usize, usize)> {
        let (start, end) = self.normalized();
        if row < start.row || row > end.row {
            return None;
        }
        if start.row == end.row {
            return (start.col < end.col).then_some((start.col, end.col));
        }
        if row == start.row {
            Some((start.col, usize::MAX))
        } else if row == end.row {
            (end.col > 0).then_some((0, end.col))
        } else {
            Some((0, usize::MAX))
        }
    }
}

#[derive(Clone, Debug)]
enum PendingBreak<'a> {
    Soft(&'a str),
    Hard(usize),
}

/// Extracts exact logical text from rendered `&[StyledRow]` using copy provenance.
///
/// Contract (aligned with `src/selection-copy/`):
/// - Joins `RowBreakKind::SoftWrap` rows without inserting `\n` (restoring any
///   wrapper-consumed whitespace via `soft_wrap_bridge`).
/// - Preserves `RowBreakKind::HardNewline`, blank logical lines, and code indentation.
/// - Skips all `CopySpanKind::Decoration` spans (borders, rails, diff gutters,
///   margins, timestamps, hidden thinking).
/// - Returns `None` when the selection is empty or covers ONLY decorations.
pub struct SelectionExtractor;

impl SelectionExtractor {
    pub fn extract(rows: &[StyledRow], range: SelectionRange) -> Option<String> {
        if rows.is_empty() {
            return None;
        }
        let (start, end) = range.normalized();
        if start.row >= rows.len() || start == end {
            return None;
        }
        let last_row = end.row.min(rows.len() - 1);

        let mut out = String::new();
        let mut has_copyable = false;
        let mut pending: Option<PendingBreak<'_>> = None;
        let mut table_rows: Vec<LogicalTableRow> = Vec::new();

        for (row_idx, row) in rows.iter().enumerate().take(last_row + 1).skip(start.row) {
            let Some((sel_start, sel_end)) = range.columns_for_row(row_idx) else {
                continue;
            };

            if let Some(meta) = row.table_row.as_deref() {
                if !meta.header_delimiters.is_empty() && !table_rows.is_empty() {
                    flush_table_rows(&mut table_rows, &mut out, &mut has_copyable, &mut pending);
                }
                push_table_visual_row(&mut table_rows, row, meta, sel_start, sel_end);
                continue;
            }

            let (row_text, had_empty_logical) = extract_row_slice(row, sel_start, sel_end);

            if !table_rows.is_empty() {
                if row_text.is_empty() && !had_empty_logical {
                    if row.line_break == RowBreakKind::BlockBoundary {
                        flush_table_rows(&mut table_rows, &mut out, &mut has_copyable, &mut pending);
                    }
                    continue;
                }
                flush_table_rows(&mut table_rows, &mut out, &mut has_copyable, &mut pending);
            }

            if !row_text.is_empty() {
                let next_break = match row.line_break {
                    RowBreakKind::SoftWrap => PendingBreak::Soft(&row.soft_wrap_bridge),
                    RowBreakKind::HardNewline | RowBreakKind::BlockBoundary => PendingBreak::Hard(1),
                };
                push_copy_segment(&mut out, &mut has_copyable, &mut pending, &row_text, next_break);
            } else if had_empty_logical && has_copyable {
                pending = match pending {
                    Some(PendingBreak::Hard(n)) => Some(PendingBreak::Hard(n + 1)),
                    Some(PendingBreak::Soft(_)) | None => Some(PendingBreak::Hard(1)),
                };
            } else if has_copyable && matches!(pending, Some(PendingBreak::Soft(_))) {
                pending = Some(PendingBreak::Hard(1));
            }
        }

        flush_table_rows(&mut table_rows, &mut out, &mut has_copyable, &mut pending);

        (has_copyable && !out.is_empty()).then_some(out)
    }
}

struct LogicalTableRow {
    header_delimiters: Vec<&'static str>,
    cells: Vec<Option<String>>,
    pending_bridges: Vec<String>,
}

fn push_copy_segment<'a>(
    out: &mut String,
    has_copyable: &mut bool,
    pending: &mut Option<PendingBreak<'a>>,
    text: &str,
    next_break: PendingBreak<'a>,
) {
    if *has_copyable
        && let Some(brk) = pending.take()
    {
        match brk {
            PendingBreak::Soft(bridge) => out.push_str(bridge),
            PendingBreak::Hard(count) => out.extend(std::iter::repeat_n('\n', count)),
        }
    }
    out.push_str(text);
    *has_copyable = true;
    *pending = Some(next_break);
}

fn slice_copy_span(span: &CopySpan, s: &str, sel_start: usize, sel_end: usize) -> Option<String> {
    let from = span.col_start.max(sel_start);
    let to = span.col_end.min(sel_end);
    if to <= from {
        return None;
    }
    let piece = if from == span.col_start && to == span.col_end {
        s.to_string()
    } else {
        slice_by_column(s, from - span.col_start, to - from, false).0
    };
    (!piece.is_empty()).then_some(piece)
}

fn push_table_visual_row(
    table_rows: &mut Vec<LogicalTableRow>,
    row: &StyledRow,
    meta: &TableRowCopyMeta,
    sel_start: usize,
    sel_end: usize,
) {
    let num_cols = meta.cell_bridges.len().max(1);
    let mut pieces: Vec<Option<String>> = vec![None; num_cols];
    let mut col_idx = 0usize;
    for span in &row.copy_spans {
        match &span.kind {
            CopySpanKind::Decoration => continue,
            CopySpanKind::Separator(_) => col_idx = (col_idx + 1).min(num_cols - 1),
            CopySpanKind::LogicalRange { text: s, .. } | CopySpanKind::Literal(s) => {
                if let Some(piece) = slice_copy_span(span, s, sel_start, sel_end) {
                    pieces[col_idx].get_or_insert_with(String::new).push_str(&piece);
                }
            }
        }
    }

    if meta.is_continuation
        && let Some(cur) = table_rows.last_mut()
        && cur.cells.len() == num_cols
    {
        for ((cell, pending_bridge), (piece, meta_bridge)) in cur
            .cells
            .iter_mut()
            .zip(cur.pending_bridges.iter_mut())
            .zip(pieces.iter().zip(meta.cell_bridges.iter()))
        {
            if let Some(piece) = piece.as_deref() {
                match cell {
                    Some(existing) => {
                        existing.push_str(pending_bridge);
                        existing.push_str(piece);
                    }
                    slot => *slot = Some(piece.to_string()),
                }
            }
            pending_bridge.clone_from(meta_bridge);
        }
        return;
    }

    table_rows.push(LogicalTableRow {
        header_delimiters: meta.header_delimiters.clone(),
        cells: pieces,
        pending_bridges: meta.cell_bridges.clone(),
    });
}

fn flush_table_rows<'a>(
    table_rows: &mut Vec<LogicalTableRow>,
    out: &mut String,
    has_copyable: &mut bool,
    pending: &mut Option<PendingBreak<'a>>,
) {
    if table_rows.is_empty() {
        return;
    }
    let rows = std::mem::take(table_rows);
    let active: Vec<&LogicalTableRow> = rows.iter().filter(|r| r.cells.iter().any(Option::is_some)).collect();
    let Some(min_col) = active
        .iter()
        .flat_map(|r| r.cells.iter().enumerate().filter_map(|(i, c)| c.is_some().then_some(i)))
        .min()
    else {
        return;
    };
    let max_col = active
        .iter()
        .flat_map(|r| r.cells.iter().enumerate().filter_map(|(i, c)| c.is_some().then_some(i)))
        .max()
        .unwrap_or(min_col);

    let formatted = if active.len() == 1 && min_col == max_col {
        active[0].cells[min_col].clone().unwrap_or_default()
    } else {
        let mut lines = Vec::with_capacity(active.len() + 1);
        for (idx, row) in active.iter().enumerate() {
            lines.push(format_md_row((min_col..=max_col).map(|col| {
                escape_md_table_cell(row.cells.get(col).and_then(Option::as_deref).unwrap_or(""))
            })));
            if idx == 0 && active.len() > 1 && !row.header_delimiters.is_empty() {
                lines.push(format_md_row(
                    (min_col..=max_col).map(|col| row.header_delimiters.get(col).copied().unwrap_or("---").to_string()),
                ));
            }
        }
        lines.join("\n")
    };

    if !formatted.is_empty() {
        push_copy_segment(out, has_copyable, pending, &formatted, PendingBreak::Hard(1));
    }
}

fn format_md_row(cells: impl Iterator<Item = String>) -> String {
    let mut line = String::from("|");
    for cell in cells {
        if cell.is_empty() {
            line.push_str(" |");
        } else {
            line.push(' ');
            line.push_str(&cell);
            line.push_str(" |");
        }
    }
    line
}

fn escape_md_table_cell(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            '|' => out.push_str("\\|"),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn extract_row_slice(row: &StyledRow, sel_start: usize, sel_end: usize) -> (String, bool) {
    let mut text = String::new();
    let mut had_empty_logical = false;
    let mut pending_sep: Option<&str> = None;

    for span in &row.copy_spans {
        match &span.kind {
            CopySpanKind::Decoration => continue,
            CopySpanKind::Separator(sep) => {
                if span.col_end.min(sel_end) > span.col_start.max(sel_start) && !text.is_empty() {
                    pending_sep = Some(sep.as_str());
                }
            }
            CopySpanKind::LogicalRange { text: s, .. } | CopySpanKind::Literal(s) => {
                if span.col_start == span.col_end && s.is_empty() {
                    if span.col_start >= sel_start && span.col_start <= sel_end {
                        had_empty_logical = true;
                    }
                    continue;
                }
                if let Some(piece) = slice_copy_span(span, s, sel_start, sel_end) {
                    if let Some(sep) = pending_sep.take() {
                        text.push_str(sep);
                    }
                    text.push_str(&piece);
                }
            }
        }
    }

    (text, had_empty_logical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Color;

    #[test]
    fn soft_wrap_joins_without_newline_and_restores_bridge_space() {
        let spans = [WrapInputSpan::content("hello world again", Style::new())];
        let rows = wrap_spans(&spans, 11, &WrapOptions::default());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].plain_text(), "hello world");
        assert_eq!(rows[0].line_break, RowBreakKind::SoftWrap);
        assert_eq!(rows[0].soft_wrap_bridge, " ");
        assert_eq!(rows[1].plain_text(), "again");

        let extracted = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 1, 5));
        assert_eq!(extracted.as_deref(), Some("hello world again"));
    }

    #[test]
    fn long_word_and_cjk_soft_wrap_join_without_extra_space() {
        let spans = [WrapInputSpan::content("supercalifragilistic", Style::new())];
        let rows = wrap_spans(&spans, 8, &WrapOptions::default());
        assert_eq!(rows.len(), 3);
        let extracted = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 2, 10));
        assert_eq!(extracted.as_deref(), Some("supercalifragilistic"));

        let cjk = [WrapInputSpan::content("你好世界测试", Style::new())];
        let cjk_rows = wrap_spans(&cjk, 6, &WrapOptions::default());
        assert_eq!(cjk_rows.len(), 2);
        assert_eq!(cjk_rows[0].plain_text(), "你好世");
        assert_eq!(cjk_rows[1].plain_text(), "界测试");
        assert_eq!(
            SelectionExtractor::extract(&cjk_rows, SelectionRange::new(0, 0, 1, 6)).as_deref(),
            Some("你好世界测试")
        );
    }

    #[test]
    fn decoration_only_selection_returns_none() {
        let rows = vec![
            StyledRow::decoration(
                vec![StyledSpan::new("────────────", Style::new())],
                RowBreakKind::BlockBoundary,
            ),
            StyledRow::from_parts(
                vec![
                    (StyledSpan::new("│ ", Style::new()), CopySpanKind::Decoration),
                    (
                        StyledSpan::new("quoted text", Style::new()),
                        CopySpanKind::Literal("quoted text".to_string()),
                    ),
                ],
                RowBreakKind::HardNewline,
            ),
        ];

        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 0, 12)), None);
        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(1, 0, 1, 2)), None);
        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(1, 0, 1, 8)).as_deref(),
            Some("quoted")
        );
    }

    #[test]
    fn preserves_code_indentation_and_blank_lines_while_skipping_margins() {
        let code = "fn main() {\n\n    let x = 1;\n}";
        let opts = WrapOptions {
            first_prefix: vec![(StyledSpan::new("  ", Style::new()), CopySpanKind::Decoration)],
            continuation_prefix: vec![(StyledSpan::new("  ", Style::new()), CopySpanKind::Decoration)],
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: true,
        };
        let rows = wrap_spans(&[WrapInputSpan::content(code, Style::new().fg(Color::Rgb(181, 189, 104)))], 40, &opts);
        assert_eq!(rows.len(), 4);
        let extracted = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 3, 20));
        assert_eq!(extracted.as_deref(), Some(code));
    }

    #[test]
    fn reverse_selection_range_normalizes_and_slices_wide_graphemes() {
        let rows = vec![StyledRow::from_parts(
            vec![(
                StyledSpan::new("a漢b字c", Style::new()),
                CopySpanKind::Literal("a漢b字c".to_string()),
            )],
            RowBreakKind::HardNewline,
        )];
        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(0, 4, 0, 1)).as_deref(),
            Some("漢b")
        );
        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(0, 2, 0, 3)).as_deref(),
            Some("漢")
        );
    }

    #[test]
    fn trailing_overflow_space_does_not_emit_spurious_row_and_keeps_decorations_out_of_bridge() {
        let rows = wrap_spans(
            &[WrapInputSpan::content("hello world ", Style::new())],
            11,
            &WrapOptions::default(),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].plain_text(), "hello world");
        assert_eq!(rows[0].line_break, RowBreakKind::HardNewline);
        assert_eq!(rows[0].soft_wrap_bridge, "");

        let dec_rows = wrap_spans(
            &[
                WrapInputSpan::content("abc", Style::new()),
                WrapInputSpan::decoration(" ", Style::new()),
                WrapInputSpan::content("defgh", Style::new()),
            ],
            5,
            &WrapOptions::default(),
        );
        assert_eq!(dec_rows.len(), 2);
        assert_eq!(dec_rows[0].soft_wrap_bridge, "");
        assert_eq!(
            SelectionExtractor::extract(&dec_rows, SelectionRange::new(0, 0, 1, 10)).as_deref(),
            Some("abcdefgh")
        );
    }

    #[test]
    fn cjk_kinsoku_keeps_closing_and_separating_punctuation_off_line_start() {
        let sample = "一二三；四五六、七八（九十）。";
        let rows = wrap_spans(&[WrapInputSpan::content(sample, Style::new())], 6, &WrapOptions::default());
        assert!(rows.len() >= 3);
        for row in &rows {
            let text = row.plain_text();
            let first = text.chars().next().unwrap_or(' ');
            assert!(
                !matches!(first, '；' | '、' | '）' | '。' | '，' | '：'),
                "line must not start with forbidden CJK punctuation: {text:?}"
            );
        }
        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 12)).as_deref(),
            Some(sample)
        );
    }
}
