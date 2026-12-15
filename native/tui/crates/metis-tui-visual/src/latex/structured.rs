use metis_tui_render::display_width;

use super::layout::{AnnotationPosition, Layout, MAX_COLUMNS, MAX_ROWS};
use super::parser::{MathMode, MathParser, SequenceEnd};
use super::tables::lookup_mathcal;

impl MathParser<'_> {
    pub(super) fn compact_argument(&mut self) -> Option<Layout> {
        let prev_ann = self.stack_annotations;
        let prev_frac = self.stack_fractions;
        self.stack_annotations = false;
        self.stack_fractions = false;
        let arg = self.argument();
        self.stack_annotations = prev_ann;
        self.stack_fractions = prev_frac;
        arg
    }

    pub(super) fn display_operator(&mut self, symbol: &str) -> Option<Layout> {
        let mut lower = None;
        let mut upper = None;
        loop {
            let trimmed = self.remaining.trim_start();
            let limit = match trimmed.chars().next() {
                Some('_') => &mut lower,
                Some('^') => &mut upper,
                _ => break,
            };
            if limit.is_some() {
                return None;
            }
            self.remaining = &trimmed[1..];
            *limit = Some(self.compact_argument()?);
        }
        let width = lower
            .iter()
            .chain(&upper)
            .map(Layout::width)
            .max()
            .unwrap_or(1)
            .max(display_width(symbol))
            .max(1);
        let sym_w = display_width(symbol);
        let left_pad = (width.saturating_sub(sym_w)) / 2;
        let right_pad = width.saturating_sub(sym_w + left_pad);
        let mut base = Layout::text(format!("{}{symbol}{}", " ".repeat(left_pad), " ".repeat(right_pad)));
        if let Some(lower) = lower {
            base = base.annotated(lower, AnnotationPosition::Below)?;
        }
        if let Some(upper) = upper {
            base = base.annotated(upper, AnnotationPosition::Above)?;
        }
        Some(base)
    }

    pub(super) fn structured_command(&mut self, name: &str) -> Option<Layout> {
        match name {
            "begin" => self.parse_environment(),
            "boxed" | "fbox" => {
                if self.mode == MathMode::Inline {
                    let inner = self.compact_argument()?;
                    return Some(Layout::text(format!("[{}]", inner.single()?.trim())));
                }
                let inner = self.argument()?;
                let width = inner.width();
                if inner.rows.len() + 2 > MAX_ROWS || width + 4 > MAX_COLUMNS {
                    return None;
                }
                let border = "─".repeat(width + 2);
                let mut rows = vec![format!("┌{border}┐")];
                for row in &inner.rows {
                    let padding = " ".repeat(width.saturating_sub(display_width(row)));
                    rows.push(format!("│ {row}{padding} │"));
                }
                rows.push(format!("└{border}┘"));
                Some(Layout {
                    rows,
                    baseline: inner.baseline + 1,
                })
            }
            "underset" | "overset" | "stackrel" => {
                let annotation = self.compact_argument()?;
                let base = self.argument()?;
                if self.stack_annotations {
                    let position = if name == "underset" {
                        AnnotationPosition::Below
                    } else {
                        AnnotationPosition::Above
                    };
                    return base.annotated(annotation, position);
                }
                let ann_s = annotation.single()?.trim();
                let base_s = base.single()?.trim();
                let marker = if name == "underset" { '_' } else { '^' };
                Some(Layout::text(format!("({base_s}){marker}{{{ann_s}}}")))
            }
            "underbrace" => {
                if self.mode != MathMode::Display || !self.stack_annotations {
                    return None;
                }
                self.remaining = self.remaining.trim_start();
                if !self.remaining.starts_with('{') {
                    return None;
                }
                let expression = self.compact_argument()?;
                let expr = expression.single()?.trim();
                self.remaining = self.remaining.trim_start().strip_prefix('_')?.trim_start();
                if !self.remaining.starts_with('{') {
                    return None;
                }
                let label = self.compact_argument()?;
                let lbl = label.single()?.trim();
                let width = display_width(expr);
                let label_w = display_width(lbl);
                if width == 0 || label_w == 0 {
                    return None;
                }
                let tip = (width - 1) / 2;
                let label_center = (label_w - 1) / 2;
                let expr_pad = label_center.saturating_sub(tip);
                let label_pad = tip.saturating_sub(label_center);
                if (expr_pad + width).max(label_pad + label_w) > MAX_COLUMNS {
                    return None;
                }
                let marker = match width {
                    1 => "┬".to_string(),
                    2 => "└┘".to_string(),
                    _ => format!(
                        "└{}┬{}┘",
                        "─".repeat((width - 3) / 2),
                        "─".repeat((width - 2) / 2),
                    ),
                };
                let pad = " ".repeat(expr_pad);
                Some(Layout {
                    rows: vec![
                        format!("{pad}{expr}"),
                        format!("{pad}{marker}"),
                        format!("{}{lbl}", " ".repeat(label_pad)),
                    ],
                    baseline: 0,
                })
            }
            "substack" => {
                self.remaining = self.remaining.trim_start().strip_prefix('{')?;
                let mut rows = Vec::new();
                loop {
                    if rows.len() == MAX_ROWS {
                        return None;
                    }
                    self.remaining = self.remaining.trim_start();
                    let row = self.sequence(SequenceEnd::Cell)?;
                    rows.push(row.single()?.trim().to_string());
                    if let Some(rest) = self.remaining.strip_prefix('}') {
                        self.remaining = rest;
                        break;
                    }
                    self.remaining = self.remaining.strip_prefix(r"\\")?;
                }
                Some(Layout::text(format!("({})", rows.join("; "))))
            }
            "mathcal" => {
                let arg = self.compact_argument()?;
                let mapped: Option<String> = arg.single()?.chars().map(lookup_mathcal).collect();
                Some(Layout::text(mapped?))
            }
            _ => None,
        }
    }

    fn parse_environment(&mut self) -> Option<Layout> {
        if self.mode == MathMode::Inline {
            return None;
        }
        let (env, rest) = self
            .remaining
            .trim_start()
            .strip_prefix('{')?
            .split_once('}')?;
        let end = format!("\\end{{{env}}}");
        match env {
            "equation" | "equation*" | "displaymath" => {
                let body_end = rest.find(&end)?;
                let body = &rest[..body_end];
                self.remaining = &rest[body_end + end.len()..];
                let mut inner = MathParser {
                    remaining: body.trim(),
                    depth: self.depth + 1,
                    mode: self.mode,
                    stack_annotations: self.stack_annotations,
                    stack_fractions: self.stack_fractions,
                };
                inner.sequence(SequenceEnd::Input)
            }
            "aligned" | "align" | "align*" | "alignedat" | "alignat" | "alignat*" | "gather"
            | "gathered" | "multline" | "multline*" | "split" => {
                let mut body = rest;
                if matches!(env, "alignedat" | "alignat" | "alignat*") {
                    body = strip_leading_braced_arg(body)?;
                } else if body.trim_start().starts_with('[') {
                    return None;
                }
                self.remaining = body;
                self.parse_grid(&end, GridKind::Aligned)
            }
            "pmatrix" | "bmatrix" | "Bmatrix" | "vmatrix" | "Vmatrix" | "matrix"
            | "smallmatrix" | "array" => {
                let mut body = rest;
                if env == "array" {
                    body = strip_leading_braced_arg(body)?;
                }
                self.remaining = body;
                let delim = matrix_delimiters(env);
                self.parse_grid(&end, GridKind::Matrix(delim))
            }
            "cases" | "cases*" => {
                self.remaining = rest;
                self.parse_cases(&end)
            }
            _ => None,
        }
    }

    fn parse_grid(&mut self, end: &str, kind: GridKind) -> Option<Layout> {
        let is_matrix = matches!(kind, GridKind::Matrix(_));
        let mut rows = Vec::new();
        let mut cells = Vec::new();
        let mut widths = Vec::<usize>::new();
        loop {
            self.remaining = self.remaining.trim_start();
            if cells.is_empty()
                && let Some(rest) = self.remaining.strip_prefix(end)
            {
                self.remaining = rest;
                break;
            }
            if rows.len() == MAX_ROWS || cells.len() == 16 {
                return None;
            }
            let mut cell = self.sequence(SequenceEnd::Cell)?;
            if cell.rows.len() == 1 {
                cell.rows[0] = cell.rows[0].trim().to_string();
            }
            if is_matrix && cell.width() == 0 {
                return None;
            }
            if widths.len() == cells.len() {
                widths.push(cell.width());
            } else {
                widths[cells.len()] = widths[cells.len()].max(cell.width());
            }
            cells.push(cell);
            if let Some(rest) = self.remaining.strip_prefix('&') {
                self.remaining = rest;
                continue;
            }
            if let Some(rest) = self.remaining.strip_prefix(end) {
                self.remaining = rest;
                rows.push(cells);
                break;
            }
            let next = self.remaining.strip_prefix(r"\\")?;
            self.remaining = if is_matrix {
                next.strip_prefix('*').unwrap_or(next)
            } else {
                next.trim_start()
            };
            if let Some(rest) = strip_optional_tex_spacing(self.remaining)? {
                self.remaining = rest;
            }
            rows.push(std::mem::take(&mut cells));
        }

        let mut output = Vec::new();
        let mut layout_baseline = 0usize;
        let max_content_w = if is_matrix { MAX_COLUMNS - 4 } else { MAX_COLUMNS };
        for row_cells in rows {
            if is_matrix && row_cells.len() != widths.len() {
                return None;
            }
            let baseline = row_cells.iter().map(|c| c.baseline).max()?;
            if output.is_empty() {
                layout_baseline = baseline;
            }
            let height = row_cells
                .iter()
                .map(|c| baseline + c.rows.len() - c.baseline)
                .max()?;
            if output.len() + height > MAX_ROWS {
                return None;
            }
            for line_idx in 0..height {
                let mut line = String::new();
                for (col_idx, cell) in row_cells.iter().enumerate() {
                    let text = line_idx
                        .checked_sub(baseline - cell.baseline)
                        .and_then(|r| cell.rows.get(r))
                        .map(String::as_str)
                        .unwrap_or("");
                    let leading = if is_matrix {
                        (widths[col_idx].saturating_sub(cell.width())) / 2
                    } else if col_idx % 2 == 0 {
                        widths[col_idx].saturating_sub(cell.width())
                    } else {
                        0
                    };
                    line.push_str(&" ".repeat(leading));
                    line.push_str(text);
                    let tail = widths[col_idx].saturating_sub(leading + display_width(text));
                    line.push_str(&" ".repeat(tail));
                    if col_idx + 1 < row_cells.len() {
                        line.push_str(if !is_matrix && col_idx % 2 == 0 { " " } else { "  " });
                    }
                }
                if display_width(&line) > max_content_w {
                    return None;
                }
                if !is_matrix {
                    line.truncate(line.trim_end().len());
                }
                output.push(line);
            }
        }

        if let GridKind::Matrix(delim) = kind {
            let last = output.len().checked_sub(1)?;
            layout_baseline = last / 2;
            if let Some(d) = delim {
                for (idx, line) in output.iter_mut().enumerate() {
                    let (left, right) = if last == 0 {
                        (d.single_left, d.single_right)
                    } else if idx == 0 {
                        (d.top_left, d.top_right)
                    } else if idx == last {
                        (d.bot_left, d.bot_right)
                    } else {
                        (d.mid_left, d.mid_right)
                    };
                    *line = format!("{left} {line} {right}");
                }
            }
        }
        Some(Layout {
            rows: output,
            baseline: layout_baseline,
        })
    }

    fn parse_cases(&mut self, end: &str) -> Option<Layout> {
        let mut entries: Vec<(String, String)> = Vec::new();
        loop {
            self.remaining = self.remaining.trim_start();
            if let Some(rest) = self.remaining.strip_prefix(end) {
                self.remaining = rest;
                break;
            }
            if entries.len() == MAX_ROWS {
                return None;
            }
            let val = self.sequence(SequenceEnd::Cell)?;
            let mut val_s = val.single()?.trim().to_string();
            if let Some(stripped) = val_s.strip_suffix(',') {
                val_s = stripped.trim_end().to_string();
            }
            let cond_s = if let Some(rest) = self.remaining.strip_prefix('&') {
                self.remaining = rest;
                let cond = self.sequence(SequenceEnd::Cell)?;
                cond.single()?.trim().to_string()
            } else {
                String::new()
            };
            entries.push((val_s, cond_s));
            if let Some(rest) = self.remaining.strip_prefix(end) {
                self.remaining = rest;
                break;
            }
            let next = self.remaining.strip_prefix(r"\\")?;
            self.remaining = next.trim_start();
            if let Some(rest) = strip_optional_tex_spacing(self.remaining)? {
                self.remaining = rest;
            }
        }
        if entries.is_empty() {
            return None;
        }
        let val_w = entries.iter().map(|(v, _)| display_width(v)).max().unwrap_or(0);
        let contents: Vec<String> = entries
            .into_iter()
            .map(|(v, c)| {
                if c.is_empty() {
                    return v;
                }
                let pad = " ".repeat(val_w.saturating_sub(display_width(&v)));
                let sep = if starts_with_condition_keyword(&c) { " " } else { " if " };
                format!("{v}{pad}{sep}{c}")
            })
            .collect();
        if contents.len() == 1 {
            return Some(Layout::text(format!("⎧ {}", contents[0])));
        }
        let middle = contents.len() / 2;
        let mut visual: Vec<Option<String>> = contents.into_iter().map(Some).collect();
        if visual.len().is_multiple_of(2) {
            visual.insert(middle, None);
        }
        let total = visual.len();
        let rows: Vec<String> = visual
            .into_iter()
            .enumerate()
            .map(|(i, item)| {
                let d = if i == 0 { '⎧' } else if i + 1 == total { '⎩' } else { '⎨' };
                match item {
                    Some(c) => format!("{d} {c}"),
                    None => d.to_string(),
                }
            })
            .collect();
        Some(Layout { rows, baseline: middle })
    }
}

#[derive(Clone, Copy)]
enum GridKind {
    Aligned,
    Matrix(Option<MatrixDelim>),
}

#[derive(Clone, Copy)]
struct MatrixDelim {
    single_left: &'static str,
    single_right: &'static str,
    top_left: &'static str,
    top_right: &'static str,
    mid_left: &'static str,
    mid_right: &'static str,
    bot_left: &'static str,
    bot_right: &'static str,
}

fn matrix_delimiters(env: &str) -> Option<MatrixDelim> {
    Some(match env {
        "pmatrix" => MatrixDelim {
            single_left: "(",
            single_right: ")",
            top_left: "⎛",
            top_right: "⎞",
            mid_left: "⎜",
            mid_right: "⎟",
            bot_left: "⎝",
            bot_right: "⎠",
        },
        "bmatrix" => MatrixDelim {
            single_left: "[",
            single_right: "]",
            top_left: "⎡",
            top_right: "⎤",
            mid_left: "⎢",
            mid_right: "⎥",
            bot_left: "⎣",
            bot_right: "⎦",
        },
        "Bmatrix" => MatrixDelim {
            single_left: "{",
            single_right: "}",
            top_left: "⎧",
            top_right: "⎫",
            mid_left: "⎨",
            mid_right: "⎬",
            bot_left: "⎩",
            bot_right: "⎭",
        },
        "vmatrix" => MatrixDelim {
            single_left: "|",
            single_right: "|",
            top_left: "│",
            top_right: "│",
            mid_left: "│",
            mid_right: "│",
            bot_left: "│",
            bot_right: "│",
        },
        "Vmatrix" => MatrixDelim {
            single_left: "‖",
            single_right: "‖",
            top_left: "║",
            top_right: "║",
            mid_left: "║",
            mid_right: "║",
            bot_left: "║",
            bot_right: "║",
        },
        _ => return None,
    })
}

fn strip_leading_braced_arg(s: &str) -> Option<&str> {
    let rest = s.trim_start().strip_prefix('{')?;
    let end = rest.find('}')?;
    Some(&rest[end + 1..])
}

fn strip_optional_tex_spacing(s: &str) -> Option<Option<&str>> {
    let Some(rest) = s.strip_prefix('[') else {
        return Some(None);
    };
    let (distance, after) = rest.split_once(']')?;
    let units = ["pt", "pc", "in", "bp", "cm", "mm", "dd", "cc", "sp", "em", "ex"];
    let number = units.iter().find_map(|u| distance.trim().strip_suffix(u))?;
    if !number.trim().parse::<f64>().ok()?.is_finite() {
        return None;
    }
    Some(Some(after))
}

fn starts_with_condition_keyword(cond: &str) -> bool {
    let lower = cond.trim_start().to_ascii_lowercase();
    ["if", "for", "when", "where", "otherwise", "else"].iter().any(|kw| {
        lower
            .strip_prefix(kw)
            .is_some_and(|rest| rest.is_empty() || !rest.chars().next().unwrap().is_alphanumeric())
    })
}
