//! Pure-Rust visual and clipboard engines for Metis TUI:
//! - LaTeX 2D Unicode/ASCII math renderer (`latex`)
//! - Mermaid terminal diagram renderer (`mermaid`)
//! - Kitty graphics protocol, image header parsing, transcoding, cropping, and LRU (`kitty_image`)
//! - Cross-platform clipboard copy/paste & WSL/Win32 bridges (`clipboard`)

pub mod clipboard;
pub mod kitty_image;
pub mod latex;
pub mod mermaid;

pub use clipboard::{
    CLIPBOARD_SINK_ENV, ClipboardEnv, ClipboardError, ClipboardSession, CopyBackend, CopyOutcome,
    CopyTransports, MAX_PASTED_IMAGE_BYTES, OSC52_MAX_RAW_BYTES, Osc52Target, PastedImageFile,
    PastedImageStore, dib_to_png, encode_powershell_command, format_osc52, prepare_clip_exe_input,
    route_copy_with, wrap_screen_dcs, wrap_tmux_dcs, write_atomic_sink, write_osc52_terminal,
};
pub use kitty_image::{
    CellDimensions, ImageCellSize, ImageDecodeLimits, ImageDimensions, ImageError, ImageFormatKind,
    KITTY_CHUNK_SIZE, KITTY_DELETE_ALL_IMAGES, KITTY_DELETE_PLACEMENTS, KITTY_MAX_IMAGE_ID,
    KittyIdAllocator, KittyImageCache, KittyPlacementOptions, KittyTransmitOptions,
    KittyVerticalCrop, MAX_HYPERLINK_URL_LENGTH, PngTranscodeCache, PreparedKittySlot,
    UploadedKittyImage, apply_kitty_slots_with_occlusion, calculate_image_cell_size,
    compute_vertical_crop, crop_kitty_sequence, delete_kitty_image, encode_kitty_placement,
    encode_kitty_transmit, encode_kitty_transmit_base64, format_image_fallback,
    format_osc8_hyperlink, image_fallback_row, parse_csi_16t_response, parse_gif_dimensions,
    parse_image_dimensions, parse_jpeg_dimensions, parse_png_dimensions, parse_webp_dimensions,
    path_to_file_url, shorten_home_path, strip_occluded_kitty_slots, transcode_to_png,
    validate_image_budget,
};
pub use latex::{LatexMarkdownHooks, LatexOptions, MathCopyMode, render_latex, render_math_block_rows};
pub use mermaid::{
    CellRole, DiagramKind, Direction, MermaidArt, MermaidConfig, MermaidCopyMode, MermaidError,
    MermaidHookConfig, MermaidMarkdownHooks, MermaidRenderMode, detect_diagram_kind,
    render_mermaid, render_mermaid_rows,
};
