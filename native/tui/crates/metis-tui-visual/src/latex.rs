//! Pure-Rust LaTeX 2D Unicode/ASCII math renderer aligned with `pi-tui/src/latex.ts`
//! plus `metis_tui_render::MarkdownHooks` integration with semantic `CopySpan` provenance.

use metis_tui_render::{
    CopySpan, CopySpanKind, MarkdownHooks, RowBreakKind, Style, StyledRow, StyledSpan, Theme,
    ThemeToken, WrapInputSpan, WrapOptions, display_width, wrap_spans,
};

const LAYOUT_MARKER_START: char = '\u{F0000}';
const LAYOUT_MARKER_END: char = '\u{F0001}';
const PROTECTED_SPACE: char = '\u{F0002}';
const NAMED_OPERATOR_START: char = '\u{F0004}';
const NAMED_OPERATOR_END: char = '\u{F0005}';
const NEGATIVE_SPACE: &str = "\u{0000}";
const MAX_LATEX_DEPTH: usize = 64;

fn contains_internal_sentinel(source: &str) -> bool {
    source
        .chars()
        .any(|c| c == '\0' || ('\u{F0000}'..='\u{F0005}').contains(&c))
}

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
        let mut prefix = Vec::new();
        let effective_indent_w = if !block_indent.is_empty() && indent_w < width {
            prefix.push((
                StyledSpan::new(block_indent, Style::new()),
                CopySpanKind::Decoration,
            ));
            indent_w
        } else {
            0
        };
        let wrap_opts = WrapOptions {
            first_prefix: prefix.clone(),
            continuation_prefix: prefix,
            final_break: RowBreakKind::BlockBoundary,
            preserve_whitespace: false,
        };
        let mut rows = wrap_spans(&[WrapInputSpan::content(compact, math_style)], width, &wrap_opts);
        if copy_mode == MathCopyMode::LatexSource {
            apply_source_copy_spans(&mut rows, effective_indent_w, source);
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
        let mut col = 0usize;
        if !block_indent.is_empty() && indent_w < width {
            cells.push(StyledSpan::new(block_indent, Style::new()));
            copy_spans.push(CopySpan {
                col_start: 0,
                col_end: indent_w,
                kind: CopySpanKind::Decoration,
            });
            col = indent_w;
        }
        cells.extend(styled_spans);
        let kind = match copy_mode {
            MathCopyMode::LatexSource => {
                if idx == 0 {
                    CopySpanKind::Literal(source.to_string())
                } else {
                    CopySpanKind::Decoration
                }
            }
            MathCopyMode::RenderedUnicode => CopySpanKind::Literal((*line).to_string()),
        };
        copy_spans.push(CopySpan {
            col_start: col,
            col_end: col + content_w,
            kind,
        });
        rows.push(StyledRow {
            cells,
            copy_spans,
            line_break: brk,
            soft_wrap_bridge: String::new(),
        });
    }
    Some(rows)
}

fn apply_source_copy_spans(rows: &mut [StyledRow], indent_w: usize, source: &str) {
    for (idx, row) in rows.iter_mut().enumerate() {
        let total_w = row.display_width();
        row.copy_spans.clear();
        if indent_w > 0 && total_w >= indent_w {
            row.copy_spans.push(CopySpan {
                col_start: 0,
                col_end: indent_w,
                kind: CopySpanKind::Decoration,
            });
        }
        let start = indent_w.min(total_w);
        if idx == 0 {
            row.copy_spans.push(CopySpan {
                col_start: start,
                col_end: total_w,
                kind: CopySpanKind::Literal(source.to_string()),
            });
        } else if total_w > start {
            row.copy_spans.push(CopySpan {
                col_start: start,
                col_end: total_w,
                kind: CopySpanKind::Decoration,
            });
        }
    }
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

// ---------------------------------------------------------------------------
// Symbol & operator tables
// ---------------------------------------------------------------------------

fn lookup_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "varkappa" => "ϰ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "·",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "oslash" => "⊘",
        "odot" => "⊙",
        "bigcirc" => "○",
        "dagger" => "†",
        "ddagger" => "‡",
        "amalg" => "⨿",
        "uplus" => "⊎",
        "sqcap" => "⊓",
        "sqcup" => "⊔",
        "bowtie" | "Join" => "⋈",
        "ltimes" => "⋉",
        "rtimes" => "⋊",
        "leftouterjoin" => "⟕",
        "rightouterjoin" => "⟖",
        "fullouterjoin" => "⟗",
        "triangleleft" => "◁",
        "triangleright" => "▷",
        "wr" => "≀",
        "cap" => "∩",
        "cup" => "∪",
        "bigcap" => "⋂",
        "bigcup" => "⋃",
        "bigwedge" => "⋀",
        "bigvee" => "⋁",
        "bigsqcup" => "⨆",
        "biguplus" => "⨄",
        "bigoplus" => "⨁",
        "bigotimes" => "⨂",
        "bigodot" => "⨀",
        "setminus" => "∖",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "sqsubset" => "⊏",
        "sqsupset" => "⊐",
        "sqsubseteq" => "⊑",
        "sqsupseteq" => "⊒",
        "prec" => "≺",
        "preceq" => "≼",
        "succ" => "≻",
        "succeq" => "≽",
        "ll" => "≪",
        "gg" => "≫",
        "le" | "leq" | "leqslant" => "≤",
        "ge" | "geq" | "geqslant" => "≥",
        "ne" | "neq" => "≠",
        "equiv" => "≡",
        "approx" => "≈",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "asymp" => "≍",
        "doteq" => "≐",
        "propto" => "∝",
        "parallel" => "∥",
        "perp" | "bot" => "⊥",
        "mid" => "∣",
        "vdash" => "⊢",
        "dashv" => "⊣",
        "models" => "⊨",
        "Vdash" => "⊩",
        "Vvdash" => "⊪",
        "nvdash" => "⊬",
        "nvDash" => "⊭",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "to" | "rightarrow" | "longrightarrow" => "→",
        "leftarrow" | "longleftarrow" | "gets" => "←",
        "leftrightarrow" | "longleftrightarrow" => "↔",
        "hookleftarrow" => "↩",
        "hookrightarrow" => "↪",
        "twoheadleftarrow" => "↞",
        "twoheadrightarrow" => "↠",
        "leftharpoonup" => "↼",
        "leftharpoondown" => "↽",
        "rightharpoonup" => "⇀",
        "rightharpoondown" => "⇁",
        "rightleftharpoons" => "⇌",
        "leftrightharpoons" => "⇋",
        "nearrow" => "↗",
        "searrow" => "↘",
        "swarrow" => "↙",
        "nwarrow" => "↖",
        "rightsquigarrow" | "leadsto" => "⇝",
        "Rightarrow" | "Longrightarrow" | "implies" => "⇒",
        "Leftarrow" | "Longleftarrow" => "⇐",
        "Leftrightarrow" | "Longleftrightarrow" | "iff" => "⇔",
        "mapsto" | "longmapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "partial" => "∂",
        "nabla" => "∇",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "infty" => "∞",
        "emptyset" | "varnothing" => "∅",
        "angle" => "∠",
        "therefore" => "∴",
        "because" => "∵",
        "aleph" => "ℵ",
        "beth" => "ℶ",
        "gimel" => "ℷ",
        "daleth" => "ℸ",
        "top" => "⊤",
        "triangle" => "△",
        "square" => "□",
        "lozenge" => "◊",
        "checkmark" => "✓",
        "complement" => "∁",
        "wp" => "℘",
        "prime" => "′",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "Im" => "ℑ",
        "Re" => "ℜ",
        "langle" => "⟨",
        "rangle" => "⟩",
        "vert" | "lvert" | "rvert" => "|",
        "Vert" | "lVert" | "rVert" => "‖",
        "lbrace" => "{",
        "rbrace" => "}",
        "backslash" => "\\",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "colon" => ":",
        _ => return None,
    })
}

fn is_named_operator(cmd: &str) -> bool {
    matches!(
        cmd,
        "arccos"
            | "arcsin"
            | "arctan"
            | "arg"
            | "cos"
            | "cosh"
            | "cot"
            | "coth"
            | "csc"
            | "deg"
            | "det"
            | "dim"
            | "exp"
            | "gcd"
            | "hom"
            | "inf"
            | "ker"
            | "lg"
            | "lim"
            | "liminf"
            | "limsup"
            | "ln"
            | "log"
            | "max"
            | "min"
            | "Pr"
            | "sec"
            | "sin"
            | "sinh"
            | "sup"
            | "tan"
            | "tanh"
    )
}

fn is_limit_operator(cmd: &str) -> bool {
    matches!(
        cmd,
        "argmax" | "argmin" | "inf" | "injlim" | "lim" | "liminf" | "limsup" | "max" | "min" | "projlim" | "sup"
    )
}

fn is_display_limit_symbol(cmd: &str) -> bool {
    matches!(
        cmd,
        "bigcap"
            | "bigcup"
            | "bigodot"
            | "bigoplus"
            | "bigotimes"
            | "bigsqcup"
            | "biguplus"
            | "bigvee"
            | "bigwedge"
            | "coprod"
            | "int"
            | "iint"
            | "iiint"
            | "oint"
            | "prod"
            | "sum"
    )
}

fn is_relation_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "Leftarrow"
            | "Leftrightarrow"
            | "Longleftarrow"
            | "Longleftrightarrow"
            | "Longrightarrow"
            | "Rightarrow"
            | "Join"
            | "Vdash"
            | "Vvdash"
            | "approx"
            | "asymp"
            | "bowtie"
            | "cong"
            | "dashv"
            | "fullouterjoin"
            | "doteq"
            | "downarrow"
            | "equiv"
            | "ge"
            | "geq"
            | "geqslant"
            | "gets"
            | "gg"
            | "hookleftarrow"
            | "hookrightarrow"
            | "iff"
            | "implies"
            | "in"
            | "leadsto"
            | "le"
            | "leftarrow"
            | "leftharpoondown"
            | "leftharpoonup"
            | "leftrightarrow"
            | "leftrightharpoons"
            | "leftouterjoin"
            | "leq"
            | "leqslant"
            | "ll"
            | "longleftarrow"
            | "longleftrightarrow"
            | "longmapsto"
            | "longrightarrow"
            | "ltimes"
            | "mapsto"
            | "mid"
            | "models"
            | "ne"
            | "nearrow"
            | "neq"
            | "ni"
            | "notin"
            | "nvdash"
            | "nvDash"
            | "nwarrow"
            | "parallel"
            | "perp"
            | "prec"
            | "preceq"
            | "propto"
            | "rightharpoondown"
            | "rightharpoonup"
            | "rightleftharpoons"
            | "rightouterjoin"
            | "rightarrow"
            | "rightsquigarrow"
            | "rtimes"
            | "searrow"
            | "sim"
            | "simeq"
            | "sqsubset"
            | "sqsubseteq"
            | "sqsupset"
            | "sqsupseteq"
            | "subset"
            | "subseteq"
            | "succ"
            | "succeq"
            | "supset"
            | "supseteq"
            | "swarrow"
            | "to"
            | "triangleleft"
            | "triangleright"
            | "twoheadleftarrow"
            | "twoheadrightarrow"
            | "uparrow"
            | "vdash"
    )
}

fn lookup_negated(sym: &str) -> Option<&'static str> {
    Some(match sym {
        "<" => "≮",
        ">" => "≯",
        "=" => "≠",
        "∈" => "∉",
        "∋" => "∌",
        "∣" => "∤",
        "∥" => "∦",
        "∼" => "≁",
        "≃" => "≄",
        "≅" => "≇",
        "≈" => "≉",
        "≡" => "≢",
        "≤" => "≰",
        "≥" => "≱",
        "≺" => "⊀",
        "≻" => "⊁",
        "⊂" => "⊄",
        "⊃" => "⊅",
        "⊆" => "⊈",
        "⊇" => "⊉",
        "⊢" => "⊬",
        "⊨" => "⊭",
        "↔" => "↮",
        "←" => "↚",
        "→" => "↛",
        "⇒" => "⇏",
        "⇐" => "⇍",
        "⇔" => "⇎",
        "≼" => "⋠",
        "≽" => "⋡",
        _ => return None,
    })
}

fn lookup_blackboard(ch: char) -> Option<char> {
    Some(match ch {
        'C' => 'ℂ',
        'H' => 'ℍ',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        _ => return None,
    })
}

fn lookup_superscript(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'i' => 'ⁱ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'n' => 'ⁿ',
        'o' => 'ᵒ',
        'p' => 'ᵖ',
        'r' => 'ʳ',
        's' => 'ˢ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'z' => 'ᶻ',
        _ => return None,
    })
}

fn lookup_subscript(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        _ => return None,
    })
}

fn lookup_accent(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "acute" => "\u{0301}",
        "bar" | "overline" => "\u{0305}",
        "breve" => "\u{0306}",
        "check" => "\u{030C}",
        "ddot" => "\u{0308}",
        "dot" => "\u{0307}",
        "grave" => "\u{0300}",
        "hat" | "widehat" => "\u{0302}",
        "mathring" => "\u{030A}",
        "overleftarrow" => "\u{20D6}",
        "overleftrightarrow" => "\u{20E1}",
        "overrightarrow" | "vec" => "\u{20D7}",
        "tilde" | "widetilde" => "\u{0303}",
        "underline" => "\u{0332}",
        _ => return None,
    })
}

fn is_spacing_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "," | ":" | ";" | " " | ">" | "enspace" | "enskip" | "medspace" | "quad" | "qquad" | "thickspace" | "thinspace"
    )
}

fn is_negative_spacing_command(cmd: &str) -> bool {
    matches!(cmd, "!" | "negmedspace" | "negthickspace" | "negthinspace")
}

fn is_font_switch_command(cmd: &str) -> bool {
    matches!(cmd, "bf" | "cal" | "it" | "rm" | "sf" | "sl" | "tt")
}

fn is_ignored_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "displaystyle" | "limits" | "nolimits" | "scriptstyle" | "scriptscriptstyle" | "textstyle"
    )
}

fn is_size_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "big" | "Big" | "bigg" | "Bigg" | "bigl" | "Bigl" | "biggl" | "Biggl" | "bigr" | "Bigr" | "biggr" | "Biggr"
    )
}

fn is_plain_wrapper(cmd: &str) -> bool {
    matches!(
        cmd,
        "emph"
            | "mathcal"
            | "mathbf"
            | "mathfrak"
            | "mathit"
            | "mathrm"
            | "mathnormal"
            | "mathscr"
            | "mathsf"
            | "mathtt"
            | "mathup"
            | "mbox"
            | "overbrace"
            | "pmb"
            | "smash"
            | "substack"
            | "text"
            | "textbf"
            | "textit"
            | "textmd"
            | "textnormal"
            | "textrm"
            | "textsc"
            | "textsf"
            | "textsl"
            | "texttt"
            | "textup"
            | "underbrace"
            | "bm"
            | "boldsymbol"
    )
}

// ---------------------------------------------------------------------------
// Formatting & normalization helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    Sub,
    Sup,
}

fn normalize_script_value(value: &str) -> String {
    let trimmed = value.trim();
    let mut out = String::with_capacity(trimmed.len());
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let next_op = j < chars.len() && matches!(chars[j], '=' | '+' | '-');
            let prev_op = out.chars().last().is_some_and(|c| matches!(c, '=' | '+' | '-'));
            if !next_op && !prev_op {
                out.push(' ');
            }
            i = j;
        } else {
            out.push(ch);
            i += 1;
        }
    }
    out
}

fn format_unicode_script(value: &str, kind: ScriptKind) -> Option<String> {
    let norm = normalize_script_value(value);
    if norm.is_empty() {
        return Some(String::new());
    }
    let mut out = String::with_capacity(norm.len() * 2);
    for ch in norm.chars() {
        let mapped = match kind {
            ScriptKind::Sub => lookup_subscript(ch)?,
            ScriptKind::Sup => lookup_superscript(ch)?,
        };
        out.push(mapped);
    }
    Some(out)
}

fn format_script(value: &str, kind: ScriptKind) -> String {
    let norm = normalize_script_value(value);
    if let Some(unicode) = format_unicode_script(&norm, kind) {
        return unicode;
    }
    let prefix = match kind {
        ScriptKind::Sub => '_',
        ScriptKind::Sup => '^',
    };
    let char_count = norm.chars().count();
    let all_ascii_alpha = !norm.is_empty() && norm.bytes().all(|b| b.is_ascii_alphabetic());
    if char_count == 1 || (kind == ScriptKind::Sub && all_ascii_alpha) {
        format!("{prefix}{norm}")
    } else {
        format!("{prefix}({norm})")
    }
}

fn is_simple_alnum_dot(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '.')
}

fn is_simple_num_dot(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_numeric() || c == '.')
}

fn format_fraction(numerator: &str, denominator: &str) -> String {
    let num = numerator.trim();
    let den = denominator.trim();
    let simple_num = is_simple_alnum_dot(num);
    let simple_den = is_simple_num_dot(den) || den.chars().count() == 1;
    let n = if simple_num { num.to_string() } else { format!("({num})") };
    let d = if simple_den { den.to_string() } else { format!("({den})") };
    format!("{n}/{d}")
}

fn format_root(value: &str, symbol: &str) -> String {
    let v = value.trim();
    if is_simple_alnum_dot(v) {
        format!("{symbol}{v}")
    } else {
        format!("{symbol}({v})")
    }
}

fn normalize_output(value: &str) -> String {
    // Expand NAMED_OPERATOR_START / END spacing rules before collapsing whitespace.
    let chars: Vec<char> = value.chars().collect();
    let mut expanded = String::with_capacity(value.len());
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == NAMED_OPERATOR_START {
            if let Some(&prev) = idx.checked_sub(1).and_then(|p| chars.get(p))
                && (prev.is_alphanumeric() || matches!(prev, ')' | ']' | '}' | LAYOUT_MARKER_END))
            {
                expanded.push(' ');
            }
        } else if ch == NAMED_OPERATOR_END {
            if let Some(&next) = chars.get(idx + 1)
                && (next.is_alphanumeric() || matches!(next, '√' | LAYOUT_MARKER_START))
            {
                expanded.push(' ');
            }
        } else {
            expanded.push(ch);
        }
    }

    let raw_lines: Vec<String> = expanded
        .split('\n')
        .map(|line| {
            let mut collapsed = String::with_capacity(line.len());
            let mut prev_space = false;
            for ch in line.chars() {
                if ch == ' ' || ch == '\t' {
                    if !prev_space {
                        collapsed.push(' ');
                        prev_space = true;
                    }
                } else {
                    collapsed.push(ch);
                    prev_space = false;
                }
            }
            collapsed.trim().to_string()
        })
        .collect();

    let len = raw_lines.len();
    let filtered: Vec<&str> = raw_lines
        .iter()
        .enumerate()
        .filter(|(i, l)| !l.is_empty() || (*i > 0 && *i + 1 < len))
        .map(|(_, l)| l.as_str())
        .collect();
    filtered.join("\n").trim().to_string()
}

// ---------------------------------------------------------------------------
// 2D Layout Engine
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum LayoutNode {
    Fraction {
        numerator: String,
        denominator: String,
    },
    Operator {
        operator: String,
        lower: Option<String>,
        upper: Option<String>,
    },
    Script {
        lower: Option<String>,
        upper: Option<String>,
    },
    Matrix {
        lines: Vec<String>,
        baseline: usize,
    },
}

#[derive(Clone, Debug)]
struct Layout {
    lines: Vec<String>,
    width: usize,
    baseline: usize,
}

fn layout_display_width(s: &str) -> usize {
    // PROTECTED_SPACE renders as 1 column (becomes ' ' after layout).
    let mut w = 0usize;
    let mut chunk_start = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == PROTECTED_SPACE {
            if idx > chunk_start {
                w += display_width(&s[chunk_start..idx]);
            }
            w += 1;
            chunk_start = idx + ch.len_utf8();
        }
    }
    if chunk_start < s.len() {
        w += display_width(&s[chunk_start..]);
    }
    w
}

fn pad_layout_line(line: &str, width: usize, centered: bool) -> String {
    let w = layout_display_width(line);
    let padding = width.saturating_sub(w);
    let left = if centered { padding / 2 } else { 0 };
    let right = padding - left;
    let mut out = String::with_capacity(line.len() + padding);
    for _ in 0..left {
        out.push(' ');
    }
    out.push_str(line);
    for _ in 0..right {
        out.push(' ');
    }
    out
}

fn join_layouts(layouts: &[Layout]) -> Layout {
    if layouts.is_empty() {
        return Layout {
            lines: vec![String::new()],
            width: 0,
            baseline: 0,
        };
    }
    let baseline = layouts.iter().map(|l| l.baseline).max().unwrap_or(0);
    let below = layouts
        .iter()
        .map(|l| l.lines.len().saturating_sub(l.baseline + 1))
        .max()
        .unwrap_or(0);
    let total_rows = baseline + below + 1;
    let mut lines = Vec::with_capacity(total_rows);
    for row in 0..total_rows {
        let mut line = String::new();
        for layout in layouts {
            let source_row = (row as isize) - (baseline as isize) + (layout.baseline as isize);
            if source_row >= 0 && (source_row as usize) < layout.lines.len() {
                line.push_str(&pad_layout_line(
                    &layout.lines[source_row as usize],
                    layout.width,
                    false,
                ));
            } else {
                for _ in 0..layout.width {
                    line.push(' ');
                }
            }
        }
        lines.push(line.trim_end().to_string());
    }
    Layout {
        lines,
        width: layouts.iter().map(|l| l.width).sum(),
        baseline,
    }
}

fn find_next_layout_marker(s: &str, from: usize) -> Option<(usize, usize, usize)> {
    let rest = &s[from..];
    let rel_start = rest.find(LAYOUT_MARKER_START)?;
    let abs_start = from + rel_start;
    let digits_start = abs_start + LAYOUT_MARKER_START.len_utf8();
    let rel_end = s[digits_start..].find(LAYOUT_MARKER_END)?;
    let abs_end = digits_start + rel_end;
    let idx: usize = s[digits_start..abs_end].parse().ok()?;
    Some((abs_start, abs_end + LAYOUT_MARKER_END.len_utf8(), idx))
}

fn trailing_layout_marker_index(s: &str) -> Option<usize> {
    let without_end = s.strip_suffix(LAYOUT_MARKER_END)?;
    let start_pos = without_end.rfind(LAYOUT_MARKER_START)?;
    let digits = &without_end[start_pos + LAYOUT_MARKER_START.len_utf8()..];
    digits.parse().ok()
}

fn render_layout(source: &str, nodes: &[LayoutNode], depth: usize) -> Option<Layout> {
    if depth > MAX_LATEX_DEPTH {
        return None;
    }
    let mut rendered_lines: Vec<String> = Vec::new();
    let mut first_baseline = 0usize;

    for source_line in source.split('\n') {
        let mut layouts: Vec<Layout> = Vec::new();
        let mut position = 0usize;
        let mut previous_is_matrix = false;
        let mut had_previous = false;

        while let Some((marker_start, marker_end, node_idx)) = find_next_layout_marker(source_line, position) {
            let Some(node) = nodes.get(node_idx) else {
                position = marker_end;
                continue;
            };
            let cur_is_matrix = matches!(node, LayoutNode::Matrix { .. });
            if marker_start > position {
                let sliced = &source_line[position..marker_start];
                let trimmed = if had_previous { sliced.trim_start() } else { sliced }.trim_end();
                let preserve_lead = previous_is_matrix && sliced.chars().next().is_some_and(char::is_whitespace);
                let preserve_trail = cur_is_matrix && sliced.chars().last().is_some_and(char::is_whitespace);
                let text = if !trimmed.is_empty() {
                    format!(
                        "{}{trimmed}{}",
                        if preserve_lead { " " } else { "" },
                        if preserve_trail { " " } else { "" }
                    )
                } else if preserve_lead || preserve_trail {
                    " ".to_string()
                } else {
                    String::new()
                };
                let w = layout_display_width(&text);
                layouts.push(Layout {
                    lines: vec![text],
                    width: w,
                    baseline: 0,
                });
            }

            let node_layout = match node {
                LayoutNode::Fraction { numerator, denominator } => {
                    let num = render_layout(numerator, nodes, depth + 1)?;
                    let den = render_layout(denominator, nodes, depth + 1)?;
                    let content_w = num.width.max(den.width).max(1);
                    let width = content_w + 2;
                    let mut lines = Vec::with_capacity(num.lines.len() + 1 + den.lines.len());
                    for l in &num.lines {
                        lines.push(pad_layout_line(l, width, true));
                    }
                    lines.push(format!(" {} ", "─".repeat(content_w)));
                    for l in &den.lines {
                        lines.push(pad_layout_line(l, width, true));
                    }
                    Layout {
                        lines,
                        width,
                        baseline: num.lines.len(),
                    }
                }
                LayoutNode::Operator { operator, lower, upper } => {
                    let op_w = layout_display_width(operator);
                    let low_w = lower.as_deref().map_or(0, layout_display_width);
                    let up_w = upper.as_deref().map_or(0, layout_display_width);
                    let content_w = op_w.max(low_w).max(up_w);
                    let mut lines = Vec::new();
                    if let Some(u) = upper {
                        lines.push(format!("{} ", pad_layout_line(u, content_w, true)));
                    }
                    lines.push(format!("{} ", pad_layout_line(operator, content_w, true)));
                    if let Some(l) = lower {
                        lines.push(format!("{} ", pad_layout_line(l, content_w, true)));
                    }
                    Layout {
                        lines,
                        width: content_w + 1,
                        baseline: usize::from(upper.is_some()),
                    }
                }
                LayoutNode::Script { lower, upper } => {
                    let up = match upper.as_deref() {
                        Some(s) => Some(render_layout(s, nodes, depth + 1)?),
                        None => None,
                    };
                    let low = match lower.as_deref() {
                        Some(s) => Some(render_layout(s, nodes, depth + 1)?),
                        None => None,
                    };
                    let width = up.as_ref().map_or(0, |l| l.width).max(low.as_ref().map_or(0, |l| l.width));
                    let mut lines = Vec::new();
                    let baseline = up.as_ref().map_or(0, |l| l.lines.len());
                    if let Some(u) = &up {
                        for l in &u.lines {
                            lines.push(pad_layout_line(l, width, false));
                        }
                    }
                    lines.push(" ".repeat(width));
                    if let Some(l) = &low {
                        for line in &l.lines {
                            lines.push(pad_layout_line(line, width, false));
                        }
                    }
                    Layout { lines, width, baseline }
                }
                LayoutNode::Matrix { lines, baseline } => {
                    let width = lines.iter().map(|l| layout_display_width(l)).max().unwrap_or(0);
                    let padded = lines.iter().map(|l| pad_layout_line(l, width, false)).collect();
                    Layout {
                        lines: padded,
                        width,
                        baseline: *baseline,
                    }
                }
            };
            layouts.push(node_layout);
            position = marker_end;
            had_previous = true;
            previous_is_matrix = cur_is_matrix;
        }

        if position < source_line.len() {
            let sliced = &source_line[position..];
            let trimmed = if had_previous { sliced.trim_start() } else { sliced };
            let text = if previous_is_matrix && sliced.chars().next().is_some_and(char::is_whitespace) {
                format!(" {trimmed}")
            } else {
                trimmed.to_string()
            };
            let w = layout_display_width(&text);
            layouts.push(Layout {
                lines: vec![text],
                width: w,
                baseline: 0,
            });
        }

        let line_layout = join_layouts(&layouts);
        if rendered_lines.is_empty() {
            first_baseline = line_layout.baseline;
        }
        rendered_lines.extend(line_layout.lines);
    }

    let width = rendered_lines.iter().map(|l| layout_display_width(l)).max().unwrap_or(0);
    Some(Layout {
        lines: rendered_lines,
        width,
        baseline: first_baseline,
    })
}

// ---------------------------------------------------------------------------
// Recursive-Descent LaTeX Parser
// ---------------------------------------------------------------------------

struct LatexParser<'a> {
    source: &'a str,
    layout_nodes: &'a mut Vec<LayoutNode>,
    display: bool,
    pos: usize,
    supported: bool,
    stack_fractions: bool,
    script_depth: usize,
    depth: usize,
}

impl<'a> LatexParser<'a> {
    fn new(source: &'a str, layout_nodes: &'a mut Vec<LayoutNode>, display: bool, depth: usize) -> Self {
        Self {
            source,
            layout_nodes,
            display,
            pos: 0,
            supported: depth <= MAX_LATEX_DEPTH,
            stack_fractions: true,
            script_depth: 0,
            depth,
        }
    }

    fn enter_depth(&mut self) -> bool {
        if self.depth >= MAX_LATEX_DEPTH {
            self.supported = false;
            return false;
        }
        self.depth += 1;
        true
    }

    fn exit_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn peek(&self) -> Option<char> {
        self.source[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn render(&mut self) -> Option<String> {
        let rendered = self.parse_sequence(None);
        if !self.supported || self.pos != self.source.len() {
            return None;
        }
        Some(normalize_output(&rendered))
    }

    fn parse_sequence(&mut self, end_char: Option<char>) -> String {
        if !self.supported || !self.enter_depth() {
            return String::new();
        }
        let mut result = String::new();
        while self.supported
            && let Some(ch) = self.peek()
        {
            if Some(ch) == end_char {
                self.bump();
                self.exit_depth();
                return result;
            }
            if ch == '}' {
                self.supported = false;
                self.exit_depth();
                return result;
            }
            if ch == '{' {
                self.bump();
                result.push_str(&self.parse_sequence(Some('}')));
                continue;
            }
            if ch == '\\' {
                let cmd = self.parse_command();
                if cmd == NEGATIVE_SPACE {
                    let trimmed_len = result.trim_end().len();
                    result.truncate(trimmed_len);
                    if result.ends_with(NAMED_OPERATOR_END) {
                        result.pop();
                    }
                } else {
                    result.push_str(&cmd);
                }
                continue;
            }
            if ch == '^' || ch == '_' {
                self.bump();
                let trimmed_len = result.trim_end().len();
                result.truncate(trimmed_len);
                let script = self.parse_scripts(ch);
                if result.ends_with(NAMED_OPERATOR_END) {
                    result.pop();
                    result.push_str(&script);
                    result.push(NAMED_OPERATOR_END);
                } else {
                    result.push_str(&script);
                }
                continue;
            }
            if ch.is_whitespace() {
                self.skip_whitespace();
                result.push(' ');
                continue;
            }
            if matches!(ch, '=' | '<' | '>') {
                let trimmed_len = result.trim_end().len();
                result.truncate(trimmed_len);
                result.push(' ');
                result.push(ch);
                result.push(' ');
                self.bump();
                continue;
            }
            if ch == '&' {
                self.bump();
                continue;
            }
            if ch == '~' {
                self.bump();
                result.push(' ');
                continue;
            }
            if ch == '.'
                && let Some(idx) = trailing_layout_marker_index(&result)
                && let Some(LayoutNode::Matrix { lines, .. }) = self.layout_nodes.get_mut(idx)
                && let Some(last) = lines.last_mut()
            {
                last.push('.');
                self.bump();
                continue;
            }
            result.push(ch);
            self.bump();
        }
        if end_char.is_some() {
            self.supported = false;
        }
        self.exit_depth();
        result
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
    }

    fn skip_hspaces(&mut self) {
        while self.peek().is_some_and(|c| c == ' ' || c == '\t') {
            self.bump();
        }
    }

    fn parse_scripts(&mut self, initial_marker: char) -> String {
        let mut sub: Option<String> = None;
        let mut sup: Option<String> = None;
        let mut order: Vec<ScriptKind> = Vec::with_capacity(2);

        let mut parse_one = |parser: &mut Self, marker: char| {
            let kind = if marker == '_' { ScriptKind::Sub } else { ScriptKind::Sup };
            parser.script_depth += 1;
            let val = parser.parse_required_argument(false);
            parser.script_depth -= 1;
            match kind {
                ScriptKind::Sub => sub = Some(val),
                ScriptKind::Sup => sup = Some(val),
            }
            order.push(kind);
        };

        parse_one(self, initial_marker);
        let mut next_pos = self.pos;
        while let Some(c) = self.source[next_pos..].chars().next() {
            if c.is_whitespace() {
                next_pos += c.len_utf8();
            } else {
                break;
            }
        }
        if let Some(next_marker) = self.source[next_pos..].chars().next()
            && (next_marker == '^' || next_marker == '_')
            && next_marker != initial_marker
        {
            self.pos = next_pos + next_marker.len_utf8();
            parse_one(self, next_marker);
        }

        let sub_unicode = sub.as_deref().and_then(|s| format_unicode_script(s, ScriptKind::Sub));
        let sup_unicode = sup.as_deref().and_then(|s| format_unicode_script(s, ScriptKind::Sup));
        let blocks_layout = |val: &Option<String>| -> bool {
            let Some(v) = val.as_deref() else {
                return false;
            };
            v.contains('/')
                || (!v.contains(LAYOUT_MARKER_START)
                    && v.chars().count() > 1
                    && !v.chars().any(|c| c.is_ascii_uppercase() || c == '*' || c == '∗'))
        };
        let can_use_layout = !blocks_layout(&sub) && !blocks_layout(&sup);
        let needs_layout = self.display
            && can_use_layout
            && (self.script_depth > 0
                || (sub.is_some() && sub_unicode.is_none())
                || (sup.is_some() && sup_unicode.is_none()));

        if !needs_layout {
            let mut out = String::new();
            for kind in order {
                match kind {
                    ScriptKind::Sub => {
                        if let Some(u) = &sub_unicode {
                            out.push_str(u);
                        } else {
                            out.push_str(&format_script(sub.as_deref().unwrap_or(""), ScriptKind::Sub));
                        }
                    }
                    ScriptKind::Sup => {
                        if let Some(u) = &sup_unicode {
                            out.push_str(u);
                        } else {
                            out.push_str(&format_script(sup.as_deref().unwrap_or(""), ScriptKind::Sup));
                        }
                    }
                }
            }
            return out;
        }

        let idx = self.layout_nodes.len();
        self.layout_nodes.push(LayoutNode::Script {
            lower: sub.as_deref().map(normalize_output),
            upper: sup.as_deref().map(normalize_output),
        });
        format!("{LAYOUT_MARKER_START}{idx}{LAYOUT_MARKER_END}")
    }

    fn parse_command(&mut self) -> String {
        self.bump(); // consume '\'
        let Some(first) = self.peek() else {
            self.supported = false;
            return String::new();
        };
        if first == '\n' || first == '\r' {
            self.bump();
            if first == '\r' && self.peek() == Some('\n') {
                self.bump();
            }
            return " ".to_string();
        }
        let command: String = if first.is_ascii_alphabetic() {
            let start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                self.bump();
            }
            self.source[start..self.pos].to_string()
        } else {
            self.bump();
            first.to_string()
        };

        let cmd = command.as_str();
        if cmd == "\\" {
            return "\n".to_string();
        }
        if is_spacing_command(cmd) {
            return " ".to_string();
        }
        if is_negative_spacing_command(cmd) {
            return NEGATIVE_SPACE.to_string();
        }
        if is_font_switch_command(cmd) {
            self.skip_whitespace();
            return String::new();
        }
        if is_ignored_command(cmd) {
            return String::new();
        }
        if matches!(cmd, "{" | "}" | "$" | "%" | "#" | "_" | "&") {
            return command;
        }
        if cmd == "|" {
            return "‖".to_string();
        }
        if cmd == "not" {
            let val = self.parse_required_argument(false);
            let trimmed = val.trim();
            if let Some(neg) = lookup_negated(trimmed) {
                return format!(" {neg} ");
            }
            let mut chars = trimmed.chars();
            let Some(first_ch) = chars.next() else {
                self.supported = false;
                return String::new();
            };
            let rest: String = chars.collect();
            return format!(" {first_ch}\u{0338}{rest} ");
        }
        if is_limit_operator(cmd) {
            return self.parse_operator(cmd, false, true, true);
        }
        if let Some(sym) = lookup_symbol(cmd) {
            if is_display_limit_symbol(cmd) {
                return self.parse_operator(sym, true, true, false);
            }
            return if cmd == "cdot" || cmd == "times" || is_relation_command(cmd) {
                format!(" {sym} ")
            } else {
                sym.to_string()
            };
        }
        if is_named_operator(cmd) {
            return format!("{NAMED_OPERATOR_START}{cmd}{NAMED_OPERATOR_END}");
        }
        if is_size_command(cmd) {
            return String::new();
        }
        if matches!(cmd, "left" | "middle" | "right") {
            if self.peek() == Some('.') {
                self.bump();
            }
            return String::new();
        }
        if matches!(cmd, "frac" | "dfrac" | "tfrac") {
            let should_stack = self.display && self.stack_fractions && cmd != "tfrac";
            let numerator = self.parse_required_argument(!should_stack);
            let denominator = self.parse_required_argument(!should_stack);
            if should_stack {
                let idx = self.layout_nodes.len();
                self.layout_nodes.push(LayoutNode::Fraction {
                    numerator: normalize_output(&numerator),
                    denominator: normalize_output(&denominator),
                });
                return format!("{LAYOUT_MARKER_START}{idx}{LAYOUT_MARKER_END}");
            }
            return format_fraction(&numerator, &denominator);
        }
        if cmd == "sqrt" {
            let degree = self.parse_optional_argument().map(|s| s.trim().to_string());
            let value = self.parse_required_argument(true);
            return match degree.as_deref() {
                None | Some("2") => format_root(&value, "√"),
                Some("3") => format_root(&value, "∛"),
                Some("4") => format_root(&value, "∜"),
                Some(d) => format!("{}{}", format_script(d, ScriptKind::Sup), format_root(&value, "√")),
            };
        }
        if matches!(cmd, "boxed" | "fbox") {
            let inner = self.parse_required_argument(true);
            return format!("[{}]", inner.trim());
        }
        if matches!(cmd, "binom" | "dbinom" | "tbinom") {
            let n = self.parse_required_argument(true);
            let k = self.parse_required_argument(true);
            return format!("({n} choose {k})");
        }
        if let Some(accent) = lookup_accent(cmd) {
            let value = self.parse_required_argument(true);
            return if value.chars().count() == 1 {
                format!("{value}{accent}")
            } else {
                format!("{cmd}({value})")
            };
        }
        if cmd == "mathbb" {
            let value = self.parse_required_argument(true);
            return value.chars().map(|c| lookup_blackboard(c).unwrap_or(c)).collect();
        }
        if cmd == "operatorname" {
            let starred = self.peek() == Some('*');
            if starred {
                self.bump();
            }
            let raw = self.parse_required_argument(true);
            let op = normalize_output(&raw);
            return self.parse_operator(op.trim(), false, starred, true);
        }
        if matches!(cmd, "mod" | "bmod") {
            return " mod ".to_string();
        }
        if matches!(cmd, "pmod" | "pod") {
            let val = self.parse_required_argument(true);
            let t = val.trim();
            return if cmd == "pmod" { format!(" (mod {t})") } else { format!(" ({t})") };
        }
        if matches!(cmd, "overset" | "stackrel") {
            let upper = self.parse_required_argument(true);
            let value = self.parse_required_argument(true);
            return format!("{}{}", value.trim(), format_script(&upper, ScriptKind::Sup));
        }
        if cmd == "underset" {
            let lower = self.parse_required_argument(true);
            let value = self.parse_required_argument(true);
            return format!("{}{}", value.trim(), format_script(&lower, ScriptKind::Sub));
        }
        if is_plain_wrapper(cmd) {
            let value = self.parse_required_argument(true);
            return if cmd.starts_with("text") || cmd == "mbox" {
                value
            } else {
                value.trim().to_string()
            };
        }
        if cmd == "begin" {
            return self.parse_environment();
        }
        if cmd == "end" {
            self.supported = false;
            return String::new();
        }

        self.supported = false;
        format!("\\{cmd}")
    }

    fn parse_operator(
        &mut self,
        operator: &str,
        inline_script_lower: bool,
        display_limits: bool,
        spaced: bool,
    ) -> String {
        let mut use_display_limits = display_limits;
        let saved = self.pos;
        self.skip_hspaces();
        let rest = &self.source[self.pos..];
        if let Some(after) = rest.strip_prefix("\\limits")
            && !after.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        {
            use_display_limits = true;
            self.pos += "\\limits".len();
        } else if let Some(after) = rest.strip_prefix("\\nolimits")
            && !after.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        {
            use_display_limits = false;
            self.pos += "\\nolimits".len();
        } else {
            self.pos = saved;
        }

        let mut lower: Option<String> = None;
        let mut upper: Option<String> = None;
        loop {
            let before_spaces = self.pos;
            self.skip_hspaces();
            let Some(kind) = self.peek() else {
                self.pos = before_spaces;
                break;
            };
            if kind != '_' && kind != '^' {
                self.pos = before_spaces;
                break;
            }
            self.bump();
            let raw = self.parse_required_argument(false);
            let value = normalize_output(&raw).replace(' ', "");
            if kind == '_' {
                if lower.is_some() {
                    self.supported = false;
                }
                lower = Some(value);
            } else {
                if upper.is_some() {
                    self.supported = false;
                }
                upper = Some(value);
            }
        }

        if self.display && use_display_limits && (lower.is_some() || upper.is_some()) {
            let idx = self.layout_nodes.len();
            self.layout_nodes.push(LayoutNode::Operator {
                operator: operator.to_string(),
                lower,
                upper,
            });
            return format!("{LAYOUT_MARKER_START}{idx}{LAYOUT_MARKER_END}");
        }

        let mut rendered = operator.to_string();
        if let Some(l) = &lower {
            if inline_script_lower {
                rendered.push_str(&format_script(l, ScriptKind::Sub));
            } else {
                rendered.push('[');
                rendered.push_str(l);
                rendered.push(']');
            }
        }
        if let Some(u) = &upper {
            rendered.push_str(&format_script(u, ScriptKind::Sup));
        }
        if spaced {
            format!(" {rendered} ")
        } else {
            rendered
        }
    }

    fn parse_required_argument(&mut self, stack_fractions: bool) -> String {
        if !self.supported || !self.enter_depth() {
            return String::new();
        }
        let prev = self.stack_fractions;
        self.stack_fractions = prev && stack_fractions;
        let val = self.parse_required_argument_value();
        self.stack_fractions = prev;
        self.exit_depth();
        val
    }

    fn parse_required_argument_value(&mut self) -> String {
        self.skip_whitespace();
        let Some(ch) = self.peek() else {
            self.supported = false;
            return String::new();
        };
        if ch == '{' {
            self.bump();
            return self.parse_sequence(Some('}'));
        }
        if ch == '\\' {
            return self.parse_command();
        }
        self.bump();
        ch.to_string()
    }

    fn parse_optional_argument(&mut self) -> Option<String> {
        let saved = self.pos;
        self.skip_hspaces();
        if self.peek() != Some('[') {
            self.pos = saved;
            return None;
        }
        let rest = &self.source[self.pos + 1..];
        let Some(rel_end) = rest.find(']') else {
            self.supported = false;
            return None;
        };
        let value = &rest[..rel_end];
        self.pos += 1 + rel_end + 1;
        Some(self.render_nested(value, true))
    }

    fn read_raw_group(&mut self) -> Option<String> {
        self.skip_hspaces();
        if self.peek() != Some('{') {
            self.supported = false;
            return None;
        }
        self.bump();
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(ch) = self.peek() {
            if ch == '\\' {
                self.bump();
                self.bump();
                continue;
            }
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    let val = self.source[start..self.pos].to_string();
                    self.bump();
                    return Some(val);
                }
            }
            self.bump();
        }
        self.supported = false;
        None
    }

    fn parse_environment(&mut self) -> String {
        let Some(env) = self.read_raw_group() else {
            return String::new();
        };
        let end_marker = format!("\\end{{{env}}}");
        let Some(rel_end) = self.source[self.pos..].find(&end_marker) else {
            self.supported = false;
            return String::new();
        };
        let body = &self.source[self.pos..self.pos + rel_end];
        self.pos += rel_end + end_marker.len();

        match env.as_str() {
            "equation" | "equation*" | "displaymath" => self.render_nested(body, true).trim().to_string(),
            "aligned" | "align" | "align*" | "alignedat" | "alignat" | "alignat*" | "gather"
            | "gathered" | "multline" | "multline*" | "split" => {
                let aligned_at = matches!(env.as_str(), "alignedat" | "alignat" | "alignat*");
                let aligned_body = if aligned_at {
                    strip_leading_brace_arg(body)
                } else {
                    body
                };
                let mut rows = Vec::new();
                for row in split_environment_rows(aligned_body) {
                    let cells: Vec<&str> = row.split('&').collect();
                    let source = if aligned_at {
                        cells
                            .chunks(2)
                            .map(|pair| pair.concat())
                            .collect::<Vec<_>>()
                            .join(" ")
                    } else {
                        cells.concat()
                    };
                    let rendered = self.render_nested(&source, true).trim().to_string();
                    if !rendered.is_empty() {
                        rows.push(rendered);
                    }
                }
                rows.join("\n")
            }
            "cases" | "cases*" => self.render_cases(body),
            "array" | "matrix" | "smallmatrix" | "pmatrix" | "bmatrix" | "Bmatrix" | "vmatrix" | "Vmatrix" => {
                let mat_body = if env == "array" {
                    strip_leading_brace_arg(body)
                } else {
                    body
                };
                self.render_matrix(&env, mat_body)
            }
            _ => {
                self.supported = false;
                body.to_string()
            }
        }
    }

    fn render_cases(&mut self, body: &str) -> String {
        let mut rows: Vec<Vec<String>> = Vec::new();
        for row in split_environment_rows(body) {
            let cells: Vec<String> = row
                .split('&')
                .map(|cell| self.render_nested(cell, false).trim().to_string())
                .collect();
            if cells.iter().any(|c| !c.is_empty()) {
                rows.push(cells);
            }
        }
        let strip_trailing_comma = |s: &str| -> String {
            let t = s.trim_end();
            t.strip_suffix(',').unwrap_or(t).to_string()
        };
        let value_w = rows
            .iter()
            .map(|r| layout_display_width(&strip_trailing_comma(r.first().map_or("", String::as_str))))
            .max()
            .unwrap_or(0);
        let contents: Vec<String> = rows
            .iter()
            .map(|r| {
                let value = strip_trailing_comma(r.first().map_or("", String::as_str));
                let cond = r.get(1).map_or("", String::as_str);
                if cond.is_empty() {
                    return value;
                }
                let pad = value_w.saturating_sub(layout_display_width(&value));
                let prefix = if starts_with_condition_keyword(cond) { " " } else { " if " };
                format!("{value}{}{prefix}{cond}", PROTECTED_SPACE.to_string().repeat(pad))
            })
            .collect();

        if contents.len() <= 1 {
            return contents.first().map_or_else(String::new, |c| format!("⎧ {c}"));
        }

        let middle = contents.len() / 2;
        let mut visual_rows: Vec<Option<String>> = contents.into_iter().map(Some).collect();
        if visual_rows.len().is_multiple_of(2) {
            visual_rows.insert(middle, None);
        }
        let total = visual_rows.len();
        let lines: Vec<String> = visual_rows
            .into_iter()
            .enumerate()
            .map(|(idx, content)| {
                let delim = if idx == 0 {
                    '⎧'
                } else if idx + 1 == total {
                    '⎩'
                } else {
                    '⎨'
                };
                match content {
                    Some(c) => format!("{delim} {c}"),
                    None => delim.to_string(),
                }
            })
            .collect();
        let idx = self.layout_nodes.len();
        self.layout_nodes.push(LayoutNode::Matrix { lines, baseline: middle });
        format!("{LAYOUT_MARKER_START}{idx}{LAYOUT_MARKER_END}")
    }

    fn render_matrix(&mut self, env: &str, body: &str) -> String {
        let mut matrix: Vec<Vec<String>> = Vec::new();
        for row in split_environment_rows(body) {
            let cells: Vec<String> = row
                .split('&')
                .map(|cell| self.render_nested(cell, false).trim().to_string())
                .collect();
            if cells.iter().any(|c| !c.is_empty()) {
                matrix.push(cells);
            }
        }
        let col_count = matrix.iter().map(Vec::len).max().unwrap_or(0);
        let col_widths: Vec<usize> = (0..col_count)
            .map(|c| {
                matrix
                    .iter()
                    .map(|row| layout_display_width(row.get(c).map_or("", String::as_str)))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let rows: Vec<String> = matrix
            .iter()
            .map(|row| {
                (0..col_count)
                    .map(|c| {
                        let cell = row.get(c).map_or("", String::as_str);
                        let pad = col_widths[c].saturating_sub(layout_display_width(cell));
                        format!("{cell}{}", PROTECTED_SPACE.to_string().repeat(pad))
                    })
                    .collect::<Vec<_>>()
                    .join(" │ ")
            })
            .collect();

        let lines: Vec<String> = match env {
            "array" | "matrix" | "smallmatrix" => rows,
            _ => {
                let delim = match env {
                    "pmatrix" => ["⎛", "⎞", "⎜", "⎟", "⎝", "⎠"],
                    "bmatrix" => ["⎡", "⎤", "⎢", "⎥", "⎣", "⎦"],
                    "Bmatrix" => ["⎧", "⎫", "⎨", "⎬", "⎩", "⎭"],
                    "vmatrix" => ["│", "│", "│", "│", "│", "│"],
                    "Vmatrix" => ["║", "║", "║", "║", "║", "║"],
                    _ => {
                        self.supported = false;
                        return rows.join("\n");
                    }
                };
                let len = rows.len();
                rows.into_iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let left = if i == 0 { delim[0] } else if i + 1 == len { delim[4] } else { delim[2] };
                        let right = if i == 0 { delim[1] } else if i + 1 == len { delim[5] } else { delim[3] };
                        format!("{left} {r} {right}")
                    })
                    .collect()
            }
        };

        if lines.len() <= 1 {
            return lines.into_iter().next().unwrap_or_default();
        }
        let idx = self.layout_nodes.len();
        self.layout_nodes.push(LayoutNode::Matrix { lines, baseline: 0 });
        format!("{LAYOUT_MARKER_START}{idx}{LAYOUT_MARKER_END}")
    }

    fn render_nested(&mut self, source: &str, stack_fractions: bool) -> String {
        if self.depth >= MAX_LATEX_DEPTH {
            self.supported = false;
            return source.to_string();
        }
        let mut nested = LatexParser::new(
            source,
            self.layout_nodes,
            self.display && stack_fractions,
            self.depth + 1,
        );
        match nested.render() {
            Some(rendered) => rendered,
            None => {
                self.supported = false;
                source.to_string()
            }
        }
    }
}

fn split_environment_rows(body: &str) -> Vec<&str> {
    let mut rows = Vec::new();
    let bytes = body.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' && bytes[i + 1] == b'\\' {
            rows.push(&body[start..i]);
            i += 2;
            // Skip optional spacing argument like \\[4pt] on the same line.
            if i < bytes.len() && bytes[i] == b'[' {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != b']' && bytes[j] != b'\n' {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b']' {
                    i = j + 1;
                }
            }
            start = i;
        } else {
            i += 1;
        }
    }
    rows.push(&body[start..]);
    rows
}

fn strip_leading_brace_arg(body: &str) -> &str {
    let trimmed = body.trim_start();
    if let Some(rest) = trimmed.strip_prefix('{')
        && let Some(end) = rest.find('}')
    {
        return &rest[end + 1..];
    }
    body
}

fn starts_with_condition_keyword(cond: &str) -> bool {
    let lower = cond.trim_start().to_ascii_lowercase();
    for kw in ["if", "when", "for", "otherwise"] {
        if let Some(rest) = lower.strip_prefix(kw)
            && rest.chars().next().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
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

        // Semantic copy extracts clean Unicode inline math and original LaTeX display source!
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
