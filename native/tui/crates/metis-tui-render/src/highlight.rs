use crate::provenance::StyledSpan;
use crate::text::{SanitizeMode, sanitize_untrusted};
use crate::theme::{Style, Theme, ThemeToken};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

pub const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;
pub const MAX_HIGHLIGHT_LINES: usize = 10_000;
pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static SCOPE_MATCHERS: OnceLock<ScopeMatchers> = OnceLock::new();
static DEFER_UNTIL_WARM: AtomicBool = AtomicBool::new(false);

struct ScopeMatchers {
    comment: Scope,
    string: Scope,
    constant_numeric: Scope,
    constant_language: Scope,
    constant_character: Scope,
    keyword_operator: Scope,
    keyword: Scope,
    storage_type: Scope,
    storage_modifier: Scope,
    entity_name_function: Scope,
    support_function: Scope,
    variable_function: Scope,
    meta_function_call: Scope,
    entity_name_type: Scope,
    entity_name_struct: Scope,
    entity_name_enum: Scope,
    entity_name_class: Scope,
    entity_name_trait: Scope,
    entity_name_interface: Scope,
    support_type: Scope,
    support_class: Scope,
    punctuation: Scope,
    variable: Scope,
    entity_name_tag: Scope,
    entity_other_attribute_name: Scope,
}

impl ScopeMatchers {
    fn compile() -> Self {
        let s = |name: &str| Scope::new(name).expect("valid static scope");
        Self {
            comment: s("comment"),
            string: s("string"),
            constant_numeric: s("constant.numeric"),
            constant_language: s("constant.language"),
            constant_character: s("constant.character"),
            keyword_operator: s("keyword.operator"),
            keyword: s("keyword"),
            storage_type: s("storage.type"),
            storage_modifier: s("storage.modifier"),
            entity_name_function: s("entity.name.function"),
            support_function: s("support.function"),
            variable_function: s("variable.function"),
            meta_function_call: s("meta.function-call"),
            entity_name_type: s("entity.name.type"),
            entity_name_struct: s("entity.name.struct"),
            entity_name_enum: s("entity.name.enum"),
            entity_name_class: s("entity.name.class"),
            entity_name_trait: s("entity.name.trait"),
            entity_name_interface: s("entity.name.interface"),
            support_type: s("support.type"),
            support_class: s("support.class"),
            punctuation: s("punctuation"),
            variable: s("variable"),
            entity_name_tag: s("entity.name.tag"),
            entity_other_attribute_name: s("entity.other.attribute-name"),
        }
    }
}

fn scope_matchers() -> &'static ScopeMatchers {
    SCOPE_MATCHERS.get_or_init(ScopeMatchers::compile)
}

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

pub fn set_defer_highlight_until_warm(defer: bool) {
    DEFER_UNTIL_WARM.store(defer, Ordering::Release);
}

pub fn warm_highlighter() {
    let _ = syntax_set();
    let _ = scope_matchers();
    DEFER_UNTIL_WARM.store(false, Ordering::Release);
}

/// Resolve a language identifier or file extension to a bundled `syntect` syntax.
pub fn find_syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let trimmed = lang.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ss = if DEFER_UNTIL_WARM.load(Ordering::Acquire) {
        SYNTAX_SET.get()?
    } else {
        syntax_set()
    };
    if let Some(syn) = ss.find_syntax_by_token(trimmed) {
        return Some(syn);
    }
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

pub fn exceeds_highlight_limits(lines: &[&str]) -> bool {
    exceeds_highlight_limits_iter(lines.iter().copied(), lines.len())
}

pub(crate) fn exceeds_highlight_limits_iter<'a>(
    lines: impl Iterator<Item = &'a str>,
    count: usize,
) -> bool {
    if count > MAX_HIGHLIGHT_LINES {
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

pub(crate) struct HighlightSession<'a> {
    ss: &'a SyntaxSet,
    state: ParseState,
    stack: ScopeStack,
}

impl<'a> HighlightSession<'a> {
    pub(crate) fn new(syntax: &'a SyntaxReference) -> Self {
        Self {
            ss: syntax_set(),
            state: ParseState::new(syntax),
            stack: ScopeStack::new(),
        }
    }

    pub(crate) fn clone_state(&self) -> Self {
        Self {
            ss: self.ss,
            state: self.state.clone(),
            stack: self.stack.clone(),
        }
    }

    pub(crate) fn advance_line(&mut self, line: &str, line_buf: &mut String) {
        line_buf.clear();
        line_buf.push_str(line);
        line_buf.push('\n');
        if let Ok(ops) = self.state.parse_line(line_buf, self.ss) {
            for (_, op) in ops {
                let _ = self.stack.apply(&op);
            }
        }
    }

    pub(crate) fn highlight_line(
        &mut self,
        line: &str,
        theme: &Theme,
        base_style: Style,
        line_buf: &mut String,
    ) -> Vec<StyledSpan> {
        line_buf.clear();
        line_buf.push_str(line);
        line_buf.push('\n');

        let Ok(ops) = self.state.parse_line(line_buf, self.ss) else {
            return plain_line(line, base_style);
        };

        let mut spans: Vec<StyledSpan> = Vec::new();
        let mut cursor = 0usize;
        let line_len = line.len();

        for (offset, op) in ops {
            let clamped = offset.min(line_len);
            if clamped > cursor {
                let piece = &line[cursor..clamped];
                let style = style_for_scopes(stack_slice(&self.stack), theme, base_style);
                push_merged_span(&mut spans, piece, style);
                cursor = clamped;
            }
            let _ = self.stack.apply(&op);
        }

        if cursor < line_len {
            let piece = &line[cursor..line_len];
            let style = style_for_scopes(stack_slice(&self.stack), theme, base_style);
            push_merged_span(&mut spans, piece, style);
        }

        spans
    }
}

fn stack_slice(stack: &ScopeStack) -> &[Scope] {
    stack.as_slice()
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

    let mut session = HighlightSession::new(syntax);
    let mut out = Vec::with_capacity(lines.len());
    let mut line_buf = String::new();

    for &line in lines {
        out.push(session.highlight_line(line, theme, base_style, &mut line_buf));
    }

    out
}

fn plain_lines(lines: &[&str], style: Style) -> Vec<Vec<StyledSpan>> {
    lines.iter().map(|&l| plain_line(l, style)).collect()
}

pub(crate) fn plain_line(line: &str, style: Style) -> Vec<StyledSpan> {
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

fn style_for_scopes(scopes: &[Scope], theme: &Theme, base_style: Style) -> Style {
    let m = scope_matchers();
    for &scope in scopes.iter().rev() {
        if let Some(style) = map_scope(scope, m, theme, base_style) {
            return style;
        }
    }
    base_style
}

fn map_scope(scope: Scope, m: &ScopeMatchers, theme: &Theme, base: Style) -> Option<Style> {
    if m.comment.is_prefix_of(scope) {
        return Some(base.fg(theme.color(ThemeToken::SyntaxComment)).italic());
    }
    if m.string.is_prefix_of(scope) {
        return Some(base.fg(theme.color(ThemeToken::SyntaxString)));
    }
    if m.constant_numeric.is_prefix_of(scope)
        || m.constant_language.is_prefix_of(scope)
        || m.constant_character.is_prefix_of(scope)
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxNumber)));
    }
    if m.keyword_operator.is_prefix_of(scope) {
        return Some(base.fg(theme.color(ThemeToken::SyntaxOperator)));
    }
    if m.keyword.is_prefix_of(scope)
        || m.storage_type.is_prefix_of(scope)
        || m.storage_modifier.is_prefix_of(scope)
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxKeyword)));
    }
    if m.entity_name_function.is_prefix_of(scope)
        || m.support_function.is_prefix_of(scope)
        || m.variable_function.is_prefix_of(scope)
        || m.meta_function_call.is_prefix_of(scope)
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxFunction)));
    }
    if m.entity_name_type.is_prefix_of(scope)
        || m.entity_name_struct.is_prefix_of(scope)
        || m.entity_name_enum.is_prefix_of(scope)
        || m.entity_name_class.is_prefix_of(scope)
        || m.entity_name_trait.is_prefix_of(scope)
        || m.entity_name_interface.is_prefix_of(scope)
        || m.support_type.is_prefix_of(scope)
        || m.support_class.is_prefix_of(scope)
    {
        return Some(base.fg(theme.color(ThemeToken::SyntaxType)));
    }
    if m.punctuation.is_prefix_of(scope) {
        return Some(base.fg(theme.color(ThemeToken::SyntaxPunctuation)));
    }
    if m.variable.is_prefix_of(scope)
        || m.entity_name_tag.is_prefix_of(scope)
        || m.entity_other_attribute_name.is_prefix_of(scope)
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

        let comment_color = theme.color(ThemeToken::SyntaxComment);
        assert!(lines[0].iter().any(|s| s.text.contains("block") && s.style.fg == comment_color));
        assert!(lines[1].iter().any(|s| s.text.contains("comment") && s.style.fg == comment_color));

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
