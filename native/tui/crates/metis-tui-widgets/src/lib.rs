//! Pure-Rust Codex chrome, compact tool/codemode cards, Pi selectors, Metis feature panels,
//! and non-blocking native service clients for Metis TUI.

pub mod input;
pub mod ui;

pub use input::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseKind, TextField};
pub use ui::{
    CODEX_ORANGE, CODEX_SURFACE_BG, HitTarget, centered_percent_rect, centered_rect,
    decoration_row, draw_codex_rail_surface, draw_panel_box, format_duration_ms, format_pct,
    format_tokens_compact, hit_test, paint_clipped, paint_scrollbar, prefixed_copyable_row,
    scroll_window, shorten_home,
};
