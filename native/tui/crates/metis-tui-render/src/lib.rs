//! Core terminal rendering, text layout, semantic copy provenance, theme,
//! streaming Markdown, syntax highlighting, and diff crate for Metis TUI.

pub mod canvas;
pub mod oklab;
pub mod provenance;
pub mod text;
pub mod theme;

pub use canvas::{
    Cell, CellBuffer, DiffEmitter, DiffOptions, HyperlinkTable, KITTY_DELETE_PLACEMENTS,
    KittyImageSlot, Rect, SearchMatch, SelectionHighlight,
};
pub use provenance::{
    CopySpan, CopySpanKind, RowBreakKind, SelectionExtractor, SelectionPoint, SelectionRange,
    StyledRow, StyledSpan, WrapInputSpan, WrapOptions, wrap_spans,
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
