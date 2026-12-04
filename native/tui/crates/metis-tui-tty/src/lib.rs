//! Thin platform TTY driver, ConPTY chunked writer, VT/Kitty input engine, and frame pacer.

pub mod frame_pacer;
pub mod keys;
pub mod mouse;
pub mod paste_burst;
pub mod platform;
pub mod protocol;
pub mod stdin_buffer;
pub mod writer;

use std::ffi::{OsStr, OsString};
use std::io;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use frame_pacer::FramePacer;
use keys::KeyContext;
use platform::{ModeFlags, ResumeOutcome, TerminalGuard, TerminalSize, TtyBackend, TtyError, TtyState};
use protocol::KeyboardProtocolNegotiator;
use stdin_buffer::{StdinBuffer, StdinEvent};
use writer::{
    CLEAR_SCREEN_HOME, CursorShape, DISABLE_AUTOWRAP, ENABLE_BRACKETED_PASTE, ENTER_ALT_SCREEN,
    EnvLookup, HIDE_CURSOR, ProgressState, TerminalWriter, format_osc_title, format_progress,
    mouse_enable_sequence,
};

/// Options for entering a managed fullscreen TUI session.
#[derive(Debug, Clone, Copy)]
pub struct SessionOptions {
    pub alt_screen: bool,
    pub mouse: bool,
    pub bracketed_paste: bool,
    pub negotiate_keyboard: bool,
    pub cursor_shape: Option<CursorShape>,
    pub drain_on_exit: Option<(Duration, Duration)>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            alt_screen: true,
            mouse: true,
            bracketed_paste: true,
            negotiate_keyboard: true,
            cursor_shape: Some(CursorShape::SteadyBar),
            drain_on_exit: Some((Duration::from_millis(200), Duration::from_millis(50))),
        }
    }
}

/// High-level TTY session uniting RAII guard, ConPTY writer, `StdinBuffer`, keyboard negotiation,
/// and 120 FPS `FramePacer`.
pub struct TtySession<B: TtyBackend> {
    guard: TerminalGuard<B>,
    writer: TerminalWriter,
    stdin_buffer: StdinBuffer,
    negotiator: KeyboardProtocolNegotiator,
    pacer: FramePacer,
    options: SessionOptions,
    is_windows_terminal: bool,
    mouse_enable_seq: &'static str,
}

impl<B: TtyBackend> TtySession<B> {
    pub fn new(backend: B, env: &impl EnvLookup, options: SessionOptions) -> Self {
        Self {
            guard: TerminalGuard::new(backend),
            writer: TerminalWriter::from_env(env),
            stdin_buffer: StdinBuffer::from_env(env),
            negotiator: KeyboardProtocolNegotiator::new(),
            pacer: FramePacer::default(),
            options,
            is_windows_terminal: keys::is_windows_terminal_session(env),
            mouse_enable_seq: mouse_enable_sequence(env),
        }
    }

    pub fn with_global_panic_restore(mut self) -> Self {
        self.guard = self.guard.with_global_panic_restore();
        self
    }

    pub fn state(&self) -> TtyState {
        self.guard.state()
    }

    pub fn key_context(&self) -> KeyContext {
        KeyContext::new(self.negotiator.kitty_active(), self.is_windows_terminal)
    }

    pub fn guard(&self) -> &TerminalGuard<B> {
        &self.guard
    }

    pub fn writer(&self) -> &TerminalWriter {
        &self.writer
    }

    pub fn stdin_buffer_mut(&mut self) -> &mut StdinBuffer {
        &mut self.stdin_buffer
    }

    pub fn negotiator(&self) -> &KeyboardProtocolNegotiator {
        &self.negotiator
    }

    pub fn pacer_mut(&mut self) -> &mut FramePacer {
        &mut self.pacer
    }

    pub fn size(&self) -> io::Result<TerminalSize> {
        self.guard.backend().size()
    }

    /// Acquire raw mode and enter configured terminal modes (alt-screen, mouse, paste, Kitty query).
    pub fn start(&mut self, env: &impl EnvLookup) -> Result<(), TtyError> {
        self.guard.acquire()?;
        self.apply_enter_modes(env)?;
        Ok(())
    }

    /// Render a frame wrapped in DEC 2026 sync output and split into ConPTY `<= 16 KiB` chunks.
    pub fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.guard.add_modes(ModeFlags::SYNC_OUTPUT);
        let res = self.writer.write_frame(frame, |chunk| self.guard.backend_mut().write_sync(chunk));
        self.guard.remove_modes(ModeFlags::SYNC_OUTPUT);
        res
    }

    /// Write raw terminal control bytes (e.g. CSI 16 t query, BEL, OSC 52, Kitty delete) directly.
    pub fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.guard.backend_mut().write_sync(bytes)
    }

    pub fn set_title(&mut self, title: &str) -> io::Result<()> {
        let seq = format_osc_title(title);
        self.guard.backend_mut().write_sync(seq.as_bytes())
    }

    pub fn set_progress(&mut self, state: ProgressState) -> io::Result<()> {
        if state == ProgressState::Clear {
            self.guard.remove_modes(ModeFlags::PROGRESS);
        } else {
            self.guard.add_modes(ModeFlags::PROGRESS);
        }
        let seq = format_progress(state);
        self.guard.backend_mut().write_sync(seq.as_bytes())
    }

    pub fn set_program_status(&mut self, status: writer::ProgramStatus) -> io::Result<()> {
        if let Some(seq) = self.negotiator.set_program_status(status) {
            self.guard.add_modes(ModeFlags::PROGRAM_STATUS);
            self.guard.backend_mut().write_sync(seq.as_bytes())?;
        }
        Ok(())
    }

    /// Process raw stdin bytes through `StdinBuffer` and keyboard protocol negotiation.
    pub fn feed_bytes(&mut self, bytes: &[u8], now: Instant) -> io::Result<Vec<StdinEvent>> {
        let raw_events = self.stdin_buffer.push_bytes(bytes, now);
        self.route_events(raw_events, now)
    }

    /// Flush expired `StdinBuffer` / negotiation fragment timeouts.
    pub fn tick_timeouts(&mut self, now: Instant) -> io::Result<Vec<StdinEvent>> {
        let flushed = self.stdin_buffer.flush_if_due(now);
        let mut out = self.route_events(flushed, now)?;
        let step = self.negotiator.flush_if_due(now);
        self.apply_negotiation_writes(&step.write_out)?;
        out.extend(step.forward.into_iter().map(StdinEvent::Data));
        Ok(out)
    }

    /// Earliest pending timeout across `StdinBuffer`, protocol negotiation, and `FramePacer`.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.stdin_buffer.next_deadline(),
            self.negotiator.next_deadline(),
            self.pacer.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Suspend (`SIGTSTP`) and re-enter configured terminal modes upon `SIGCONT`.
    pub fn suspend_and_resume(&mut self, env: &impl EnvLookup) -> Result<ResumeOutcome, TtyError> {
        self.stdin_buffer.clear();
        let res = self.guard.suspend_and_resume();
        // Teardown ran before yielding; sync negotiator state whether suspend succeeded or failed
        // so neither subsequent re-negotiation nor Drop/stop sees stale active flags.
        self.negotiator.reset_after_teardown();
        let outcome = res?;
        self.apply_enter_modes(env)?;
        Ok(outcome)
    }

    /// Lend the TTY to an external `$EDITOR` (strict argv, no shell) and re-enter modes afterward.
    pub fn run_editor_command(
        &mut self,
        env: &impl EnvLookup,
        program: &OsStr,
        args: &[OsString],
    ) -> Result<(ExitStatus, ResumeOutcome), TtyError> {
        self.stdin_buffer.clear();
        let res = self.guard.run_editor_command(program, args);
        self.negotiator.reset_after_teardown();
        let (status, outcome) = res?;
        self.apply_enter_modes(env)?;
        Ok((status, outcome))
    }

    /// Cleanly drain input (if configured) and synchronously restore all terminal modes.
    pub fn stop(&mut self) -> Result<(), TtyError> {
        let proto_stop = self.negotiator.stop_sequences();
        if !proto_stop.is_empty() {
            let _ = self.guard.backend_mut().write_sync(proto_stop.as_bytes());
            self.guard.remove_modes(
                ModeFlags::KITTY_KEYBOARD
                    .union(ModeFlags::MODIFY_OTHER_KEYS)
                    .union(ModeFlags::PROGRAM_STATUS),
            );
        }
        if let Some((max_wait, idle)) = self.options.drain_on_exit
            && self.guard.state() == TtyState::Acquired
        {
            let _ = self.guard.backend_mut().drain_input(max_wait, idle);
        }
        self.stdin_buffer.clear();
        self.guard.restore()
    }

    fn apply_enter_modes(&mut self, env: &impl EnvLookup) -> io::Result<()> {
        let mut init = String::new();
        let mut flags = ModeFlags::NONE;

        if self.options.alt_screen {
            init.push_str(ENTER_ALT_SCREEN);
            init.push_str(DISABLE_AUTOWRAP);
            flags = flags.union(ModeFlags::ALT_SCREEN).union(ModeFlags::AUTOWRAP_DISABLED);
        }
        if self.options.mouse {
            init.push_str(self.mouse_enable_seq);
            flags = flags.union(ModeFlags::MOUSE);
        }
        if self.options.alt_screen {
            init.push_str(CLEAR_SCREEN_HOME);
            init.push_str(HIDE_CURSOR);
            flags = flags.union(ModeFlags::CURSOR_HIDDEN);
        }
        if self.options.bracketed_paste {
            init.push_str(ENABLE_BRACKETED_PASTE);
            flags = flags.union(ModeFlags::BRACKETED_PASTE);
        }
        if let Some(shape) = self.options.cursor_shape {
            init.push_str(shape.as_sequence());
            if shape != CursorShape::Default {
                flags = flags.union(ModeFlags::CURSOR_SHAPE);
            }
        }
        if self.options.negotiate_keyboard {
            init.push_str(&self.negotiator.begin_negotiation(env));
            flags = flags.union(ModeFlags::KITTY_KEYBOARD);
        }

        self.guard.add_modes(flags);
        if !init.is_empty() {
            self.guard.backend_mut().write_sync(init.as_bytes())?;
        }
        Ok(())
    }

    fn route_events(&mut self, events: Vec<StdinEvent>, now: Instant) -> io::Result<Vec<StdinEvent>> {
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            match event {
                StdinEvent::Paste(content) => out.push(StdinEvent::Paste(content)),
                StdinEvent::Data(seq) => {
                    let step = self.negotiator.feed(&seq, now);
                    self.apply_negotiation_writes(&step.write_out)?;
                    out.extend(step.forward.into_iter().map(StdinEvent::Data));
                }
            }
        }
        Ok(out)
    }

    fn apply_negotiation_writes(&mut self, writes: &[String]) -> io::Result<()> {
        if self.negotiator.modify_other_keys_active() {
            self.guard.add_modes(ModeFlags::MODIFY_OTHER_KEYS);
        } else {
            self.guard.remove_modes(ModeFlags::MODIFY_OTHER_KEYS);
        }
        if self.negotiator.program_status_supported() {
            self.guard.add_modes(ModeFlags::PROGRAM_STATUS);
        }
        for seq in writes {
            self.guard.backend_mut().write_sync(seq.as_bytes())?;
        }
        Ok(())
    }
}
