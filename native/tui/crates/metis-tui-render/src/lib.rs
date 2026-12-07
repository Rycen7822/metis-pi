pub mod ansi;
pub mod canvas;
pub mod diff;
pub mod highlight;
pub mod markdown;
pub mod oklab;
pub mod provenance;
pub mod text;
pub mod theme;

pub use ansi::{parse_ansi_line, parse_ansi_line_clipped, parse_ansi_lines};
pub use canvas::{
    Cell, CellBuffer, DiffEmitter, DiffOptions, GraphemeStr, HyperlinkTable,
    KITTY_DELETE_PLACEMENTS, KittyImageSlot, Rect, SearchMatch, SelectionHighlight,
};
pub use diff::{
    DiffMode, DiffRenderOptions, DiffSummary, diff_stats_from_before_after,
    diff_stats_from_unified, render_codex_before_after_window, render_codex_unified_window,
    render_diff, render_unified_diff,
};
pub use highlight::{
    find_syntax, highlight_code, highlight_lines_coherent, set_defer_highlight_until_warm,
    warm_highlighter,
};
pub use markdown::{
    FenceKind, FenceTracker, MarkdownHooks, MarkdownOptions, NoopMarkdownHooks, StreamingMarkdown,
    TableHoldbackScanner, TableHoldbackState, render_markdown, strip_blockquote_prefix,
    trim_partial_closing_fence,
};
pub use provenance::{
    CopySpan, CopySpanKind, RowBreakKind, SelectionExtractor, SelectionPoint, SelectionRange,
    StyledRow, StyledSpan, TableRowCopyMeta, WrapInputSpan, WrapOptions, clip_styled_spans,
    wrap_spans,
};
pub use text::{
    DEFAULT_TEXT_PRESENTATION_GLYPHS, GlyphPresenter, SanitizeMode, TAB_SPACES, TAB_WIDTH,
    display_width, grapheme_width, normalize_terminal_output, sanitize_osc8_url,
    sanitize_untrusted, slice_by_column, truncate_to_width,
};
pub use theme::{
    Color, ColorCapability, ExportColors, Modifiers, Style, Theme, ThemeAppearance, ThemeError,
    ThemeToken, rgb_to_ansi16, rgb_to_ansi256,
};

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn full_pipeline_markdown_to_canvas_diff_preserves_copy_and_vs15_display_only() {
        let theme = Theme::metis_default();
        let md = "Status: ✔ ok and ⚠ warn\n\n```rust\nfn hi() {\n    println!(\"ok\");\n}\n```\n";
        let rows = render_markdown(md, 40, &theme, &MarkdownOptions::default(), &NoopMarkdownHooks);

        let mut buf = CellBuffer::new(40, rows.len() as u16);
        buf.paint_rows(&rows, buf.bounds(), 0);
        buf.apply_selection_highlight(
            SelectionRange::new(0, 0, 0, 12),
            buf.bounds(),
            SelectionHighlight::ThemeBg {
                bg: theme.color(ThemeToken::SelectedBg),
                fg: None,
            },
        );

        let emitter = DiffEmitter::default();
        let ansi = emitter.emit(None, &buf);
        assert!(ansi.contains("✔\u{FE0E}"));
        assert!(ansi.contains("⚠\u{FE0E}"));

        let copied_status = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 0, 40));
        assert_eq!(copied_status.as_deref(), Some("Status: ✔ ok and ⚠ warn"));

        let copied_code = SelectionExtractor::extract(&rows, SelectionRange::new(2, 0, rows.len() - 1, 40));
        assert_eq!(copied_code.as_deref(), Some("fn hi() {\n    println!(\"ok\");\n}"));

        let mut vt = vt100::Parser::new(rows.len() as u16, 40, 0);
        vt.process(ansi.as_bytes());
        let screen_contents = vt.screen().contents();
        let first_line = screen_contents.lines().next().unwrap_or("");
        assert!(first_line.contains("Status:"));
        assert!(first_line.contains("ok and"));
    }
}
