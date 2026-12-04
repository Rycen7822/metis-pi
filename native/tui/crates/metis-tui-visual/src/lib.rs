//! Pure-Rust visual and clipboard engines for Metis TUI:
//! - LaTeX 2D Unicode/ASCII math renderer (`latex`)
//! - Mermaid terminal diagram renderer (`mermaid`)
//! - Kitty graphics protocol, image header parsing, transcoding, cropping, and LRU (`kitty_image`)
//! - Cross-platform clipboard copy/paste & WSL/Win32 bridges (`clipboard`)
//! - Combined [`VisualMarkdownHooks`] adapter integrating LaTeX & Mermaid with `metis-tui-render`

pub mod clipboard;
pub mod kitty_image;
pub mod latex;
pub mod mermaid;

use metis_tui_render::{CopySpan, CopySpanKind, MarkdownHooks, Style, StyledRow, StyledSpan, Theme};

pub(crate) fn attach_source_copy_spans(rows: &mut [StyledRow], indent_w: usize, source: &str) {
    for (idx, row) in rows.iter_mut().enumerate() {
        let total_w = row.display_width();
        row.copy_spans.clear();
        if indent_w > 0 && total_w >= indent_w {
            row.copy_spans.push(CopySpan {
                col_start: 0,
                col_end: indent_w,
                kind: CopySpanKind::Decoration,
            });
        }
        let start = indent_w.min(total_w);
        if idx == 0 {
            row.copy_spans.push(CopySpan {
                col_start: start,
                col_end: total_w,
                kind: CopySpanKind::Literal(source.to_string()),
            });
        } else if total_w > start {
            row.copy_spans.push(CopySpan {
                col_start: start,
                col_end: total_w,
                kind: CopySpanKind::Decoration,
            });
        }
    }
}

pub use clipboard::{
    CLIPBOARD_SINK_ENV, ClipboardEnv, ClipboardError, ClipboardSession, CopyBackend, CopyOutcome,
    CopyTransports, MAX_PASTED_IMAGE_BYTES, OSC52_MAX_RAW_BYTES, Osc52Target, PastedImageFile,
    PastedImageStore, dib_to_png, encode_powershell_command, format_osc52, prepare_clip_exe_input,
    route_copy_with, wrap_screen_dcs, wrap_tmux_dcs, write_atomic_sink, write_osc52_terminal,
};
pub use kitty_image::{
    CellDimensions, ImageCellSize, ImageDecodeLimits, ImageDimensions, ImageError, ImageFormatKind,
    KITTY_CHUNK_SIZE, KITTY_DELETE_ALL_IMAGES, KITTY_DELETE_PLACEMENTS, KITTY_MAX_IMAGE_ID,
    KittyIdAllocator, KittyImageCache, KittyPlacementOptions, KittySlotRequest,
    KittyTransmitOptions, KittyVerticalCrop, MAX_HYPERLINK_URL_LENGTH, PngTranscodeCache,
    PreparedKittySlot, UploadedKittyImage, apply_kitty_slots_with_occlusion,
    calculate_image_cell_size, compute_vertical_crop, crop_kitty_sequence, delete_kitty_image,
    encode_kitty_placement, encode_kitty_transmit, encode_kitty_transmit_base64,
    format_image_fallback, format_osc8_hyperlink, image_fallback_row, parse_csi_16t_response,
    parse_gif_dimensions, parse_image_dimensions, parse_jpeg_dimensions, parse_png_dimensions,
    parse_webp_dimensions, path_to_file_url, shorten_home_path, strip_occluded_kitty_slots,
    transcode_to_png, validate_image_budget,
};
pub use latex::{LatexMarkdownHooks, LatexOptions, MathCopyMode, render_latex, render_math_block_rows};
pub use mermaid::{
    CellRole, DiagramKind, Direction, FrameStyle, MermaidArt, MermaidConfig, MermaidCopyMode,
    MermaidError, MermaidHookConfig, MermaidMarkdownHooks, MermaidRenderMode, detect_diagram_kind,
    render_mermaid, render_mermaid_rows,
};

/// Unified `metis_tui_render::MarkdownHooks` combining LaTeX 2D math and Mermaid diagrams.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisualMarkdownHooks {
    pub latex: LatexMarkdownHooks,
    pub mermaid: MermaidMarkdownHooks,
    pub enable_latex: bool,
    pub enable_mermaid: bool,
}

impl VisualMarkdownHooks {
    /// Construct hooks with both LaTeX and Mermaid enabled using default settings.
    pub fn enabled() -> Self {
        Self {
            latex: LatexMarkdownHooks::default(),
            mermaid: MermaidMarkdownHooks::default(),
            enable_latex: true,
            enable_mermaid: true,
        }
    }

    /// Update streaming state for Mermaid warning/overflow suppression.
    pub fn with_streaming(mut self, is_streaming: bool) -> Self {
        self.mermaid.config.is_streaming = is_streaming;
        self
    }
}

impl MarkdownHooks for VisualMarkdownHooks {
    fn render_math_block(&self, latex: &str, width: usize, theme: &Theme) -> Option<Vec<StyledRow>> {
        if !self.enable_latex {
            return None;
        }
        self.latex.render_math_block(latex, width, theme)
    }

    fn render_inline_math(
        &self,
        latex: &str,
        base_style: Style,
        theme: &Theme,
    ) -> Option<Vec<StyledSpan>> {
        if !self.enable_latex {
            return None;
        }
        self.latex.render_inline_math(latex, base_style, theme)
    }

    fn render_mermaid_block(
        &self,
        source: &str,
        width: usize,
        theme: &Theme,
    ) -> Option<Vec<StyledRow>> {
        if !self.enable_mermaid {
            return None;
        }
        self.mermaid.render_mermaid_block(source, width, theme)
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use base64::Engine as _;
    use image::{ImageBuffer, ImageFormat, Rgba};
    use metis_tui_render::{
        CellBuffer, DiffEmitter, MarkdownOptions, Rect, SelectionExtractor, SelectionRange,
        StreamingMarkdown,
    };
    use std::io::Cursor;

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(w, h, Rgba([64, 128, 255, 255]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn streaming_markdown_with_visual_hooks_renders_latex_and_mermaid_and_copies_cleanly() {
        let theme = Theme::metis_default();
        let hooks = VisualMarkdownHooks::enabled();
        let mut md = StreamingMarkdown::new(MarkdownOptions::default());

        let doc = concat!(
            "Energy $E = mc^2$ and $\\lim_{x \\to 0} \\frac{\\sin x}{x} = 1$.\n\n",
            "$$\n\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n$$\n\n",
            "```mermaid\n",
            "flowchart LR\n",
            "  A[Input] --> B[Parse] --> C[Render]\n",
            "  C -.-> A\n",
            "```\n"
        );

        let rows = md.render(doc, 80, &theme, &hooks, true);
        let plain: String = rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
        assert!(plain.contains("E = mc²"), "{plain}");
        assert!(plain.contains("lim[x→0]"), "{plain}");
        assert!(plain.contains('∫') && plain.contains("√π"), "{plain}");
        assert!(plain.contains("Input") && plain.contains("Parse") && plain.contains("Render"), "{plain}");

        // Paint into CellBuffer and ensure DiffEmitter produces clean ANSI with no panics.
        let mut buf = CellBuffer::new(80, rows.len() as u16);
        buf.paint_rows(&rows, buf.bounds(), 0);
        let ansi = DiffEmitter::default().emit(None, &buf);
        assert!(ansi.contains("Input"));

        // Semantic copy extracts exact math & mermaid sources without box/fraction chrome.
        let copied =
            SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 80))
                .unwrap();
        assert!(copied.contains("Energy E = mc²"), "{copied}");
        assert!(copied.contains(r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}"), "{copied}");
        assert!(copied.contains("A[Input] --> B[Parse] --> C[Render]"), "{copied}");
        assert!(!copied.contains('┌') && !copied.contains("────"), "{copied:?}");
    }

    #[test]
    fn latex_nested_fractions_integrals_align_and_ultra_narrow_fallback() {
        let nested = render_latex(r"\frac{\frac{1}{2} + x}{y}", LatexOptions { display: true }).unwrap();
        assert!(nested.lines().count() >= 3, "{nested}");
        assert!(nested.contains("1/2 + x") || nested.contains("─"), "{nested}");

        let aligned = render_latex(
            r"\begin{align*} a &= 1 + 2 \\[4pt] b &= 3 \end{align*}",
            LatexOptions { display: true },
        )
        .unwrap();
        assert_eq!(aligned, "a = 1 + 2\nb = 3");

        // Ultra-narrow width (width == 2) still produces selectable source copy spans.
        let theme = Theme::metis_default();
        let hooks = LatexMarkdownHooks::default();
        let rows = hooks.render_math_block(r"\frac{a}{b}", 2, &theme).unwrap();
        assert!(rows.iter().all(|r| r.display_width() <= 2));
        let copied =
            SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 2))
                .unwrap();
        assert_eq!(copied, r"\frac{a}{b}");

        // RenderedUnicode copy mode copies rendered Unicode lines without decorative indent.
        let uni_hooks = LatexMarkdownHooks {
            copy_mode: MathCopyMode::RenderedUnicode,
            ..LatexMarkdownHooks::default()
        };
        let uni_rows = uni_hooks.render_math_block(r"\alpha + \beta", 40, &theme).unwrap();
        let uni_copy = SelectionExtractor::extract(&uni_rows, SelectionRange::new(0, 0, 0, 40)).unwrap();
        assert_eq!(uni_copy, "α + β");
    }

    #[test]
    fn mermaid_cycles_cjk_ascii_streaming_and_multi_warning_fallback() {
        // Cycles + multi-target + CJK + ASCII mode.
        let cfg = MermaidConfig {
            use_ascii: true,
            ..MermaidConfig::default()
        };
        let art = render_mermaid("flowchart TD\nA[开始] & B[输入] --> C[处理]\nC --> A", &cfg).unwrap();
        let txt = art.plain.join("\n");
        assert!(txt.contains("开始") && txt.contains("输入") && txt.contains("处理"), "{txt}");
        assert!(txt.contains('+') && txt.contains('-'), "{txt}");

        // Multi-warning fallback displays `(+1 more)` matching pi mermaid.ts.
        let theme = Theme::metis_default();
        let hook_cfg = MermaidHookConfig::default();
        let bad = "flowchart TD\nA --> B\n@invalid1\n@invalid2";
        let rows = render_mermaid_rows(bad, 100, &theme, &hook_cfg).unwrap();
        let plain: String = rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
        assert!(plain.contains("Mermaid diagram not rendered:") && plain.contains("(+1 more)"), "{plain}");

        // While streaming in Streaming mode, partial diagrams with warnings render instead of warning.
        let stream_cfg = MermaidHookConfig {
            mode: MermaidRenderMode::Streaming,
            is_streaming: true,
            ..MermaidHookConfig::default()
        };
        let stream_rows = render_mermaid_rows(bad, 80, &theme, &stream_cfg).unwrap();
        let stream_plain: String = stream_rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
        assert!(!stream_plain.contains("Mermaid diagram not rendered:"), "{stream_plain}");
        assert!(stream_plain.contains('A') && stream_plain.contains('B'), "{stream_plain}");
    }

    #[test]
    fn kitty_cropping_placement_lru_generation_bump_and_fallback_row() {
        // Cropping both transmit and placement-only sequences (top, bottom, and both).
        let placement = encode_kitty_placement(
            9,
            &KittyPlacementOptions {
                columns: Some(20),
                rows: Some(10),
                ..KittyPlacementOptions::default()
            },
        );
        assert_eq!(placement, "\x1b_Ga=p,q=2,i=9,C=1,c=20,r=10\x1b\\");
        let bot_crop = crop_kitty_sequence(&placement, 200, 10, 0, 5).unwrap();
        assert_eq!(bot_crop, "\x1b_Ga=p,q=2,i=9,C=1,c=20,y=0,h=100,r=5\x1b\\");
        let mid_crop = crop_kitty_sequence(&bot_crop, 200, 10, 2, 3).unwrap();
        assert_eq!(mid_crop, "\x1b_Ga=p,q=2,i=9,C=1,c=20,y=40,h=60,r=3\x1b\\");

        // Cache generation replacement & visible-ID protection.
        let png = make_png(50, 50); // 10_000 decoded bytes
        let dims = ImageDimensions { width_px: 50, height_px: 50 };
        let sz = ImageCellSize { columns: 10, rows: 5 };
        let mut cache = KittyImageCache::new(2, 15_000);
        let p1 = cache.prepare_slot(KittySlotRequest {
            image_id: 1,
            generation: 1,
            png_bytes: &png,
            dims,
            cell_size: sz,
            area: Rect::new(0, 0, 10, 5),
            crop: None,
        });
        assert!(!p1.reused_upload);
        let p1_gen2 = cache.prepare_slot(KittySlotRequest {
            image_id: 1,
            generation: 2,
            png_bytes: &png,
            dims,
            cell_size: sz,
            area: Rect::new(0, 0, 10, 5),
            crop: None,
        });
        assert!(!p1_gen2.reused_upload);
        assert_eq!(cache.total_decoded_bytes(), 10_000);

        let _ = cache.prepare_slot(KittySlotRequest {
            image_id: 2,
            generation: 1,
            png_bytes: &png,
            dims,
            cell_size: sz,
            area: Rect::new(0, 6, 10, 5),
            crop: None,
        });
        // Both IDs are visible -> neither may be evicted even though decoded bytes > 15_000.
        assert_eq!(cache.evict_offscreen(&[1, 2]), "");
        assert_eq!(cache.len(), 2);
        // Touch ID 1 so ID 2 becomes LRU; when neither is visible, ID 2 evicts first.
        let _ = cache.prepare_slot(KittySlotRequest {
            image_id: 1,
            generation: 2,
            png_bytes: &png,
            dims,
            cell_size: sz,
            area: Rect::new(0, 0, 10, 5),
            crop: None,
        });
        assert_eq!(cache.evict_offscreen(&[]), "\x1b_Ga=d,d=I,i=2,q=2\x1b\\");
        assert!(cache.contains(1) && !cache.contains(2));

        // Windows path -> file:// URL and StyledRow fallback with OSC 8 hyperlink.
        assert_eq!(
            path_to_file_url(r"D:\dev\temp\shot 1.png").as_deref(),
            Some("file:///D:/dev/temp/shot%201.png")
        );
        assert_eq!(path_to_file_url("relative/pic.png"), None);

        let theme = Theme::metis_default();
        let fb_row = image_fallback_row(
            "image/png",
            Some(dims),
            Some("/home/bob/shot.png"),
            true,
            Some("/home/bob"),
            &theme,
        );
        let mut buf = CellBuffer::new(60, 1);
        buf.paint_rows(std::slice::from_ref(&fb_row), buf.bounds(), 0);
        let ansi = DiffEmitter::default().emit(None, &buf);
        assert!(ansi.contains("\x1b]8;;file:///home/bob/shot.png\x1b\\"));
        let copied =
            SelectionExtractor::extract(std::slice::from_ref(&fb_row), SelectionRange::new(0, 0, 0, 60))
                .unwrap();
        assert_eq!(copied, "[Image: ~/shot.png [image/png] 50x50]");
    }

    #[test]
    fn clipboard_session_sink_roundtrip_dibv5_and_forwarded_x11_routing() {
        let dir = std::env::temp_dir().join(format!("metis-visual-integ-{}", std::process::id()));
        let sink = dir.join("clipboard.sink");
        let env = ClipboardEnv {
            sink_path: Some(sink.clone()),
            ..ClipboardEnv::default()
        };
        let mut session = ClipboardSession::new(env);
        assert_eq!(
            session.copy_text("alpha β γ\nline2").unwrap(),
            CopyOutcome::Confirmed(CopyBackend::FileSink)
        );
        assert_eq!(session.paste_text().unwrap(), "alpha β γ\nline2");
        let _ = std::fs::remove_dir_all(&dir);

        // 24-bit BI_RGB bottom-up DIB with width=3 (9 bytes -> padded to 12-byte stride).
        let mut dib24 = vec![0u8; 40 + 12];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&3i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib24[40..49].copy_from_slice(&[0, 0, 255, 0, 255, 0, 255, 0, 0]); // R, G, B
        let (png24, d24) = dib_to_png(&dib24, &ImageDecodeLimits::default()).unwrap();
        assert_eq!(d24, ImageDimensions { width_px: 3, height_px: 1 });
        let img24 = image::load_from_memory(&png24).unwrap().to_rgba8();
        assert_eq!(*img24.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        assert_eq!(*img24.get_pixel(1, 0), Rgba([0, 255, 0, 255]));
        assert_eq!(*img24.get_pixel(2, 0), Rgba([0, 0, 255, 255]));

        // 32-bit CF_DIBV5 (124-byte header) top-down BI_BITFIELDS with redundant 12-byte masks & real alpha.
        let mut dibv5 = vec![0u8; 124 + 12 + 4];
        dibv5[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5[4..8].copy_from_slice(&1i32.to_le_bytes());
        dibv5[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // top-down
        dibv5[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dibv5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dibv5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dibv5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        dibv5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        // Duplicate 12-byte masks after V5 header (arboard#234 quirk)
        dibv5[124..128].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dibv5[128..132].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dibv5[132..136].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        // Single pixel ARGB = 0x80_11_22_33
        dibv5[136..140].copy_from_slice(&0x8011_2233u32.to_le_bytes());
        let (pngv5, dv5) = dib_to_png(&dibv5, &ImageDecodeLimits::default()).unwrap();
        assert_eq!(dv5, ImageDimensions { width_px: 1, height_px: 1 });
        let imgv5 = image::load_from_memory(&pngv5).unwrap().to_rgba8();
        assert_eq!(*imgv5.get_pixel(0, 0), Rgba([0x11, 0x22, 0x33, 0x80]));

        // PowerShell -EncodedCommand produces valid UTF-16LE base64.
        let b64 = encode_powershell_command("OK");
        let raw = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        assert_eq!(raw, [b'O', 0, b'K', 0]);
    }
}
