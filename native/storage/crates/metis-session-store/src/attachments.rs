use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use memchr::memmem;
use sha2::{Digest, Sha256};

pub const MIN_ATTACHMENT_RAW_BYTES: usize = 4096;
pub const CODEC_ATTACH_RAW: i64 = 0;
pub const CODEC_ATTACH_ZSTD: i64 = 1;

#[derive(Clone, Debug)]
pub struct ExtractedAttachment {
    pub sha256: [u8; 32],
    pub hex: String,
    pub mime: String,
    pub raw_bytes: usize,
    pub codec: i64,
    pub body: Vec<u8>,
}

fn is_already_compressed_mime(mime: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    m.starts_with("image/png")
        || m.starts_with("image/jpeg")
        || m.starts_with("image/jpg")
        || m.starts_with("image/webp")
        || m.starts_with("image/gif")
        || m.starts_with("image/avif")
        || m.starts_with("audio/mpeg")
        || m.starts_with("audio/mp4")
        || m.starts_with("audio/ogg")
        || m.starts_with("video/")
        || m.starts_with("application/pdf")
        || m.starts_with("application/zip")
        || m.starts_with("application/gzip")
}

pub fn might_contain_base64_attachment(raw_line: &[u8]) -> bool {
    if raw_line.len() < MIN_ATTACHMENT_RAW_BYTES {
        return false;
    }
    memmem::find(raw_line, b"\"image\"").is_some() || memmem::find(raw_line, b";base64,").is_some()
}

fn encode_attachment(mime: String, decoded: Vec<u8>, zstd_level: i32) -> ExtractedAttachment {
    let raw_bytes = decoded.len();
    let digest = Sha256::digest(&decoded);
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&digest);
    let hex = hex_encode(&sha256);

    if is_already_compressed_mime(&mime) {
        ExtractedAttachment {
            sha256,
            hex,
            mime,
            raw_bytes,
            codec: CODEC_ATTACH_RAW,
            body: decoded,
        }
    } else {
        match zstd::bulk::compress(&decoded, zstd_level) {
            Ok(comp) if comp.len() < decoded.len() => ExtractedAttachment {
                sha256,
                hex,
                mime,
                raw_bytes,
                codec: CODEC_ATTACH_ZSTD,
                body: comp,
            },
            _ => ExtractedAttachment {
                sha256,
                hex,
                mime,
                raw_bytes,
                codec: CODEC_ATTACH_RAW,
                body: decoded,
            },
        }
    }
}

fn try_decode_canonical_b64(b64: &str) -> Option<Vec<u8>> {
    if b64.len() < MIN_ATTACHMENT_RAW_BYTES {
        return None;
    }
    if b64.as_bytes().iter().any(|&c| c == b'\\' || c.is_ascii_whitespace()) {
        return None;
    }
    let decoded = STANDARD.decode(b64).ok()?;
    if decoded.len() < MIN_ATTACHMENT_RAW_BYTES {
        return None;
    }
    if STANDARD.encode(&decoded) != b64 {
        return None;
    }
    Some(decoded)
}

fn find_json_string_end(raw: &[u8], quote_pos: usize) -> Option<usize> {
    let mut i = quote_pos + 1;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn find_mime_in_window(window: &[u8]) -> Option<String> {
    for key in [b"\"mimeType\":".as_slice(), b"\"media_type\":".as_slice()] {
        if let Some(pos) = memmem::find(window, key) {
            let mut i = pos + key.len();
            while i < window.len() && window[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < window.len()
                && window[i] == b'"'
                && let Some(end) = find_json_string_end(window, i)
                && let Ok(s) = std::str::from_utf8(&window[i + 1..end])
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn find_nearby_mime(raw: &[u8], start: usize, end: usize) -> String {
    let before = &raw[start.saturating_sub(256)..start.min(raw.len())];
    if let Some(m) = find_mime_in_window(before) {
        return m;
    }
    let after = &raw[end.min(raw.len())..(end + 256).min(raw.len())];
    find_mime_in_window(after).unwrap_or_else(|| "application/octet-stream".to_string())
}

pub fn strip_base64_attachments(
    raw_line: &[u8],
    zstd_level: i32,
) -> Option<(Vec<u8>, Vec<ExtractedAttachment>)> {
    if !might_contain_base64_attachment(raw_line) {
        return None;
    }

    let mut replacements: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let mut extracted: Vec<ExtractedAttachment> = Vec::new();

    let mut i = 0usize;
    let mut last_key_is_data = false;
    let mut seen_image_type_recently: usize = 0;

    while i < raw_line.len() {
        if raw_line[i] != b'"' {
            i += 1;
            continue;
        }
        let Some(end) = find_json_string_end(raw_line, i) else {
            break;
        };
        let inner = &raw_line[i + 1..end];
        let mut after = end + 1;
        while after < raw_line.len() && raw_line[after].is_ascii_whitespace() {
            after += 1;
        }
        let is_key = after < raw_line.len() && raw_line[after] == b':';

        if is_key {
            last_key_is_data = inner == b"data";
        } else {
            if inner == b"image" {
                seen_image_type_recently = end;
            }
            if inner.len() >= MIN_ATTACHMENT_RAW_BYTES {
                if inner.starts_with(b"data:") {
                    if let Some(semi) = memmem::find(inner, b";base64,")
                        && let Ok(prefix) = std::str::from_utf8(&inner[..semi + 8])
                        && let Ok(b64) = std::str::from_utf8(&inner[semi + 8..])
                        && let Some(decoded) = try_decode_canonical_b64(b64)
                    {
                        let mime = std::str::from_utf8(&inner[5..semi])
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        let att = encode_attachment(mime.clone(), decoded, zstd_level);
                        let marker = serde_json::json!({
                            "$metis_bin": att.hex,
                            "mime": mime,
                            "orig_enc": "data_uri",
                            "prefix": prefix,
                        });
                        replacements.push((i, end, serde_json::to_vec(&marker).ok()?));
                        extracted.push(att);
                    }
                } else if last_key_is_data
                    && ((seen_image_type_recently > 0
                        && i.saturating_sub(seen_image_type_recently) < 512)
                        || memmem::find(
                            &raw_line[i.saturating_sub(256)..(end + 256).min(raw_line.len())],
                            b"\"image\"",
                        )
                        .is_some())
                    && let Ok(b64) = std::str::from_utf8(inner)
                    && let Some(decoded) = try_decode_canonical_b64(b64)
                {
                    let mime = find_nearby_mime(raw_line, i, end);
                    let att = encode_attachment(mime.clone(), decoded, zstd_level);
                    let marker = serde_json::json!({
                        "$metis_bin": att.hex,
                        "mime": mime,
                        "orig_enc": "base64",
                    });
                    replacements.push((i, end, serde_json::to_vec(&marker).ok()?));
                    extracted.push(att);
                }
            }
            last_key_is_data = false;
        }
        i = end + 1;
    }

    if replacements.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(raw_line.len().min(65536));
    let mut cursor = 0usize;
    for (start, end, repl) in replacements {
        out.extend_from_slice(&raw_line[cursor..start]);
        out.extend_from_slice(&repl);
        cursor = end + 1;
    }
    out.extend_from_slice(&raw_line[cursor..]);
    Some((out, extracted))
}

pub fn restore_base64_attachments<F>(
    stored_json: &[u8],
    mut resolver: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(&[u8; 32]) -> Result<Vec<u8>, String>,
{
    let needle = b"{\"$metis_bin\":";
    if memmem::find(stored_json, needle).is_none() {
        return Ok(stored_json.to_vec());
    }

    let mut cache: HashMap<String, Vec<u8>> = HashMap::new();
    let mut out = Vec::with_capacity(stored_json.len());
    let mut cursor = 0usize;
    let mut i = 0usize;

    while i < stored_json.len() {
        if stored_json[i] == b'"' {
            if let Some(end) = find_json_string_end(stored_json, i) {
                i = end + 1;
                continue;
            }
            break;
        }
        if !stored_json[i..].starts_with(needle) {
            i += 1;
            continue;
        }

        let start = i;
        let mut j = start + 1;
        let mut depth = 1usize;
        let mut terminated = true;
        while j < stored_json.len() && depth > 0 {
            match stored_json[j] {
                b'"' => {
                    if let Some(end) = find_json_string_end(stored_json, j) {
                        j = end + 1;
                        continue;
                    }
                    terminated = false;
                    break;
                }
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        if !terminated || depth != 0 {
            i = start + 1;
            continue;
        }

        let marker_slice = &stored_json[start..j];
        let parsed: Option<(String, [u8; 32], Option<String>)> = (|| {
            let v: serde_json::Value = serde_json::from_slice(marker_slice).ok()?;
            let obj = v.as_object()?;
            let hex = obj.get("$metis_bin")?.as_str()?;
            let enc = obj
                .get("orig_enc")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("base64");
            if enc != "base64" && enc != "data_uri" {
                return None;
            }
            let digest = hex_decode_32(hex).ok()?;
            let prefix = if enc == "data_uri" {
                obj.get("prefix")
                    .and_then(serde_json::Value::as_str)
                    .map(String::from)
            } else {
                None
            };
            Some((hex.to_string(), digest, prefix))
        })();

        if let Some((hex, digest, prefix)) = parsed {
            let raw = if let Some(hit) = cache.get(&hex) {
                hit.clone()
            } else {
                let bytes = resolver(&digest)?;
                cache.insert(hex, bytes.clone());
                bytes
            };
            out.extend_from_slice(&stored_json[cursor..start]);
            let b64 = STANDARD.encode(&raw);
            out.push(b'"');
            if let Some(prefix) = prefix {
                out.extend_from_slice(prefix.as_bytes());
            }
            out.extend_from_slice(b64.as_bytes());
            out.push(b'"');
            cursor = j;
            i = j;
        } else {
            i = start + 1;
        }
    }
    out.extend_from_slice(&stored_json[cursor..]);
    Ok(out)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode_32(hex: &str) -> Result<[u8; 32], String> {
    if hex.len() != 64 {
        return Err(format!("invalid sha256 hex length: {}", hex.len()));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = from_hex_digit(bytes[i * 2])?;
        let lo = from_hex_digit(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn from_hex_digit(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte: {b}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_marker_text_and_unresolvable_object_do_not_break_restore() {
        let digest = [0xab; 32];
        let valid_hex = hex_encode(&digest);
        let input = format!(
            concat!(
                r#"{{"note":"literal {{\"$metis_bin\":\"bad\"}}","#,
                r#""fake":{{"$metis_bin":"not-a-hex","orig_enc":"base64"}},"#,
                r#""real":{{"$metis_bin":"{valid_hex}","mime":"image/png","orig_enc":"base64"}}}}"#
            ),
            valid_hex = valid_hex,
        );
        let restored = restore_base64_attachments(input.as_bytes(), |d| {
            if d == &digest {
                Ok(b"PNGDATA".to_vec())
            } else {
                Err("missing".into())
            }
        })
        .unwrap();
        let text = String::from_utf8(restored).unwrap();
        assert!(text.contains(r#""fake":{"$metis_bin":"not-a-hex","orig_enc":"base64"}"#));
        assert!(text.contains(&format!(r#""real":"{}""#, STANDARD.encode(b"PNGDATA"))));
    }
}
