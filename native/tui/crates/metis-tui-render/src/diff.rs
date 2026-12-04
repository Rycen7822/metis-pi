//! Unified and inline diff renderer powered by `similar`, with coherent
//! hunk-level syntax highlighting and `Decoration`-tagged line-number & `+`/`-`
//! gutters so copying code from a diff yields clean source code.

use crate::highlight::highlight_lines_coherent;
use crate::provenance::{
    CopySpanKind, RowBreakKind, StyledRow, StyledSpan, WrapInputSpan, WrapOptions, wrap_spans,
};
use crate::text::{SanitizeMode, sanitize_untrusted};
use crate::theme::{Color, ColorCapability, Modifiers, Style, Theme, ThemeAppearance, ThemeToken};
use similar::{ChangeTag, TextDiff};

/// Diff presentation style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffMode {
    /// Traditional unified diff hunks with line numbers and `+`/`-`/` ` gutters.
    #[default]
    Unified,
    /// Inline diff highlighting intra-line word changes inside replaced lines.
    Inline,
}

/// Options controlling diff rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRenderOptions {
    /// Total viewport column width for wrapping diff rows.
    pub width: usize,
    /// Presentation mode (`Unified` or `Inline`).
    pub mode: DiffMode,
    /// Number of unchanged context lines around each hunk (default: 3).
    pub context_lines: usize,
    /// Optional language or file extension for hunk-coherent syntax highlighting.
    pub language: Option<String>,
    /// Terminal color capability (disables tinted backgrounds on `Ansi16`/`Mono`).
    pub color_cap: ColorCapability,
    /// Show subtle tinted diff row backgrounds on TrueColor/Ansi256 terminals.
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
    /// Optional intra-line emphasis ranges (byte offsets) in `Inline` mode.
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
                    let kind = match change.tag() {
                        ChangeTag::Equal => LineKind::Context,
                        ChangeTag::Insert => LineKind::Insert,
                        ChangeTag::Delete => LineKind::Delete,
                    };
                    let line_num = match kind {
                        LineKind::Delete => change.old_index().unwrap_or(0) + 1,
                        LineKind::Insert | LineKind::Context => change.new_index().unwrap_or(0) + 1,
                    };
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
                        let end = text.len();
                        if emphasized && kind != LineKind::Context {
                            highlights.push((start, end));
                        }
                    }
                    entries.push(DiffEntry {
                        kind,
                        line_num,
                        text,
                        inline_highlights: highlights,
                    });
                }
            } else {
                for change in diff.iter_changes(&op) {
                    let kind = match change.tag() {
                        ChangeTag::Equal => LineKind::Context,
                        ChangeTag::Insert => LineKind::Insert,
                        ChangeTag::Delete => LineKind::Delete,
                    };
                    let line_num = match kind {
                        LineKind::Delete => change.old_index().unwrap_or(0) + 1,
                        LineKind::Insert | LineKind::Context => change.new_index().unwrap_or(0) + 1,
                    };
                    max_line_num = max_line_num.max(line_num);
                    let text = change.value().trim_end_matches('\n').to_string();
                    entries.push(DiffEntry {
                        kind,
                        line_num,
                        text,
                        inline_highlights: Vec::new(),
                    });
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
        if let Some(rest) = line.strip_prefix('+') {
            max_line_num = max_line_num.max(new_ln);
            current.push(DiffEntry {
                kind: LineKind::Insert,
                line_num: new_ln,
                text: rest.to_string(),
                inline_highlights: Vec::new(),
            });
            new_ln += 1;
        } else if let Some(rest) = line.strip_prefix('-') {
            max_line_num = max_line_num.max(old_ln);
            current.push(DiffEntry {
                kind: LineKind::Delete,
                line_num: old_ln,
                text: rest.to_string(),
                inline_highlights: Vec::new(),
            });
            old_ln += 1;
        } else if let Some(rest) = line.strip_prefix(' ') {
            max_line_num = max_line_num.max(new_ln);
            current.push(DiffEntry {
                kind: LineKind::Context,
                line_num: new_ln,
                text: rest.to_string(),
                inline_highlights: Vec::new(),
            });
            old_ln += 1;
            new_ln += 1;
        }
    }

    if !current.is_empty() {
        hunks.push(current);
    }

    render_hunks(&hunks, max_line_num, opts, theme)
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

        // Highlight old view (Context + Delete) and new view (Context + Insert)
        // coherently as separate blocks so multiline comments/strings remain accurate!
        let old_view_indices: Vec<usize> = hunk
            .iter()
            .enumerate()
            .filter_map(|(i, e)| (e.kind != LineKind::Insert).then_some(i))
            .collect();
        let new_view_indices: Vec<usize> = hunk
            .iter()
            .enumerate()
            .filter_map(|(i, e)| (e.kind != LineKind::Delete).then_some(i))
            .collect();

        let old_texts: Vec<&str> = old_view_indices.iter().map(|&i| hunk[i].text.as_str()).collect();
        let new_texts: Vec<&str> = new_view_indices.iter().map(|&i| hunk[i].text.as_str()).collect();

        let lang = opts.language.as_deref();
        let base_del = Style::new().fg(theme.color(ThemeToken::ToolDiffRemoved));
        let base_add = Style::new().fg(theme.color(ThemeToken::ToolDiffAdded));
        let base_ctx = Style::new().fg(theme.color(ThemeToken::ToolDiffContext));

        let old_hl = highlight_lines_coherent(&old_texts, lang, theme, base_del);
        let new_hl = highlight_lines_coherent(&new_texts, lang, theme, base_add);

        let mut line_spans: Vec<Vec<StyledSpan>> = vec![Vec::new(); hunk.len()];
        for (pos, &entry_idx) in old_view_indices.iter().enumerate() {
            if hunk[entry_idx].kind == LineKind::Delete {
                line_spans[entry_idx] = old_hl[pos].clone();
            }
        }
        for (pos, &entry_idx) in new_view_indices.iter().enumerate() {
            if hunk[entry_idx].kind == LineKind::Insert {
                line_spans[entry_idx] = new_hl[pos].clone();
            } else {
                // Context lines: preserve syntax colors when language is known, else context fg.
                line_spans[entry_idx] = if lang.is_some() {
                    new_hl[pos].clone()
                } else if hunk[entry_idx].text.is_empty() {
                    Vec::new()
                } else {
                    vec![StyledSpan::new(&hunk[entry_idx].text, base_ctx)]
                };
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

        // Split span cleanly across any overlapping inline-change highlight ranges.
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
        // Rendered lines visibly contain line numbers and +/- gutters.
        assert!(rows[1].plain_text().contains("-     let msg = \"old\";"));
        assert!(rows[2].plain_text().contains("+     let msg = \"new\";"));

        // Selecting only the line number + gutter columns on row 2 returns None!
        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(2, 0, 2, 5)), None);

        // Selecting across context + inserted lines strips gutters and preserves exact indentation!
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
        // Row 0 is deleted line; rows 1.. are wrapped inserted line.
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
        // Inline changed token `2` on inserted row receives bold emphasis.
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
        // Both deleted and inserted middle lines inherit the block comment state from `/* start`.
        assert!(rows[1].cells.iter().any(|s| s.text.contains("old middle") && s.style.fg == comment_fg));
        assert!(rows[2].cells.iter().any(|s| s.text.contains("new middle") && s.style.fg == comment_fg));
    }
}
