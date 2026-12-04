//! Pure-Rust syntax highlighting powered by `syntect` (`default-fancy`,
//! zero C/oniguruma dependencies), mapping TextMate scopes directly onto
//! active Metis theme `syntax*` semantic tokens.

use crate::provenance::StyledSpan;
use crate::text::{SanitizeMode, sanitize_untrusted};
use crate::theme::{Style, Theme, ThemeToken};
use std::sync::OnceLock;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

/// Guardrails preventing pathological CPU/memory use on huge generated files.
pub const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;
pub const MAX_HIGHLIGHT_LINES: usize = 10_000;
pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// Resolve a language identifier or file extension to a bundled `syntect` syntax.
pub fn find_syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let trimmed = lang.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ss = syntax_set();
    if let Some(syn) = ss.find_syntax_by_token(trimmed) {
        return Some(syn);
    }
    // Common fence/extension aliases mapped onto syntect's default grammar set.
    let lower = trimmed.to_ascii_lowercase();
    let alias = match lower.as_str() {
        "rs" | "rust" => "rs",
        "ts" | "tsx" | "mts" | "cts" | "typescript" | "jsx" | "mjs" | "cjs" => "js",
        "py" | "py3" | "python3" => "py",
        "sh" | "zsh" | "shell" | "bash" | "shellsession" | "console" => "sh",
        "yml" => "yaml",
        "jsonc" | "json5" => "json",
        "md" | "markdown" => "md",
        "toml" | "ini" | "cfg" | "conf" => "ini",
        "h" => "c",
        "hpp" | "hxx" | "cc" | "cxx" | "c++" => "cpp",
        "patch" => "diff",
        "dockerfile" => "sh",
        _ => return None,
    };
    ss.find_syntax_by_token(alias)
}

/// Return true if input exceeds safe highlighting guardrails.
pub fn exceeds_highlight_limits(lines: &[&str]) -> bool {
    if lines.len() > MAX_HIGHLIGHT_LINES {
        return true;
    }
    let mut total_bytes = 0usize;
    for line in lines {
        if line.len() > MAX_HIGHLIGHT_LINE_BYTES {
            return true;
        }
        total_bytes = total_bytes.saturating_add(line.len());
        if total_bytes > MAX_HIGHLIGHT_BYTES {
            return true;
        }
    }
    false
}

/// Highlight a multi-line code snippet, returning one `Vec<StyledSpan>` per logical line.
///
/// Preserves multiline parser state (block comments, multiline strings) across lines.
/// Falls back cleanly to `base_style` when language is unknown or guardrails trigger.
pub fn highlight_code(
    code: &str,
    lang: Option<&str>,
    theme: &Theme,
    base_style: Style,
) -> Vec<Vec<StyledSpan>> {
    let sanitized = sanitize_untrusted(code, SanitizeMode::Multiline);
    if sanitized.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = sanitized.split('\n').collect();
    highlight_lines_coherent(&lines, lang, theme, base_style)
}

/// Highlight a contiguous slice of logical lines (without trailing `\n`) coherently
/// so multiline comments and strings stay synchronized across the entire block/hunk.
pub fn highlight_lines_coherent(
    lines: &[&str],
    lang: Option<&str>,
    theme: &Theme,
    base_style: Style,
) -> Vec<Vec<StyledSpan>> {
    let syntax = lang.and_then(find_syntax);
    let Some(syntax) = syntax else {
        return plain_lines(lines, base_style);
    };
    if exceeds_highlight_limits(lines) {
        return plain_lines(lines, base_style);
    }

    let ss = syntax_set();
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut out = Vec::with_capacity(lines.len());
    let mut line_buf = String::new();

    for &line in lines {
        line_buf.clear();
        line_buf.push_str(line);
        line_buf.push('\n');

        let Ok(ops) = state.parse_line(&line_buf, ss) else {
            out.push(plain_line(line, base_style));
            continue;
        };

        let mut spans: Vec<StyledSpan> = Vec::new();
        let mut cursor = 0usize;
        let line_len = line.len();

        for (offset, op) in ops {
            let clamped = offset.min(line_len);
            if clamped > cursor {
                let piece = &line[cursor..clamped];
                let style = style_for_scopes(stack.as_slice(), theme, base_style);
                push_merged_span(&mut spans, piece, style);
                cursor = clamped;
            }
            let _ = stack.apply(&op);
        }

        if cursor < line_len {
            let piece = &line[cursor..line_len];
            let style = style_for_scopes(stack.as_slice(), theme, base_style);
            push_merged_span(&mut spans, piece, style);
        }

        out.push(spans);
    }

    out
}

fn plain_lines(lines: &[&str], style: Style) -> Vec<Vec<StyledSpan>> {
    lines.iter().map(|&l| plain_line(l, style)).collect()
}

fn plain_line(line: &str, style: Style) -> Vec<StyledSpan> {
    if line.is_empty() {
        Vec::new()
    } else {
        vec![StyledSpan::new(line, style)]
    }
}

fn push_merged_span(spans: &mut Vec<StyledSpan>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
        && last.hyperlink.is_none()
    {
        last.text.push_str(text);
    } else {
        spans.push(StyledSpan::new(text, style));
    }
}

/// Map the active TextMate `ScopeStack` (innermost scope first) to Metis `syntax*` theme colors.
fn style_for_scopes(scopes: &[Scope], theme: &Theme, base_style: Style) -> Style {
    for scope in scopes.iter().rev() {
        let name = scope.build_string();
        if let Some(style) = map_scope_name(&name, theme, base_style) {
            return style;
        }
    }
    base_style
}

fn map_scope_name(scope: &str, theme: &Theme, base: Style) -> Option<Style> {
    if scope.starts_with("comment") {
        return Some(base.fg(theme.color(ThemeToken::SyntaxComment)).italic());
    }
    if scope.starts_with("string") {
        return Some(base.fg(theme.color(ThemeToken::SyntaxString)));
    }
    if scope.starts_with("constant.numeric")
        || scope.starts_with("constant.language")
        || scope.starts_with("constant.character")
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxNumber)));
    }
    if scope.starts_with("keyword.operator") {
        return Some(base.fg(theme.color(ThemeToken::SyntaxOperator)));
    }
    if scope.starts_with("keyword")
        || scope.starts_with("storage.type")
        || scope.starts_with("storage.modifier")
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxKeyword)));
    }
    if scope.starts_with("entity.name.function")
        || scope.starts_with("support.function")
        || scope.starts_with("variable.function")
        || scope.starts_with("meta.function-call")
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxFunction)));
    }
    if scope.starts_with("entity.name.type")
        || scope.starts_with("entity.name.struct")
        || scope.starts_with("entity.name.enum")
        || scope.starts_with("entity.name.class")
        || scope.starts_with("entity.name.trait")
        || scope.starts_with("entity.name.interface")
        || scope.starts_with("support.type")
        || scope.starts_with("support.class")
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxType)));
    }
    if scope.starts_with("punctuation") {
        return Some(base.fg(theme.color(ThemeToken::SyntaxPunctuation)));
    }
    if scope.starts_with("variable")
        || scope.starts_with("entity.name.tag")
        || scope.starts_with("entity.other.attribute-name")
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxVariable)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn highlights_rust_with_metis_theme_syntax_tokens_and_multiline_state() {
        let theme = Theme::metis_default();
        let code = "/* block\n   comment */\nfn add(x: usize) -> usize {\n    let s = \"hi\";\n    x + 42\n}";
        let lines = highlight_code(code, Some("rust"), &theme, Style::new());
        assert_eq!(lines.len(), 6);

        // Both lines of the multiline block comment must carry SyntaxComment color.
        let comment_color = theme.color(ThemeToken::SyntaxComment);
        assert!(lines[0].iter().any(|s| s.text.contains("block") && s.style.fg == comment_color));
        assert!(lines[1].iter().any(|s| s.text.contains("comment") && s.style.fg == comment_color));

        // Keyword `fn` / `let` and string `"hi"` and number `42` map to theme tokens.
        assert!(lines[2]
            .iter()
            .any(|s| s.text.contains("fn") && s.style.fg == theme.color(ThemeToken::SyntaxKeyword)));
        assert!(lines[3]
            .iter()
            .any(|s| s.text.contains("hi") && s.style.fg == theme.color(ThemeToken::SyntaxString)));
        assert!(lines[4]
            .iter()
            .any(|s| s.text.contains("42") && s.style.fg == theme.color(ThemeToken::SyntaxNumber)));
    }

    #[test]
    fn unknown_language_falls_back_cleanly_and_sanitizes_escapes() {
        let theme = Theme::metis_default();
        let base = theme.fg(ThemeToken::MdCodeBlock);
        let lines = highlight_code("echo \x1b[31mhi\x1b[0m", Some("unknownlang"), &theme, base);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), 1);
        assert_eq!(lines[0][0].text, "echo hi");
        assert_eq!(lines[0][0].style, base);
    }

    #[test]
    fn cargo_lock_contains_zero_onig_crates() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_lock = manifest_dir.join("../../Cargo.lock");
        let lock_path = if workspace_lock.exists() {
            workspace_lock
        } else {
            manifest_dir.join("Cargo.lock")
        };
        let lock = std::fs::read_to_string(&lock_path).expect("Cargo.lock must exist");
        assert!(!lock.contains("name = \"onig\""), "Cargo.lock must not contain onig");
        assert!(!lock.contains("name = \"onig_sys\""), "Cargo.lock must not contain onig_sys");
    }
}
