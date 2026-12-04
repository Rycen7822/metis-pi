//! First-class semantic copy provenance, grapheme-safe styled span wrapping,
//! and logical text extraction (`SelectionExtractor`).

use crate::text::{display_width, grapheme_width, is_cjk_breakable, slice_by_column};
use crate::theme::Style;
use unicode_segmentation::UnicodeSegmentation;

/// A styled text fragment on a rendered row.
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

/// How a rendered `StyledRow` transitions into the next row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowBreakKind {
    /// Row wrapped visually within the same logical line (join without `\n`).
    SoftWrap,
    /// Row ended at an explicit logical newline (emit `\n`).
    HardNewline,
    /// Row ended at a structural block boundary (emit `\n` between blocks).
    BlockBoundary,
}

/// Provenance classification for a column range on a `StyledRow`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopySpanKind {
    /// Backed by logical document text (with source byte offsets when known).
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

/// Column-aligned copy metadata attached to a `StyledRow`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopySpan {
    pub col_start: usize,
    pub col_end: usize,
    pub kind: CopySpanKind,
}

/// A single visual terminal row paired with first-class semantic copy provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledRow {
    pub cells: Vec<StyledSpan>,
    pub copy_spans: Vec<CopySpan>,
    pub line_break: RowBreakKind,
    /// Whitespace consumed at the end of this row when `line_break == SoftWrap`.
    /// Reinserted only when selection continues onto the next row.
    pub soft_wrap_bridge: String,
}

impl StyledRow {
    /// Build a row consisting purely of non-copyable decoration spans.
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
        }
    }

    /// Build a row from `(StyledSpan, CopySpanKind)` segments, computing column bounds automatically.
    pub fn from_parts(parts: Vec<(StyledSpan, CopySpanKind)>, line_break: RowBreakKind) -> Self {
        let mut cells = Vec::with_capacity(parts.len());
        let mut copy_spans = Vec::with_capacity(parts.len());
        let mut col = 0;
        for (span, kind) in parts {
            let w = span.display_width();
            copy_spans.push(CopySpan {
                col_start: col,
                col_end: col + w,
                kind,
            });
            col += w;
            if !span.text.is_empty() {
                cells.push(span);
            }
        }
        Self {
            cells,
            copy_spans,
            line_break,
            soft_wrap_bridge: String::new(),
        }
    }

    /// Total visible display width of the row in terminal columns.
    pub fn display_width(&self) -> usize {
        self.cells.iter().map(StyledSpan::display_width).sum()
    }

    /// Plain visible text of all cells concatenated (for debugging/tests).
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
        let mut shift = 0;
        let mut new_cells = Vec::with_capacity(prefixes.len() + self.cells.len());
        let mut new_copy = Vec::with_capacity(prefixes.len() + self.copy_spans.len());
        for (span, kind) in prefixes {
            let w = span.display_width();
            new_copy.push(CopySpan {
                col_start: shift,
                col_end: shift + w,
                kind: kind.clone(),
            });
            shift += w;
            if !span.text.is_empty() {
                new_cells.push(span.clone());
            }
        }
        new_cells.append(&mut self.cells);
        for mut cs in self.copy_spans.drain(..) {
            cs.col_start += shift;
            cs.col_end += shift;
            new_copy.push(cs);
        }
        self.cells = new_cells;
        self.copy_spans = new_copy;
    }

    /// Append decorative or copyable suffix spans to this row.
    pub fn append(&mut self, suffixes: &[(StyledSpan, CopySpanKind)]) {
        let mut col = self.display_width();
        for (span, kind) in suffixes {
            let w = span.display_width();
            self.copy_spans.push(CopySpan {
                col_start: col,
                col_end: col + w,
                kind: kind.clone(),
            });
            col += w;
            if !span.text.is_empty() {
                self.cells.push(span.clone());
            }
        }
    }
}

/// An input span annotated with whether it is copyable content or decoration.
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

/// Options controlling styled span wrapping (`wrap_spans`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrapOptions {
    /// Prefixes placed at the start of the first wrapped row of each logical line.
    pub first_prefix: Vec<(StyledSpan, CopySpanKind)>,
    /// Prefixes placed at the start of continuation rows after soft wraps.
    pub continuation_prefix: Vec<(StyledSpan, CopySpanKind)>,
    /// Break kind attached to the final visual row.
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

#[derive(Clone)]
struct Atom {
    grapheme: String,
    width: usize,
    style: Style,
    hyperlink: Option<String>,
    is_decoration: bool,
    byte_start: usize,
    byte_end: usize,
}

#[derive(Clone)]
struct Token {
    atoms: Vec<Atom>,
    width: usize,
    is_space: bool,
}

/// Wrap styled spans into `Vec<StyledRow>` within `max_width` terminal columns,
/// preserving styles, OSC 8 hyperlinks, CJK break rules, grapheme boundaries,
/// and exact `CopySpan` provenance.
pub fn wrap_spans(spans: &[WrapInputSpan], max_width: usize, opts: &WrapOptions) -> Vec<StyledRow> {
    let max_width = max_width.max(1);
    let logical_lines = split_input_by_newlines(spans);
    let mut rows = Vec::new();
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
        rows.append(&mut line_rows);
    }

    if rows.is_empty() {
        let mut row = StyledRow {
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
            line_break: opts.final_break,
            soft_wrap_bridge: String::new(),
        };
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

fn spans_to_atoms(spans: &[WrapInputSpan]) -> Vec<Atom> {
    let mut atoms = Vec::new();
    let mut synthetic_offset = 0usize;
    for item in spans {
        let mut offset = item.source_offset.unwrap_or(synthetic_offset);
        for g in item.span.text.graphemes(true) {
            let len = g.len();
            let w = grapheme_width(g);
            atoms.push(Atom {
                grapheme: g.to_string(),
                width: w,
                style: item.span.style,
                hyperlink: item.span.hyperlink.clone(),
                is_decoration: item.is_decoration,
                byte_start: offset,
                byte_end: offset + len,
            });
            offset += len;
        }
        synthetic_offset = offset;
    }
    atoms
}

fn prefix_width(prefix: &[(StyledSpan, CopySpanKind)]) -> usize {
    prefix.iter().map(|(s, _)| s.display_width()).sum()
}

fn wrap_preformatted_line(
    line_spans: &[WrapInputSpan],
    max_width: usize,
    opts: &WrapOptions,
    end_break: RowBreakKind,
) -> Vec<StyledRow> {
    let atoms = spans_to_atoms(line_spans);
    if atoms.is_empty() {
        let mut row = StyledRow {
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
            line_break: end_break,
            soft_wrap_bridge: String::new(),
        };
        row.prepend(&opts.first_prefix);
        return vec![row];
    }

    let first_avail = max_width.saturating_sub(prefix_width(&opts.first_prefix)).max(1);
    let cont_avail = max_width
        .saturating_sub(prefix_width(&opts.continuation_prefix))
        .max(1);

    let mut rows = Vec::new();
    let mut cur: Vec<Atom> = Vec::new();
    let mut cur_w = 0usize;
    let mut is_first = true;

    for atom in atoms {
        let avail = if is_first { first_avail } else { cont_avail };
        if cur_w > 0 && cur_w + atom.width > avail {
            let mut row = build_row_from_atoms(&cur, RowBreakKind::SoftWrap, String::new());
            row.prepend(if is_first {
                &opts.first_prefix
            } else {
                &opts.continuation_prefix
            });
            rows.push(row);
            cur.clear();
            cur_w = 0;
            is_first = false;
        }
        cur_w += atom.width;
        cur.push(atom);
    }

    let mut row = build_row_from_atoms(&cur, end_break, String::new());
    row.prepend(if is_first {
        &opts.first_prefix
    } else {
        &opts.continuation_prefix
    });
    rows.push(row);
    rows
}

fn wrap_prose_line(
    line_spans: &[WrapInputSpan],
    max_width: usize,
    opts: &WrapOptions,
    end_break: RowBreakKind,
) -> Vec<StyledRow> {
    let atoms = spans_to_atoms(line_spans);
    if atoms.is_empty() {
        let mut row = StyledRow {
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
            line_break: end_break,
            soft_wrap_bridge: String::new(),
        };
        row.prepend(&opts.first_prefix);
        return vec![row];
    }

    let tokens = tokenize_atoms(atoms);
    let first_avail = max_width.saturating_sub(prefix_width(&opts.first_prefix)).max(1);
    let cont_avail = max_width
        .saturating_sub(prefix_width(&opts.continuation_prefix))
        .max(1);

    let mut rows: Vec<StyledRow> = Vec::new();
    let mut cur: Vec<Atom> = Vec::new();
    let mut cur_w = 0usize;
    let mut is_first = true;

    let flush_row = |cur: &mut Vec<Atom>,
                     cur_w: &mut usize,
                     is_first: &mut bool,
                     rows: &mut Vec<StyledRow>,
                     line_break: RowBreakKind,
                     bridge: String| {
        let mut row = build_row_from_atoms(cur, line_break, bridge);
        row.prepend(if *is_first {
            &opts.first_prefix
        } else {
            &opts.continuation_prefix
        });
        rows.push(row);
        cur.clear();
        *cur_w = 0;
        *is_first = false;
    };

    for token in tokens {
        let avail = if is_first { first_avail } else { cont_avail };

        // Oversized non-space token: flush existing line, then break grapheme by grapheme.
        if !token.is_space && token.width > avail {
            if !cur.is_empty() {
                let bridge = pop_trailing_spaces(&mut cur, &mut cur_w);
                flush_row(&mut cur, &mut cur_w, &mut is_first, &mut rows, RowBreakKind::SoftWrap, bridge);
            }
            for atom in token.atoms {
                let a_avail = if is_first { first_avail } else { cont_avail };
                if cur_w > 0 && cur_w + atom.width > a_avail {
                    flush_row(
                        &mut cur,
                        &mut cur_w,
                        &mut is_first,
                        &mut rows,
                        RowBreakKind::SoftWrap,
                        String::new(),
                    );
                }
                cur_w += atom.width;
                cur.push(atom);
            }
            continue;
        }

        if cur_w > 0 && cur_w + token.width > avail {
            let mut bridge = pop_trailing_spaces(&mut cur, &mut cur_w);
            if token.is_space {
                for a in &token.atoms {
                    bridge.push_str(&a.grapheme);
                }
                flush_row(
                    &mut cur,
                    &mut cur_w,
                    &mut is_first,
                    &mut rows,
                    RowBreakKind::SoftWrap,
                    bridge,
                );
                continue;
            }
            flush_row(
                &mut cur,
                &mut cur_w,
                &mut is_first,
                &mut rows,
                RowBreakKind::SoftWrap,
                bridge,
            );
            cur_w = token.width;
            cur.extend(token.atoms);
            continue;
        }

        cur_w += token.width;
        cur.extend(token.atoms);
    }

    if !cur.is_empty() || rows.is_empty() {
        flush_row(&mut cur, &mut cur_w, &mut is_first, &mut rows, end_break, String::new());
    } else if let Some(last) = rows.last_mut() {
        last.line_break = end_break;
        last.soft_wrap_bridge.clear();
    }
    rows
}

fn pop_trailing_spaces(atoms: &mut Vec<Atom>, cur_w: &mut usize) -> String {
    let mut trimmed = Vec::new();
    while let Some(last) = atoms.last() {
        if !last.is_decoration && last.grapheme == " " {
            let a = atoms.pop().unwrap();
            *cur_w = cur_w.saturating_sub(a.width);
            trimmed.push(a.grapheme);
        } else {
            break;
        }
    }
    trimmed.reverse();
    trimmed.concat()
}

fn tokenize_atoms(atoms: Vec<Atom>) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut cur: Vec<Atom> = Vec::new();
    let mut cur_w = 0usize;
    let mut cur_space: Option<bool> = None;

    let flush = |tokens: &mut Vec<Token>, cur: &mut Vec<Atom>, cur_w: &mut usize, cur_space: &mut Option<bool>| {
        if !cur.is_empty() {
            tokens.push(Token {
                atoms: std::mem::take(cur),
                width: *cur_w,
                is_space: cur_space.unwrap_or(false),
            });
            *cur_w = 0;
            *cur_space = None;
        }
    };

    for atom in atoms {
        let is_space = atom.grapheme == " ";
        if !is_space && is_cjk_breakable(&atom.grapheme) {
            flush(&mut tokens, &mut cur, &mut cur_w, &mut cur_space);
            let w = atom.width;
            tokens.push(Token {
                atoms: vec![atom],
                width: w,
                is_space: false,
            });
            continue;
        }
        if cur_space.is_some_and(|s| s != is_space) {
            flush(&mut tokens, &mut cur, &mut cur_w, &mut cur_space);
        }
        cur_space = Some(is_space);
        cur_w += atom.width;
        cur.push(atom);
    }
    flush(&mut tokens, &mut cur, &mut cur_w, &mut cur_space);
    tokens
}

fn build_row_from_atoms(atoms: &[Atom], line_break: RowBreakKind, soft_wrap_bridge: String) -> StyledRow {
    let mut cells: Vec<StyledSpan> = Vec::new();
    let mut copy_spans: Vec<CopySpan> = Vec::new();
    let mut col = 0usize;

    for atom in atoms {
        // Coalesce adjacent cells with identical style and hyperlink.
        if let Some(last) = cells.last_mut()
            && last.style == atom.style
            && last.hyperlink == atom.hyperlink
        {
            last.text.push_str(&atom.grapheme);
        } else {
            cells.push(StyledSpan {
                text: atom.grapheme.clone(),
                style: atom.style,
                hyperlink: atom.hyperlink.clone(),
            });
        }

        // Coalesce adjacent copy spans of compatible provenance.
        let atom_end = col + atom.width;
        if atom.is_decoration {
            if let Some(last) = copy_spans.last_mut()
                && matches!(last.kind, CopySpanKind::Decoration)
                && last.col_end == col
            {
                last.col_end = atom_end;
            } else {
                copy_spans.push(CopySpan {
                    col_start: col,
                    col_end: atom_end,
                    kind: CopySpanKind::Decoration,
                });
            }
        } else if let Some(last) = copy_spans.last_mut()
            && let CopySpanKind::LogicalRange {
                text,
                byte_end,
                ..
            } = &mut last.kind
            && last.col_end == col
        {
            text.push_str(&atom.grapheme);
            *byte_end = atom.byte_end;
            last.col_end = atom_end;
        } else {
            copy_spans.push(CopySpan {
                col_start: col,
                col_end: atom_end,
                kind: CopySpanKind::LogicalRange {
                    text: atom.grapheme.clone(),
                    byte_start: atom.byte_start,
                    byte_end: atom.byte_end,
                },
            });
        }

        col = atom_end;
    }

    StyledRow {
        cells,
        copy_spans,
        line_break,
        soft_wrap_bridge,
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

        for (row_idx, row) in rows.iter().enumerate().take(last_row + 1).skip(start.row) {
            let Some((sel_start, sel_end)) = range.columns_for_row(row_idx) else {
                continue;
            };

            let (row_text, had_empty_logical) = extract_row_slice(row, sel_start, sel_end);

            if !row_text.is_empty() {
                if has_copyable
                    && let Some(brk) = pending.take()
                {
                    match brk {
                        PendingBreak::Soft(bridge) => out.push_str(bridge),
                        PendingBreak::Hard(count) => {
                            for _ in 0..count {
                                out.push('\n');
                            }
                        }
                    }
                }
                out.push_str(&row_text);
                has_copyable = true;
                pending = Some(match row.line_break {
                    RowBreakKind::SoftWrap => PendingBreak::Soft(&row.soft_wrap_bridge),
                    RowBreakKind::HardNewline | RowBreakKind::BlockBoundary => PendingBreak::Hard(1),
                });
            } else if had_empty_logical && has_copyable {
                // Preserve intentional empty logical lines (e.g. blank lines inside code blocks).
                pending = match pending {
                    Some(PendingBreak::Hard(n)) => Some(PendingBreak::Hard(n + 1)),
                    Some(PendingBreak::Soft(_)) | None => Some(PendingBreak::Hard(1)),
                };
            } else if has_copyable {
                // Pure decoration row (fence, table separator, hunk divider) breaks softness
                // without injecting spurious extra blank lines.
                if matches!(pending, Some(PendingBreak::Soft(_))) {
                    pending = Some(PendingBreak::Hard(1));
                }
            }
        }

        if has_copyable && !out.is_empty() {
            Some(out)
        } else {
            None
        }
    }
}

fn extract_row_slice(row: &StyledRow, sel_start: usize, sel_end: usize) -> (String, bool) {
    let mut text = String::new();
    let mut had_empty_logical = false;
    let mut pending_sep: Option<&str> = None;

    for span in &row.copy_spans {
        match &span.kind {
            CopySpanKind::Decoration => continue,
            CopySpanKind::Separator(sep) => {
                let from = span.col_start.max(sel_start);
                let to = span.col_end.min(sel_end);
                if to > from && !text.is_empty() {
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
                let from = span.col_start.max(sel_start);
                let to = span.col_end.min(sel_end);
                if to <= from {
                    continue;
                }
                let piece = if from == span.col_start && to == span.col_end {
                    s.clone()
                } else {
                    let local_start = from - span.col_start;
                    let local_len = to - from;
                    slice_by_column(s, local_start, local_len, false).0
                };
                if !piece.is_empty() {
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

        // Selecting only the horizontal rule decoration row -> None.
        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 0, 12)), None);
        // Selecting only the blockquote rail "│ " on row 1 -> None.
        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(1, 0, 1, 2)), None);
        // Selecting across the decoration rail into text excludes "│ ".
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
        // Reverse order (end before start): cols 1..4 covers "漢b".
        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(0, 4, 0, 1)).as_deref(),
            Some("漢b")
        );
        // Selecting only the continuation cell (col 2..3) of '漢' matches visual snap highlight.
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

        // Decorative trailing space must not be stolen into soft_wrap_bridge.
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
}
