//! SGR & legacy X10 mouse event parsing plus velocity-based wheel scroll acceleration.

use crate::writer::EnvLookup;

pub const ALT_WHEEL_SCROLL_MULTIPLIER: u32 = 5;

const BURST_GAP_MS: f64 = 5.0;
const GESTURE_GAP_MS: f64 = 200.0;
const REFERENCE_GAP_MS: f64 = 100.0;
const MAX_AUTO_LINES: f64 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Drag,
    Move,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MouseModifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// Normalized cell-based mouse event with 0-based coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub action: MouseAction,
    pub button: MouseButton,
    pub x: u16,
    pub y: u16,
    pub modifiers: MouseModifiers,
    pub raw_button: u16,
}

fn decode_button(raw_btn: u16) -> MouseButton {
    match raw_btn & 3 {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        _ => MouseButton::None,
    }
}

fn decode_modifiers(raw_btn: u16) -> MouseModifiers {
    MouseModifiers {
        shift: (raw_btn & 4) != 0,
        alt: (raw_btn & 8) != 0,
        ctrl: (raw_btn & 16) != 0,
    }
}

fn build_mouse_event(raw_btn: u16, x: u16, y: u16, release: bool) -> MouseEvent {
    let modifiers = decode_modifiers(raw_btn);
    if (raw_btn & 64) != 0 {
        let action = match raw_btn & 3 {
            0 => MouseAction::WheelUp,
            1 => MouseAction::WheelDown,
            2 => MouseAction::WheelLeft,
            _ => MouseAction::WheelRight,
        };
        return MouseEvent {
            action,
            button: MouseButton::None,
            x,
            y,
            modifiers,
            raw_button: raw_btn,
        };
    }
    let button = decode_button(raw_btn);
    let is_motion = (raw_btn & 32) != 0;
    let action = if release {
        MouseAction::Release
    } else if is_motion {
        if button == MouseButton::None {
            MouseAction::Move
        } else {
            MouseAction::Drag
        }
    } else {
        MouseAction::Press
    };
    MouseEvent { action, button, x, y, modifiers, raw_button: raw_btn }
}

/// Parse an SGR mouse sequence (`\x1b[<button;x;y[Mm]`). Coordinates are normalized to 0-based.
pub fn parse_sgr_mouse(data: &str) -> Option<MouseEvent> {
    let body = data.strip_prefix("\x1b[<")?;
    let last = *body.as_bytes().last()?;
    let release = match last {
        b'M' => false,
        b'm' => true,
        _ => return None,
    };
    let coords = &body[..body.len() - 1];
    let mut parts = coords.split(';');
    let btn_s = parts.next()?;
    let x_s = parts.next()?;
    let y_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if btn_s.is_empty()
        || x_s.is_empty()
        || y_s.is_empty()
        || !btn_s.bytes().all(|b| b.is_ascii_digit())
        || !x_s.bytes().all(|b| b.is_ascii_digit())
        || !y_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let raw_btn = btn_s.parse::<u16>().ok()?;
    let x = x_s.parse::<u16>().ok()?.saturating_sub(1);
    let y = y_s.parse::<u16>().ok()?.saturating_sub(1);
    Some(build_mouse_event(raw_btn, x, y, release))
}

/// Parse a legacy X10/normal mouse sequence (`\x1b[M` followed by 3 chars).
pub fn parse_legacy_mouse(data: &str) -> Option<MouseEvent> {
    let rest = data.strip_prefix("\x1b[M")?;
    let mut chars = rest.chars();
    let cb = chars.next()?;
    let cx = chars.next()?;
    let cy = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let raw_btn = (cb as u32).checked_sub(32)? as u16;
    let x = (cx as u32).saturating_sub(33) as u16;
    let y = (cy as u32).saturating_sub(33) as u16;
    let release = (raw_btn & 64) == 0 && (raw_btn & 32) == 0 && (raw_btn & 3) == 3;
    Some(build_mouse_event(raw_btn, x, y, release))
}

/// Parse either an SGR or legacy X10/normal mouse sequence.
pub fn parse_mouse_event(data: &str) -> Option<MouseEvent> {
    parse_sgr_mouse(data).or_else(|| parse_legacy_mouse(data))
}

/// Returns `true` when `data` is a syntactically valid SGR or legacy mouse sequence.
pub fn is_mouse_sequence(data: &str) -> bool {
    parse_mouse_event(data).is_some()
}

/// Scroll step policy for [`WheelScrollAccelerator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelScrollLines {
    Auto,
    Fixed(u32),
}

/// Returns `true` on local macOS terminals where the OS already accelerates trackpad/wheel events.
pub fn terminal_accelerates_wheel(env: &impl EnvLookup) -> bool {
    let is_ssh = env.get("SSH_CONNECTION").is_some()
        || env.get("SSH_CLIENT").is_some()
        || env.get("SSH_TTY").is_some();
    cfg!(target_os = "macos") && !is_ssh
}

/// Velocity-sensitive mouse wheel accelerator ported from `pi-tui`'s `WheelScrollAccelerator`.
#[derive(Debug, Clone)]
pub struct WheelScrollAccelerator {
    lines: WheelScrollLines,
    accelerate: bool,
    last_time_ms: f64,
    last_direction: i8,
    average_gap_ms: Option<f64>,
    carry: f64,
}

impl Default for WheelScrollAccelerator {
    fn default() -> Self {
        Self::new(WheelScrollLines::Auto, true)
    }
}

impl WheelScrollAccelerator {
    pub fn new(lines: WheelScrollLines, accelerate: bool) -> Self {
        Self {
            lines,
            accelerate,
            last_time_ms: f64::NEG_INFINITY,
            last_direction: 0,
            average_gap_ms: None,
            carry: 0.0,
        }
    }

    pub fn from_env(lines: WheelScrollLines, env: &impl EnvLookup) -> Self {
        Self::new(lines, !terminal_accelerates_wheel(env))
    }

    pub fn set_lines(&mut self, lines: WheelScrollLines) {
        self.lines = lines;
        self.reset();
    }

    pub fn reset(&mut self) {
        self.last_time_ms = f64::NEG_INFINITY;
        self.last_direction = 0;
        self.average_gap_ms = None;
        self.carry = 0.0;
    }

    /// Compute positive line count for a wheel event in `direction` (`-1` up, `+1` down) at `now_ms`.
    pub fn next(&mut self, direction: i8, now_ms: f64) -> u32 {
        match self.lines {
            WheelScrollLines::Fixed(n) => return n.max(1),
            WheelScrollLines::Auto => {}
        }
        if !self.accelerate {
            return 1;
        }
        let gap = now_ms - self.last_time_ms;
        let same_gesture = direction == self.last_direction && gap <= GESTURE_GAP_MS;
        self.last_time_ms = now_ms;
        self.last_direction = direction;

        if !same_gesture {
            self.average_gap_ms = None;
            self.carry = 0.0;
            return 1;
        }
        if gap < BURST_GAP_MS {
            return 1;
        }

        let avg = match self.average_gap_ms {
            None => gap,
            Some(prev) => (prev + gap) / 2.0,
        };
        self.average_gap_ms = Some(avg);

        let lines = (REFERENCE_GAP_MS / avg).clamp(1.0, MAX_AUTO_LINES) + self.carry;
        let whole = lines.floor();
        self.carry = lines - whole;
        whole as u32
    }

    /// Compute signed wheel delta (including `Alt` multiplier) for a vertical wheel [`MouseEvent`].
    pub fn signed_delta(&mut self, event: &MouseEvent, now_ms: f64) -> Option<i32> {
        let dir: i8 = match event.action {
            MouseAction::WheelUp => -1,
            MouseAction::WheelDown => 1,
            _ => return None,
        };
        let base = self.next(dir, now_ms);
        let scaled = if event.modifiers.alt {
            base.saturating_mul(ALT_WHEEL_SCROLL_MULTIPLIER)
        } else {
            base
        };
        Some(i32::from(dir) * (scaled as i32))
    }
}
