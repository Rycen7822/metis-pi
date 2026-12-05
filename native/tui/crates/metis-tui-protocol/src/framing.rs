use std::fmt;

use crate::messages::{BlockDeltaPayload, WireEnvelope};
use crate::types::{
    BINARY_FRAME_SENTINEL, BINARY_HEADER_BYTES, BinaryBlobKind, DEFAULT_MAX_BINARY_FRAME_BYTES,
    DEFAULT_MAX_JSON_LINE_BYTES,
};

const MULTIPLEX_BINARY_PREFIX_BYTES: usize = 1 + BINARY_HEADER_BYTES;
const BINARY_BLOCK_DELTA_HEADER_BYTES: usize = 23;
const BINARY_BLOCK_KIND_TEXT: u8 = 0;
const BINARY_BLOCK_KIND_THINKING: u8 = 1;
const BINARY_BLOCK_KIND_CUSTOM: u8 = 255;
const MAX_RETAINED_BUF_CAPACITY: usize = 64 * 1024;
const SHRINK_BUF_CAPACITY: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum WireFrame {
    Json(Box<WireEnvelope>),
    Binary(BinaryFrame),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFrame {
    pub kind: BinaryBlobKind,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    LineTooLarge { limit: usize, observed: usize },
    BinaryTooLarge { limit: usize, declared: usize },
    CarriageReturnNotAllowed,
    EmptyLine,
    InvalidUtf8(String),
    InvalidJson(String),
    UnexpectedLeadingByte(u8),
    TruncatedBinaryFrame,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLarge { limit, observed } => {
                write!(f, "JSONL frame exceeds limit ({observed} > {limit} bytes)")
            }
            Self::BinaryTooLarge { limit, declared } => {
                write!(f, "binary frame exceeds limit ({declared} > {limit} bytes)")
            }
            Self::CarriageReturnNotAllowed => write!(f, "strict-LF JSONL rejects CR (\\r)"),
            Self::EmptyLine => write!(f, "empty JSONL frame"),
            Self::InvalidUtf8(msg) => write!(f, "invalid UTF-8 frame: {msg}"),
            Self::InvalidJson(msg) => write!(f, "invalid JSON frame: {msg}"),
            Self::UnexpectedLeadingByte(b) => write!(f, "unexpected leading wire byte 0x{b:02x}"),
            Self::TruncatedBinaryFrame => write!(f, "truncated binary frame"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Encodes a JSONL envelope with strict LF termination and enforces pre-send byte limit.
pub fn encode_json_line(envelope: &WireEnvelope, max_line_bytes: usize) -> Result<Vec<u8>, FrameError> {
    let mut bytes = serde_json::to_vec(envelope).map_err(|e| FrameError::InvalidJson(e.to_string()))?;
    if bytes.len() > max_line_bytes {
        return Err(FrameError::LineTooLarge { limit: max_line_bytes, observed: bytes.len() });
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// Decodes a single JSONL line (with or without trailing `\n`), enforcing byte limit before parse.
pub fn decode_json_line(raw: &[u8], max_line_bytes: usize) -> Result<WireEnvelope, FrameError> {
    let line = raw.strip_suffix(b"\n").unwrap_or(raw);
    if line.len() > max_line_bytes {
        return Err(FrameError::LineTooLarge { limit: max_line_bytes, observed: line.len() });
    }
    if line.is_empty() {
        return Err(FrameError::EmptyLine);
    }
    if line.ends_with(b"\r") {
        return Err(FrameError::CarriageReturnNotAllowed);
    }
    let text = std::str::from_utf8(line).map_err(|e| FrameError::InvalidUtf8(e.to_string()))?;
    serde_json::from_str(text).map_err(|e| FrameError::InvalidJson(e.to_string()))
}

/// Encodes a standalone binary blob frame: `[u32 LE len][u8 kind][payload]`.
pub fn encode_binary_frame(frame: &BinaryFrame, max_binary_bytes: usize) -> Result<Vec<u8>, FrameError> {
    let len = frame.payload.len();
    if len > max_binary_bytes || len > u32::MAX as usize {
        return Err(FrameError::BinaryTooLarge { limit: max_binary_bytes, declared: len });
    }
    let mut out = Vec::with_capacity(BINARY_HEADER_BYTES + len);
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.push(frame.kind.to_byte());
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

/// Decodes a standalone binary blob frame `[u32 LE len][u8 kind][payload]`.
pub fn decode_binary_frame(raw: &[u8], max_binary_bytes: usize) -> Result<(BinaryFrame, usize), FrameError> {
    if raw.len() < BINARY_HEADER_BYTES {
        return Err(FrameError::TruncatedBinaryFrame);
    }
    let declared = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    if declared > max_binary_bytes {
        return Err(FrameError::BinaryTooLarge { limit: max_binary_bytes, declared });
    }
    let total = BINARY_HEADER_BYTES + declared;
    if raw.len() < total {
        return Err(FrameError::TruncatedBinaryFrame);
    }
    let kind = BinaryBlobKind::from_byte(raw[4]);
    let payload = raw[BINARY_HEADER_BYTES..total].to_vec();
    Ok((BinaryFrame { kind, payload }, total))
}

pub fn encode_binary_block_delta_payload(
    seq: u64,
    payload: &BlockDeltaPayload,
) -> Result<Vec<u8>, FrameError> {
    let run_id = payload.run_id.as_bytes();
    let live_id = payload.live_id.as_bytes();
    let part_id = payload.part_id.as_bytes();
    let (kind_code, custom_kind): (u8, &[u8]) = match payload.block_kind.as_str() {
        "text" => (BINARY_BLOCK_KIND_TEXT, &[]),
        "thinking" => (BINARY_BLOCK_KIND_THINKING, &[]),
        other => (BINARY_BLOCK_KIND_CUSTOM, other.as_bytes()),
    };
    if run_id.len() > u16::MAX as usize
        || live_id.len() > u16::MAX as usize
        || part_id.len() > u16::MAX as usize
        || custom_kind.len() > u16::MAX as usize
    {
        return Err(FrameError::BinaryTooLarge {
            limit: u16::MAX as usize,
            declared: run_id.len().max(live_id.len()).max(part_id.len()).max(custom_kind.len()),
        });
    }
    let delta = payload.delta.as_bytes();
    let total = BINARY_BLOCK_DELTA_HEADER_BYTES
        + run_id.len()
        + live_id.len()
        + part_id.len()
        + if kind_code == BINARY_BLOCK_KIND_CUSTOM { 2 + custom_kind.len() } else { 0 }
        + delta.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&payload.offset.to_le_bytes());
    out.push(kind_code);
    out.extend_from_slice(&(run_id.len() as u16).to_le_bytes());
    out.extend_from_slice(&(live_id.len() as u16).to_le_bytes());
    out.extend_from_slice(&(part_id.len() as u16).to_le_bytes());
    out.extend_from_slice(run_id);
    out.extend_from_slice(live_id);
    out.extend_from_slice(part_id);
    if kind_code == BINARY_BLOCK_KIND_CUSTOM {
        out.extend_from_slice(&(custom_kind.len() as u16).to_le_bytes());
        out.extend_from_slice(custom_kind);
    }
    out.extend_from_slice(delta);
    Ok(out)
}

pub fn decode_binary_block_delta_payload(raw: &[u8]) -> Result<(u64, BlockDeltaPayload), FrameError> {
    if raw.len() < BINARY_BLOCK_DELTA_HEADER_BYTES {
        return Err(FrameError::TruncatedBinaryFrame);
    }
    let seq = u64::from_le_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]]);
    let offset = u64::from_le_bytes([
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
    ]);
    let kind_code = raw[16];
    let run_id_len = u16::from_le_bytes([raw[17], raw[18]]) as usize;
    let live_id_len = u16::from_le_bytes([raw[19], raw[20]]) as usize;
    let part_id_len = u16::from_le_bytes([raw[21], raw[22]]) as usize;
    let mut pos = BINARY_BLOCK_DELTA_HEADER_BYTES;
    let meta_end = pos
        .checked_add(run_id_len)
        .and_then(|v| v.checked_add(live_id_len))
        .and_then(|v| v.checked_add(part_id_len))
        .ok_or(FrameError::TruncatedBinaryFrame)?;
    if meta_end > raw.len() {
        return Err(FrameError::TruncatedBinaryFrame);
    }
    let run_id = std::str::from_utf8(&raw[pos..pos + run_id_len])
        .map_err(|e| FrameError::InvalidUtf8(e.to_string()))?
        .to_string();
    pos += run_id_len;
    let live_id = std::str::from_utf8(&raw[pos..pos + live_id_len])
        .map_err(|e| FrameError::InvalidUtf8(e.to_string()))?
        .to_string();
    pos += live_id_len;
    let part_id = std::str::from_utf8(&raw[pos..pos + part_id_len])
        .map_err(|e| FrameError::InvalidUtf8(e.to_string()))?
        .to_string();
    pos += part_id_len;

    let block_kind = match kind_code {
        BINARY_BLOCK_KIND_TEXT => "text".to_string(),
        BINARY_BLOCK_KIND_THINKING => "thinking".to_string(),
        BINARY_BLOCK_KIND_CUSTOM => {
            if pos + 2 > raw.len() {
                return Err(FrameError::TruncatedBinaryFrame);
            }
            let kind_len = u16::from_le_bytes([raw[pos], raw[pos + 1]]) as usize;
            pos += 2;
            if pos + kind_len > raw.len() {
                return Err(FrameError::TruncatedBinaryFrame);
            }
            let kind = std::str::from_utf8(&raw[pos..pos + kind_len])
                .map_err(|e| FrameError::InvalidUtf8(e.to_string()))?
                .to_string();
            pos += kind_len;
            kind
        }
        other => {
            return Err(FrameError::InvalidJson(format!("unknown binary blockKind code {other}")));
        }
    };
    let delta = std::str::from_utf8(&raw[pos..])
        .map_err(|e| FrameError::InvalidUtf8(e.to_string()))?
        .to_string();
    Ok((
        seq,
        BlockDeltaPayload {
            run_id,
            live_id,
            part_id,
            block_kind,
            offset,
            delta,
        },
    ))
}

/// Encodes a frame onto a multiplexed byte stream:
/// - JSON frames start with `{` (`0x7B`) and end with strict `\n` (`0x0A`)
/// - Binary frames are prefixed with sentinel `0x00` followed by `[u32 LE len][u8 kind][payload]`
pub fn encode_wire_frame(
    frame: &WireFrame,
    max_line_bytes: usize,
    max_binary_bytes: usize,
) -> Result<Vec<u8>, FrameError> {
    match frame {
        WireFrame::Json(env) => encode_json_line(env, max_line_bytes),
        WireFrame::Binary(bin) => {
            let mut body = encode_binary_frame(bin, max_binary_bytes)?;
            let mut out = Vec::with_capacity(1 + body.len());
            out.push(BINARY_FRAME_SENTINEL);
            out.append(&mut body);
            Ok(out)
        }
    }
}

/// Incremental bounded stream decoder for multiplexed strict-LF JSONL and binary blob frames.
/// Enforces byte limits before buffering unbounded data or invoking JSON deserialization.
#[derive(Debug)]
pub struct WireDecoder {
    max_line_bytes: usize,
    max_binary_bytes: usize,
    buf: Vec<u8>,
}

impl Default for WireDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_JSON_LINE_BYTES, DEFAULT_MAX_BINARY_FRAME_BYTES)
    }
}

impl WireDecoder {
    pub fn new(max_line_bytes: usize, max_binary_bytes: usize) -> Self {
        Self { max_line_bytes, max_binary_bytes, buf: Vec::new() }
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    fn clear_buf_reuse(&mut self) {
        if self.buf.capacity() > MAX_RETAINED_BUF_CAPACITY {
            self.buf = Vec::with_capacity(SHRINK_BUF_CAPACITY);
        } else {
            self.buf.clear();
        }
    }

    fn read_declared_binary_total(&mut self) -> Result<usize, FrameError> {
        let declared =
            u32::from_le_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if declared > self.max_binary_bytes {
            self.clear_buf_reuse();
            return Err(FrameError::BinaryTooLarge {
                limit: self.max_binary_bytes,
                declared,
            });
        }
        Ok(MULTIPLEX_BINARY_PREFIX_BYTES + declared)
    }

    fn consume_json_chunk<F>(
        &mut self,
        remaining: &[u8],
        on_frame: &mut F,
    ) -> Result<usize, FrameError>
    where
        F: FnMut(WireFrame, usize),
    {
        if let Some(nl) = remaining.iter().position(|&b| b == b'\n') {
            let total_line_len = self.buf.len() + nl;
            if total_line_len > self.max_line_bytes {
                self.clear_buf_reuse();
                return Err(FrameError::LineTooLarge {
                    limit: self.max_line_bytes,
                    observed: total_line_len,
                });
            }
            let env = if self.buf.is_empty() {
                decode_json_line(&remaining[..nl], self.max_line_bytes)?
            } else {
                self.buf.extend_from_slice(&remaining[..nl]);
                let line_end = self.buf.len();
                let res = decode_json_line(&self.buf[..line_end], self.max_line_bytes);
                self.clear_buf_reuse();
                res?
            };
            on_frame(WireFrame::Json(Box::new(env)), total_line_len + 1);
            return Ok(nl + 1);
        }
        let next_len = self.buf.len() + remaining.len();
        if next_len > self.max_line_bytes {
            self.clear_buf_reuse();
            return Err(FrameError::LineTooLarge {
                limit: self.max_line_bytes,
                observed: next_len,
            });
        }
        self.buf.extend_from_slice(remaining);
        Ok(remaining.len())
    }

    /// Pushes bytes and decodes all complete frames currently available.
    /// Rejects oversized lines or binary headers immediately before full buffering.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<WireFrame>, FrameError> {
        let mut frames = Vec::new();
        self.push_into(chunk, |frame, _| frames.push(frame))?;
        Ok(frames)
    }

    pub fn push_with_sizes(&mut self, chunk: &[u8]) -> Result<Vec<(WireFrame, usize)>, FrameError> {
        let mut frames = Vec::new();
        self.push_into(chunk, |frame, size| frames.push((frame, size)))?;
        Ok(frames)
    }

    fn push_into<F>(&mut self, chunk: &[u8], mut on_frame: F) -> Result<(), FrameError>
    where
        F: FnMut(WireFrame, usize),
    {
        let mut cursor = 0usize;
        while cursor < chunk.len() {
            let remaining = &chunk[cursor..];
            if self.buf.is_empty() {
                match remaining[0] {
                    BINARY_FRAME_SENTINEL => {
                        let take = remaining.len().min(MULTIPLEX_BINARY_PREFIX_BYTES);
                        self.buf.extend_from_slice(&remaining[..take]);
                        cursor += take;
                    }
                    b'{' => {
                        cursor += self.consume_json_chunk(remaining, &mut on_frame)?;
                        continue;
                    }
                    other => return Err(FrameError::UnexpectedLeadingByte(other)),
                }
            } else if self.buf[0] == BINARY_FRAME_SENTINEL {
                let header_need = MULTIPLEX_BINARY_PREFIX_BYTES.saturating_sub(self.buf.len());
                if header_need > 0 {
                    let take = remaining.len().min(header_need);
                    self.buf.extend_from_slice(&remaining[..take]);
                    cursor += take;
                }
                if self.buf.len() >= MULTIPLEX_BINARY_PREFIX_BYTES {
                    let total = self.read_declared_binary_total()?;
                    let still_need = total.saturating_sub(self.buf.len());
                    if still_need > 0 && cursor < chunk.len() {
                        let rest = &chunk[cursor..];
                        let take = rest.len().min(still_need);
                        self.buf.extend_from_slice(&rest[..take]);
                        cursor += take;
                    }
                }
            } else {
                cursor += self.consume_json_chunk(remaining, &mut on_frame)?;
                continue;
            }

            if self.buf.first() == Some(&BINARY_FRAME_SENTINEL)
                && self.buf.len() >= MULTIPLEX_BINARY_PREFIX_BYTES
            {
                let total = self.read_declared_binary_total()?;
                if self.buf.len() >= total {
                    let kind = BinaryBlobKind::from_byte(self.buf[5]);
                    let payload = self.buf[MULTIPLEX_BINARY_PREFIX_BYTES..total].to_vec();
                    if total == self.buf.len() {
                        self.clear_buf_reuse();
                    } else {
                        self.buf.drain(..total);
                    }
                    on_frame(WireFrame::Binary(BinaryFrame { kind, payload }), total);
                }
            }
        }
        Ok(())
    }
}
