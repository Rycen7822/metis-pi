//! Recursive-descent LaTeX math parser emitting Unicode text + 2D `LayoutNode` placeholders.

use super::layout::{
    LAYOUT_MARKER_END, LAYOUT_MARKER_START, LayoutNode, MAX_LATEX_DEPTH, NAMED_OPERATOR_END,
    NAMED_OPERATOR_START, NEGATIVE_SPACE, PROTECTED_SPACE_STR, ScriptKind, format_fraction,
    format_root, format_script, format_unicode_script, layout_display_width, normalize_output,
    trailing_layout_marker_index,
};
use super::tables::{
    SymbolKind, is_font_switch_command, is_ignored_command, is_limit_operator, is_named_operator,
    is_negative_spacing_command, is_plain_wrapper, is_size_command, is_spacing_command,
    lookup_accent, lookup_blackboard, lookup_negated, lookup_symbol,
};

pub(super) struct LatexParser<'a> {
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
    pub(super) fn new(
        source: &'a str,
        layout_nodes: &'a mut Vec<LayoutNode>,
        display: bool,
        depth: usize,
    ) -> Self {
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

    fn push_layout_node(&mut self, node: LayoutNode) -> String {
        let idx = self.layout_nodes.len();
        self.layout_nodes.push(node);
        format!("{LAYOUT_MARKER_START}{idx}{LAYOUT_MARKER_END}")
    }

    pub(super) fn render(&mut self) -> Option<String> {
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
                let (uni, raw) = match kind {
                    ScriptKind::Sub => (&sub_unicode, sub.as_deref().unwrap_or("")),
                    ScriptKind::Sup => (&sup_unicode, sup.as_deref().unwrap_or("")),
                };
                if let Some(u) = uni {
                    out.push_str(u);
                } else {
                    out.push_str(&format_script(raw, kind));
                }
            }
            return out;
        }

        self.push_layout_node(LayoutNode::Script {
            lower: sub.as_deref().map(normalize_output),
            upper: sup.as_deref().map(normalize_output),
        })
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
        if is_ignored_command(cmd) || is_size_command(cmd) {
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
        if let Some((sym, kind)) = lookup_symbol(cmd) {
            return match kind {
                SymbolKind::DisplayLimit => self.parse_operator(sym, true, true, false),
                SymbolKind::Spaced => format!(" {sym} "),
                SymbolKind::Plain => sym.to_string(),
            };
        }
        if is_named_operator(cmd) {
            return format!("{NAMED_OPERATOR_START}{cmd}{NAMED_OPERATOR_END}");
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
                return self.push_layout_node(LayoutNode::Fraction {
                    numerator: normalize_output(&numerator),
                    denominator: normalize_output(&denominator),
                });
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
            return self.push_layout_node(LayoutNode::Operator {
                operator: operator.to_string(),
                lower,
                upper,
            });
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

    fn parse_env_cells(&mut self, body: &str) -> Vec<Vec<String>> {
        let mut rows = Vec::new();
        for row in split_environment_rows(body) {
            let cells: Vec<String> = row
                .split('&')
                .map(|cell| self.render_nested(cell, false).trim().to_string())
                .collect();
            if cells.iter().any(|c| !c.is_empty()) {
                rows.push(cells);
            }
        }
        rows
    }

    fn render_cases(&mut self, body: &str) -> String {
        let rows = self.parse_env_cells(body);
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
                format!("{value}{}{prefix}{cond}", PROTECTED_SPACE_STR.repeat(pad))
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
        self.push_layout_node(LayoutNode::Matrix { lines, baseline: middle })
    }

    fn render_matrix(&mut self, env: &str, body: &str) -> String {
        let matrix = self.parse_env_cells(body);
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
                        format!("{cell}{}", PROTECTED_SPACE_STR.repeat(pad))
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
        self.push_layout_node(LayoutNode::Matrix { lines, baseline: 0 })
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
