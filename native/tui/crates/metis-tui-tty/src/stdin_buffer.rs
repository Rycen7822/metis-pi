use std::time::{Duration, Instant};

use crate::writer::EnvLookup;

pub const DEFAULT_SEQUENCE_TIMEOUT: Duration = Duration::from_millis(50);
pub const DEFAULT_ESCAPE_TIMEOUT: Duration = Duration::from_millis(10);
pub const DEFAULT_SSH_ESCAPE_TIMEOUT: Duration = Duration::from_millis(100);

const ESC: char = '\x1b';
const ESC_STR: &str = "\x1b";
const BRACKETED_PASTE_START: &str = "\x1b[200~";
const BRACKETED_PASTE_END: &str = "\x1b[201~";
const MAX_RETAINED_SCRATCH_CAP: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinEvent {
    /// Complete single keypress, escape sequence, mouse sequence, or terminal reply.
    Data(String),
    /// Decoded bracketed paste payload (markers stripped).
    Paste(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdinBufferConfig {
    /// Timeout for incomplete keyboard/mouse CSI or ambiguous control strings (default: 50ms).
    /// Recognized terminal reply headers (OSC 10/11/4/7501, DCS `>|`, APC `_G`) NEVER time out.
    pub sequence_timeout: Duration,
    /// Timeout for a lone ESC byte before dispatching it as the Escape key
    /// (default: 10ms local, 100ms SSH, or `PI_TUI_ESC_TIMEOUT`).
    pub escape_timeout: Duration,
}

impl Default for StdinBufferConfig {
    fn default() -> Self {
        Self {
            sequence_timeout: DEFAULT_SEQUENCE_TIMEOUT,
            escape_timeout: DEFAULT_ESCAPE_TIMEOUT,
        }
    }
}

impl StdinBufferConfig {
    pub fn from_env(env: &impl EnvLookup) -> Self {
        Self {
            sequence_timeout: DEFAULT_SEQUENCE_TIMEOUT,
            escape_timeout: resolve_escape_timeout(env),
        }
    }
}

/// Resolve the lone-ESC timeout from `PI_TUI_ESC_TIMEOUT`, `SSH_CONNECTION`, or `SSH_TTY`.
pub fn resolve_escape_timeout(env: &impl EnvLookup) -> Duration {
    if let Some(raw) = env.get("PI_TUI_ESC_TIMEOUT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && let Ok(ms) = trimmed.parse::<f64>()
            && ms.is_finite()
            && ms > 0.0
        {
            return Duration::from_secs_f64((ms / 1000.0).min(60.0));
        }
    }
    if crate::writer::is_ssh_env(env) {
        DEFAULT_SSH_ESCAPE_TIMEOUT
    } else {
        DEFAULT_ESCAPE_TIMEOUT
    }
}

fn is_control_string(data: &str) -> bool {
    data.starts_with("\x1b]") || data.starts_with("\x1bP") || data.starts_with("\x1b_")
}

/// Matches recognized terminal reply headers that MUST NOT time out:
/// - OSC 10 / 11 (`\x1b]10;`, `\x1b]11;`)
/// - OSC 4 palette (`\x1b]4;<1..3 digits>;`)
/// - OSC 7501 program status (`\x1b]7501;?`)
/// - DCS XTVersion (`\x1bP>|`)
/// - APC Kitty graphics (`\x1b_G([a-z]=<digits>,)*[a-z]=<digits>;`)
pub fn has_recognized_terminal_reply_header(data: &str) -> bool {
    let Some(rest) = data.strip_prefix('\x1b') else {
        return false;
    };
    if let Some(osc) = rest.strip_prefix(']') {
        if osc.starts_with("10;") || osc.starts_with("11;") || osc.starts_with("7501;?") {
            return true;
        }
        if let Some(after_four) = osc.strip_prefix("4;") {
            let digits = after_four.bytes().take_while(|b| b.is_ascii_digit()).count();
            return (1..=3).contains(&digits) && after_four.as_bytes().get(digits) == Some(&b';');
        }
        return false;
    }
    if let Some(dcs) = rest.strip_prefix('P') {
        return dcs.starts_with(">|");
    }
    if let Some(apc) = rest.strip_prefix("_G") {
        return has_kitty_graphics_header(apc);
    }
    false
}

fn has_kitty_graphics_header(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut pairs = 0usize;
    loop {
        if i + 2 >= bytes.len() {
            return false;
        }
        if !bytes[i].is_ascii_lowercase() || bytes[i + 1] != b'=' {
            return false;
        }
        i += 2;
        let digit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == digit_start {
            return false;
        }
        pairs += 1;
        match bytes.get(i) {
            Some(b',') => i += 1,
            Some(b';') => return pairs > 0,
            _ => return false,
        }
    }
}

/// Parse an unmodified Kitty CSI-u printable sequence (`\x1b[<cp>[:<sh>][:<base>]u` with `cp >= 32`)
/// to deduplicate terminals that also emit the raw UTF-8 character right after it.
fn parse_unmodified_kitty_printable_codepoint(sequence: &str) -> Option<u32> {
    let inner = sequence.strip_prefix("\x1b[")?.strip_suffix('u')?;
    let bytes = inner.as_bytes();
    let cp_end = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if cp_end == 0 {
        return None;
    }
    let cp: u32 = inner[..cp_end].parse().ok()?;
    let rest = &inner[cp_end..];
    if !rest.is_empty() {
        let mut parts = rest.strip_prefix(':')?.split(':');
        let first = parts.next()?;
        if !first.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if let Some(second) = parts.next()
            && (second.is_empty() || !second.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        if parts.next().is_some() {
            return None;
        }
    }
    (cp >= 32).then_some(cp)
}

fn is_complete_sgr_mouse_payload(payload: &str) -> bool {
    let Some(body) = payload.strip_prefix('<') else {
        return false;
    };
    let Some(last) = body.as_bytes().last().copied() else {
        return false;
    };
    if !matches!(last, b'M' | b'm') {
        return false;
    }
    let coords = &body[..body.len() - 1];
    let mut parts = coords.split(';');
    let ok = matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
    );
    ok
}

enum ControlScan {
    Complete(usize),
    Cancelled(usize),
    AbortedAtEsc(usize),
    Incomplete,
}

fn scan_control_string(remaining: &str, allow_bel: bool, terminal_reply: bool) -> ControlScan {
    let bytes = remaining.as_bytes();
    let mut i = 2usize;
    while i < bytes.len() {
        let b = bytes[i];
        if terminal_reply {
            if b == 0x18 || b == 0x1a {
                return ControlScan::Cancelled(i + 1);
            }
            if b == 0x1b {
                if i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\\' {
                        return ControlScan::Complete(i + 2);
                    }
                    return ControlScan::AbortedAtEsc(i);
                }
                // Trailing ESC may still be the start of ST (`\x1b\\`).
                return ControlScan::Incomplete;
            }
        }
        if allow_bel && b == 0x07 {
            return ControlScan::Complete(i + 1);
        }
        if b == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
            return ControlScan::Complete(i + 2);
        }
        i += 1;
    }
    ControlScan::Incomplete
}

fn emit_single_char_into(
    ch: char,
    pending_kitty_cp: &mut Option<u32>,
    events: &mut Vec<StdinEvent>,
) {
    if Some(ch as u32) == *pending_kitty_cp {
        *pending_kitty_cp = None;
        return;
    }
    *pending_kitty_cp = None;
    let mut s = String::with_capacity(ch.len_utf8());
    s.push(ch);
    events.push(StdinEvent::Data(s));
}

fn emit_data_sequence_into(
    sequence: String,
    pending_kitty_cp: &mut Option<u32>,
    events: &mut Vec<StdinEvent>,
) {
    let mut chars = sequence.chars();
    let single_cp = match (chars.next(), chars.next()) {
        (Some(ch), None) => Some(ch as u32),
        _ => None,
    };
    if let Some(cp) = single_cp
        && Some(cp) == *pending_kitty_cp
    {
        *pending_kitty_cp = None;
        return;
    }
    *pending_kitty_cp = parse_unmodified_kitty_printable_codepoint(&sequence);
    events.push(StdinEvent::Data(sequence));
}

fn extract_complete_sequences_into(
    buffer: &str,
    pending_kitty_cp: &mut Option<u32>,
    events: &mut Vec<StdinEvent>,
) -> usize {
    let mut pos = 0usize;

    while pos < buffer.len() {
        let remaining = &buffer[pos..];
        let bytes = remaining.as_bytes();

        if bytes[0] != 0x1b {
            let ch = remaining.chars().next().expect("non-empty UTF-8 slice");
            emit_single_char_into(ch, pending_kitty_cp, events);
            pos += ch.len_utf8();
            continue;
        }

        if remaining.len() == 1 {
            return pos;
        }

        match bytes[1] {
            b'[' => {
                // Old-style X10/normal mouse: ESC [ M + 3 chars
                if remaining.starts_with("\x1b[M") {
                    let mut chars = remaining.char_indices();
                    if let Some((end, ch)) = chars.nth(5) {
                        let seq_len = end + ch.len_utf8();
                        emit_data_sequence_into(
                            remaining[..seq_len].to_string(),
                            pending_kitty_cp,
                            events,
                        );
                        pos += seq_len;
                        continue;
                    }
                    return pos;
                }
                if remaining.len() < 3 {
                    return pos;
                }
                let mut found_end = None;
                let mut i = 2usize;
                while i < bytes.len() {
                    let b = bytes[i];
                    if (0x40..=0x7e).contains(&b) {
                        let payload = &remaining[2..=i];
                        if payload.starts_with('<') {
                            if is_complete_sgr_mouse_payload(payload) {
                                found_end = Some(i + 1);
                                break;
                            }
                            i += 1;
                            continue;
                        }
                        found_end = Some(i + 1);
                        break;
                    }
                    i += 1;
                }
                if let Some(seq_len) = found_end {
                    emit_data_sequence_into(
                        remaining[..seq_len].to_string(),
                        pending_kitty_cp,
                        events,
                    );
                    pos += seq_len;
                } else {
                    return pos;
                }
            }
            b']' | b'P' | b'_' => {
                let allow_bel = bytes[1] == b']';
                let terminal_reply = has_recognized_terminal_reply_header(remaining);
                match scan_control_string(remaining, allow_bel, terminal_reply) {
                    ControlScan::Complete(seq_len) => {
                        emit_data_sequence_into(
                            remaining[..seq_len].to_string(),
                            pending_kitty_cp,
                            events,
                        );
                        pos += seq_len;
                    }
                    ControlScan::Cancelled(advance) => {
                        pos += advance;
                    }
                    ControlScan::AbortedAtEsc(esc_offset) => {
                        pos += esc_offset;
                    }
                    ControlScan::Incomplete => {
                        return pos;
                    }
                }
            }
            b'O' => {
                // SS3: ESC O + 1 char
                let mut chars = remaining[2..].chars();
                if let Some(ch) = chars.next() {
                    let seq_len = 2 + ch.len_utf8();
                    emit_data_sequence_into(
                        remaining[..seq_len].to_string(),
                        pending_kitty_cp,
                        events,
                    );
                    pos += seq_len;
                } else {
                    return pos;
                }
            }
            _ => {
                let ch = remaining[1..].chars().next().expect("remaining len >= 2");
                let seq_len = 1 + ch.len_utf8();
                let candidate = &remaining[..seq_len];
                // WezTerm sends Escape press as raw `\x1b` followed immediately by Kitty CSI-u
                // release (`\x1b[27;...u`). When `\x1b\x1b` is followed by CSI/OSC/SS3/DCS/APC,
                // emit the first lone ESC and restart parsing at the second ESC.
                if candidate == "\x1b\x1b"
                    && matches!(bytes.get(seq_len), Some(b'[' | b']' | b'O' | b'P' | b'_'))
                {
                    emit_data_sequence_into(ESC_STR.to_string(), pending_kitty_cp, events);
                    pos += 1;
                } else {
                    emit_data_sequence_into(candidate.to_string(), pending_kitty_cp, events);
                    pos += seq_len;
                }
            }
        }
    }

    pos
}

fn find_bracketed_paste_end(haystack: &str, scan_start: usize) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let needle = BRACKETED_PASTE_END.as_bytes();
    let mut offset = scan_start.min(bytes.len());
    while let Some(rel) = memchr::memchr(0x1b, &bytes[offset..]) {
        let pos = offset + rel;
        if bytes[pos..].starts_with(needle) {
            return Some(pos);
        }
        offset = pos + 1;
    }
    None
}

/// Buffers raw terminal stdin chunks and emits complete escape sequences and bracketed pastes.
///
/// Uses an explicit [`Instant`] clock so both real event loops (`poll` + `next_deadline()`) and
/// unit tests are completely deterministic without timers or sleeps.
#[derive(Debug, Clone)]
pub struct StdinBuffer {
    config: StdinBufferConfig,
    utf8_pending: Vec<u8>,
    utf8_deadline: Option<Instant>,
    buffer: String,
    buffer_deadline: Option<Instant>,
    paste_mode: bool,
    paste_buffer: String,
    decode_scratch: String,
    search_scratch: String,
    pending_kitty_printable_codepoint: Option<u32>,
}

impl Default for StdinBuffer {
    fn default() -> Self {
        Self::new(StdinBufferConfig::default())
    }
}

impl StdinBuffer {
    pub fn new(config: StdinBufferConfig) -> Self {
        Self {
            config,
            utf8_pending: Vec::new(),
            utf8_deadline: None,
            buffer: String::new(),
            buffer_deadline: None,
            paste_mode: false,
            paste_buffer: String::new(),
            decode_scratch: String::new(),
            search_scratch: String::new(),
            pending_kitty_printable_codepoint: None,
        }
    }

    pub fn from_env(env: &impl EnvLookup) -> Self {
        Self::new(StdinBufferConfig::from_env(env))
    }

    pub fn config(&self) -> StdinBufferConfig {
        self.config
    }

    pub fn pending_buffer(&self) -> &str {
        &self.buffer
    }

    pub fn in_paste_mode(&self) -> bool {
        self.paste_mode
    }

    /// Earliest instant at which [`Self::flush_if_due`] should be invoked, or `None` when idle or
    /// waiting indefinitely on a recognized terminal reply header or bracketed paste end marker.
    pub fn next_deadline(&self) -> Option<Instant> {
        match (self.utf8_deadline, self.buffer_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Feed raw bytes from the OS TTY, handling chunked UTF-8 reassembly and legacy high-bit Meta.
    pub fn push_bytes(&mut self, bytes: &[u8], now: Instant) -> Vec<StdinEvent> {
        let mut events = Vec::new();
        if bytes.is_empty() && self.utf8_pending.is_empty() && self.buffer.is_empty() {
            self.emit_data_sequence(String::new(), &mut events);
            return events;
        }
        // Single legacy high-bit Meta byte that cannot start a valid UTF-8 sequence (e.g. 0x80..0xC1
        // or 0xF5..0xFF): convert immediately to `ESC + (byte - 128)`.
        if self.utf8_pending.is_empty()
            && bytes.len() == 1
            && bytes[0] > 127
            && !(0xC2..=0xF4).contains(&bytes[0])
        {
            let stack = [0x1b_u8, bytes[0] - 128];
            let s = std::str::from_utf8(&stack).expect("valid ASCII meta sequence");
            self.process_str_into(s, now, &mut events);
            return events;
        }

        if self.utf8_pending.is_empty()
            && let Ok(valid) = std::str::from_utf8(bytes)
        {
            self.utf8_deadline = None;
            if !valid.is_empty() {
                self.process_str_into(valid, now, &mut events);
            }
            return events;
        }

        self.utf8_pending.extend_from_slice(bytes);
        self.utf8_deadline = None;

        let mut decoded = std::mem::take(&mut self.decode_scratch);
        decoded.clear();
        loop {
            match std::str::from_utf8(&self.utf8_pending) {
                Ok(valid) => {
                    decoded.push_str(valid);
                    self.utf8_pending.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let prefix = std::str::from_utf8(&self.utf8_pending[..valid_up_to])
                            .expect("validated UTF-8 prefix");
                        decoded.push_str(prefix);
                        self.utf8_pending.drain(..valid_up_to);
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            if invalid_len == 1 && self.utf8_pending[0] > 127 {
                                let b = self.utf8_pending.remove(0);
                                decoded.push(ESC);
                                decoded.push((b - 128) as char);
                            } else {
                                self.utf8_pending.drain(..invalid_len);
                                decoded.push(char::REPLACEMENT_CHARACTER);
                            }
                        }
                        None => {
                            // Incomplete trailing UTF-8 sequence: wait briefly for continuation
                            // bytes before resolving a lone high byte as legacy Meta.
                            self.utf8_deadline = Some(now + self.config.escape_timeout);
                            break;
                        }
                    }
                }
            }
        }

        if !decoded.is_empty() {
            self.process_str_into(&decoded, now, &mut events);
        }
        decoded.clear();
        if decoded.capacity() <= MAX_RETAINED_SCRATCH_CAP {
            self.decode_scratch = decoded;
        }
        events
    }

    pub fn push_str(&mut self, data: &str, now: Instant) -> Vec<StdinEvent> {
        let mut events = Vec::new();
        self.process_str_into(data, now, &mut events);
        events
    }

    fn process_str_into(&mut self, data: &str, now: Instant, events: &mut Vec<StdinEvent>) {
        self.buffer_deadline = None;

        if data.is_empty() && self.buffer.is_empty() && !self.paste_mode {
            self.emit_data_sequence(String::new(), events);
            return;
        }

        if self.paste_mode {
            let prev_len = self.paste_buffer.len();
            self.paste_buffer.push_str(data);
            let scan_start = prev_len.saturating_sub(BRACKETED_PASTE_END.len() - 1);
            if let Some(end_idx) = find_bracketed_paste_end(&self.paste_buffer, scan_start) {
                self.finish_paste_at(end_idx, now, events);
            }
            return;
        }

        if self.buffer.is_empty() {
            if let Some(start_idx) = data.find(BRACKETED_PASTE_START) {
                if start_idx > 0 {
                    extract_complete_sequences_into(
                        &data[..start_idx],
                        &mut self.pending_kitty_printable_codepoint,
                        events,
                    );
                }
                self.pending_kitty_printable_codepoint = None;
                let after_start = &data[start_idx + BRACKETED_PASTE_START.len()..];
                self.paste_mode = true;
                self.paste_buffer.clear();
                self.paste_buffer.push_str(after_start);
                if let Some(end_idx) = find_bracketed_paste_end(&self.paste_buffer, 0) {
                    self.finish_paste_at(end_idx, now, events);
                }
                return;
            }
            let consumed = extract_complete_sequences_into(
                data,
                &mut self.pending_kitty_printable_codepoint,
                events,
            );
            if consumed < data.len() {
                self.buffer.push_str(&data[consumed..]);
            }
        } else {
            self.buffer.push_str(data);
            if let Some(start_idx) = self.buffer.find(BRACKETED_PASTE_START) {
                let mut buf = std::mem::take(&mut self.buffer);
                if start_idx > 0 {
                    extract_complete_sequences_into(
                        &buf[..start_idx],
                        &mut self.pending_kitty_printable_codepoint,
                        events,
                    );
                }
                self.pending_kitty_printable_codepoint = None;
                let after_start = &buf[start_idx + BRACKETED_PASTE_START.len()..];
                self.paste_mode = true;
                self.paste_buffer.clear();
                self.paste_buffer.push_str(after_start);
                buf.clear();
                if buf.capacity() <= MAX_RETAINED_SCRATCH_CAP {
                    self.buffer = buf;
                }
                if let Some(end_idx) = find_bracketed_paste_end(&self.paste_buffer, 0) {
                    self.finish_paste_at(end_idx, now, events);
                }
                return;
            }
            let mut buf = std::mem::take(&mut self.buffer);
            let consumed = extract_complete_sequences_into(
                &buf,
                &mut self.pending_kitty_printable_codepoint,
                events,
            );
            if consumed == buf.len() {
                buf.clear();
            } else if consumed > 0 {
                buf.drain(..consumed);
            }
            if buf.capacity() <= MAX_RETAINED_SCRATCH_CAP || !buf.is_empty() {
                self.buffer = buf;
            }
        }

        if !self.buffer.is_empty() {
            // Recognized terminal replies MUST wait indefinitely for their terminator so a late
            // BEL cannot be misread as Ctrl+G.
            if has_recognized_terminal_reply_header(&self.buffer) {
                self.buffer_deadline = None;
            } else {
                let timeout = if self.buffer == ESC_STR {
                    self.config.escape_timeout
                } else {
                    self.config.sequence_timeout
                };
                self.buffer_deadline = Some(now + timeout);
            }
        }
    }

    fn finish_paste_at(&mut self, end_idx: usize, now: Instant, events: &mut Vec<StdinEvent>) {
        self.search_scratch.clear();
        let rem_start = end_idx + BRACKETED_PASTE_END.len();
        if rem_start < self.paste_buffer.len() {
            self.search_scratch.push_str(&self.paste_buffer[rem_start..]);
        }
        let mut pasted = std::mem::take(&mut self.paste_buffer);
        pasted.truncate(end_idx);
        self.paste_mode = false;
        self.pending_kitty_printable_codepoint = None;
        events.push(StdinEvent::Paste(pasted));
        if !self.search_scratch.is_empty() {
            let mut remaining = std::mem::take(&mut self.search_scratch);
            self.process_str_into(&remaining, now, events);
            remaining.clear();
            if remaining.capacity() <= MAX_RETAINED_SCRATCH_CAP
                && self.search_scratch.capacity() < remaining.capacity()
            {
                self.search_scratch = remaining;
            }
        }
    }

    /// Flush any expired lone ESC, incomplete keyboard/mouse sequence, or timed-out high-bit byte.
    pub fn flush_if_due(&mut self, now: Instant) -> Vec<StdinEvent> {
        let mut events = Vec::new();
        if let Some(deadline) = self.utf8_deadline
            && now >= deadline
        {
            self.utf8_deadline = None;
            let pending = std::mem::take(&mut self.utf8_pending);
            let mut recovered = String::new();
            if pending.len() == 1 && pending[0] > 127 {
                recovered.push(ESC);
                recovered.push((pending[0] - 128) as char);
            } else {
                for b in pending {
                    if b > 127 {
                        recovered.push(ESC);
                        recovered.push((b - 128) as char);
                    } else {
                        recovered.push(b as char);
                    }
                }
            }
            if !recovered.is_empty() {
                self.process_str_into(&recovered, now, &mut events);
            }
        }

        if let Some(deadline) = self.buffer_deadline
            && now >= deadline
        {
            self.buffer_deadline = None;
            let flushed = self.flush_raw();
            for seq in flushed {
                if seq.len() > 2 && is_control_string(&seq) {
                    // Recover legacy Alt+`]`/`P`/`_` and reparse trailing batched input.
                    self.emit_data_sequence(seq[..2].to_string(), &mut events);
                    self.process_str_into(&seq[2..], now, &mut events);
                } else {
                    self.emit_data_sequence(seq, &mut events);
                }
            }
        }
        events
    }

    /// Force-flush the buffered sequence immediately (e.g. on shutdown).
    pub fn flush_raw(&mut self) -> Vec<String> {
        self.buffer_deadline = None;
        if self.buffer.is_empty() {
            return Vec::new();
        }
        self.pending_kitty_printable_codepoint = None;
        vec![std::mem::take(&mut self.buffer)]
    }

    pub fn clear(&mut self) {
        self.utf8_pending.clear();
        self.utf8_deadline = None;
        self.buffer.clear();
        self.buffer_deadline = None;
        self.paste_mode = false;
        self.paste_buffer.clear();
        self.decode_scratch.clear();
        self.search_scratch.clear();
        self.pending_kitty_printable_codepoint = None;
    }

    fn emit_data_sequence(&mut self, sequence: String, events: &mut Vec<StdinEvent>) {
        emit_data_sequence_into(sequence, &mut self.pending_kitty_printable_codepoint, events);
    }
}
