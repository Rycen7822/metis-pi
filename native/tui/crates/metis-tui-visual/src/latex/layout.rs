//! 2D math layout engine, baseline alignment, and script/output normalization.

use metis_tui_render::display_width;

use super::tables::{lookup_subscript, lookup_superscript};

pub(super) const LAYOUT_MARKER_START: char = '\u{F0000}';
pub(super) const LAYOUT_MARKER_END: char = '\u{F0001}';
pub(super) const PROTECTED_SPACE: char = '\u{F0002}';
pub(super) const PROTECTED_SPACE_STR: &str = "\u{F0002}";
pub(super) const NAMED_OPERATOR_START: char = '\u{F0004}';
pub(super) const NAMED_OPERATOR_END: char = '\u{F0005}';
pub(super) const NEGATIVE_SPACE: &str = "\u{0000}";
pub(super) const MAX_LATEX_DEPTH: usize = 64;

pub(super) fn contains_internal_sentinel(source: &str) -> bool {
    source
        .chars()
        .any(|c| c == '\0' || ('\u{F0000}'..='\u{F0005}').contains(&c))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScriptKind {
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

fn map_unicode_script(norm: &str, kind: ScriptKind) -> Option<String> {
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

pub(super) fn format_unicode_script(value: &str, kind: ScriptKind) -> Option<String> {
    map_unicode_script(&normalize_script_value(value), kind)
}

pub(super) fn format_script(value: &str, kind: ScriptKind) -> String {
    let norm = normalize_script_value(value);
    if let Some(unicode) = map_unicode_script(&norm, kind) {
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

pub(super) fn format_fraction(numerator: &str, denominator: &str) -> String {
    let num = numerator.trim();
    let den = denominator.trim();
    let simple_num = is_simple_alnum_dot(num);
    let simple_den = is_simple_num_dot(den) || den.chars().count() == 1;
    let n = if simple_num { num.to_string() } else { format!("({num})") };
    let d = if simple_den { den.to_string() } else { format!("({den})") };
    format!("{n}/{d}")
}

pub(super) fn format_root(value: &str, symbol: &str) -> String {
    let v = value.trim();
    if is_simple_alnum_dot(v) {
        format!("{symbol}{v}")
    } else {
        format!("{symbol}({v})")
    }
}

pub(super) fn normalize_output(value: &str) -> String {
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

#[derive(Clone, Debug)]
pub(super) enum LayoutNode {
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
pub(super) struct Layout {
    pub(super) lines: Vec<String>,
    pub(super) width: usize,
    pub(super) baseline: usize,
}

pub(super) fn layout_display_width(s: &str) -> usize {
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

pub(super) fn trailing_layout_marker_index(s: &str) -> Option<usize> {
    let without_end = s.strip_suffix(LAYOUT_MARKER_END)?;
    let start_pos = without_end.rfind(LAYOUT_MARKER_START)?;
    let digits = &without_end[start_pos + LAYOUT_MARKER_START.len_utf8()..];
    digits.parse().ok()
}

pub(super) fn render_layout(source: &str, nodes: &[LayoutNode], depth: usize) -> Option<Layout> {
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

            let node_layout = render_layout_node(node, nodes, depth)?;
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

fn render_layout_node(node: &LayoutNode, nodes: &[LayoutNode], depth: usize) -> Option<Layout> {
    Some(match node {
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
    })
}
