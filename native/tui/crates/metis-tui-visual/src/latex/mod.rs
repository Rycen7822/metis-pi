//! Pure-Rust LaTeX 2D Unicode/ASCII math renderer aligned with `pi-tui/src/latex.ts`
//! plus `metis_tui_render::MarkdownHooks` integration with semantic `CopySpan` provenance.

mod layout;
mod parser;
mod tables;

use metis_tui_render::{
    CopySpan, CopySpanKind, MarkdownHooks, RowBreakKind, Style, StyledRow, StyledSpan, Theme,
    ThemeToken, WrapInputSpan, WrapOptions, display_width, wrap_spans,
};

use crate::attach_source_copy_spans;
use layout::{PROTECTED_SPACE, contains_internal_sentinel, render_layout};
use parser::LatexParser;

/// Options controlling LaTeX rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatexOptions {
    /// Stack fractions, operator limits, and complex scripts vertically (`$$...$$` display mode).
    pub display: bool,
}

/// Controls what semantic text is copied when selecting a rendered display math block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MathCopyMode {
    /// Copy the original trimmed LaTeX source without 2D bar/bracket layout artifacts.
    #[default]
    LatexSource,
    /// Copy the rendered Unicode lines (without decorative margins).
    RenderedUnicode,
}

/// Standalone `MarkdownHooks` adapter for inline and display LaTeX math.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatexMarkdownHooks {
    pub copy_mode: MathCopyMode,
    pub block_indent: String,
}

impl Default for LatexMarkdownHooks {
    fn default() -> Self {
        Self {
            copy_mode: MathCopyMode::LatexSource,
            block_indent: "  ".to_string(),
        }
    }
}

impl MarkdownHooks for LatexMarkdownHooks {
    fn render_math_block(&self, latex: &str, width: usize, theme: &Theme) -> Option<Vec<StyledRow>> {
        render_math_block_rows(latex, width, theme, self.copy_mode, &self.block_indent)
    }

    fn render_inline_math(
        &self,
        latex: &str,
        base_style: Style,
        theme: &Theme,
    ) -> Option<Vec<StyledSpan>> {
        let rendered = render_latex(latex, LatexOptions { display: false })?;
        if rendered.is_empty() {
            return None;
        }
        let style = base_style.fg(theme.color(ThemeToken::MdCode));
        Some(vec![StyledSpan::new(rendered, style)])
    }
}

/// Render a display math block (`$$...$$`) into `StyledRow`s with theme colors and `CopySpan`s.
pub fn render_math_block_rows(
    latex: &str,
    width: usize,
    theme: &Theme,
    copy_mode: MathCopyMode,
    block_indent: &str,
) -> Option<Vec<StyledRow>> {
    let source = latex.trim();
    if source.is_empty() {
        return None;
    }
    let width = width.max(1);
    let indent_w = display_width(block_indent);
    let effective_indent_w = if !block_indent.is_empty() && indent_w < width {
        indent_w
    } else {
        0
    };
    let avail = width.saturating_sub(indent_w).max(1);
    let math_style = theme.fg(ThemeToken::MdCodeBlock);
    let accent_style = theme.fg(ThemeToken::Accent);

    let rendered_2d = render_latex(source, LatexOptions { display: true })?;
    let lines_2d: Vec<&str> = rendered_2d.lines().collect();
    let max_line_w = lines_2d.iter().map(|l| display_width(l)).max().unwrap_or(0);

    // If 2D stacked art overflows available width, fall back to wrapped 1D Unicode math.
    if max_line_w > avail {
        let compact = render_latex(source, LatexOptions { display: false })
            .unwrap_or_else(|| source.to_string());
        let prefix = if effective_indent_w > 0 {
            vec![(StyledSpan::new(block_indent, Style::new()), CopySpanKind::Decoration)]
        } else {
            Vec::new()
        };
        let wrap_opts = WrapOptions {
            first_prefix: prefix.clone(),
            continuation_prefix: prefix,
            final_break: RowBreakKind::BlockBoundary,
            preserve_whitespace: false,
        };
        let mut rows = wrap_spans(&[WrapInputSpan::content(compact, math_style)], width, &wrap_opts);
        if copy_mode == MathCopyMode::LatexSource {
            attach_source_copy_spans(&mut rows, effective_indent_w, source);
        }
        return Some(rows);
    }

    let total = lines_2d.len();
    let mut rows = Vec::with_capacity(total);
    for (idx, line) in lines_2d.iter().enumerate() {
        let brk = if idx + 1 == total {
            RowBreakKind::BlockBoundary
        } else {
            RowBreakKind::HardNewline
        };
        let styled_spans = style_math_line(line, math_style, accent_style);
        let content_w: usize = styled_spans.iter().map(StyledSpan::display_width).sum();

        let mut cells = Vec::with_capacity(styled_spans.len() + 1);
        let mut copy_spans = Vec::with_capacity(2);
        if effective_indent_w > 0 {
            cells.push(StyledSpan::new(block_indent, Style::new()));
            copy_spans.push(CopySpan {
                col_start: 0,
                col_end: effective_indent_w,
                kind: CopySpanKind::Decoration,
            });
        }
        cells.extend(styled_spans);
        if copy_mode == MathCopyMode::RenderedUnicode {
            copy_spans.push(CopySpan {
                col_start: effective_indent_w,
                col_end: effective_indent_w + content_w,
                kind: CopySpanKind::Literal((*line).to_string()),
            });
        }
        rows.push(StyledRow {
            cells,
            copy_spans,
            line_break: brk,
            soft_wrap_bridge: String::new(),
        });
    }
    if copy_mode == MathCopyMode::LatexSource {
        attach_source_copy_spans(&mut rows, effective_indent_w, source);
    }
    Some(rows)
}

fn is_structural_math_glyph(ch: char) -> bool {
    matches!(
        ch,
        '─' | '│' | '║' | '⎛' | '⎞' | '⎜' | '⎟' | '⎝' | '⎠' | '⎡' | '⎤' | '⎢' | '⎥' | '⎣' | '⎦'
            | '⎧' | '⎫' | '⎨' | '⎬' | '⎩' | '⎭' | '∑' | '∏' | '∐' | '∫' | '∬' | '∭' | '∮'
    )
}

fn style_math_line(line: &str, math_style: Style, accent_style: Style) -> Vec<StyledSpan> {
    let mut spans: Vec<StyledSpan> = Vec::new();
    let mut cur = String::new();
    let mut cur_accent = false;
    for ch in line.chars() {
        let is_accent = is_structural_math_glyph(ch);
        if !cur.is_empty() && is_accent != cur_accent {
            let st = if cur_accent { accent_style } else { math_style };
            spans.push(StyledSpan::new(std::mem::take(&mut cur), st));
        }
        cur_accent = is_accent;
        cur.push(ch);
    }
    if !cur.is_empty() {
        let st = if cur_accent { accent_style } else { math_style };
        spans.push(StyledSpan::new(cur, st));
    }
    spans
}

/// Render a LaTeX math expression as terminal-friendly Unicode/2D text.
/// Returns `None` when the expression contains unsupported or malformed syntax.
pub fn render_latex(source: &str, options: LatexOptions) -> Option<String> {
    if contains_internal_sentinel(source) {
        return None;
    }
    let mut layout_nodes = Vec::new();
    let rendered = LatexParser::new(source, &mut layout_nodes, options.display, 0).render()?;
    if layout_nodes.is_empty() {
        return Some(rendered.replace(PROTECTED_SPACE, " "));
    }
    let lines = render_layout(&rendered, &layout_nodes, 0)?.lines;
    let indentation = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.bytes().take_while(|&b| b == b' ').count())
        .min()
        .unwrap_or(0);
    let joined = lines
        .iter()
        .map(|line| {
            let skip = line.bytes().take(indentation).take_while(|&b| b == b' ').count();
            line[skip..].trim_end()
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(joined.trim_end().replace(PROTECTED_SPACE, " "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use layout::{LAYOUT_MARKER_END, LAYOUT_MARKER_START};
    use metis_tui_render::{MarkdownOptions, SelectionExtractor, SelectionRange, render_markdown};

    #[test]
    fn renders_greek_operators_scripts_and_roots_inline() {
        let out = render_latex(r"\alpha^2 + \beta_i \le \sqrt{x + y}", LatexOptions::default()).unwrap();
        assert_eq!(out, "α² + βᵢ ≤ √(x + y)");

        let cube = render_latex(r"\sqrt[3]{27} = 3, \sqrt[n]{x}", LatexOptions::default()).unwrap();
        assert_eq!(cube, "∛27 = 3, ⁿ√x");

        let neg = render_latex(r"x \not\in \mathbb{R}", LatexOptions::default()).unwrap();
        assert_eq!(neg, "x ∉ ℝ");
    }

    #[test]
    fn renders_2d_stacked_fraction_and_limits_in_display_mode() {
        let frac = render_latex(r"x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}", LatexOptions { display: true }).unwrap();
        let lines: Vec<&str> = frac.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("-b ± √(b² - 4ac)"));
        assert!(lines[1].contains("x =") && lines[1].contains("───"));
        assert!(lines[2].contains("2a"));

        let sum = render_latex(r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}", LatexOptions { display: true }).unwrap();
        let sum_lines: Vec<&str> = sum.lines().collect();
        assert_eq!(sum_lines.len(), 3);
        assert!(sum_lines[0].contains('n') && sum_lines[0].contains("n(n+1)"));
        assert!(sum_lines[1].contains('∑') && sum_lines[1].contains('─'));
        assert!(sum_lines[2].contains("i=1") && sum_lines[2].contains('2'));
    }

    #[test]
    fn renders_matrices_cases_and_align_environments() {
        let mat = render_latex(
            r"A = \begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}",
            LatexOptions { display: true },
        )
        .unwrap();
        assert!(mat.contains("⎛ 1 │ 2 ⎞"));
        assert!(mat.contains("⎝ 3 │ 4 ⎠"));

        let cases = render_latex(
            r"|x| = \begin{cases} x & x \ge 0 \\ -x & \text{otherwise} \end{cases}",
            LatexOptions { display: true },
        )
        .unwrap();
        assert!(cases.contains("⎧ x  if x ≥ 0"));
        assert!(cases.contains("⎩ -x otherwise"));
    }

    #[test]
    fn rejects_malformed_or_unknown_commands_cleanly() {
        assert_eq!(render_latex(r"\unknowncmd{x}", LatexOptions::default()), None);
        assert_eq!(render_latex(r"\frac{1}{2", LatexOptions::default()), None);
        assert_eq!(render_latex(r"\begin{pmatrix} 1 & 2", LatexOptions::default()), None);
    }

    #[test]
    fn rejects_pua_sentinel_injection_and_deep_recursion_without_stack_overflow() {
        let injected = format!("\\frac{{{LAYOUT_MARKER_START}0{LAYOUT_MARKER_END}}}{{2}}");
        assert_eq!(render_latex(&injected, LatexOptions { display: true }), None);
        assert_eq!(render_latex("a\0b", LatexOptions::default()), None);

        let deep_braces = format!("{}{}{}", "{".repeat(120), "x", "}".repeat(120));
        assert_eq!(render_latex(&deep_braces, LatexOptions { display: true }), None);

        let mut deep_frac = "x".to_string();
        for _ in 0..80 {
            deep_frac = format!("\\frac{{1}}{{{deep_frac}}}");
        }
        assert_eq!(render_latex(&deep_frac, LatexOptions { display: true }), None);
    }

    #[test]
    fn markdown_hooks_render_math_and_preserve_clean_copy_spans() {
        let theme = Theme::metis_default();
        let hooks = LatexMarkdownHooks::default();
        let md = "Inline $\\alpha^2 + \\beta^2$ text.\n\n$$\n\\frac{a + b}{c}\n$$\n";
        let rows = render_markdown(md, 40, &theme, &MarkdownOptions::default(), &hooks);

        let all_plain: String = rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
        assert!(all_plain.contains("α² + β²"));
        assert!(all_plain.contains("─────"));

        let copied = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 40)).unwrap();
        assert!(copied.contains("Inline α² + β² text."));
        assert!(copied.contains(r"\frac{a + b}{c}"));
        assert!(!copied.contains("─────"), "2D fraction bar must not leak into copied text: {copied:?}");
    }

    #[test]
    fn display_math_falls_back_to_wrapped_1d_when_narrow() {
        let theme = Theme::metis_default();
        let hooks = LatexMarkdownHooks::default();
        let rows = hooks
            .render_math_block(r"\frac{a + b + c + d + e + f}{g + h}", 14, &theme)
            .unwrap();
        assert!(rows.iter().all(|r| r.display_width() <= 14));
        let copied = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 20)).unwrap();
        assert_eq!(copied, r"\frac{a + b + c + d + e + f}{g + h}");
    }
}
