//! Kitty graphics protocol encoder, binary image header parsers (PNG/JPEG/GIF/WebP),
//! decompression-bomb pixel budget enforcement, bounded PNG transcoding LRU cache,
//! offscreen Kitty image LRU eviction, vertical viewport cropping, overlay occlusion
//! stripping, cell-dimension aspect sizing, and OSC 8 `file://` text fallback.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::io::Cursor;

use base64::Engine as _;
use image::{ImageFormat, ImageReader, Limits};
use metis_tui_render::{
    CellBuffer, CopySpanKind, KittyImageSlot, Rect, RowBreakKind, SanitizeMode, StyledRow,
    StyledSpan, Theme, ThemeToken, sanitize_osc8_url, sanitize_untrusted,
};

/// Maximum valid Kitty graphics image ID (`i32::MAX` for Konsole compatibility).
pub const KITTY_MAX_IMAGE_ID: u32 = 0x7FFF_FFFF;

/// Kitty graphics transmission payload chunk size in base64 bytes.
pub const KITTY_CHUNK_SIZE: usize = 4096;

/// Longest URL wrapped in an OSC 8 hyperlink sequence (guards against quadratic wrap growth).
pub const MAX_HYPERLINK_URL_LENGTH: usize = 8192;

/// Delete all visible Kitty graphics placements while keeping uploaded image data.
pub use metis_tui_render::KITTY_DELETE_PLACEMENTS;

/// Delete all visible Kitty graphics placements AND free uploaded image data.
pub const KITTY_DELETE_ALL_IMAGES: &str = "\x1b_Ga=d,d=A,q=2\x1b\\";

/// Supported image container formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormatKind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageFormatKind {
    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime.trim().to_ascii_lowercase().as_str() {
            "image/png" => Some(Self::Png),
            "image/jpeg" | "image/jpg" => Some(Self::Jpeg),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }

    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    /// Detect image format from magic header bytes.
    pub fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
            return Some(Self::Png);
        }
        if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
            return Some(Self::Jpeg);
        }
        if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
            return Some(Self::Gif);
        }
        if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            return Some(Self::Webp);
        }
        None
    }

    fn to_image_crate_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Gif => ImageFormat::Gif,
            Self::Webp => ImageFormat::WebP,
        }
    }
}

/// Image pixel dimensions parsed from container headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageDimensions {
    pub width_px: u32,
    pub height_px: u32,
}

impl ImageDimensions {
    /// Total pixel count (`width * height`) using widening arithmetic.
    pub const fn pixel_count(self) -> u64 {
        (self.width_px as u64) * (self.height_px as u64)
    }

    /// Estimated decoded 8-bit RGBA byte footprint (`width * height * 4`).
    pub const fn decoded_rgba_bytes(self) -> u64 {
        self.pixel_count().saturating_mul(4)
    }
}

/// Terminal cell pixel dimensions (reported by `CSI 16 t`, default `9x18`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellDimensions {
    pub width_px: u32,
    pub height_px: u32,
}

impl Default for CellDimensions {
    fn default() -> Self {
        Self {
            width_px: 9,
            height_px: 18,
        }
    }
}

/// Target terminal cell dimensions for placing an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageCellSize {
    pub columns: u16,
    pub rows: u16,
}

/// Budget caps enforced before decoding image payloads to defeat decompression bombs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDecodeLimits {
    pub max_encoded_bytes: usize,
    pub max_dimension: u32,
    pub max_pixels: u64,
    pub max_decoded_bytes: u64,
}

impl Default for ImageDecodeLimits {
    fn default() -> Self {
        Self {
            max_encoded_bytes: 32 * 1024 * 1024,
            max_dimension: 16_384,
            max_pixels: 16_777_216,
            max_decoded_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Errors encountered while inspecting, validating, or transcoding an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageError {
    UnsupportedFormat,
    InvalidHeader(&'static str),
    EncodedTooLarge { actual: usize, limit: usize },
    DimensionExceeded { width: u32, height: u32, max_dimension: u32 },
    PixelBudgetExceeded { pixels: u64, max_pixels: u64 },
    DecodedBytesExceeded { bytes: u64, max_bytes: u64 },
    DecodeFailed(String),
    EncodeFailed(String),
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat => write!(f, "unsupported image format"),
            Self::InvalidHeader(msg) => write!(f, "invalid image header: {msg}"),
            Self::EncodedTooLarge { actual, limit } => {
                write!(f, "encoded image size {actual} exceeds limit {limit}")
            }
            Self::DimensionExceeded {
                width,
                height,
                max_dimension,
            } => write!(
                f,
                "image dimensions {width}x{height} exceed limit {max_dimension}"
            ),
            Self::PixelBudgetExceeded { pixels, max_pixels } => {
                write!(f, "image pixel count {pixels} exceeds budget {max_pixels}")
            }
            Self::DecodedBytesExceeded { bytes, max_bytes } => {
                write!(f, "decoded RGBA footprint {bytes} exceeds budget {max_bytes}")
            }
            Self::DecodeFailed(msg) => write!(f, "image decode failed: {msg}"),
            Self::EncodeFailed(msg) => write!(f, "PNG encode failed: {msg}"),
        }
    }
}

impl std::error::Error for ImageError {}

// ---------------------------------------------------------------------------
// Binary Header Parsers (zero full-frame allocation)
// ---------------------------------------------------------------------------

/// Parse PNG dimensions directly from the IHDR header.
pub fn parse_png_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 24 {
        return None;
    }
    if bytes[..8] != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return None;
    }
    if &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width_px = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height_px = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width_px > 0 && height_px > 0).then_some(ImageDimensions { width_px, height_px })
}

/// Parse JPEG dimensions by scanning for SOF0..=SOF2 markers.
pub fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut offset = 2usize;
    while offset + 1 < bytes.len() {
        if bytes[offset] != 0xFF {
            offset += 1;
            continue;
        }
        // Skip padding 0xFF bytes.
        while offset < bytes.len() && bytes[offset] == 0xFF {
            offset += 1;
        }
        if offset >= bytes.len() {
            break;
        }
        let marker = bytes[offset];
        offset += 1;

        // Standalone markers without length prefix (RST0..RST7, SOI, EOI, TEM, stuffed 0x00).
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            if marker == 0xD9 {
                break;
            }
            continue;
        }

        if offset + 2 > bytes.len() {
            return None;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
        if seg_len < 2 || offset + seg_len > bytes.len() {
            return None;
        }

        // SOF0 (Baseline), SOF1 (Extended Sequential), SOF2 (Progressive)
        if matches!(marker, 0xC0..=0xC2) {
            if seg_len < 7 || offset + 7 > bytes.len() {
                return None;
            }
            let height_px = u32::from(u16::from_be_bytes([bytes[offset + 3], bytes[offset + 4]]));
            let width_px = u32::from(u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]));
            return (width_px > 0 && height_px > 0).then_some(ImageDimensions { width_px, height_px });
        }

        // Start of Scan (0xDA): compressed image data follows; SOF must appear before SOS.
        if marker == 0xDA {
            return None;
        }
        offset += seg_len;
    }
    None
}

/// Parse GIF dimensions from the logical screen descriptor (`GIF87a` / `GIF89a`).
pub fn parse_gif_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 10 {
        return None;
    }
    if &bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a" {
        return None;
    }
    let width_px = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let height_px = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    (width_px > 0 && height_px > 0).then_some(ImageDimensions { width_px, height_px })
}

/// Parse WebP dimensions for `VP8 ` (lossy), `VP8L` (lossless), and `VP8X` (extended) chunks.
pub fn parse_webp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 25 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let chunk = &bytes[12..16];
    let (width_px, height_px) = if chunk == b"VP8 " {
        if bytes.len() < 30 {
            return None;
        }
        // VP8 keyframe start code 0x9D 0x01 0x2A at offset 23..26.
        if bytes[23..26] != [0x9D, 0x01, 0x2A] {
            return None;
        }
        let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
        let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
        (w, h)
    } else if chunk == b"VP8L" {
        if bytes.len() < 25 || bytes[20] != 0x2F {
            return None;
        }
        let bits = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
        let w = (bits & 0x3FFF) + 1;
        let h = ((bits >> 14) & 0x3FFF) + 1;
        (w, h)
    } else if chunk == b"VP8X" {
        if bytes.len() < 30 {
            return None;
        }
        let w = (u32::from(bytes[24]) | (u32::from(bytes[25]) << 8) | (u32::from(bytes[26]) << 16)) + 1;
        let h = (u32::from(bytes[27]) | (u32::from(bytes[28]) << 8) | (u32::from(bytes[29]) << 16)) + 1;
        (w, h)
    } else {
        return None;
    };
    (width_px > 0 && height_px > 0).then_some(ImageDimensions { width_px, height_px })
}

/// Auto-detect format (or use `format_hint`) and parse binary container dimensions.
pub fn parse_image_dimensions(
    bytes: &[u8],
    format_hint: Option<ImageFormatKind>,
) -> Option<(ImageFormatKind, ImageDimensions)> {
    let format = format_hint.or_else(|| ImageFormatKind::detect(bytes))?;
    let dims = match format {
        ImageFormatKind::Png => parse_png_dimensions(bytes)?,
        ImageFormatKind::Jpeg => parse_jpeg_dimensions(bytes)?,
        ImageFormatKind::Gif => parse_gif_dimensions(bytes)?,
        ImageFormatKind::Webp => parse_webp_dimensions(bytes)?,
    };
    Some((format, dims))
}

/// Validate parsed image dimensions against pixel and decoded-byte budgets.
pub(crate) fn validate_dimensions_budget(
    dims: ImageDimensions,
    limits: &ImageDecodeLimits,
) -> Result<(), ImageError> {
    if dims.width_px > limits.max_dimension || dims.height_px > limits.max_dimension {
        return Err(ImageError::DimensionExceeded {
            width: dims.width_px,
            height: dims.height_px,
            max_dimension: limits.max_dimension,
        });
    }
    let pixels = dims.pixel_count();
    if pixels > limits.max_pixels {
        return Err(ImageError::PixelBudgetExceeded {
            pixels,
            max_pixels: limits.max_pixels,
        });
    }
    let decoded = dims.decoded_rgba_bytes();
    if decoded > limits.max_decoded_bytes {
        return Err(ImageError::DecodedBytesExceeded {
            bytes: decoded,
            max_bytes: limits.max_decoded_bytes,
        });
    }
    Ok(())
}

/// Validate encoded size and header dimensions against `limits` BEFORE allocating full pixel buffers.
pub fn validate_image_budget(
    bytes: &[u8],
    format_hint: Option<ImageFormatKind>,
    limits: &ImageDecodeLimits,
) -> Result<(ImageFormatKind, ImageDimensions), ImageError> {
    if bytes.len() > limits.max_encoded_bytes {
        return Err(ImageError::EncodedTooLarge {
            actual: bytes.len(),
            limit: limits.max_encoded_bytes,
        });
    }
    let format = format_hint
        .or_else(|| ImageFormatKind::detect(bytes))
        .ok_or(ImageError::UnsupportedFormat)?;
    let (_, dims) = parse_image_dimensions(bytes, Some(format))
        .ok_or(ImageError::InvalidHeader("could not read image dimensions"))?;
    validate_dimensions_budget(dims, limits)?;
    Ok((format, dims))
}

fn transcode_validated_to_png(
    bytes: &[u8],
    format: ImageFormatKind,
    dims: ImageDimensions,
    limits: &ImageDecodeLimits,
) -> Result<(Vec<u8>, ImageDimensions), ImageError> {
    if format == ImageFormatKind::Png {
        return Ok((bytes.to_vec(), dims));
    }

    let mut crate_limits = Limits::default();
    crate_limits.max_image_width = Some(limits.max_dimension);
    crate_limits.max_image_height = Some(limits.max_dimension);
    crate_limits.max_alloc = Some(limits.max_decoded_bytes);

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format.to_image_crate_format());
    reader.limits(crate_limits);
    let img = reader
        .decode()
        .map_err(|e| ImageError::DecodeFailed(e.to_string()))?;

    let decoded_dims = ImageDimensions {
        width_px: img.width(),
        height_px: img.height(),
    };
    validate_dimensions_budget(decoded_dims, limits)?;

    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .map_err(|e| ImageError::EncodeFailed(e.to_string()))?;
    Ok((out.into_inner(), decoded_dims))
}

/// Transcode a non-PNG image (JPEG/GIF/WebP) to PNG, enforcing `limits` prior to allocation.
/// PNG inputs are validated and passed through without re-encoding.
pub fn transcode_to_png(
    bytes: &[u8],
    format_hint: Option<ImageFormatKind>,
    limits: &ImageDecodeLimits,
) -> Result<(Vec<u8>, ImageDimensions), ImageError> {
    let (format, dims) = validate_image_budget(bytes, format_hint, limits)?;
    transcode_validated_to_png(bytes, format, dims, limits)
}

// ---------------------------------------------------------------------------
// Bounded LRU Cache for Non-PNG -> PNG Transcoding (default: 32 entries)
// ---------------------------------------------------------------------------

struct PngCacheEntry {
    key_format: ImageFormatKind,
    key_bytes: Vec<u8>,
    png_bytes: Vec<u8>,
    dims: ImageDimensions,
}

/// Bounded collision-free LRU cache for transcoded PNG payloads.
pub struct PngTranscodeCache {
    max_entries: usize,
    max_cached_bytes: usize,
    total_bytes: usize,
    limits: ImageDecodeLimits,
    entries: VecDeque<PngCacheEntry>,
}

impl Default for PngTranscodeCache {
    fn default() -> Self {
        Self::new(32, 32 * 1024 * 1024, ImageDecodeLimits::default())
    }
}

impl PngTranscodeCache {
    pub fn new(max_entries: usize, max_cached_bytes: usize, limits: ImageDecodeLimits) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_cached_bytes,
            total_bytes: 0,
            limits,
            entries: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    /// Return cached PNG payload and dimensions, or transcode and insert into the LRU cache.
    pub fn get_or_transcode(
        &mut self,
        source_bytes: &[u8],
        format_hint: Option<ImageFormatKind>,
    ) -> Result<(Vec<u8>, ImageDimensions), ImageError> {
        let (format, header_dims) = validate_image_budget(source_bytes, format_hint, &self.limits)?;
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.key_format == format && e.key_bytes == source_bytes)
        {
            let entry = self.entries.remove(pos).unwrap();
            let result = (entry.png_bytes.clone(), entry.dims);
            self.entries.push_back(entry);
            return Ok(result);
        }

        let (png_bytes, dims) = transcode_validated_to_png(source_bytes, format, header_dims, &self.limits)?;
        let entry_footprint = source_bytes.len().saturating_add(png_bytes.len());
        if entry_footprint <= self.max_cached_bytes {
            while self.entries.len() >= self.max_entries
                || self.total_bytes.saturating_add(entry_footprint) > self.max_cached_bytes
            {
                let Some(evicted) = self.entries.pop_front() else {
                    break;
                };
                let ev_size = evicted.key_bytes.len().saturating_add(evicted.png_bytes.len());
                self.total_bytes = self.total_bytes.saturating_sub(ev_size);
            }
            self.total_bytes = self.total_bytes.saturating_add(entry_footprint);
            self.entries.push_back(PngCacheEntry {
                key_format: format,
                key_bytes: source_bytes.to_vec(),
                png_bytes: png_bytes.clone(),
                dims,
            });
        }
        Ok((png_bytes, dims))
    }
}

// ---------------------------------------------------------------------------
// Cell-Dimension Aspect-Ratio Sizing (`CSI 16 t`)
// ---------------------------------------------------------------------------

/// Parse a `CSI 16 t` terminal response (`\x1b[6;<height_px>;<width_px>t`).
pub fn parse_csi_16t_response(response: &str) -> Option<CellDimensions> {
    let body = response.strip_prefix("\x1b[6;")?.strip_suffix('t')?;
    let (h_str, w_str) = body.split_once(';')?;
    if h_str.is_empty()
        || w_str.is_empty()
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !w_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let height_px: u32 = h_str.parse().ok()?;
    let width_px: u32 = w_str.parse().ok()?;
    if (1..=512).contains(&width_px) && (1..=512).contains(&height_px) {
        Some(CellDimensions { width_px, height_px })
    } else {
        None
    }
}

fn choose_less_distorted_cell_count(upper_count: u16, ideal_count: f64) -> u16 {
    if upper_count <= 1 || ideal_count <= 0.0 {
        return upper_count;
    }
    let upper = f64::from(upper_count);
    let lower = f64::from(upper_count - 1);
    let upper_dist = (upper / ideal_count).max(ideal_count / upper);
    let lower_dist = (lower / ideal_count).max(ideal_count / lower);
    if lower_dist < upper_dist {
        upper_count - 1
    } else {
        upper_count
    }
}

/// Compute terminal cell size (`columns x rows`) fitting within `max_width_cells`
/// (and optional `max_height_cells`), minimizing cell aspect-ratio distortion when
/// `optimize_aspect_ratio` is `true` (matching `pi-tui/src/terminal-image.ts`).
pub fn calculate_image_cell_size(
    image: ImageDimensions,
    max_width_cells: u16,
    max_height_cells: Option<u16>,
    cell: CellDimensions,
    optimize_aspect_ratio: bool,
) -> ImageCellSize {
    let max_w = max_width_cells.max(1);
    let max_h = max_height_cells.map(|h| h.max(1));
    let img_w = f64::from(image.width_px.max(1));
    let img_h = f64::from(image.height_px.max(1));
    let cell_w = f64::from(cell.width_px.max(1));
    let cell_h = f64::from(cell.height_px.max(1));

    let width_scale = (f64::from(max_w) * cell_w) / img_w;
    let height_scale = max_h.map_or(width_scale, |mh| (f64::from(mh) * cell_h) / img_h);
    let scale = width_scale.min(height_scale);

    let scaled_w_px = img_w * scale;
    let scaled_h_px = img_h * scale;
    let mut columns = ((scaled_w_px / cell_w).ceil() as u16).clamp(1, max_w);
    let mut rows = ((scaled_h_px / cell_h).ceil() as u16).max(1);
    if let Some(mh) = max_h {
        rows = rows.min(mh);
    }

    if !optimize_aspect_ratio {
        return ImageCellSize { columns, rows };
    }

    if width_scale <= height_scale {
        let ideal_rows = (f64::from(columns) * cell_w * img_h) / (img_w * cell_h);
        rows = choose_less_distorted_cell_count(rows, ideal_rows);
    } else {
        let ideal_cols = (f64::from(rows) * cell_h * img_w) / (img_h * cell_w);
        columns = choose_less_distorted_cell_count(columns, ideal_cols);
    }

    ImageCellSize { columns, rows }
}

// ---------------------------------------------------------------------------
// Kitty Graphics Protocol Encoder & Viewport Cropping
// ---------------------------------------------------------------------------

/// Allocates signed-i32-safe Kitty image IDs strictly within `1..=0x7FFF_FFFF`.
#[derive(Clone, Debug)]
pub struct KittyIdAllocator {
    next: u32,
}

impl Default for KittyIdAllocator {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl KittyIdAllocator {
    pub fn with_seed(seed: u32) -> Self {
        let clamped = (seed & KITTY_MAX_IMAGE_ID).max(1);
        Self { next: clamped }
    }

    pub fn allocate(&mut self) -> u32 {
        let id = self.next;
        self.next = if self.next >= KITTY_MAX_IMAGE_ID { 1 } else { self.next + 1 };
        id
    }
}

/// Source-pixel vertical crop parameters for Kitty placements (`y`, `h`, `r`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KittyVerticalCrop {
    pub source_y: u32,
    pub source_height: u32,
    pub visible_rows: u16,
}

/// Compute top/bottom viewport crop parameters for a Kitty image spanning `total_rows`.
/// Returns `None` if the image is completely scrolled out of view.
pub fn compute_vertical_crop(
    height_px: u32,
    total_rows: u16,
    hidden_top_rows: u16,
    visible_rows: u16,
) -> Option<KittyVerticalCrop> {
    if height_px == 0 || total_rows == 0 || hidden_top_rows >= total_rows || visible_rows == 0 {
        return None;
    }
    let cropped_rows = visible_rows.min(total_rows - hidden_top_rows);
    let h_u64 = u64::from(height_px);
    let tot_u64 = u64::from(total_rows);
    let top_u64 = u64::from(hidden_top_rows);
    let end_row = u64::from(hidden_top_rows) + u64::from(cropped_rows);

    let source_y = ((h_u64 * top_u64) / tot_u64) as u32;
    let source_end = (h_u64 * end_row).div_ceil(tot_u64).min(h_u64) as u32;
    let source_height = source_end.saturating_sub(source_y).max(1);
    Some(KittyVerticalCrop {
        source_y,
        source_height,
        visible_rows: cropped_rows,
    })
}

/// Options for encoding a Kitty graphics transmit-and-display (`a=T`) sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KittyTransmitOptions {
    pub image_id: u32,
    pub placement_id: Option<u32>,
    pub columns: Option<u16>,
    pub rows: Option<u16>,
    /// When `false` (default for alt-screen), emits `C=1` to suppress cursor movement.
    pub move_cursor: bool,
    pub crop: Option<KittyVerticalCrop>,
}

impl KittyTransmitOptions {
    pub fn new(image_id: u32, columns: u16, rows: u16) -> Self {
        Self {
            image_id: image_id.clamp(1, KITTY_MAX_IMAGE_ID),
            placement_id: None,
            columns: Some(columns.max(1)),
            rows: Some(rows.max(1)),
            move_cursor: false,
            crop: None,
        }
    }
}

/// Options for encoding a Kitty placement-only (`a=p`) reuse sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KittyPlacementOptions {
    pub placement_id: Option<u32>,
    pub columns: Option<u16>,
    pub rows: Option<u16>,
    pub move_cursor: bool,
    pub crop: Option<KittyVerticalCrop>,
}

fn push_placement_params(
    params: &mut Vec<String>,
    placement_id: Option<u32>,
    columns: Option<u16>,
    rows: Option<u16>,
    crop: Option<KittyVerticalCrop>,
) {
    if let Some(pid) = placement_id {
        params.push(format!("p={pid}"));
    }
    if let Some(cols) = columns {
        params.push(format!("c={cols}"));
    }
    if let Some(crop) = crop {
        params.push(format!("y={}", crop.source_y));
        params.push(format!("h={}", crop.source_height));
        params.push(format!("r={}", crop.visible_rows));
    } else if let Some(rows) = rows {
        params.push(format!("r={rows}"));
    }
}

/// Encode PNG bytes into a Kitty graphics `a=T,f=100,q=2` APC sequence split into 4096-byte chunks.
pub fn encode_kitty_transmit(png_bytes: &[u8], opts: &KittyTransmitOptions) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    encode_kitty_transmit_base64(&b64, opts)
}

/// Encode pre-base64-encoded PNG bytes into a Kitty graphics APC sequence.
pub fn encode_kitty_transmit_base64(base64_png: &str, opts: &KittyTransmitOptions) -> String {
    let safe_id = opts.image_id.clamp(1, KITTY_MAX_IMAGE_ID);
    let mut params = vec!["a=T".to_string(), "f=100".to_string(), "q=2".to_string()];
    if !opts.move_cursor {
        params.push("C=1".to_string());
    }
    params.push(format!("i={safe_id}"));
    push_placement_params(&mut params, opts.placement_id, opts.columns, opts.rows, opts.crop);

    let header = params.join(",");
    if base64_png.len() <= KITTY_CHUNK_SIZE {
        return format!("\x1b_G{header};{base64_png}\x1b\\");
    }

    let mut out = String::with_capacity(base64_png.len() + (base64_png.len() / KITTY_CHUNK_SIZE + 2) * 24);
    let mut offset = 0usize;
    let mut first = true;
    while offset < base64_png.len() {
        let end = (offset + KITTY_CHUNK_SIZE).min(base64_png.len());
        let chunk = &base64_png[offset..end];
        let is_last = end >= base64_png.len();
        if first {
            out.push_str("\x1b_G");
            out.push_str(&header);
            out.push_str(",m=1;");
            out.push_str(chunk);
            out.push_str("\x1b\\");
            first = false;
        } else if is_last {
            out.push_str("\x1b_Gm=0;");
            out.push_str(chunk);
            out.push_str("\x1b\\");
        } else {
            out.push_str("\x1b_Gm=1;");
            out.push_str(chunk);
            out.push_str("\x1b\\");
        }
        offset = end;
    }
    out
}

/// Encode a Kitty placement-only (`a=p`) command reusing an already-uploaded image ID.
pub fn encode_kitty_placement(image_id: u32, opts: &KittyPlacementOptions) -> String {
    let safe_id = image_id.clamp(1, KITTY_MAX_IMAGE_ID);
    let mut params = vec!["a=p".to_string(), "q=2".to_string(), format!("i={safe_id}")];
    if !opts.move_cursor {
        params.push("C=1".to_string());
    }
    push_placement_params(&mut params, opts.placement_id, opts.columns, opts.rows, opts.crop);
    format!("\x1b_G{}\x1b\\", params.join(","))
}

/// Build a Kitty command deleting a single uploaded image and freeing its terminal memory (`d=I`).
pub fn delete_kitty_image(image_id: u32) -> String {
    let safe_id = image_id.clamp(1, KITTY_MAX_IMAGE_ID);
    format!("\x1b_Ga=d,d=I,i={safe_id},q=2\x1b\\")
}

/// Rewrite vertical crop parameters (`y`, `h`, `r`) inside an existing Kitty APC sequence.
pub fn crop_kitty_sequence(
    sequence: &str,
    height_px: u32,
    total_rows: u16,
    hidden_top_rows: u16,
    visible_rows: u16,
) -> Option<String> {
    let crop = compute_vertical_crop(height_px, total_rows, hidden_top_rows, visible_rows)?;
    let start = sequence.find("\x1b_G")?;
    let ctrl_start = start + 3;
    let rest = &sequence[ctrl_start..];
    // Placement-only sequences (`a=p,...\x1b\\`) have no payload semicolon; transmit sequences have `;`.
    let (ctrl_end, sep_len, has_semicolon) = match (rest.find(';'), rest.find("\x1b\\")) {
        (Some(semi), Some(st)) if semi < st => (ctrl_start + semi, 1, true),
        (_, Some(st)) => (ctrl_start + st, 0, false),
        _ => return None,
    };
    let mut controls: Vec<String> = sequence[ctrl_start..ctrl_end]
        .split(',')
        .filter(|kv| {
            !kv.is_empty()
                && !kv.starts_with("y=")
                && !kv.starts_with("h=")
                && !kv.starts_with("r=")
        })
        .map(str::to_string)
        .collect();
    controls.push(format!("y={}", crop.source_y));
    controls.push(format!("h={}", crop.source_height));
    controls.push(format!("r={}", crop.visible_rows));
    let mut out = String::with_capacity(sequence.len() + 32);
    out.push_str(&sequence[..ctrl_start]);
    out.push_str(&controls.join(","));
    if has_semicolon {
        out.push(';');
    }
    out.push_str(&sequence[ctrl_end + sep_len..]);
    Some(out)
}

// ---------------------------------------------------------------------------
// Offscreen Kitty Image LRU Cache (`a=p` reuse + `d=I` eviction)
// ---------------------------------------------------------------------------

/// Metadata tracked for an uploaded Kitty image in terminal RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadedKittyImage {
    pub image_id: u32,
    pub generation: u64,
    pub dims: ImageDimensions,
    pub cell_size: ImageCellSize,
    pub decoded_bytes: u64,
}

/// Input parameters for [`KittyImageCache::prepare_slot`].
#[derive(Clone, Copy, Debug)]
pub struct KittySlotRequest<'a> {
    pub image_id: u32,
    pub generation: u64,
    pub png_bytes: &'a [u8],
    pub dims: ImageDimensions,
    pub cell_size: ImageCellSize,
    pub area: Rect,
    pub crop: Option<KittyVerticalCrop>,
}

/// Result of preparing a Kitty image placement through [`KittyImageCache`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedKittySlot {
    pub slot: KittyImageSlot,
    pub reused_upload: bool,
}

/// Bounded LRU tracker for Kitty images uploaded to the terminal.
///
/// Reuses `a=p` placements for images already resident in terminal memory and
/// generates `a=d,d=I` deletion sequences when evicting offscreen LRU images.
pub struct KittyImageCache {
    max_entries: usize,
    max_decoded_bytes: u64,
    total_decoded_bytes: u64,
    entries: VecDeque<UploadedKittyImage>,
}

impl Default for KittyImageCache {
    fn default() -> Self {
        Self::new(64, 64 * 1024 * 1024)
    }
}

impl KittyImageCache {
    pub fn new(max_entries: usize, max_decoded_bytes: u64) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_decoded_bytes: max_decoded_bytes.max(1),
            total_decoded_bytes: 0,
            entries: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_decoded_bytes(&self) -> u64 {
        self.total_decoded_bytes
    }

    pub fn contains(&self, image_id: u32) -> bool {
        self.entries.iter().any(|e| e.image_id == image_id)
    }

    /// Prepare a `KittyImageSlot` for `req.area`: emits a cheap `a=p` placement if `(image_id, generation)`
    /// is already cached, otherwise transmits full `a=T` PNG data and records it in the LRU.
    pub fn prepare_slot(&mut self, req: KittySlotRequest<'_>) -> PreparedKittySlot {
        let safe_id = req.image_id.clamp(1, KITTY_MAX_IMAGE_ID);
        if let Some(pos) = self.entries.iter().position(|e| e.image_id == safe_id) {
            let existing = self.entries[pos];
            if existing.generation == req.generation {
                let mut touched = self.entries.remove(pos).unwrap();
                touched.cell_size = req.cell_size;
                self.entries.push_back(touched);
                let seq = encode_kitty_placement(
                    safe_id,
                    &KittyPlacementOptions {
                        placement_id: None,
                        columns: Some(req.cell_size.columns),
                        rows: Some(req.cell_size.rows),
                        move_cursor: false,
                        crop: req.crop,
                    },
                );
                return PreparedKittySlot {
                    slot: KittyImageSlot {
                        image_id: safe_id,
                        area: req.area,
                        sequence: seq,
                    },
                    reused_upload: true,
                };
            }
            // Same ID replaced by newer generation: remove old accounting before re-uploading.
            let removed = self.entries.remove(pos).unwrap();
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(removed.decoded_bytes);
        }

        let seq = encode_kitty_transmit(
            req.png_bytes,
            &KittyTransmitOptions {
                image_id: safe_id,
                placement_id: None,
                columns: Some(req.cell_size.columns),
                rows: Some(req.cell_size.rows),
                move_cursor: false,
                crop: req.crop,
            },
        );
        let decoded_bytes = req.dims.decoded_rgba_bytes();
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_add(decoded_bytes);
        self.entries.push_back(UploadedKittyImage {
            image_id: safe_id,
            generation: req.generation,
            dims: req.dims,
            cell_size: req.cell_size,
            decoded_bytes,
        });
        PreparedKittySlot {
            slot: KittyImageSlot {
                image_id: safe_id,
                area: req.area,
                sequence: seq,
            },
            reused_upload: false,
        }
    }

    /// Evict least-recently-used offscreen images (not in `visible_ids`) until within entry and
    /// decoded-byte budgets. Returns concatenated `a=d,d=I` deletion APC sequences to write to TTY.
    pub fn evict_offscreen(&mut self, visible_ids: &[u32]) -> String {
        let visible: HashSet<u32> = visible_ids.iter().copied().collect();
        let mut deletions = String::new();

        while self.entries.len() > self.max_entries || self.total_decoded_bytes > self.max_decoded_bytes {
            let Some(victim_idx) = self.entries.iter().position(|e| !visible.contains(&e.image_id)) else {
                break;
            };
            let victim = self.entries.remove(victim_idx).unwrap();
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(victim.decoded_bytes);
            deletions.push_str(&delete_kitty_image(victim.image_id));
        }
        deletions
    }

    /// Forget all uploaded images and return the `a=d,d=A` terminal wipe command.
    pub fn clear_all(&mut self) -> &'static str {
        self.entries.clear();
        self.total_decoded_bytes = 0;
        KITTY_DELETE_ALL_IMAGES
    }
}

// ---------------------------------------------------------------------------
// Overlay Occlusion Stripping (integrates with `metis_tui_render::CellBuffer`)
// ---------------------------------------------------------------------------

fn is_slot_occluded(slot: &KittyImageSlot, overlays: &[Rect]) -> bool {
    overlays
        .iter()
        .any(|ov| !ov.is_empty() && !slot.area.intersect(*ov).is_empty())
}

/// Strip any `KittyImageSlot` intersecting one or more active overlay `Rect`s.
/// Returns the removed slots so callers can track occluded image IDs if needed.
pub fn strip_occluded_kitty_slots(
    slots: &mut Vec<KittyImageSlot>,
    overlays: &[Rect],
) -> Vec<KittyImageSlot> {
    let mut removed = Vec::new();
    let mut kept = Vec::with_capacity(slots.len());
    for slot in slots.drain(..) {
        if is_slot_occluded(&slot, overlays) {
            removed.push(slot);
        } else {
            kept.push(slot);
        }
    }
    *slots = kept;
    removed
}

/// Register all non-occluded, in-bounds `KittyImageSlot`s onto `buffer` for 3-pass emission.
pub fn apply_kitty_slots_with_occlusion(
    buffer: &mut CellBuffer,
    slots: &[KittyImageSlot],
    overlays: &[Rect],
) {
    let bounds = buffer.bounds();
    for slot in slots {
        if !slot.area.intersect(bounds).is_empty() && !is_slot_occluded(slot, overlays) {
            buffer.add_kitty_slot(slot.clone());
        }
    }
}

// ---------------------------------------------------------------------------
// OSC 8 `file://` Text Fallback
// ---------------------------------------------------------------------------

/// Shorten a leading home-directory path prefix to `~/...` for compact display.
pub fn shorten_home_path(path: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return path.to_string();
    };
    let trimmed_home = home.trim_end_matches(['/', '\\']);
    if path == trimmed_home {
        return "~".to_string();
    }
    if let Some(rest) = path.strip_prefix(trimmed_home)
        && (rest.starts_with('/') || rest.starts_with('\\'))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

/// Convert an absolute Unix or Windows filesystem path into a percent-encoded `file://` URL.
pub fn path_to_file_url(path: &str) -> Option<String> {
    let is_unix_abs = path.starts_with('/');
    let is_win_abs = matches!(
        path.as_bytes(),
        [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic()
    );
    if !is_unix_abs && !is_win_abs {
        return None;
    }
    let normalized = if is_win_abs {
        format!("/{}", path.replace('\\', "/"))
    } else {
        path.to_string()
    };
    let mut url = String::with_capacity(7 + normalized.len() + 16);
    url.push_str("file://");
    for &b in normalized.as_bytes() {
        let safe = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if safe {
            url.push(char::from(b));
        } else {
            let hi = hex_digit(b >> 4);
            let lo = hex_digit(b & 0x0F);
            url.push('%');
            url.push(hi);
            url.push(lo);
        }
    }
    let clean = sanitize_osc8_url(&url);
    (clean.len() <= MAX_HYPERLINK_URL_LENGTH).then_some(clean)
}

fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        10..=15 => char::from(b'A' + (nibble - 10)),
        _ => '0',
    }
}

/// Wrap text in an OSC 8 hyperlink escape sequence, respecting `MAX_HYPERLINK_URL_LENGTH`.
pub fn format_osc8_hyperlink(text: &str, url: &str) -> String {
    let clean = sanitize_osc8_url(url);
    if clean.is_empty() || clean.len() > MAX_HYPERLINK_URL_LENGTH {
        return text.to_string();
    }
    format!("\x1b]8;;{clean}\x1b\\{text}\x1b]8;;\x1b\\")
}

struct ImageFallbackParts {
    display_name: Option<(String, Option<String>)>,
    meta_tail: String,
}

fn prepare_fallback_parts(
    mime_type: &str,
    dims: Option<ImageDimensions>,
    filename: Option<&str>,
    osc8_hyperlinks: bool,
    home_dir: Option<&str>,
) -> ImageFallbackParts {
    let clean_mime = sanitize_untrusted(mime_type, SanitizeMode::SingleLine);
    let display_name = filename.map(|name| {
        let shortened = shorten_home_path(name, home_dir);
        let display = sanitize_untrusted(&shortened, SanitizeMode::SingleLine)
            .trim()
            .to_string();
        let url = osc8_hyperlinks.then(|| path_to_file_url(name)).flatten();
        (display, url)
    });
    let mut meta_tail = format!("[{}]", clean_mime.trim());
    if let Some(d) = dims {
        meta_tail.push_str(&format!(" {}x{}", d.width_px, d.height_px));
    }
    ImageFallbackParts { display_name, meta_tail }
}

/// Build the plain/OSC 8 fallback label when inline Kitty images are unavailable.
pub fn format_image_fallback(
    mime_type: &str,
    dims: Option<ImageDimensions>,
    filename: Option<&str>,
    osc8_hyperlinks: bool,
    home_dir: Option<&str>,
) -> String {
    let parts = prepare_fallback_parts(mime_type, dims, filename, osc8_hyperlinks, home_dir);
    match parts.display_name {
        Some((display, Some(url))) => {
            format!("[Image: {} {}]", format_osc8_hyperlink(&display, &url), parts.meta_tail)
        }
        Some((display, None)) => format!("[Image: {display} {}]", parts.meta_tail),
        None => format!("[Image: {}]", parts.meta_tail),
    }
}

/// Build a themed `StyledRow` fallback with native `CellBuffer` OSC 8 hyperlink metadata.
pub fn image_fallback_row(
    mime_type: &str,
    dims: Option<ImageDimensions>,
    filename: Option<&str>,
    osc8_hyperlinks: bool,
    home_dir: Option<&str>,
    theme: &Theme,
) -> StyledRow {
    let fb = prepare_fallback_parts(mime_type, dims, filename, osc8_hyperlinks, home_dir);
    let muted = theme.fg(ThemeToken::Muted);
    let link_style = theme.fg(ThemeToken::MdLink).underline();
    let mut parts: Vec<(StyledSpan, CopySpanKind)> = Vec::new();
    parts.push((
        StyledSpan::new("[Image: ", muted),
        CopySpanKind::Literal("[Image: ".to_string()),
    ));
    if let Some((display, url)) = fb.display_name {
        let span = match url {
            Some(u) => StyledSpan::with_hyperlink(display.clone(), link_style, u),
            None => StyledSpan::new(display.clone(), muted),
        };
        parts.push((span, CopySpanKind::Literal(display)));
        parts.push((StyledSpan::new(" ", muted), CopySpanKind::Literal(" ".to_string())));
    }
    let tail = format!("{}]", fb.meta_tail);
    parts.push((StyledSpan::new(tail.clone(), muted), CopySpanKind::Literal(tail)));
    StyledRow::from_parts(parts, RowBreakKind::BlockBoundary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use metis_tui_render::{DiffEmitter, KITTY_DELETE_PLACEMENTS as RENDER_KITTY_DEL};

    fn make_png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_pixel(w, h, Rgba([30, 144, 255, 255]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn make_jpeg_bytes(w: u32, h: u32) -> Vec<u8> {
        let img: ImageBuffer<image::Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(w, h, image::Rgb([200, 80, 40]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    #[test]
    fn parses_png_jpeg_gif_and_webp_headers() {
        let png = make_png_bytes(12, 7);
        assert_eq!(
            parse_image_dimensions(&png, None),
            Some((ImageFormatKind::Png, ImageDimensions { width_px: 12, height_px: 7 }))
        );

        let jpeg = make_jpeg_bytes(24, 16);
        assert_eq!(
            parse_image_dimensions(&jpeg, None),
            Some((ImageFormatKind::Jpeg, ImageDimensions { width_px: 24, height_px: 16 }))
        );

        let gif = b"GIF89a\x20\x01\x90\x00";
        assert_eq!(
            parse_gif_dimensions(gif),
            Some(ImageDimensions { width_px: 288, height_px: 144 })
        );

        // WebP VP8L header (width=300, height=200 => stored as w-1=299, h-1=199)
        let mut webp_l = vec![0u8; 25];
        webp_l[..4].copy_from_slice(b"RIFF");
        webp_l[8..12].copy_from_slice(b"WEBP");
        webp_l[12..16].copy_from_slice(b"VP8L");
        webp_l[20] = 0x2F;
        let bits: u32 = 299u32 | (199u32 << 14);
        webp_l[21..25].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(
            parse_webp_dimensions(&webp_l),
            Some(ImageDimensions { width_px: 300, height_px: 200 })
        );

        // WebP VP8X header (width=640, height=480 => 639, 479)
        let mut webp_x = vec![0u8; 30];
        webp_x[..4].copy_from_slice(b"RIFF");
        webp_x[8..12].copy_from_slice(b"WEBP");
        webp_x[12..16].copy_from_slice(b"VP8X");
        webp_x[24..27].copy_from_slice(&639u32.to_le_bytes()[..3]);
        webp_x[27..30].copy_from_slice(&479u32.to_le_bytes()[..3]);
        assert_eq!(
            parse_webp_dimensions(&webp_x),
            Some(ImageDimensions { width_px: 640, height_px: 480 })
        );
    }

    #[test]
    fn rejects_decompression_bomb_before_decoding() {
        // Craft a tiny 24-byte forged PNG header claiming 50000 x 50000 pixels (~10 GiB RGBA!).
        let mut bomb = vec![0u8; 24];
        bomb[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        bomb[12..16].copy_from_slice(b"IHDR");
        bomb[16..20].copy_from_slice(&50_000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&50_000u32.to_be_bytes());

        let limits = ImageDecodeLimits::default();
        let err = validate_image_budget(&bomb, None, &limits).unwrap_err();
        assert!(matches!(err, ImageError::DimensionExceeded { .. }), "unexpected: {err:?}");

        // Also test pixel budget exceeded while each dimension is under max_dimension.
        let mut wide_bomb = bomb.clone();
        wide_bomb[16..20].copy_from_slice(&8000u32.to_be_bytes());
        wide_bomb[20..24].copy_from_slice(&8000u32.to_be_bytes()); // 64M pixels > 16M cap
        let err2 = validate_image_budget(&wide_bomb, None, &limits).unwrap_err();
        assert!(matches!(err2, ImageError::PixelBudgetExceeded { .. }), "unexpected: {err2:?}");
    }

    #[test]
    fn transcodes_jpeg_to_png_with_bounded_lru_cache() {
        let mut cache = PngTranscodeCache::new(2, 1024 * 1024, ImageDecodeLimits::default());
        let j1 = make_jpeg_bytes(8, 8);
        let j2 = make_jpeg_bytes(10, 6);
        let j3 = make_jpeg_bytes(12, 12);

        let (png1, d1) = cache.get_or_transcode(&j1, Some(ImageFormatKind::Jpeg)).unwrap();
        assert_eq!(ImageFormatKind::detect(&png1), Some(ImageFormatKind::Png));
        assert_eq!(d1, ImageDimensions { width_px: 8, height_px: 8 });

        let _ = cache.get_or_transcode(&j2, None).unwrap();
        // Touch j1 so j2 becomes LRU, then insert j3 -> j2 evicted, len stays 2.
        let _ = cache.get_or_transcode(&j1, None).unwrap();
        let _ = cache.get_or_transcode(&j3, None).unwrap();
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn encodes_kitty_chunks_signed_ids_cropping_and_lru_eviction() {
        let mut alloc = KittyIdAllocator::with_seed(KITTY_MAX_IMAGE_ID);
        assert_eq!(alloc.allocate(), KITTY_MAX_IMAGE_ID);
        assert_eq!(alloc.allocate(), 1);

        // Large payload (> 4096 base64 chars) splits cleanly into m=1 .. m=0 chunks.
        let big_payload = vec![0xABu8; 7000];
        let seq = encode_kitty_transmit(&big_payload, &KittyTransmitOptions::new(42, 20, 10));
        assert!(seq.starts_with("\x1b_Ga=T,f=100,q=2,C=1,i=42,c=20,r=10,m=1;"));
        assert!(seq.contains("\x1b\\\x1b_Gm=1;"));
        assert!(seq.contains("\x1b\\\x1b_Gm=0;"));

        // Vertical cropping updates y/h/r accurately.
        let cropped = crop_kitty_sequence(&seq, 200, 10, 3, 4).unwrap();
        assert!(cropped.contains(",y=60,h=80,r=4;"), "{cropped}");

        // LRU placement reuse & offscreen eviction.
        let png = make_png_bytes(100, 100);
        let dims = ImageDimensions { width_px: 100, height_px: 100 };
        let cell_sz = ImageCellSize { columns: 10, rows: 5 };
        // Budget fits 1 image (100*100*4 = 40,000 bytes).
        let mut cache = KittyImageCache::new(4, 45_000);
        let first = cache.prepare_slot(KittySlotRequest {
            image_id: 1,
            generation: 1,
            png_bytes: &png,
            dims,
            cell_size: cell_sz,
            area: Rect::new(0, 0, 10, 5),
            crop: None,
        });
        assert!(!first.reused_upload);
        assert!(first.slot.sequence.starts_with("\x1b_Ga=T,"));

        let second = cache.prepare_slot(KittySlotRequest {
            image_id: 1,
            generation: 1,
            png_bytes: &png,
            dims,
            cell_size: cell_sz,
            area: Rect::new(0, 2, 10, 5),
            crop: None,
        });
        assert!(second.reused_upload);
        assert_eq!(second.slot.sequence, "\x1b_Ga=p,q=2,i=1,C=1,c=10,r=5\x1b\\");

        // Upload second image (id=2); image 1 is offscreen -> evicted with d=I!
        let _ = cache.prepare_slot(KittySlotRequest {
            image_id: 2,
            generation: 1,
            png_bytes: &png,
            dims,
            cell_size: cell_sz,
            area: Rect::new(0, 0, 10, 5),
            crop: None,
        });
        let evicted = cache.evict_offscreen(&[2]);
        assert_eq!(evicted, "\x1b_Ga=d,d=I,i=1,q=2\x1b\\");
        assert!(!cache.contains(1));
        assert!(cache.contains(2));
    }

    #[test]
    fn strips_overlay_occluded_slots_and_formats_osc8_fallback() {
        let mut slots = vec![
            KittyImageSlot {
                image_id: 1,
                area: Rect::new(2, 2, 10, 4),
                sequence: "\x1b_Ga=p,q=2,i=1\x1b\\".to_string(),
            },
            KittyImageSlot {
                image_id: 2,
                area: Rect::new(2, 10, 10, 4),
                sequence: "\x1b_Ga=p,q=2,i=2\x1b\\".to_string(),
            },
        ];
        let modal = Rect::new(5, 3, 20, 5);
        let removed = strip_occluded_kitty_slots(&mut slots, &[modal]);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].image_id, 1);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].image_id, 2);

        // Verify integration with metis_tui_render::CellBuffer 3-pass DiffEmitter!
        let mut buf = CellBuffer::new(30, 16);
        apply_kitty_slots_with_occlusion(&mut buf, &slots, &[modal]);
        let ansi = DiffEmitter::default().emit(None, &buf);
        assert!(ansi.contains(RENDER_KITTY_DEL));
        assert!(ansi.contains("\x1b_Ga=p,q=2,i=2\x1b\\"));

        // Cell aspect sizing + CSI 16t response parser (rejects signed/malformed params).
        let cell = parse_csi_16t_response("\x1b[6;20;10t").unwrap();
        assert_eq!(cell, CellDimensions { width_px: 10, height_px: 20 });
        assert_eq!(parse_csi_16t_response("\x1b[6;+20;10t"), None);
        let sz = calculate_image_cell_size(
            ImageDimensions { width_px: 200, height_px: 200 },
            20,
            Some(10),
            cell,
            true,
        );
        assert_eq!(sz, ImageCellSize { columns: 20, rows: 10 });

        // OSC 8 file:// fallback with home shortening & space percent-encoding.
        let fb = format_image_fallback(
            "image/png",
            Some(ImageDimensions { width_px: 640, height_px: 480 }),
            Some("/home/alice/my pic.png"),
            true,
            Some("/home/alice"),
        );
        assert!(fb.contains("\x1b]8;;file:///home/alice/my%20pic.png\x1b\\~/my pic.png\x1b]8;;\x1b\\"));
        assert!(fb.contains("[image/png] 640x480"));
    }

    #[test]
    fn image_fallback_sanitizes_untrusted_escapes_in_filename_and_mime() {
        let evil_name = "/tmp/pic\x1b[31m\x1b]0;pwn\x07\n.png";
        let evil_mime = "image/png\x1b[2J\x07";

        let plain = format_image_fallback(evil_mime, None, Some(evil_name), false, None);
        assert!(!plain.contains('\x1b') && !plain.contains('\x07') && !plain.contains('\n'), "{plain:?}");
        assert!(plain.contains("/tmp/pic") && plain.contains("[image/png]"), "{plain:?}");

        let linked = format_image_fallback(evil_mime, None, Some(evil_name), true, None);
        // Only the two OSC 8 delimiters may contain ESC; no CSI/BEL/title injection survives.
        assert!(!linked.contains("\x1b[31m") && !linked.contains("\x1b[2J") && !linked.contains('\x07'), "{linked:?}");

        let theme = Theme::metis_default();
        let row = image_fallback_row(evil_mime, None, Some(evil_name), true, None, &theme);
        let row_plain = row.plain_text();
        assert!(!row_plain.contains('\x1b') && !row_plain.contains('\x07'), "{row_plain:?}");
        for cs in &row.copy_spans {
            if let CopySpanKind::Literal(lit) = &cs.kind {
                assert!(!lit.contains('\x1b') && !lit.contains('\x07'), "{lit:?}");
            }
        }
    }
}
