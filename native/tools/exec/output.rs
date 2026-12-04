use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_ESC_BUFFER_BYTES: usize = 64 * 1024;

/// Incremental UTF-8 decoder matching Node's `StringDecoder("utf8")`.
/// Incomplete trailing multi-byte sequences stay buffered until more bytes arrive
/// or `finish()` is called on true stream EOF.
#[derive(Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        if bytes.is_empty() {
            return String::new();
        }
        if self.pending.is_empty() {
            return self.decode_slice(bytes);
        }
        let mut combined = Vec::with_capacity(self.pending.len() + bytes.len());
        combined.extend_from_slice(&self.pending);
        combined.extend_from_slice(bytes);
        self.pending.clear();
        self.decode_slice(&combined)
    }

    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        self.pending.clear();
        "\u{FFFD}".to_string()
    }

    fn decode_slice(&mut self, mut slice: &[u8]) -> String {
        let mut out = String::with_capacity(slice.len());
        while !slice.is_empty() {
            match std::str::from_utf8(slice) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // SAFETY: `from_utf8` verified `..valid_up_to` is valid UTF-8.
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&slice[..valid_up_to]) });
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            slice = &slice[valid_up_to + invalid_len..];
                        }
                        None => {
                            self.pending.extend_from_slice(&slice[valid_up_to..]);
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SanitizerState {
    Normal,
    Esc,
    Osc,
    OscEsc,
    Dcs,
    DcsEsc,
    CsiParams,
    CsiIntermediates,
}

/// Streaming pipe output normalizer matching `src/execution/exec/output.ts`:
/// strips OSC/DCS/CSI/2-byte ESC sequences and bare ESC, removes disallowed
/// control/interlinear chars, and normalizes `\r\n` and `\r` to `\n`.
pub struct PipeSanitizer {
    state: SanitizerState,
    buf: String,
    suppress_next_lf: bool,
}

impl Default for PipeSanitizer {
    fn default() -> Self {
        Self {
            state: SanitizerState::Normal,
            buf: String::new(),
            suppress_next_lf: false,
        }
    }
}

impl PipeSanitizer {
    pub fn push(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut out = String::with_capacity(text.len());
        for ch in text.chars() {
            self.feed_char(ch, &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        match self.state {
            SanitizerState::Normal | SanitizerState::Esc => {}
            SanitizerState::Osc
            | SanitizerState::OscEsc
            | SanitizerState::Dcs
            | SanitizerState::DcsEsc
            | SanitizerState::CsiParams
            | SanitizerState::CsiIntermediates => {
                // Unclosed sequence: the 2-byte introducer (`ESC ]`, `ESC [`, `ESC P`, etc.)
                // matches `ESC [@-_]` in JS and is dropped; the buffered payload survives.
                let buffered = std::mem::take(&mut self.buf);
                self.state = SanitizerState::Normal;
                for ch in buffered.chars() {
                    self.emit_normal_char(ch, &mut out);
                }
            }
        }
        self.state = SanitizerState::Normal;
        self.suppress_next_lf = false;
        out
    }

    fn feed_char(&mut self, ch: char, out: &mut String) {
        match self.state {
            SanitizerState::Normal => {
                if ch == '\x1b' {
                    self.state = SanitizerState::Esc;
                } else {
                    self.emit_normal_char(ch, out);
                }
            }
            SanitizerState::Esc => match ch {
                ']' => {
                    self.buf.clear();
                    self.state = SanitizerState::Osc;
                }
                'P' | '_' | 'X' | '^' => {
                    self.buf.clear();
                    self.state = SanitizerState::Dcs;
                }
                '[' => {
                    self.buf.clear();
                    self.state = SanitizerState::CsiParams;
                }
                '@'..='_' => {
                    self.state = SanitizerState::Normal;
                }
                '\x1b' => {
                    // Bare ESC dropped; new ESC starts.
                    self.state = SanitizerState::Esc;
                }
                _ => {
                    self.state = SanitizerState::Normal;
                    self.emit_normal_char(ch, out);
                }
            },
            SanitizerState::Osc => {
                if ch == '\x07' {
                    self.buf.clear();
                    self.state = SanitizerState::Normal;
                } else if ch == '\x1b' {
                    self.state = SanitizerState::OscEsc;
                } else if self.buf.len() + ch.len_utf8() > MAX_ESC_BUFFER_BYTES {
                    let buffered = std::mem::take(&mut self.buf);
                    self.state = SanitizerState::Normal;
                    for c in buffered.chars() {
                        self.emit_normal_char(c, out);
                    }
                    self.emit_normal_char(ch, out);
                } else {
                    self.buf.push(ch);
                }
            }
            SanitizerState::OscEsc => {
                if ch == '\\' {
                    self.buf.clear();
                    self.state = SanitizerState::Normal;
                } else {
                    // Unterminated OSC followed by a new ESC sequence.
                    let buffered = std::mem::take(&mut self.buf);
                    self.state = SanitizerState::Normal;
                    for c in buffered.chars() {
                        self.emit_normal_char(c, out);
                    }
                    self.state = SanitizerState::Esc;
                    self.feed_char(ch, out);
                }
            }
            SanitizerState::Dcs => {
                if ch == '\x1b' {
                    self.state = SanitizerState::DcsEsc;
                } else if self.buf.len() + ch.len_utf8() > MAX_ESC_BUFFER_BYTES {
                    let buffered = std::mem::take(&mut self.buf);
                    self.state = SanitizerState::Normal;
                    for c in buffered.chars() {
                        self.emit_normal_char(c, out);
                    }
                    self.emit_normal_char(ch, out);
                } else {
                    self.buf.push(ch);
                }
            }
            SanitizerState::DcsEsc => {
                if ch == '\\' {
                    self.buf.clear();
                    self.state = SanitizerState::Normal;
                } else if ch == '\x1b' {
                    self.buf.push('\x1b');
                    self.state = SanitizerState::DcsEsc;
                } else {
                    if self.buf.len() + 1 + ch.len_utf8() > MAX_ESC_BUFFER_BYTES {
                        let buffered = std::mem::take(&mut self.buf);
                        self.state = SanitizerState::Normal;
                        for c in buffered.chars() {
                            self.emit_normal_char(c, out);
                        }
                        self.state = SanitizerState::Esc;
                        self.feed_char(ch, out);
                    } else {
                        self.buf.push('\x1b');
                        self.buf.push(ch);
                        self.state = SanitizerState::Dcs;
                    }
                }
            }
            SanitizerState::CsiParams => match ch {
                '0'..='?' => {
                    if self.buf.len() < MAX_ESC_BUFFER_BYTES {
                        self.buf.push(ch);
                    }
                }
                ' '..='/' => {
                    if self.buf.len() < MAX_ESC_BUFFER_BYTES {
                        self.buf.push(ch);
                    }
                    self.state = SanitizerState::CsiIntermediates;
                }
                '@'..='~' => {
                    self.buf.clear();
                    self.state = SanitizerState::Normal;
                }
                _ => {
                    let buffered = std::mem::take(&mut self.buf);
                    self.state = SanitizerState::Normal;
                    for c in buffered.chars() {
                        self.emit_normal_char(c, out);
                    }
                    self.feed_char(ch, out);
                }
            },
            SanitizerState::CsiIntermediates => match ch {
                ' '..='/' => {
                    if self.buf.len() < MAX_ESC_BUFFER_BYTES {
                        self.buf.push(ch);
                    }
                }
                '@'..='~' => {
                    self.buf.clear();
                    self.state = SanitizerState::Normal;
                }
                _ => {
                    let buffered = std::mem::take(&mut self.buf);
                    self.state = SanitizerState::Normal;
                    for c in buffered.chars() {
                        self.emit_normal_char(c, out);
                    }
                    self.feed_char(ch, out);
                }
            },
        }
    }

    fn emit_normal_char(&mut self, ch: char, out: &mut String) {
        if ch == '\x1b' || is_disallowed_output_char(ch) {
            return;
        }
        if ch == '\r' {
            // Emit the normalized newline immediately so interleaved output on
            // another stream (e.g. stderr) cannot overtake a trailing `\r`.
            out.push('\n');
            self.suppress_next_lf = true;
            return;
        }
        if ch == '\n' {
            if self.suppress_next_lf {
                self.suppress_next_lf = false;
                return;
            }
            out.push('\n');
            return;
        }
        self.suppress_next_lf = false;
        out.push(ch);
    }
}

#[inline]
fn is_disallowed_output_char(ch: char) -> bool {
    let code = ch as u32;
    (code <= 0x08)
        || code == 0x0b
        || code == 0x0c
        || (0x0e..=0x1f).contains(&code)
        || (0xfff9..=0xfffb).contains(&code)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSnapshot {
    pub path: Option<String>,
    pub bytes: u64,
    pub complete: bool,
    pub error: Option<String>,
}

/// Durable raw decoded process output archive owned inside `metis_exec_bridge`.
/// Stays in memory until `threshold_bytes` is exceeded or `preserve()` is invoked,
/// then streams directly to disk off the Node event loop.
pub struct NativeOutputArchive {
    target_path: PathBuf,
    threshold_bytes: usize,
    pending: Vec<u8>,
    file: Option<File>,
    created_path: Option<PathBuf>,
    bytes_written: u64,
    failed: bool,
    closed: bool,
    incomplete_reason: Option<String>,
}

impl NativeOutputArchive {
    pub fn new(target_path: PathBuf, threshold_bytes: usize) -> Self {
        Self {
            target_path,
            threshold_bytes,
            pending: Vec::new(),
            file: None,
            created_path: None,
            bytes_written: 0,
            failed: false,
            closed: false,
            incomplete_reason: None,
        }
    }

    pub fn append(&mut self, text: &str) {
        if self.closed || self.failed || text.is_empty() {
            return;
        }
        let bytes = text.as_bytes();
        if self.file.is_some() {
            self.write_to_file(bytes);
            return;
        }
        self.pending.extend_from_slice(bytes);
        if self.pending.len() > self.threshold_bytes {
            self.preserve();
        }
    }

    pub fn preserve(&mut self) {
        if self.closed || self.failed {
            return;
        }
        if !self.pending.is_empty() {
            if self.file.is_none() {
                if let Err(()) = self.open_file() {
                    return;
                }
            }
            let pending = std::mem::take(&mut self.pending);
            self.write_to_file(&pending);
        }
        self.flush_if_open();
    }

    pub fn flush_if_open(&mut self) {
        if let Some(file) = self.file.as_mut() {
            if file.flush().is_err() {
                self.failed = true;
            }
        }
    }

    pub fn mark_incomplete(&mut self, reason: String) {
        if self.incomplete_reason.is_none() {
            self.incomplete_reason = Some(reason);
        }
    }

    pub fn close(&mut self) {
        if let Some(mut file) = self.file.take() {
            if file.flush().is_err() {
                self.failed = true;
            }
        }
        self.closed = true;
        self.pending.clear();
        self.pending.shrink_to_fit();
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn snapshot(&self) -> ArchiveSnapshot {
        let error = if self.failed {
            Some(if self.created_path.is_some() {
                "Output archive is incomplete".to_string()
            } else {
                "Output archive unavailable".to_string()
            })
        } else {
            self.incomplete_reason.clone()
        };
        ArchiveSnapshot {
            path: self
                .created_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            bytes: self.bytes_written,
            complete: error.is_none(),
            error,
        }
    }

    fn open_file(&mut self) -> Result<(), ()> {
        if let Some(parent) = self.target_path.parent() {
            if create_dir_private(parent).is_err() {
                self.failed = true;
                self.close();
                return Err(());
            }
        }
        match open_exclusive_private(&self.target_path) {
            Ok(file) => {
                self.file = Some(file);
                self.created_path = Some(self.target_path.clone());
                Ok(())
            }
            Err(_) => {
                self.failed = true;
                self.close();
                Err(())
            }
        }
    }

    fn write_to_file(&mut self, bytes: &[u8]) {
        let Some(file) = self.file.as_mut() else {
            self.failed = true;
            self.close();
            return;
        };
        if file.write_all(bytes).is_err() {
            self.failed = true;
            self.close();
            return;
        }
        self.bytes_written = self.bytes_written.saturating_add(bytes.len() as u64);
    }
}

fn create_dir_private(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

fn open_exclusive_private(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_decoder_handles_split_multibyte_and_eof() {
        let mut dec = Utf8StreamDecoder::default();
        // Emoji 🙂 is F0 9F 99 82
        assert_eq!(dec.push(&[b'h', b'i', 0xF0, 0x9F]), "hi");
        assert_eq!(dec.push(&[0x99, 0x82, b'!']), "🙂!");
        assert_eq!(dec.finish(), "");

        // Incomplete sequence flushed only at EOF
        assert_eq!(dec.push(&[b'a', 0xF0, 0x9F]), "a");
        assert_eq!(dec.finish(), "\u{FFFD}");
    }

    #[test]
    fn pipe_sanitizer_strips_ansi_control_and_normalizes_crlf_across_chunks() {
        let mut san = PipeSanitizer::default();
        let first = san.push("FIRST\r");
        assert_eq!(first, "FIRST\n", "trailing CR must emit newline immediately");
        let mut out = first;
        out.push_str(&san.push("\n\x1b[31;1mRED\x1b[0m"));
        out.push_str(&san.push("\x1b]0;title\x07\x1b]8;;https://ex\x1b\\link"));
        out.push_str(&san.push("\x1bP1$rfoo\x1b\\ok\x00\x07\u{FFFA}\rbar\r"));
        out.push_str(&san.finish());
        assert_eq!(out, "FIRST\nREDlinkok\nbar\n");

        // Interleaved stdout trailing CR + stderr line must preserve separate lines.
        let mut stdout_san = PipeSanitizer::default();
        let mut stderr_san = PipeSanitizer::default();
        let mut merged = String::new();
        merged.push_str(&stdout_san.push("OUT\r"));
        merged.push_str(&stderr_san.push("ERR\n"));
        merged.push_str(&stdout_san.finish());
        merged.push_str(&stderr_san.finish());
        assert_eq!(merged, "OUT\nERR\n");
    }

    #[test]
    fn native_archive_respects_threshold_and_preserve() {
        let dir = std::env::temp_dir().join(format!("metis-exec-arch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("exec-1.log");
        let mut arch = NativeOutputArchive::new(path.clone(), 16);
        arch.append("hello");
        assert!(!path.exists(), "below threshold must not touch disk");
        arch.preserve();
        arch.close();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
        assert_eq!(arch.snapshot().bytes, 5);
        assert!(arch.snapshot().complete);

        let path2 = dir.join("exec-2.log");
        let mut arch2 = NativeOutputArchive::new(path2.clone(), 4);
        arch2.append("hello world");
        assert!(path2.exists(), "above threshold spills immediately");
        arch2.close();
        arch2.append("late ignored");
        assert_eq!(fs::read_to_string(&path2).unwrap(), "hello world");
        let _ = fs::remove_dir_all(&dir);
    }
}
