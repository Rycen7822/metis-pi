use metis_tui_render::display_width;

use super::tables::{lookup_subscript, lookup_superscript};

pub(super) const MAX_ROWS: usize = 16;
pub(super) const MAX_COLUMNS: usize = 256;
pub(super) const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Layout {
    pub(super) rows: Vec<String>,
    pub(super) baseline: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AnnotationPosition {
    Above,
    Below,
}

impl Layout {
    pub(super) fn text(text: impl Into<String>) -> Self {
        Self {
            rows: vec![text.into()],
            baseline: 0,
        }
    }

    pub(super) fn width(&self) -> usize {
        self.rows
            .iter()
            .map(|row| display_width(row))
            .max()
            .unwrap_or_default()
    }

    pub(super) fn single(&self) -> Option<&str> {
        (self.rows.len() == 1).then(|| self.rows[0].as_str())
    }

    pub(super) fn join(self, right: Self) -> Option<Self> {
        let baseline = self.baseline.max(right.baseline);
        let height = (baseline + self.rows.len() - self.baseline)
            .max(baseline + right.rows.len() - right.baseline);
        let needs_sep = self.rows.len() > 1
            && right.rows.len() > 1
            && !self.rows.get(self.baseline).is_some_and(|r| r.ends_with(' '));
        let width = self.width() + usize::from(needs_sep);
        if height > MAX_ROWS || width + right.width() > MAX_COLUMNS {
            return None;
        }
        let mut rows = vec![String::new(); height];
        for (index, row) in rows.iter_mut().enumerate() {
            if let Some(left) = index
                .checked_sub(baseline - self.baseline)
                .and_then(|i| self.rows.get(i))
            {
                row.push_str(left);
            }
            let pad = width.saturating_sub(display_width(row));
            if pad > 0 {
                row.push_str(&" ".repeat(pad));
            }
            if let Some(right_row) = index
                .checked_sub(baseline - right.baseline)
                .and_then(|i| right.rows.get(i))
            {
                row.push_str(right_row);
            }
        }
        Some(Self { rows, baseline })
    }

    pub(super) fn annotated(self, annotation: Self, position: AnnotationPosition) -> Option<Self> {
        let width = self.width().max(annotation.width());
        if self.rows.len() + annotation.rows.len() > MAX_ROWS || width > MAX_COLUMNS {
            return None;
        }
        let baseline = match position {
            AnnotationPosition::Above => self.baseline + annotation.rows.len(),
            AnnotationPosition::Below => self.baseline,
        };
        let parts = match position {
            AnnotationPosition::Above => [annotation, self],
            AnnotationPosition::Below => [self, annotation],
        };
        let mut rows = Vec::new();
        for part in parts {
            let padding = " ".repeat((width.saturating_sub(part.width())) / 2);
            rows.extend(part.rows.into_iter().map(|row| format!("{padding}{row}")));
        }
        Some(Self { rows, baseline })
    }
}

pub(super) fn format_script_text(marker: char, text: &str) -> String {
    let trimmed = text.trim();
    let unicode: Option<String> = trimmed
        .chars()
        .map(|ch| {
            if marker == '^' {
                lookup_superscript(ch)
            } else {
                lookup_subscript(ch)
            }
        })
        .collect();
    unicode.unwrap_or_else(|| format!("{marker}{{{trimmed}}}"))
}

fn is_simple_atom(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(' ')
        && !s.chars().any(|c| matches!(c, '+' | '-' | '/' | '=' | '<' | '>'))
}

pub(super) fn format_inline_fraction(numerator: &str, denominator: &str) -> String {
    let num = numerator.trim();
    let den = denominator.trim();
    let n = if is_simple_atom(num) { num.to_string() } else { format!("({num})") };
    let d = if is_simple_atom(den) { den.to_string() } else { format!("({den})") };
    format!("{n}/{d}")
}

pub(super) fn format_root(value: &str, symbol: &str) -> String {
    let v = value.trim();
    if is_simple_atom(v) && v.chars().count() == 1 {
        format!("{symbol}{v}")
    } else {
        format!("{symbol}({v})")
    }
}
