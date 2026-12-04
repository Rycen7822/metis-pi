//! Pure-Rust visual and clipboard engines for Metis TUI:
//! - LaTeX 2D Unicode/ASCII math renderer (`latex`)
//! - Mermaid terminal diagram renderer (`mermaid`)
//! - Kitty graphics protocol, image header parsing, transcoding, cropping, and LRU (`kitty_image`)
//! - Cross-platform clipboard copy/paste & WSL/Win32 bridges (`clipboard`)

pub mod latex;

pub use latex::{LatexMarkdownHooks, LatexOptions, MathCopyMode, render_latex, render_math_block_rows};
