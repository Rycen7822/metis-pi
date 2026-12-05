use crate::highlight::{
    HighlightSession, exceeds_highlight_limits_iter, find_syntax, plain_line,
};
use crate::provenance::{
    CopySpanKind, RowBreakKind, StyledRow, StyledSpan, WrapInputSpan, WrapOptions, wrap_spans,
};
use crate::text::{SanitizeMode, sanitize_untrusted};
use crate::theme::{Color, ColorCapability, Modifiers, Style, Theme, ThemeAppearance, ThemeToken};
use similar::{ChangeTag, TextDiff};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffMode {
    #[default]
    Unified,
    /// Inline diff highlighting intra-line word changes inside replaced lines.
    Inline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRenderOptions {
    /// Total viewport column width for wrapping diff rows.
    pub width: usize,
    pub mode: DiffMode,
    pub context_lines: usize,
    /// Optional language or file extension for hunk-coherent syntax highlighting.
    pub language: Option<String>,
    /// Terminal color capability (disables tinted backgrounds on `Ansi16`/`Mono`).
    pub color_cap: ColorCapability,
    pub show_backgrounds: bool,
}

impl Default for DiffRenderOptions {
    fn default() -> Self {
        Self {
            width: 80,
            mode: DiffMode::Unified,
            context_lines: 3,
            language: None,
            color_cap: ColorCapability::TrueColor,
            show_backgrounds: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineKind {
    Context,
    Insert,
    Delete,
}

#[derive(Clone, Debug)]
struct DiffEntry {
    kind: LineKind,
    line_num: usize,
    text: String,
    inline_highlights: Vec<(usize, usize)>,
}

/// Render a diff between `old` and `new` text into `Vec<StyledRow>` with full
/// semantic copy provenance (line numbers and `+`/`-` gutters are `Decoration`).
pub fn render_diff(old: &str, new: &str, opts: &DiffRenderOptions, theme: &Theme) -> Vec<StyledRow> {
    let old_clean = sanitize_untrusted(old, SanitizeMode::Multiline);
    let new_clean = sanitize_untrusted(new, SanitizeMode::Multiline);

    let diff = TextDiff::from_lines(old_clean.as_ref(), new_clean.as_ref());
    let groups = diff.grouped_ops(opts.context_lines);
    if groups.is_empty() {
        return Vec::new();
    }

    let mut hunks: Vec<Vec<DiffEntry>> = Vec::with_capacity(groups.len());
    let mut max_line_num = 1usize;

    for group in groups {
        let mut entries = Vec::new();
        for op in group {
            if opts.mode == DiffMode::Inline {
                for change in diff.iter_inline_changes(&op) {
                    let (kind, line_num) =
                        map_change_meta(change.tag(), change.old_index(), change.new_index());
                    max_line_num = max_line_num.max(line_num);
                    let mut text = String::new();
                    let mut highlights = Vec::new();
                    for &(emphasized, val) in change.values() {
                        let clean_val = val.trim_end_matches('\n');
                        if clean_val.is_empty() {
                            continue;
                        }
                        let start = text.len();
                        text.push_str(clean_val);
                        if emphasized && kind != LineKind::Context {
                            highlights.push((start, text.len()));
                        }
                    }
                    entries.push(DiffEntry { kind, line_num, text, inline_highlights: highlights });
                }
            } else {
                for change in diff.iter_changes(&op) {
                    let (kind, line_num) =
                        map_change_meta(change.tag(), change.old_index(), change.new_index());
                    max_line_num = max_line_num.max(line_num);
                    entries.push(DiffEntry::plain(
                        kind,
                        line_num,
                        change.value().trim_end_matches('\n'),
                    ));
                }
            }
        }
        hunks.push(entries);
    }

    render_hunks(&hunks, max_line_num, opts, theme)
}

/// Render an existing unified diff text (e.g. `@@ -1,3 +1,4 @@` hunks) into `Vec<StyledRow>`.
pub fn render_unified_diff(
    unified_diff: &str,
    opts: &DiffRenderOptions,
    theme: &Theme,
) -> Vec<StyledRow> {
    let clean = sanitize_untrusted(unified_diff, SanitizeMode::Multiline);
    let mut hunks: Vec<Vec<DiffEntry>> = Vec::new();
    let mut current: Vec<DiffEntry> = Vec::new();
    let mut old_ln = 1usize;
    let mut new_ln = 1usize;
    let mut max_line_num = 1usize;
    let mut in_hunk = false;

    for line in clean.lines() {
        if let Some((o_start, n_start)) = parse_hunk_header(line) {
            if !current.is_empty() {
                hunks.push(std::mem::take(&mut current));
            }
            old_ln = o_start;
            new_ln = n_start;
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        let Some((kind, line_num, rest)) = (if let Some(rest) = line.strip_prefix('+') {
            let ln = new_ln;
            new_ln += 1;
            Some((LineKind::Insert, ln, rest))
        } else if let Some(rest) = line.strip_prefix('-') {
            let ln = old_ln;
            old_ln += 1;
            Some((LineKind::Delete, ln, rest))
        } else if let Some(rest) = line.strip_prefix(' ') {
            let ln = new_ln;
            old_ln += 1;
            new_ln += 1;
            Some((LineKind::Context, ln, rest))
        } else {
            None
        }) else {
            continue;
        };
        max_line_num = max_line_num.max(line_num);
        current.push(DiffEntry::plain(kind, line_num, rest));
    }

    if !current.is_empty() {
        hunks.push(current);
    }

    render_hunks(&hunks, max_line_num, opts, theme)
}

impl DiffEntry {
    fn plain(kind: LineKind, line_num: usize, text: &str) -> Self {
        Self { kind, line_num, text: text.to_string(), inline_highlights: Vec::new() }
    }
}

fn map_change_meta(
    tag: ChangeTag,
    old_idx: Option<usize>,
    new_idx: Option<usize>,
) -> (LineKind, usize) {
    let kind = match tag {
        ChangeTag::Equal => LineKind::Context,
        ChangeTag::Insert => LineKind::Insert,
        ChangeTag::Delete => LineKind::Delete,
    };
    let line_num = match kind {
        LineKind::Delete => old_idx.unwrap_or(0) + 1,
        LineKind::Insert | LineKind::Context => new_idx.unwrap_or(0) + 1,
    };
    (kind, line_num)
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let header = &rest[..end];
    let mut parts = header.split_whitespace();
    let old_part = parts.next()?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start: usize = old_part.split(',').next()?.parse().ok()?;
    let new_start: usize = new_part.split(',').next()?.parse().ok()?;
    Some((old_start, new_start))
}

fn render_hunks(
    hunks: &[Vec<DiffEntry>],
    max_line_num: usize,
    opts: &DiffRenderOptions,
    theme: &Theme,
) -> Vec<StyledRow> {
    let ln_width = digit_width(max_line_num).max(2);
    let palette = DiffPalette::for_theme(theme, opts.color_cap, opts.show_backgrounds);
    let mut rows = Vec::new();

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        if hunk_idx > 0 {
            let sep = format!("{:width$} ⋮", "", width = ln_width);
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(sep, theme.fg(ThemeToken::Dim))],
                RowBreakKind::BlockBoundary,
            ));
        }

        let lang = opts.language.as_deref();
        let base_del = Style::new().fg(theme.color(ThemeToken::ToolDiffRemoved));
        let base_add = Style::new().fg(theme.color(ThemeToken::ToolDiffAdded));
        let base_ctx = Style::new().fg(theme.color(ThemeToken::ToolDiffContext));

        let mut line_spans: Vec<Vec<StyledSpan>> = vec![Vec::new(); hunk.len()];
        let syntax = lang.and_then(find_syntax);

        if let Some(syntax) = syntax {
            let old_count = hunk.iter().filter(|e| e.kind != LineKind::Insert).count();
            let new_count = hunk.iter().filter(|e| e.kind != LineKind::Delete).count();
            let old_exceeds = exceeds_highlight_limits_iter(
                hunk.iter()
                    .filter(|e| e.kind != LineKind::Insert)
                    .map(|e| e.text.as_str()),
                old_count,
            );
            let new_exceeds = exceeds_highlight_limits_iter(
                hunk.iter()
                    .filter(|e| e.kind != LineKind::Delete)
                    .map(|e| e.text.as_str()),
                new_count,
            );

            let first_change = hunk
                .iter()
                .position(|e| e.kind != LineKind::Context)
                .unwrap_or(hunk.len());
            let last_delete = hunk.iter().rposition(|e| e.kind == LineKind::Delete);
            let mut line_buf = String::new();
            let mut new_sess = (!new_exceeds).then(|| HighlightSession::new(syntax));

            for idx in 0..first_change {
                if let Some(sess) = new_sess.as_mut() {
                    line_spans[idx] = sess.highlight_line(&hunk[idx].text, theme, base_add, &mut line_buf);
                } else {
                    line_spans[idx] = plain_line(&hunk[idx].text, base_add);
                }
            }

            if let Some(last_del) = last_delete {
                if !old_exceeds {
                    let mut old_sess = match new_sess.as_ref() {
                        Some(s) => s.clone_state(),
                        None => {
                            let mut s = HighlightSession::new(syntax);
                            for entry in &hunk[..first_change] {
                                s.advance_line(&entry.text, &mut line_buf);
                            }
                            s
                        }
                    };
                    for idx in first_change..=last_del {
                        match hunk[idx].kind {
                            LineKind::Delete => {
                                line_spans[idx] =
                                    old_sess.highlight_line(&hunk[idx].text, theme, base_del, &mut line_buf);
                            }
                            LineKind::Context => {
                                old_sess.advance_line(&hunk[idx].text, &mut line_buf);
                            }
                            LineKind::Insert => {}
                        }
                    }
                } else {
                    for idx in first_change..=last_del {
                        if hunk[idx].kind == LineKind::Delete {
                            line_spans[idx] = plain_line(&hunk[idx].text, base_del);
                        }
                    }
                }
            }

            for idx in first_change..hunk.len() {
                if hunk[idx].kind != LineKind::Delete {
                    if let Some(sess) = new_sess.as_mut() {
                        line_spans[idx] = sess.highlight_line(&hunk[idx].text, theme, base_add, &mut line_buf);
                    } else {
                        line_spans[idx] = plain_line(&hunk[idx].text, base_add);
                    }
                }
            }
        } else {
            let ctx_base = if lang.is_some() { base_add } else { base_ctx };
            for (idx, entry) in hunk.iter().enumerate() {
                let base = match entry.kind {
                    LineKind::Delete => base_del,
                    LineKind::Insert => base_add,
                    LineKind::Context => ctx_base,
                };
                line_spans[idx] = plain_line(&entry.text, base);
            }
        }

        for (entry_idx, entry) in hunk.iter().enumerate() {
            let (sign, sign_style, line_bg, emph_bg) = match entry.kind {
                LineKind::Insert => (
                    "+ ",
                    Style::new()
                        .fg(theme.color(ThemeToken::ToolDiffAdded))
                        .bg(palette.add_bg),
                    palette.add_bg,
                    palette.add_emph_bg,
                ),
                LineKind::Delete => (
                    "- ",
                    Style::new()
                        .fg(theme.color(ThemeToken::ToolDiffRemoved))
                        .bg(palette.del_bg),
                    palette.del_bg,
                    palette.del_emph_bg,
                ),
                LineKind::Context => (
                    "  ",
                    Style::new().fg(theme.color(ThemeToken::ToolDiffContext)),
                    Color::Default,
                    Color::Default,
                ),
            };

            let num_style = Style::new()
                .fg(theme.color(ThemeToken::Dim))
                .bg(line_bg);
            let num_str = format!("{:>width$} ", entry.line_num, width = ln_width);
            let cont_num_str = format!("{:width$} ", "", width = ln_width);

            let first_prefix = vec![
                (StyledSpan::new(num_str, num_style), CopySpanKind::Decoration),
                (StyledSpan::new(sign, sign_style), CopySpanKind::Decoration),
            ];
            let cont_prefix = vec![
                (StyledSpan::new(cont_num_str, num_style), CopySpanKind::Decoration),
                (StyledSpan::new(sign, sign_style), CopySpanKind::Decoration),
            ];

            let styled_content = apply_diff_bg_and_inline(
                &line_spans[entry_idx],
                line_bg,
                emph_bg,
                &entry.inline_highlights,
                entry.kind == LineKind::Delete && lang.is_some(),
            );
            let wrap_inputs: Vec<WrapInputSpan> = styled_content
                .into_iter()
                .map(|span| WrapInputSpan {
                    span,
                    is_decoration: false,
                    source_offset: None,
                })
                .collect();

            let wrap_opts = WrapOptions {
                first_prefix,
                continuation_prefix: cont_prefix,
                final_break: RowBreakKind::HardNewline,
                preserve_whitespace: true,
            };
            rows.extend(wrap_spans(&wrap_inputs, opts.width.max(ln_width + 4), &wrap_opts));
        }
    }

    rows
}

fn apply_diff_bg_and_inline(
    spans: &[StyledSpan],
    line_bg: Color,
    emph_bg: Color,
    inline_highlights: &[(usize, usize)],
    dim_deleted: bool,
) -> Vec<StyledSpan> {
    let mut out = Vec::with_capacity(spans.len());
    let mut offset = 0usize;

    for span in spans {
        let span_start = offset;
        let span_end = offset + span.text.len();
        offset = span_end;

        let base_style = {
            let mut s = span.style;
            if line_bg != Color::Default {
                s.bg = line_bg;
            }
            if dim_deleted {
                s.modifiers = s.modifiers.union(Modifiers::DIM);
            }
            s
        };

        if inline_highlights.is_empty() {
            out.push(StyledSpan {
                text: span.text.clone(),
                style: base_style,
                hyperlink: span.hyperlink.clone(),
            });
            continue;
        }

        let mut cur = span_start;
        for &(hl_start, hl_end) in inline_highlights {
            let overlap_start = hl_start.max(cur).min(span_end);
            let overlap_end = hl_end.min(span_end);
            if overlap_start >= overlap_end {
                continue;
            }
            if overlap_start > cur {
                out.push(StyledSpan::new(
                    &span.text[cur - span_start..overlap_start - span_start],
                    base_style,
                ));
            }
            let emph_style = if emph_bg != Color::Default {
                base_style.bg(emph_bg).bold()
            } else {
                base_style.bold().underline()
            };
            out.push(StyledSpan::new(
                &span.text[overlap_start - span_start..overlap_end - span_start],
                emph_style,
            ));
            cur = overlap_end;
        }
        if cur < span_end {
            out.push(StyledSpan::new(&span.text[cur - span_start..], base_style));
        }
    }

    out
}

struct DiffPalette {
    add_bg: Color,
    del_bg: Color,
    add_emph_bg: Color,
    del_emph_bg: Color,
}

impl DiffPalette {
    fn for_theme(theme: &Theme, cap: ColorCapability, enabled: bool) -> Self {
        if !enabled || matches!(cap, ColorCapability::Ansi16 | ColorCapability::Mono) {
            return Self {
                add_bg: Color::Default,
                del_bg: Color::Default,
                add_emph_bg: Color::Default,
                del_emph_bg: Color::Default,
            };
        }
        let (add, del, add_e, del_e) = match theme.appearance {
            ThemeAppearance::Dark => (
                Color::Rgb(33, 58, 43),
                Color::Rgb(74, 34, 29),
                Color::Rgb(46, 92, 62),
                Color::Rgb(116, 46, 39),
            ),
            ThemeAppearance::Light => (
                Color::Rgb(218, 251, 225),
                Color::Rgb(255, 235, 233),
                Color::Rgb(172, 238, 187),
                Color::Rgb(255, 206, 203),
            ),
        };
        Self {
            add_bg: add.downgrade(cap),
            del_bg: del.downgrade(cap),
            add_emph_bg: add_e.downgrade(cap),
            del_emph_bg: del_e.downgrade(cap),
        }
    }
}

fn digit_width(n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut v = n;
    let mut d = 0;
    while v > 0 {
        d += 1;
        v /= 10;
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::{SelectionExtractor, SelectionRange};

    #[test]
    fn diff_gutters_and_line_numbers_are_excluded_from_selection_copy() {
        let theme = Theme::metis_default();
        let old = "fn greet() {\n    let msg = \"old\";\n    println!(\"{msg}\");\n}\n";
        let new = "fn greet() {\n    let msg = \"new\";\n    println!(\"{msg}\");\n}\n";
        let opts = DiffRenderOptions {
            width: 80,
            mode: DiffMode::Unified,
            language: Some("rust".to_string()),
            ..Default::default()
        };

        let rows = render_diff(old, new, &opts, &theme);
        assert_eq!(rows.len(), 5);
        assert!(rows[1].plain_text().contains("-     let msg = \"old\";"));
        assert!(rows[2].plain_text().contains("+     let msg = \"new\";"));

        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(2, 0, 2, 5)), None);

        let copied = SelectionExtractor::extract(&rows, SelectionRange::new(2, 0, 4, 80));
        assert_eq!(
            copied.as_deref(),
            Some("    let msg = \"new\";\n    println!(\"{msg}\");\n}")
        );
    }

    #[test]
    fn wrapped_diff_line_rejoins_cleanly_without_gutter_leakage() {
        let theme = Theme::metis_default();
        let old = "let x = 1;\n";
        let new = "let very_long_variable_name = compute_something_important();\n";
        let opts = DiffRenderOptions {
            width: 30,
            mode: DiffMode::Unified,
            language: Some("rust".to_string()),
            ..Default::default()
        };

        let rows = render_diff(old, new, &opts, &theme);
        assert!(rows.len() >= 3);
        let copied = SelectionExtractor::extract(&rows, SelectionRange::new(1, 0, rows.len() - 1, 80));
        assert_eq!(
            copied.as_deref(),
            Some("let very_long_variable_name = compute_something_important();")
        );
    }

    #[test]
    fn inline_diff_mode_emphasizes_changed_tokens_and_unified_parser_works() {
        let theme = Theme::metis_default();
        let opts = DiffRenderOptions {
            width: 80,
            mode: DiffMode::Inline,
            language: Some("rust".to_string()),
            ..Default::default()
        };
        let rows = render_diff("let a = 1;\n", "let a = 2;\n", &opts, &theme);
        assert_eq!(rows.len(), 2);
        assert!(rows[1].cells.iter().any(|s| s.text.contains('2') && s.style.modifiers.contains(Modifiers::BOLD)));

        let unified = "@@ -1,2 +1,2 @@\n fn main() {\n-    old();\n+    new();\n }\n";
        let u_rows = render_unified_diff(unified, &DiffRenderOptions::default(), &theme);
        assert_eq!(u_rows.len(), 4);
        assert_eq!(
            SelectionExtractor::extract(&u_rows, SelectionRange::new(2, 0, 3, 20)).as_deref(),
            Some("    new();\n}")
        );
    }

    #[test]
    fn hunk_coherent_highlighting_preserves_multiline_comments() {
        let theme = Theme::metis_default();
        let old = "/* start\n   old middle\n*/\n";
        let new = "/* start\n   new middle\n*/\n";
        let opts = DiffRenderOptions {
            width: 80,
            language: Some("rust".to_string()),
            ..Default::default()
        };
        let rows = render_diff(old, new, &opts, &theme);
        let comment_fg = theme.color(ThemeToken::SyntaxComment);
        assert!(rows[1].cells.iter().any(|s| s.text.contains("old middle") && s.style.fg == comment_fg));
        assert!(rows[2].cells.iter().any(|s| s.text.contains("new middle") && s.style.fg == comment_fg));
    }
}
