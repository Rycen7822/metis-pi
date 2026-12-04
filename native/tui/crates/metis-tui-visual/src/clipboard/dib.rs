//! Pure-Rust Windows `CF_DIB` / `CF_DIBV5` -> PNG decoder (tested on Linux & Win32).

use std::io::Cursor;

use image::{ImageBuffer, ImageFormat, Rgba};

use crate::kitty_image::{ImageDecodeLimits, ImageDimensions, validate_dimensions_budget};

use super::ClipboardError;

pub(super) const BI_RGB: u32 = 0;
pub(super) const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

/// Decode a Windows clipboard `CF_DIB` or `CF_DIBV5` memory block into PNG bytes,
/// strictly enforcing `ImageDecodeLimits` before allocating pixel buffers.
pub fn dib_to_png(
    dib: &[u8],
    limits: &ImageDecodeLimits,
) -> Result<(Vec<u8>, ImageDimensions), ClipboardError> {
    if dib.len() < 40 {
        return Err(ClipboardError::ImageDecode("DIB header shorter than 40 bytes".to_string()));
    }
    let header_size = read_u32_le(dib, 0)? as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err(ClipboardError::ImageDecode(format!("invalid DIB header size {header_size}")));
    }

    let raw_w = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let raw_h = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    if raw_w <= 0 || raw_h == 0 {
        return Err(ClipboardError::ImageDecode("non-positive DIB dimensions".to_string()));
    }
    let width = raw_w as u32;
    let height = raw_h.unsigned_abs();
    let top_down = raw_h < 0;

    let dims = ImageDimensions {
        width_px: width,
        height_px: height,
    };
    validate_dimensions_budget(dims, limits).map_err(|e| ClipboardError::ImageDecode(e.to_string()))?;

    let bpp = read_u16_le(dib, 14)?;
    let compression = read_u32_le(dib, 16)?;
    let clr_used = read_u32_le(dib, 32)? as usize;

    let (r_mask, g_mask, b_mask, a_mask, extra_masks_bytes) =
        if (compression == BI_BITFIELDS || compression == BI_ALPHABITFIELDS) && header_size >= 56 {
            (
                read_u32_le(dib, 40)?,
                read_u32_le(dib, 44)?,
                read_u32_le(dib, 48)?,
                read_u32_le(dib, 52)?,
                0usize,
            )
        } else if (compression == BI_BITFIELDS || compression == BI_ALPHABITFIELDS) && header_size == 40 {
            let mask_count = if compression == BI_ALPHABITFIELDS { 4 } else { 3 };
            let need = 40 + mask_count * 4;
            if dib.len() < need {
                return Err(ClipboardError::ImageDecode("truncated DIB bitfields".to_string()));
            }
            let am = if mask_count == 4 { read_u32_le(dib, 52)? } else { 0 };
            (
                read_u32_le(dib, 40)?,
                read_u32_le(dib, 44)?,
                read_u32_le(dib, 48)?,
                am,
                mask_count * 4,
            )
        } else {
            (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000, 0)
        };

    let color_table_entries = if clr_used > 0 {
        clr_used
    } else if bpp <= 8 {
        1usize << bpp
    } else {
        0
    };
    let mut pixel_offset = header_size
        .checked_add(extra_masks_bytes)
        .and_then(|v| v.checked_add(color_table_entries.saturating_mul(4)))
        .ok_or_else(|| ClipboardError::ImageDecode("DIB pixel offset overflow".to_string()))?;

    let bytes_per_pixel = match bpp {
        24 => 3usize,
        32 => 4usize,
        16 => 2usize,
        other => {
            return Err(ClipboardError::ImageDecode(format!(
                "unsupported DIB bit depth {other}"
            )));
        }
    };
    if compression != BI_RGB && compression != BI_BITFIELDS && compression != BI_ALPHABITFIELDS {
        return Err(ClipboardError::ImageDecode(format!(
            "unsupported DIB compression {compression}"
        )));
    }

    let stride = (width as usize)
        .checked_mul(bytes_per_pixel)
        .and_then(|row| row.checked_add(3))
        .map(|row| row & !3)
        .ok_or_else(|| ClipboardError::ImageDecode("DIB stride overflow".to_string()))?;
    let required_pixels = stride
        .checked_mul(height as usize)
        .ok_or_else(|| ClipboardError::ImageDecode("DIB buffer size overflow".to_string()))?;

    // Handle Windows CF_DIBV5 producers that append redundant 12-byte bitfields after V5 header.
    if header_size == 124
        && compression == BI_BITFIELDS
        && let Some(mask_end) = pixel_offset.checked_add(12)
        && let Some(total_end) = mask_end.checked_add(required_pixels)
        && total_end <= dib.len()
        && dib[pixel_offset..mask_end] == dib[40..52]
    {
        pixel_offset = mask_end;
    }

    let pixel_end = pixel_offset
        .checked_add(required_pixels)
        .ok_or_else(|| ClipboardError::ImageDecode("DIB pixel range overflow".to_string()))?;
    let pixel_data = dib
        .get(pixel_offset..pixel_end)
        .ok_or_else(|| ClipboardError::ImageDecode("truncated DIB pixel data".to_string()))?;

    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut any_nonzero_alpha = false;

    for y in 0..height as usize {
        let src_row = if top_down { y } else { (height as usize - 1) - y };
        let row_bytes = &pixel_data[src_row * stride..src_row * stride + (width as usize) * bytes_per_pixel];
        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];

        match (bpp, compression) {
            (24, BI_RGB) => {
                for x in 0..width as usize {
                    let (s, d) = (x * 3, x * 4);
                    dst_row[d] = row_bytes[s + 2];
                    dst_row[d + 1] = row_bytes[s + 1];
                    dst_row[d + 2] = row_bytes[s];
                    dst_row[d + 3] = 255;
                }
                any_nonzero_alpha = true;
            }
            (32, BI_RGB) => {
                for x in 0..width as usize {
                    let s = x * 4;
                    let a = row_bytes[s + 3];
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_row[s] = row_bytes[s + 2];
                    dst_row[s + 1] = row_bytes[s + 1];
                    dst_row[s + 2] = row_bytes[s];
                    dst_row[s + 3] = a;
                }
            }
            (32, BI_BITFIELDS | BI_ALPHABITFIELDS) => {
                for x in 0..width as usize {
                    let s = x * 4;
                    let px = u32::from_le_bytes(row_bytes[s..s + 4].try_into().unwrap());
                    let a = if a_mask != 0 { extract_channel(px, a_mask) } else { 255 };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_row[s] = extract_channel(px, r_mask);
                    dst_row[s + 1] = extract_channel(px, g_mask);
                    dst_row[s + 2] = extract_channel(px, b_mask);
                    dst_row[s + 3] = a;
                }
            }
            (16, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) => {
                let (rm, gm, bm) = if compression == BI_RGB {
                    (0x7C00, 0x03E0, 0x001F)
                } else {
                    (r_mask, g_mask, b_mask)
                };
                for x in 0..width as usize {
                    let (s, d) = (x * 2, x * 4);
                    let px = u32::from(u16::from_le_bytes([row_bytes[s], row_bytes[s + 1]]));
                    dst_row[d] = extract_channel(px, rm);
                    dst_row[d + 1] = extract_channel(px, gm);
                    dst_row[d + 2] = extract_channel(px, bm);
                    dst_row[d + 3] = 255;
                }
                any_nonzero_alpha = true;
            }
            _ => {
                return Err(ClipboardError::ImageDecode("unsupported DIB format".to_string()));
            }
        }
    }

    // Many Windows producers leave alpha=0 across all pixels in 32-bit BI_RGB/BI_BITFIELDS DIBs.
    if !any_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(width, height, rgba)
        .ok_or_else(|| ClipboardError::ImageDecode("failed to construct RGBA buffer".to_string()))?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .map_err(|e| ClipboardError::ImageDecode(format!("PNG encode failed: {e}")))?;
    Ok((out.into_inner(), dims))
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, ClipboardError> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| ClipboardError::ImageDecode("truncated DIB header".to_string()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, ClipboardError> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| ClipboardError::ImageDecode("truncated DIB header".to_string()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn extract_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let val = (pixel & mask) >> shift;
    if max_val == 255 {
        val as u8
    } else if max_val == 0 {
        0
    } else {
        ((u64::from(val) * 255 + u64::from(max_val) / 2) / u64::from(max_val)) as u8
    }
}
