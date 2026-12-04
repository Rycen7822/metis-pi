//! Paste-burst detection for terminals without bracketed paste (ported from Codex `paste_burst.rs`).
//!
//! ASCII input briefly holds the first fast char to suppress flicker before a burst is classified,
//! while non-ASCII / CJK IME input uses [`PasteBurst::on_plain_char_no_hold`] so the first character
//! is NEVER held.

use std::time::{Duration, Instant};

pub const PASTE_BURST_MIN_CHARS: u16 = 3;
pub const PASTE_ENTER_SUPPRESS_WINDOW: Duration = Duration::from_millis(120);
pub const PASTE_BURST_CHAR_INTERVAL: Duration = Duration::from_millis(8);

#[cfg(not(windows))]
pub const PASTE_BURST_ACTIVE_IDLE_TIMEOUT: Duration = Duration::from_millis(8);
#[cfg(windows)]
pub const PASTE_BURST_ACTIVE_IDLE_TIMEOUT: Duration = Duration::from_millis(60);

/// Decision returned when classifying a plain character against burst heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharDecision {
    /// Start buffering and retroactively capture `retro_chars` already-inserted characters.
    BeginBuffer { retro_chars: u16 },
    /// Currently buffering a burst; append this character to the burst buffer.
    BufferAppend,
    /// Hold the first fast ASCII character briefly to avoid rendering flicker.
    RetainFirstChar,
    /// Begin buffering using the previously retained first character (already placed in buffer).
    BeginBufferFromPending,
}

/// Byte offset and text slice retroactively pulled from the input buffer into the paste burst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetroGrab {
    pub start_byte: usize,
    pub grabbed: String,
}

/// Output of [`PasteBurst::flush_if_due`] or [`PasteBurst::flush_pending`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushResult {
    Paste(String),
    Typed(char),
    None,
}

/// Pure paste-burst state machine with non-blocking CJK/IME support.
#[derive(Debug, Clone, Default)]
pub struct PasteBurst {
    last_plain_char_time: Option<Instant>,
    consecutive_plain_char_burst: u16,
    burst_window_until: Option<Instant>,
    buffer: String,
    active: bool,
    pending_first_char: Option<(char, Instant)>,
}

impl PasteBurst {
    pub fn new() -> Self {
        Self::default()
    }

    /// Delay past [`PASTE_BURST_CHAR_INTERVAL`] to reliably flush a held first char.
    pub fn recommended_flush_delay() -> Duration {
        PASTE_BURST_CHAR_INTERVAL + Duration::from_millis(1)
    }

    /// Delay past [`PASTE_BURST_ACTIVE_IDLE_TIMEOUT`] to reliably flush an active burst buffer.
    pub fn recommended_active_flush_delay() -> Duration {
        PASTE_BURST_ACTIVE_IDLE_TIMEOUT + Duration::from_millis(1)
    }

    /// Safe dispatcher: routes ASCII characters through [`Self::on_plain_char`] and non-ASCII /
    /// CJK IME characters through [`Self::on_plain_char_no_hold`] so IME input is never held.
    pub fn on_char(&mut self, ch: char, now: Instant) -> Option<CharDecision> {
        if ch.is_ascii() {
            Some(self.on_plain_char(ch, now))
        } else {
            self.on_plain_char_no_hold(now)
        }
    }

    /// Classify an ASCII plain character (may hold the first char briefly for flicker suppression).
    pub fn on_plain_char(&mut self, ch: char, now: Instant) -> CharDecision {
        self.note_plain_char(now);

        if self.active {
            self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
            return CharDecision::BufferAppend;
        }

        if let Some((held, held_at)) = self.pending_first_char
            && now.duration_since(held_at) <= PASTE_BURST_CHAR_INTERVAL
        {
            self.active = true;
            let _ = self.pending_first_char.take();
            self.buffer.push(held);
            self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
            return CharDecision::BeginBufferFromPending;
        }

        if self.consecutive_plain_char_burst >= PASTE_BURST_MIN_CHARS {
            return CharDecision::BeginBuffer {
                retro_chars: self.consecutive_plain_char_burst.saturating_sub(1),
            };
        }

        self.pending_first_char = Some((ch, now));
        CharDecision::RetainFirstChar
    }

    /// Classify a non-ASCII / CJK IME plain character without EVER holding the first character.
    ///
    /// Returns only `None`, `Some(CharDecision::BufferAppend)`, or `Some(CharDecision::BeginBuffer)`.
    pub fn on_plain_char_no_hold(&mut self, now: Instant) -> Option<CharDecision> {
        self.note_plain_char(now);

        if self.active {
            self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
            return Some(CharDecision::BufferAppend);
        }

        if self.consecutive_plain_char_burst >= PASTE_BURST_MIN_CHARS {
            return Some(CharDecision::BeginBuffer {
                retro_chars: self.consecutive_plain_char_burst.saturating_sub(1),
            });
        }

        None
    }

    fn note_plain_char(&mut self, now: Instant) {
        self.consecutive_plain_char_burst = self.recent_plain_char_count(now).saturating_add(1);
        self.last_plain_char_time = Some(now);
    }

    /// Flush buffered burst or held first char when elapsed time strictly exceeds the timeout (`>`).
    pub fn flush_if_due(&mut self, now: Instant) -> FlushResult {
        let timeout = if self.is_active_internal() {
            PASTE_BURST_ACTIVE_IDLE_TIMEOUT
        } else {
            PASTE_BURST_CHAR_INTERVAL
        };
        let timed_out = self.last_plain_char_time.is_some_and(|t| now.duration_since(t) > timeout);
        if timed_out { self.flush_pending() } else { FlushResult::None }
    }

    /// Flush immediately while preserving the typed-char vs. paste distinction.
    pub fn flush_pending(&mut self) -> FlushResult {
        if self.is_active_internal() {
            self.active = false;
            self.last_plain_char_time = None;
            self.consecutive_plain_char_burst = 0;
            FlushResult::Paste(std::mem::take(&mut self.buffer))
        } else if let Some((ch, _)) = self.pending_first_char.take() {
            FlushResult::Typed(ch)
        } else {
            FlushResult::None
        }
    }

    /// Accumulate `\n` or `\t` into an active burst (promoting any held first char first).
    pub fn append_control_char_if_active(&mut self, ch: char, now: Instant) -> bool {
        if !self.is_active() {
            return false;
        }
        if let Some((held, _)) = self.pending_first_char.take() {
            self.buffer.push(held);
        }
        self.active = true;
        self.buffer.push(ch);
        self.last_plain_char_time = Some(now);
        self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
        true
    }

    /// Returns `true` if Enter should insert a newline rather than submit.
    pub fn newline_should_insert_instead_of_submit(&self, now: Instant) -> bool {
        self.is_active() || self.in_burst_window(now)
    }

    pub fn in_burst_window(&self, now: Instant) -> bool {
        self.burst_window_until.is_some_and(|until| now <= until)
    }

    pub fn direct_insert_newline_should_insert(&self, now: Instant) -> bool {
        self.newline_should_insert_instead_of_submit(now) || self.recent_plain_char_count(now) > 0
    }

    pub fn recent_plain_char_count(&self, now: Instant) -> u16 {
        if self.last_plain_char_time.is_some_and(|t| now.duration_since(t) <= PASTE_BURST_CHAR_INTERVAL) {
            self.consecutive_plain_char_burst
        } else {
            0
        }
    }

    pub fn handoff_deadline(&self) -> Option<Instant> {
        let interval = if self.is_active_internal() {
            PASTE_BURST_ACTIVE_IDLE_TIMEOUT
        } else {
            PASTE_BURST_CHAR_INTERVAL
        };
        self.last_plain_char_time.map(|t| t + interval).max(self.burst_window_until)
    }

    pub fn extend_window(&mut self, now: Instant) {
        self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
    }

    pub fn begin_with_retro_grabbed(&mut self, grabbed: String, now: Instant) {
        if !grabbed.is_empty() {
            self.buffer.push_str(&grabbed);
        }
        self.active = true;
        self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
    }

    pub fn append_char_to_buffer(&mut self, ch: char, now: Instant) {
        self.buffer.push(ch);
        self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
    }

    pub fn try_append_char_if_active(&mut self, ch: char, now: Instant) -> bool {
        if self.is_active_internal() {
            self.append_char_to_buffer(ch, now);
            true
        } else {
            false
        }
    }

    /// Retroactively capture recent chars before cursor if the prefix looks paste-like
    /// (contains whitespace or length `>= 16` chars).
    pub fn decide_begin_buffer(
        &mut self,
        now: Instant,
        before: &str,
        retro_chars: usize,
    ) -> Option<RetroGrab> {
        let start_byte = retro_start_index(before, retro_chars);
        let grabbed = before[start_byte..].to_string();
        let looks_pastey = grabbed.chars().any(char::is_whitespace) || grabbed.chars().count() >= 16;
        if looks_pastey {
            self.begin_with_retro_grabbed(grabbed.clone(), now);
            Some(RetroGrab { start_byte, grabbed })
        } else {
            None
        }
    }

    /// Flush buffered burst or pending first char immediately before applying modified/non-char input.
    pub fn flush_before_modified_input(&mut self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        self.active = false;
        let mut out = std::mem::take(&mut self.buffer);
        if let Some((ch, _)) = self.pending_first_char.take() {
            out.push(ch);
        }
        Some(out)
    }

    /// Clear timing/classification window after non-character input.
    pub fn clear_window_after_non_char(&mut self) {
        self.consecutive_plain_char_burst = 0;
        self.last_plain_char_time = None;
        self.burst_window_until = None;
        self.active = false;
        self.pending_first_char = None;
    }

    pub fn is_active(&self) -> bool {
        self.is_active_internal() || self.pending_first_char.is_some()
    }

    fn is_active_internal(&self) -> bool {
        self.active || !self.buffer.is_empty()
    }

    pub fn clear_after_explicit_paste(&mut self) {
        self.last_plain_char_time = None;
        self.consecutive_plain_char_burst = 0;
        self.burst_window_until = None;
        self.active = false;
        self.buffer.clear();
        self.pending_first_char = None;
    }
}

/// Compute the UTF-8 byte index `retro_chars` characters before the end of `before`.
pub fn retro_start_index(before: &str, retro_chars: usize) -> usize {
    if retro_chars == 0 {
        return before.len();
    }
    before
        .char_indices()
        .rev()
        .nth(retro_chars.saturating_sub(1))
        .map_or(0, |(idx, _)| idx)
}
