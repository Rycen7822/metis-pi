use std::sync::Arc;

use metis_tui_render::{
    CellBuffer, ColorCapability, CopySpanKind, Rect, RowBreakKind, SanitizeMode, StyledRow,
    StyledSpan, Theme, ThemeToken, WrapInputSpan, WrapOptions, sanitize_untrusted, wrap_spans,
};

use crate::input::KeyEvent;
use crate::ui::{format_duration_ms, paint_rows_clamped};

use super::cache::{cache_key_bash, cached_rows_or_build};
use super::{
    BASH_USER_PREVIEW_LINES, BashExecutionCard, EXPANDED_MAX_LINES, header_row_with_decor,
    parse_safe_sgr_spans,
};

impl BashExecutionCard {
    pub fn new(command: impl Into<String>, exclude_from_context: bool) -> Self {
        Self {
            command: command.into(),
            exclude_from_context,
            running: true,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
            expanded: false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.is_ctrl('o') {
            self.expanded = !self.expanded;
            return true;
        }
        false
    }

    pub fn render_rows(&self, width: usize, theme: &Theme) -> Vec<StyledRow> {
        self.render_rows_arc(width, theme).to_vec()
    }

    pub fn render_rows_arc(&self, width: usize, theme: &Theme) -> Arc<[StyledRow]> {
        if width == 0 {
            return Arc::from([]);
        }
        let key = cache_key_bash(self, width, theme);
        cached_rows_or_build(key, || self.render_rows_uncached(width, theme))
    }

    fn render_rows_uncached(&self, width: usize, theme: &Theme) -> Vec<StyledRow> {
        if width == 0 {
            return Vec::new();
        }
        let dim = theme.fg(ThemeToken::Dim);
        let rule_style = if self.exclude_from_context {
            dim
        } else {
            theme.fg(ThemeToken::BashMode)
        };
        let out_style = theme.fg(ThemeToken::ToolOutput);
        let err_style = theme.fg(ThemeToken::Error);
        let clean_cmd = sanitize_untrusted(&self.command, SanitizeMode::SingleLine);
        let mut header_spans = vec![
            StyledSpan::new(" $ ", rule_style.bold()),
            StyledSpan::new(clean_cmd.into_owned(), theme.fg(ThemeToken::Text).bold()),
        ];
        if self.running {
            header_spans.push(StyledSpan::new(" running", theme.fg(ThemeToken::Warning)));
        }
        if let Some(ms) = self.duration_ms {
            header_spans.push(StyledSpan::new(format!(" · {}", format_duration_ms(ms)), dim));
        }

        let rule_row = StyledRow::decoration(
            vec![StyledSpan::new("─".repeat(width), rule_style)],
            RowBreakKind::HardNewline,
        );
        let header = header_row_with_decor(header_spans, 1, width);

        let mut rows = vec![rule_row.clone(), header];
        let lines: Vec<&str> = self.output.lines().collect();
        let limit = if self.expanded { EXPANDED_MAX_LINES } else { BASH_USER_PREVIEW_LINES };
        let skipped = lines.len().saturating_sub(limit);
        let slice = if skipped > 0 && !self.expanded {
            &lines[lines.len() - limit..]
        } else {
            &lines[..lines.len().min(limit)]
        };

        let opts = WrapOptions {
            first_prefix: vec![(StyledSpan::new(" ", dim), CopySpanKind::Decoration)],
            continuation_prefix: vec![(StyledSpan::new(" ", dim), CopySpanKind::Decoration)],
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: true,
        };
        for line in slice {
            let parsed = parse_safe_sgr_spans(line, out_style, ColorCapability::TrueColor);
            let inputs: Vec<WrapInputSpan> = parsed
                .into_iter()
                .map(|s| WrapInputSpan::content(s.text, s.style))
                .collect();
            rows.extend(wrap_spans(&inputs, width.max(6), &opts));
        }
        if skipped > 0 && !self.expanded {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    format!(" ... {skipped} more lines (Ctrl+O to expand)"),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
        }
        if !self.running && self.exit_code != Some(0) {
            let code = self.exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(format!(" (exit {code})"), err_style)],
                RowBreakKind::HardNewline,
            ));
        }
        rows.push(rule_row);
        rows
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> u16 {
        if area.is_empty() {
            return 0;
        }
        let rows = self.render_rows_arc(usize::from(area.width), theme);
        paint_rows_clamped(buf, area, &rows)
    }
}
