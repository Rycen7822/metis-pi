//! Keyboard protocol negotiation (Kitty flags 7 + DA1 + modifyOtherKeys) & terminal reply parsers.

use std::time::{Duration, Instant};

use crate::writer::{EnvLookup, PROGRAM_STATUS_QUERY, ProgramStatus, ProgramStatusState, format_program_status};

pub const DESIRED_KITTY_KEYBOARD_FLAGS: u32 = 7;
pub const KITTY_KEYBOARD_PROTOCOL_QUERY: &str = "\x1b[>7u\x1b[?u";
pub const KITTY_KEYBOARD_PROTOCOL_POP: &str = "\x1b[<u";
pub const MODIFY_OTHER_KEYS_ENABLE: &str = "\x1b[>4;2m";
pub const MODIFY_OTHER_KEYS_DISABLE: &str = "\x1b[>4;0m";
pub const DEVICE_ATTRIBUTES_QUERY: &str = "\x1b[c";
pub const CELL_PIXEL_SIZE_QUERY: &str = "\x1b[16t";

const NEGOTIATION_FRAGMENT_TIMEOUT: Duration = Duration::from_millis(150);

/// RGB color parsed from OSC 10 / 11 / 4 terminal replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Target of an OSC color response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscColorTarget {
    Foreground,
    Background,
    Palette(u8),
}

/// Parsed OSC 10, 11, or 4 color response (`rgb` is `None` if reply payload was unparseable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OscColorResponse {
    pub target: OscColorTarget,
    pub rgb: Option<RgbColor>,
}

/// Terminal color scheme reported via `CSI ? 997 ; 1|2 n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalColorScheme {
    Dark,
    Light,
}

/// Terminal cell pixel dimensions reported via `CSI 6 ; height ; width t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellPixelSize {
    pub width_px: u32,
    pub height_px: u32,
}

/// Primary Device Attributes (`CSI ? <params> c`) reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAttributes {
    pub params: Vec<u32>,
}

/// Unified parsed terminal reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalReply {
    OscColor(OscColorResponse),
    ColorScheme(TerminalColorScheme),
    CellPixelSize(CellPixelSize),
    KittyFlags(u32),
    DeviceAttributes(DeviceAttributes),
    ProgramStatusSupported,
}

fn parse_osc_hex_channel(channel: &str) -> Option<u8> {
    if channel.is_empty() || channel.len() > 4 || !channel.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(channel, 16).ok()?;
    let max = (1u32 << (channel.len() * 4)) - 1;
    let scaled = ((val as f64 / max as f64) * 255.0).round() as u8;
    Some(scaled)
}

fn parse_osc_color_value(raw: &str) -> Option<RgbColor> {
    let val = raw.trim();
    if let Some(hex) = val.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(RgbColor { r, g, b });
        }
        if hex.len() == 12 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(RgbColor {
                r: parse_osc_hex_channel(&hex[0..4])?,
                g: parse_osc_hex_channel(&hex[4..8])?,
                b: parse_osc_hex_channel(&hex[8..12])?,
            });
        }
        return None;
    }

    let stripped = if val.len() >= 5 && val[..5].eq_ignore_ascii_case("rgba:") {
        &val[5..]
    } else if val.len() >= 4 && val[..4].eq_ignore_ascii_case("rgb:") {
        &val[4..]
    } else {
        val
    };
    let mut parts = stripped.split('/');
    let r = parse_osc_hex_channel(parts.next()?)?;
    let g = parse_osc_hex_channel(parts.next()?)?;
    let b = parse_osc_hex_channel(parts.next()?)?;
    Some(RgbColor { r, g, b })
}

fn strip_osc_terminator(data: &str) -> Option<&str> {
    data.strip_suffix('\x07').or_else(|| data.strip_suffix("\x1b\\"))
}

/// Parse an OSC 10, 11, or 4 color reply (`BEL` or `ST` terminated).
pub fn parse_osc_color_response(data: &str) -> Option<OscColorResponse> {
    let inner = strip_osc_terminator(data.strip_prefix("\x1b]")?)?;
    if inner.contains('\x07') || inner.contains('\x1b') {
        return None;
    }
    if let Some(val) = inner.strip_prefix("10;") {
        return Some(OscColorResponse { target: OscColorTarget::Foreground, rgb: parse_osc_color_value(val) });
    }
    if let Some(val) = inner.strip_prefix("11;") {
        return Some(OscColorResponse { target: OscColorTarget::Background, rgb: parse_osc_color_value(val) });
    }
    if let Some(rest) = inner.strip_prefix("4;") {
        let (idx_str, val) = rest.split_once(';')?;
        if idx_str.is_empty() || idx_str.len() > 3 || !idx_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let idx = idx_str.parse::<u16>().ok()?;
        let idx = u8::try_from(idx).ok()?;
        return Some(OscColorResponse {
            target: OscColorTarget::Palette(idx),
            rgb: parse_osc_color_value(val),
        });
    }
    None
}

/// Parse one or more concatenated `CSI ? 997 ; 1|2 n` dark/light mode reports.
pub fn parse_color_scheme_report(data: &str) -> Option<TerminalColorScheme> {
    if data.is_empty() {
        return None;
    }
    let mut rest = data;
    let mut last: Option<TerminalColorScheme> = None;
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix("\x1b[?997;1n") {
            last = Some(TerminalColorScheme::Dark);
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("\x1b[?997;2n") {
            last = Some(TerminalColorScheme::Light);
            rest = tail;
        } else {
            return None;
        }
    }
    last
}

/// Parse a `CSI 6 ; <height> ; <width> t` cell pixel size response.
pub fn parse_cell_size_response(data: &str) -> Option<CellPixelSize> {
    let inner = data.strip_prefix("\x1b[6;")?.strip_suffix('t')?;
    let (h_str, w_str) = inner.split_once(';')?;
    if h_str.is_empty()
        || w_str.is_empty()
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !w_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let height_px: u32 = h_str.parse().ok()?;
    let width_px: u32 = w_str.parse().ok()?;
    (height_px > 0 && width_px > 0).then_some(CellPixelSize { width_px, height_px })
}

/// Parse a Kitty keyboard flags query reply (`CSI ? <flags> u`).
pub fn parse_kitty_flags_response(data: &str) -> Option<u32> {
    let inner = data.strip_prefix("\x1b[?")?.strip_suffix('u')?;
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inner.parse::<u32>().ok()
}

/// Parse a Primary Device Attributes reply (`CSI ? <params> c`).
pub fn parse_device_attributes(data: &str) -> Option<DeviceAttributes> {
    let inner = data.strip_prefix("\x1b[?")?.strip_suffix('c')?;
    if !inner.bytes().all(|b| b.is_ascii_digit() || b == b';') {
        return None;
    }
    let params = if inner.is_empty() {
        Vec::new()
    } else {
        inner.split(';').filter_map(|p| p.parse::<u32>().ok()).collect()
    };
    Some(DeviceAttributes { params })
}

/// Returns `true` when `data` is an OSC 7501 program-status support reply.
pub fn is_program_status_reply(data: &str) -> bool {
    let Some(rest) = data.strip_prefix("\x1b]7501;?") else {
        return false;
    };
    let Some(inner) = strip_osc_terminator(rest) else {
        return false;
    };
    !inner.contains('\x07') && !inner.contains('\x1b')
}

/// Try parsing any recognized terminal reply.
pub fn parse_terminal_reply(data: &str) -> Option<TerminalReply> {
    if let Some(color) = parse_osc_color_response(data) {
        return Some(TerminalReply::OscColor(color));
    }
    if let Some(scheme) = parse_color_scheme_report(data) {
        return Some(TerminalReply::ColorScheme(scheme));
    }
    if let Some(cell) = parse_cell_size_response(data) {
        return Some(TerminalReply::CellPixelSize(cell));
    }
    if let Some(flags) = parse_kitty_flags_response(data) {
        return Some(TerminalReply::KittyFlags(flags));
    }
    if let Some(da1) = parse_device_attributes(data) {
        return Some(TerminalReply::DeviceAttributes(da1));
    }
    if is_program_status_reply(data) {
        return Some(TerminalReply::ProgramStatusSupported);
    }
    None
}

fn is_negotiation_prefix(seq: &str) -> bool {
    if seq == "\x1b[" {
        return true;
    }
    let Some(rest) = seq.strip_prefix("\x1b[?") else {
        return false;
    };
    rest.bytes().all(|b| b.is_ascii_digit() || b == b';')
}

/// Output produced by [`KeyboardProtocolNegotiator`] for each incoming sequence or timeout check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NegotiationStep {
    /// Non-negotiation sequences that should be forwarded to normal input handling.
    pub forward: Vec<String>,
    /// Control sequences the caller must write to the terminal (e.g. modifyOtherKeys enable/disable
    /// or deferred OSC 7501 program status).
    pub write_out: Vec<String>,
}

/// State machine coordinating Kitty keyboard protocol (`flags=7`), OSC 7501 program status probe,
/// DA1 sentinel tracking across restarts, and `modifyOtherKeys` level 2 fallback.
#[derive(Debug, Clone, Default)]
pub struct KeyboardProtocolNegotiator {
    kitty_active: bool,
    modify_other_keys_active: bool,
    keyboard_protocol_pushed: bool,
    pending_da1: usize,
    fragment_buffer: String,
    fragment_deadline: Option<Instant>,
    program_status: Option<ProgramStatus>,
    program_status_supported: bool,
    program_status_query_pending: bool,
}

impl KeyboardProtocolNegotiator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn kitty_active(&self) -> bool {
        self.kitty_active
    }

    pub fn modify_other_keys_active(&self) -> bool {
        self.modify_other_keys_active
    }

    pub fn keyboard_protocol_pushed(&self) -> bool {
        self.keyboard_protocol_pushed
    }

    pub fn program_status_supported(&self) -> bool {
        self.program_status_supported
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.fragment_deadline
    }

    /// Begin startup/restart negotiation and return the query bytes to write to the terminal.
    pub fn begin_negotiation(&mut self, env: &impl EnvLookup) -> String {
        self.keyboard_protocol_pushed = true;
        self.pending_da1 += 1;
        self.clear_fragment();

        let override_val = env.get("PI_PROGRAM_STATUS");
        self.program_status_supported = override_val.as_deref() == Some("1");
        self.program_status_query_pending =
            !matches!(override_val.as_deref(), Some("1") | Some("0"));

        let mut query = String::with_capacity(48);
        query.push_str(KITTY_KEYBOARD_PROTOCOL_QUERY);
        if self.program_status_query_pending {
            query.push_str(PROGRAM_STATUS_QUERY);
        }
        query.push_str(DEVICE_ATTRIBUTES_QUERY);
        if self.program_status_supported
            && let Some(status) = &self.program_status
        {
            query.push_str(&format_program_status(status));
        }
        query
    }

    /// Record latest program status; returns the OSC 7501 sequence to emit if support is confirmed.
    pub fn set_program_status(&mut self, status: ProgramStatus) -> Option<String> {
        let seq = self.program_status_supported.then(|| format_program_status(&status));
        self.program_status = if status.state == ProgramStatusState::Clear { None } else { Some(status) };
        seq
    }

    /// Feed a single sequence emitted by [`crate::stdin_buffer::StdinBuffer`].
    pub fn feed(&mut self, sequence: &str, now: Instant) -> NegotiationStep {
        let mut step = NegotiationStep::default();

        if is_program_status_reply(sequence) {
            if self.program_status_query_pending {
                self.program_status_query_pending = false;
                self.program_status_supported = true;
                if let Some(status) = &self.program_status {
                    step.write_out.push(format_program_status(status));
                }
            }
            return step;
        }

        // Try completing a buffered split negotiation fragment first.
        if !self.fragment_buffer.is_empty() {
            let combined = format!("{}{sequence}", self.fragment_buffer);
            if let Some(flags) = parse_kitty_flags_response(&combined) {
                self.clear_fragment();
                self.apply_kitty_flags(flags, &mut step);
                return step;
            }
            if parse_device_attributes(&combined).is_some() {
                self.clear_fragment();
                if !self.apply_da1(&mut step) {
                    step.forward.push(combined);
                }
                return step;
            }
            if is_negotiation_prefix(&combined) {
                self.fragment_buffer = combined;
                self.fragment_deadline = Some(now + NEGOTIATION_FRAGMENT_TIMEOUT);
                return step;
            }
            // Buffered fragment was not a negotiation reply; replay it ahead of current input.
            let prev = std::mem::take(&mut self.fragment_buffer);
            self.fragment_deadline = None;
            step.forward.push(prev);
        }

        if let Some(flags) = parse_kitty_flags_response(sequence) {
            self.apply_kitty_flags(flags, &mut step);
            return step;
        }
        if parse_device_attributes(sequence).is_some() {
            if !self.apply_da1(&mut step) {
                step.forward.push(sequence.to_string());
            }
            return step;
        }
        if is_negotiation_prefix(sequence) {
            self.fragment_buffer = sequence.to_string();
            self.fragment_deadline = Some(now + NEGOTIATION_FRAGMENT_TIMEOUT);
            return step;
        }

        step.forward.push(sequence.to_string());
        step
    }

    /// Replay a buffered fragment as normal input if its 150ms assembly timeout has elapsed.
    pub fn flush_if_due(&mut self, now: Instant) -> NegotiationStep {
        let mut step = NegotiationStep::default();
        if let Some(deadline) = self.fragment_deadline
            && now >= deadline
        {
            self.fragment_deadline = None;
            if !self.fragment_buffer.is_empty() {
                step.forward.push(std::mem::take(&mut self.fragment_buffer));
            }
        }
        step
    }

    /// Reset active protocol flags after an external teardown (such as suspend or `$EDITOR` lend)
    /// already wrote `\x1b[<u`, `\x1b[>4;0m`, and OSC 7501 clear. Preserves `pending_da1` and the
    /// latest `program_status` so restart negotiation handles stale DA1 replies and re-reports
    /// status once re-confirmed.
    pub fn reset_after_teardown(&mut self) {
        self.kitty_active = false;
        self.modify_other_keys_active = false;
        self.keyboard_protocol_pushed = false;
        self.program_status_supported = false;
        self.program_status_query_pending = false;
        self.clear_fragment();
    }

    /// Build protocol teardown sequences (pop Kitty stack, disable modifyOtherKeys, clear OSC 7501).
    pub fn stop_sequences(&mut self) -> String {
        let mut out = String::new();
        if self.program_status_supported && self.program_status.is_some() {
            out.push_str(&format_program_status(&ProgramStatus {
                state: ProgramStatusState::Clear,
                app: None,
                kind: None,
                message: None,
            }));
        }
        self.program_status_supported = false;
        self.program_status_query_pending = false;
        self.clear_fragment();

        if self.keyboard_protocol_pushed || self.kitty_active {
            out.push_str(KITTY_KEYBOARD_PROTOCOL_POP);
            self.keyboard_protocol_pushed = false;
            self.kitty_active = false;
        }
        if self.modify_other_keys_active {
            out.push_str(MODIFY_OTHER_KEYS_DISABLE);
            self.modify_other_keys_active = false;
        }
        out
    }

    fn apply_kitty_flags(&mut self, flags: u32, step: &mut NegotiationStep) {
        if flags != 0 {
            if self.modify_other_keys_active {
                self.modify_other_keys_active = false;
                step.write_out.push(MODIFY_OTHER_KEYS_DISABLE.to_string());
            }
            self.kitty_active = true;
        } else {
            self.enable_modify_other_keys(step);
        }
    }

    /// Returns `true` if this DA1 belonged to our negotiation sentinel (and was consumed).
    fn apply_da1(&mut self, step: &mut NegotiationStep) -> bool {
        if self.pending_da1 == 0 {
            return false;
        }
        self.pending_da1 -= 1;
        if self.pending_da1 == 0 {
            self.program_status_query_pending = false;
        }
        if !self.kitty_active {
            self.enable_modify_other_keys(step);
        }
        true
    }

    fn enable_modify_other_keys(&mut self, step: &mut NegotiationStep) {
        if !self.kitty_active && !self.modify_other_keys_active {
            self.modify_other_keys_active = true;
            step.write_out.push(MODIFY_OTHER_KEYS_ENABLE.to_string());
        }
    }

    fn clear_fragment(&mut self) {
        self.fragment_buffer.clear();
        self.fragment_deadline = None;
    }
}
