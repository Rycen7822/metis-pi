use std::sync::Arc;

use metis_tui_render::{
    CopySpanKind, MarkdownOptions, NoopMarkdownHooks, RowBreakKind, Style, StyledRow, StyledSpan,
    Theme, ThemeToken, clip_styled_spans, render_markdown, truncate_to_width,
};

use crate::ui::format_duration_ms;

use super::cache::{cache_key_thinking, cached_rows_or_build};
use super::{
    CODEX_CYAN, ThinkingBlockCard, ThinkingDisplayMode, ThinkingRenderOptions, build_mixed_row,
};

impl ThinkingBlockCard {
    pub fn new(text: impl Into<String>, duration_ms: Option<u64>) -> Self {
        Self { text: text.into(), duration_ms }
    }

    pub fn render_rows(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
    ) -> Vec<StyledRow> {
        self.render_rows_arc(width, theme, mode).to_vec()
    }

    pub fn render_rows_with_options(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
        opts: ThinkingRenderOptions,
    ) -> (Vec<StyledRow>, usize) {
        self.render_rows_uncached(width, theme, mode, opts)
    }

    pub fn render_rows_arc(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
    ) -> Arc<[StyledRow]> {
        if width == 0 {
            return Arc::from([]);
        }
        let key = cache_key_thinking(self, width, theme, mode);
        cached_rows_or_build(key, || {
            self.render_rows_uncached(width, theme, mode, ThinkingRenderOptions::default()).0
        })
    }

    fn render_rows_uncached(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
        opts: ThinkingRenderOptions,
    ) -> (Vec<StyledRow>, usize) {
        if width == 0 {
            return (Vec::new(), 0);
        }
        let dim = theme.fg(ThemeToken::Dim);
        let thinking_style = theme.fg(ThemeToken::ThinkingText).italic();
        let rail_style = Style::new().fg(CODEX_CYAN.downgrade(opts.color_cap));
        let rail_w = if opts.show_rail { 2usize } else { 0usize };
        let body_w = width.saturating_sub(rail_w).max(1);

        let thought_label = match self.duration_ms {
            Some(ms) => format!("Thought for {}", format_duration_ms(ms)),
            None => "Thought".to_string(),
        };
        let streaming_label = match self.duration_ms {
            Some(ms) => format!("thinking {}", format_duration_ms(ms)),
            None => "thinking".to_string(),
        };

        if mode == ThinkingDisplayMode::Hidden {
            let collapsed_label = if opts.is_streaming {
                match self.duration_ms {
                    Some(ms) => format!("Thinking… {}", format_duration_ms(ms)),
                    None => "Thinking...".to_string(),
                }
            } else {
                thought_label
            };
            let row = StyledRow::decoration(
                vec![StyledSpan::new(truncate_to_width(&collapsed_label, width, "…"), thinking_style)],
                RowBreakKind::HardNewline,
            );
            return (vec![row], 0);
        }

        let mut rows = Vec::new();
        if opts.is_streaming {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(truncate_to_width(&streaming_label, width, "…"), dim)],
                RowBreakKind::HardNewline,
            ));
        }
        let md_opts = MarkdownOptions {
            base_style: thinking_style,
            ..MarkdownOptions::default()
        };
        let body_rows = render_markdown(&self.text, body_w, theme, &md_opts, &NoopMarkdownHooks);
        let total = body_rows.len();

        if mode == ThinkingDisplayMode::Expanded {
            for mut body_row in body_rows {
                if opts.show_rail {
                    body_row.prepend(&[(StyledSpan::new("│ ", rail_style), CopySpanKind::Decoration)]);
                }
                rows.push(body_row);
            }
            return (rows, total);
        }

        let window = opts.peek_lines.max(1);
        let max_top = total.saturating_sub(window);
        let top = opts.peek_scroll_top.map_or(max_top, |t| t.min(max_top));
        let end = (top + window).min(total);
        let above = top;
        let below = total.saturating_sub(end);
        if above > 0 || below > 0 {
            let mut hidden = Vec::new();
            if above > 0 {
                hidden.push(format!("{above} above"));
            }
            if below > 0 {
                hidden.push(format!("{below} below"));
            }
            let hint = format!("… {} of {total} lines (scroll · right-click for all)", hidden.join(", "));
            let mut hint_spans = Vec::with_capacity(2);
            if opts.show_rail {
                hint_spans.push(StyledSpan::new("│ ", rail_style));
            }
            hint_spans.push(StyledSpan::new(truncate_to_width(&hint, body_w, "…"), dim));
            rows.push(StyledRow::decoration(
                clip_styled_spans(&hint_spans, width),
                RowBreakKind::HardNewline,
            ));
        }
        for body_row in &body_rows[top..end] {
            let mut parts = Vec::with_capacity(body_row.cells.len() + 1);
            if opts.show_rail {
                parts.push((StyledSpan::new("│ ", rail_style), CopySpanKind::Decoration));
            }
            for sp in &body_row.cells {
                parts.push((sp.clone(), CopySpanKind::Literal(sp.text.clone())));
            }
            rows.push(build_mixed_row(parts, width, body_row.line_break));
        }
        if rows.is_empty() {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(truncate_to_width(&thought_label, width, "…"), thinking_style)],
                RowBreakKind::HardNewline,
            ));
        }
        (rows, total)
    }
}
