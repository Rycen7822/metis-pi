//! Coalescing frame pacer (120 FPS / 8.33ms) with an explicit immediate fast path for keystrokes.

use std::time::{Duration, Instant};

/// 120 FPS minimum frame interval (`1s / 120 ≈ 8.333334ms`).
pub const MIN_FRAME_INTERVAL: Duration = Duration::from_nanos(8_333_334);

/// Urgency of a due frame returned by [`FramePacer::take_due`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameUrgency {
    /// Normal redraw coalesced and rate-limited to `<= 120 FPS`.
    Coalesced,
    /// Immediate redraw (e.g. keyboard input) bypassing frame throttling.
    Immediate,
}

/// Coalesces redraw requests up to `120 FPS` while letting keyboard input bypass throttling.
#[derive(Debug, Clone)]
pub struct FramePacer {
    min_interval: Duration,
    last_emitted_at: Option<Instant>,
    pending_deadline: Option<Instant>,
    pending_immediate: bool,
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::new(MIN_FRAME_INTERVAL)
    }
}

impl FramePacer {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emitted_at: None,
            pending_deadline: None,
            pending_immediate: false,
        }
    }

    pub fn min_interval(&self) -> Duration {
        self.min_interval
    }

    pub fn is_pending(&self) -> bool {
        self.pending_deadline.is_some()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_deadline
    }

    /// Schedule a normal redraw, clamped to `last_emitted_at + min_interval` and coalesced with any
    /// earlier pending deadline.
    pub fn schedule(&mut self, now: Instant) {
        self.schedule_at(now);
    }

    /// Schedule a normal redraw after `delay`, clamped and coalesced.
    pub fn schedule_in(&mut self, now: Instant, delay: Duration) {
        let target = now.checked_add(delay).unwrap_or(now);
        self.schedule_at(target);
    }

    /// Explicit immediate fast path (for keyboard input) that bypasses the 120 FPS throttle.
    pub fn request_immediate(&mut self, now: Instant) {
        self.pending_immediate = true;
        self.pending_deadline = Some(match self.pending_deadline {
            Some(cur) => cur.min(now),
            None => now,
        });
    }

    /// If a frame is due at `now`, clear the pending flag, record emission, and return its urgency.
    pub fn take_due(&mut self, now: Instant) -> Option<FrameUrgency> {
        let deadline = self.pending_deadline?;
        if now < deadline {
            return None;
        }
        let urgency = if self.pending_immediate {
            FrameUrgency::Immediate
        } else {
            FrameUrgency::Coalesced
        };
        self.pending_deadline = None;
        self.pending_immediate = false;
        self.last_emitted_at = Some(now);
        Some(urgency)
    }

    /// Record a frame emitted outside `take_due` and clear any pending request.
    pub fn mark_emitted(&mut self, emitted_at: Instant) {
        self.pending_deadline = None;
        self.pending_immediate = false;
        self.last_emitted_at = Some(emitted_at);
    }

    /// Cancel any pending scheduled frame without updating `last_emitted_at`.
    pub fn cancel(&mut self) {
        self.pending_deadline = None;
        self.pending_immediate = false;
    }

    fn schedule_at(&mut self, requested: Instant) {
        if self.pending_immediate {
            // An immediate frame is already queued; do not downgrade it.
            return;
        }
        let clamped = self.clamp_deadline(requested);
        self.pending_deadline = Some(match self.pending_deadline {
            Some(cur) => cur.min(clamped),
            None => clamped,
        });
    }

    fn clamp_deadline(&self, requested: Instant) -> Instant {
        let Some(last) = self.last_emitted_at else {
            return requested;
        };
        let earliest = last.checked_add(self.min_interval).unwrap_or(last);
        requested.max(earliest)
    }
}
