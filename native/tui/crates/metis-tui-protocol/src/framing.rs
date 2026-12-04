use std::fmt;

use crate::messages::WireEnvelope;
use crate::types::{
    BINARY_FRAME_SENTINEL, BINARY_HEADER_BYTES, BinaryBlobKind, DEFAULT_MAX_BINARY_FRAME_BYTES,
    DEFAULT_MAX_JSON_LINE_BYTES,
};

const MULTIPLEX_BINARY_PREFIX_BYTES: usize = 1 + BINARY_HEADER_BYTES;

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

    /// Pushes bytes and decodes all complete frames currently available.
    /// Rejects oversized lines or binary headers immediately before full buffering.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<WireFrame>, FrameError> {
        let mut frames = Vec::new();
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
                        if let Some(nl) = remaining.iter().position(|&b| b == b'\n') {
                            if nl > self.max_line_bytes {
                                return Err(FrameError::LineTooLarge {
                                    limit: self.max_line_bytes,
                                    observed: nl,
                                });
                            }
                            let env = decode_json_line(&remaining[..nl], self.max_line_bytes)?;
                            frames.push(WireFrame::Json(Box::new(env)));
                            cursor += nl + 1;
                            continue;
                        }
                        if remaining.len() > self.max_line_bytes {
                            return Err(FrameError::LineTooLarge {
                                limit: self.max_line_bytes,
                                observed: remaining.len(),
                            });
                        }
                        self.buf.extend_from_slice(remaining);
                        cursor = chunk.len();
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
                    let declared = u32::from_le_bytes([
                        self.buf[1], self.buf[2], self.buf[3], self.buf[4],
                    ]) as usize;
                    if declared > self.max_binary_bytes {
                        self.buf.clear();
                        return Err(FrameError::BinaryTooLarge {
                            limit: self.max_binary_bytes,
                            declared,
                        });
                    }
                    let total = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
                    let still_need = total.saturating_sub(self.buf.len());
                    if still_need > 0 && cursor < chunk.len() {
                        let rest = &chunk[cursor..];
                        let take = rest.len().min(still_need);
                        self.buf.extend_from_slice(&rest[..take]);
                        cursor += take;
                    }
                }
            } else {
                // Continuing an in-progress JSONL line.
                if let Some(nl) = remaining.iter().position(|&b| b == b'\n') {
                    let total_line_len = self.buf.len() + nl;
                    if total_line_len > self.max_line_bytes {
                        self.buf.clear();
                        return Err(FrameError::LineTooLarge {
                            limit: self.max_line_bytes,
                            observed: total_line_len,
                        });
                    }
                    self.buf.extend_from_slice(&remaining[..nl]);
                    let line = std::mem::take(&mut self.buf);
                    let env = decode_json_line(&line, self.max_line_bytes)?;
                    frames.push(WireFrame::Json(Box::new(env)));
                    cursor += nl + 1;
                    continue;
                }
                let next_len = self.buf.len() + remaining.len();
                if next_len > self.max_line_bytes {
                    self.buf.clear();
                    return Err(FrameError::LineTooLarge {
                        limit: self.max_line_bytes,
                        observed: next_len,
                    });
                }
                self.buf.extend_from_slice(remaining);
                cursor = chunk.len();
            }

            // Drain a completed binary frame if ready.
            if self.buf.first() == Some(&BINARY_FRAME_SENTINEL)
                && self.buf.len() >= MULTIPLEX_BINARY_PREFIX_BYTES
            {
                let declared = u32::from_le_bytes([
                    self.buf[1], self.buf[2], self.buf[3], self.buf[4],
                ]) as usize;
                if declared > self.max_binary_bytes {
                    self.buf.clear();
                    return Err(FrameError::BinaryTooLarge {
                        limit: self.max_binary_bytes,
                        declared,
                    });
                }
                let total = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
                if self.buf.len() >= total {
                    let kind = BinaryBlobKind::from_byte(self.buf[5]);
                    let payload = self.buf[MULTIPLEX_BINARY_PREFIX_BYTES..total].to_vec();
                    self.buf.drain(..total);
                    frames.push(WireFrame::Binary(BinaryFrame { kind, payload }));
                }
            }
        }
        Ok(frames)
    }
}
