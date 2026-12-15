use metis_tui_render::display_width;
use unicode_segmentation::UnicodeSegmentation;

use super::layout::{
    Layout, MAX_COLUMNS, MAX_DEPTH, format_inline_fraction, format_root, format_script_text,
};
use super::tables::{
    is_display_operator, is_font_switch, is_ignored_command, is_named_operator, is_size_delimiter,
    is_style_wrapper, lookup_accent, lookup_blackboard, lookup_delimiter, lookup_negated,
    lookup_symbol,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MathMode {
    Inline,
    Display,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SequenceEnd {
    Input,
    Group,
    Cell,
}

pub(super) fn render(source: &str, mode: MathMode) -> Option<String> {
    if source.chars().any(|c| c == '\0' || c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
        return None;
    }
    let mut parser = MathParser {
        remaining: source.trim(),
        depth: 0,
        mode,
        stack_annotations: mode == MathMode::Display,
        stack_fractions: mode == MathMode::Display,
    };
    let result = parser.sequence(SequenceEnd::Input)?;
    if result.rows.iter().all(|row| row.trim().is_empty()) {
        return None;
    }
    Some(
        result
            .rows
            .iter()
            .map(|r| r.trim_end())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub(super) struct MathParser<'a> {
    pub(super) remaining: &'a str,
    pub(super) depth: usize,
    pub(super) mode: MathMode,
    pub(super) stack_annotations: bool,
    pub(super) stack_fractions: bool,
}

impl<'a> MathParser<'a> {
    pub(super) fn take(&mut self) -> Option<char> {
        let ch = self.remaining.chars().next()?;
        self.remaining = &self.remaining[ch.len_utf8()..];
        Some(ch)
    }

    pub(super) fn sequence(&mut self, end: SequenceEnd) -> Option<Layout> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let mut result = Layout::text("");
        let mut scripts = 0u8;
        let mut has_base = false;
        while let Some(ch) = self.remaining.chars().next() {
            let trimmed = self.remaining.trim_start();
            if end == SequenceEnd::Cell
                && (trimmed.starts_with(['&', '}'])
                    || trimmed.starts_with(r"\\")
                    || trimmed.starts_with(r"\end{"))
            {
                self.remaining = trimmed;
                self.depth -= 1;
                return Some(result);
            }
            if ch == '}' {
                if end != SequenceEnd::Group {
                    self.depth -= 1;
                    return None;
                }
                self.take();
                self.depth -= 1;
                return Some(result);
            }
            if ch == '^' || ch == '_' {
                let script = if ch == '^' { 1 } else { 2 };
                if !has_base || scripts & script != 0 {
                    self.depth -= 1;
                    return None;
                }
                scripts |= script;
            } else if !ch.is_whitespace() {
                scripts = 0;
            }
            let Some((atom, allow_script)) = self.atom_with_meta() else {
                self.depth -= 1;
                return None;
            };
            if !ch.is_whitespace() && ch != '^' && ch != '_' {
                has_base = allow_script
                    || atom
                        .single()
                        .is_some_and(|text| text.graphemes(true).count() == 1);
            }
            if let Some(joined) = join_with_spacing(result, atom) {
                result = joined;
            } else {
                self.depth -= 1;
                return None;
            }
        }
        self.depth -= 1;
        (end == SequenceEnd::Input).then_some(result)
    }

    pub(super) fn argument(&mut self) -> Option<Layout> {
        self.remaining = self.remaining.trim_start();
        if self.remaining.starts_with(['^', '_']) {
            return None;
        }
        self.atom()
    }

    pub(super) fn atom(&mut self) -> Option<Layout> {
        self.atom_with_meta().map(|(layout, _)| layout)
    }

    fn atom_with_meta(&mut self) -> Option<(Layout, bool)> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = self.atom_inner();
        self.depth -= 1;
        result
    }

    fn atom_inner(&mut self) -> Option<(Layout, bool)> {
        let ch = self.take()?;
        match ch {
            '{' => self.sequence(SequenceEnd::Group).map(|l| (l, false)),
            '\\' => self.command(),
            '^' | '_' => {
                let arg = self.compact_argument()?;
                let text = arg.single()?;
                Some((Layout::text(format_script_text(ch, text)), false))
            }
            '}' | '$' | '%' | '#' | '&' | '`' => None,
            '~' => Some((Layout::text(" "), false)),
            ch if ch.is_whitespace() => {
                self.remaining = self.remaining.trim_start();
                Some((Layout::text(" "), false))
            }
            ch if ch.is_control() => None,
            ch => Some((Layout::text(ch.to_string()), true)),
        }
    }

    fn read_literal_braced(&mut self) -> Option<&'a str> {
        let rest = self.remaining.trim_start().strip_prefix('{')?;
        let end = rest.find('}')?;
        let text = &rest[..end];
        if text.contains(['{', '\\', '$', '%', '#', '&']) || text.chars().any(char::is_control) {
            return None;
        }
        self.remaining = &rest[end + 1..];
        Some(text)
    }

    fn command(&mut self) -> Option<(Layout, bool)> {
        let length = self
            .remaining
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if length == 0 {
            let layout = match self.take()? {
                ',' | ';' | ':' | '>' | ' ' => Layout::text(" "),
                '!' => Layout::text(""),
                '%' => Layout::text("%"),
                '{' => Layout::text("{"),
                '}' => Layout::text("}"),
                '$' => Layout::text("$"),
                '#' => Layout::text("#"),
                '_' => Layout::text("_"),
                '&' => Layout::text("&"),
                '|' => Layout::text("‖"),
                '\n' | '\r' => Layout::text(" "),
                _ => return None,
            };
            return Some((layout, false));
        }
        let name = &self.remaining[..length];
        self.remaining = &self.remaining[length..];

        if is_ignored_command(name) {
            return Some((Layout::text(""), false));
        }
        if is_font_switch(name) {
            self.remaining = self.remaining.trim_start();
            return Some((Layout::text(""), false));
        }
        if matches!(name, "quad" | "enspace" | "enskip" | "medspace" | "thickspace" | "thinspace") {
            self.remaining = self.remaining.trim_start();
            let space = if name == "quad" { "  " } else { " " };
            return Some((Layout::text(space), false));
        }
        if name == "qquad" {
            self.remaining = self.remaining.trim_start();
            return Some((Layout::text("    "), false));
        }
        if matches!(name, "negmedspace" | "negthickspace" | "negthinspace") {
            return Some((Layout::text(""), false));
        }
        if is_display_operator(name) {
            let sym = lookup_symbol(name)?;
            let mut use_limits = self.stack_annotations
                && (!matches!(name, "int" | "iint" | "iiint" | "oint") || self.mode == MathMode::Display);
            let trimmed = self.remaining.trim_start();
            if let Some(after) = trimmed.strip_prefix(r"\limits")
                && !after.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            {
                use_limits = self.stack_annotations;
                self.remaining = after;
            } else if let Some(after) = trimmed.strip_prefix(r"\nolimits")
                && !after.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            {
                use_limits = false;
                self.remaining = after;
            }
            if use_limits {
                return self.display_operator(sym).map(|l| (l, false));
            }
            return Some((Layout::text(sym), true));
        }
        match name {
            "begin" | "boxed" | "fbox" | "underset" | "overset" | "stackrel" | "underbrace"
            | "substack" | "mathcal" => {
                return self.structured_command(name).map(|l| (l, false));
            }
            "frac" | "dfrac" | "tfrac" => {
                let numerator = self.compact_argument()?;
                let denominator = self.compact_argument()?;
                let num = numerator.single()?.trim();
                let den = denominator.single()?.trim();
                if !self.stack_fractions || name == "tfrac" {
                    return Some((Layout::text(format_inline_fraction(num, den)), false));
                }
                let width = display_width(num).max(display_width(den)).max(1);
                if width > MAX_COLUMNS {
                    return None;
                }
                let num_pad = (width - display_width(num)) / 2;
                let den_pad = (width - display_width(den)) / 2;
                return Some((
                    Layout {
                        rows: vec![
                            format!("{}{num}", " ".repeat(num_pad)),
                            "─".repeat(width),
                            format!("{}{den}", " ".repeat(den_pad)),
                        ],
                        baseline: 1,
                    },
                    false,
                ));
            }
            "binom" | "dbinom" | "tbinom" => {
                let n = self.compact_argument()?;
                let k = self.compact_argument()?;
                return Some((Layout::text(format!("({} choose {})", n.single()?.trim(), k.single()?.trim())), false));
            }
            "sqrt" => {
                let degree = self.parse_optional_degree()?;
                let radicand = self.compact_argument()?;
                let val = radicand.single()?;
                let out = match degree.as_deref() {
                    None | Some("2") => format_root(val, "√"),
                    Some("3") => format_root(val, "∛"),
                    Some("4") => format_root(val, "∜"),
                    Some(d) => format!("{}{}", format_script_text('^', d), format_root(val, "√")),
                };
                return Some((Layout::text(out), false));
            }
            "not" => {
                let arg = self.compact_argument()?;
                let trimmed = arg.single()?.trim();
                if let Some(neg) = lookup_negated(trimmed) {
                    return Some((Layout::text(neg), false));
                }
                let mut chars = trimmed.chars();
                let first = chars.next()?;
                return Some((Layout::text(format!("{first}\u{0338}{}", chars.as_str())), false));
            }
            "mathbb" => {
                let arg = self.compact_argument()?;
                let mapped: Option<String> = arg.single()?.chars().map(lookup_blackboard).collect();
                return Some((Layout::text(mapped?), true));
            }
            "mod" | "bmod" => return Some((Layout::text(" mod "), false)),
            "pmod" | "pod" => {
                let arg = self.compact_argument()?;
                let t = arg.single()?.trim();
                let s = if name == "pmod" { format!(" (mod {t})") } else { format!(" ({t})") };
                return Some((Layout::text(s), false));
            }
            "text" | "textbf" | "textit" | "textmd" | "textnormal" | "textrm" | "textsc"
            | "textsf" | "textsl" | "texttt" | "textup" | "mbox" => {
                let text = self.read_literal_braced()?;
                return Some((Layout::text(text), false));
            }
            "operatorname" => {
                if self.remaining.starts_with('*') {
                    self.remaining = &self.remaining[1..];
                }
                let text = self.read_literal_braced()?;
                return Some((Layout::text(text), true));
            }
            _ => {}
        }
        if let Some(accent) = lookup_accent(name) {
            let arg = self.compact_argument()?;
            let text = arg.single()?;
            if text.graphemes(true).count() != 1 || text.trim().is_empty() || display_width(text) == 0 {
                return None;
            }
            return Some((Layout::text(format!("{text}{accent}")), true));
        }
        if is_style_wrapper(name) {
            let layout = self.argument()?;
            let single_g = layout.single().is_some_and(|t| t.graphemes(true).count() == 1);
            return Some((layout, single_g));
        }
        if is_size_delimiter(name) {
            return self.parse_delimiter_arg().map(|l| (l, false));
        }
        if is_named_operator(name) {
            return Some((Layout::text(name), true));
        }
        lookup_symbol(name).map(|sym| (Layout::text(sym), true))
    }

    fn parse_optional_degree(&mut self) -> Option<Option<String>> {
        let trimmed = self.remaining.trim_start();
        let Some(rest) = trimmed.strip_prefix('[') else {
            return Some(None);
        };
        let end = rest.find(']')?;
        let raw = &rest[..end];
        self.remaining = &rest[end + 1..];
        let rendered = render(raw, MathMode::Inline)?;
        Some(Some(rendered.trim().to_string()))
    }

    fn parse_delimiter_arg(&mut self) -> Option<Layout> {
        self.remaining = self.remaining.trim_start();
        match self.take()? {
            '.' => Some(Layout::text("")),
            ch @ ('(' | ')' | '[' | ']' | '|') => Some(Layout::text(ch.to_string())),
            '<' => Some(Layout::text("⟨")),
            '>' => Some(Layout::text("⟩")),
            '\\' => {
                let len = self
                    .remaining
                    .bytes()
                    .take_while(u8::is_ascii_alphabetic)
                    .count()
                    .max(1);
                let (name, rest) = self.remaining.split_at_checked(len)?;
                self.remaining = rest;
                lookup_delimiter(name).map(Layout::text)
            }
            _ => None,
        }
    }
}

fn join_with_spacing(left: Layout, right: Layout) -> Option<Layout> {
    if left.single() == Some("") {
        return Some(right);
    }
    if right.single() == Some("") {
        return Some(left);
    }
    if right.single() == Some(" ")
        && left.rows.get(left.baseline).is_some_and(|r| r.ends_with(' '))
    {
        return Some(left);
    }
    if let (Some(lt), Some(rt)) = (left.single(), right.single()) {
        let needs_gap = rt.starts_with(['∑', '∏', '∐', '∫', '∬', '∭', '∮'])
            && lt.chars().last().is_some_and(|c| c.is_alphanumeric() || matches!(c, ')' | ']' | '|'));
        if needs_gap {
            let bridged = left.join(Layout::text(" "))?;
            return bridged.join(right);
        }
    }
    left.join(right)
}
