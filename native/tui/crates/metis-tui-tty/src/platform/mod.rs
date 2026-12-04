//! Thin platform TTY backend, lifecycle state machine, and synchronous RAII teardown.

use std::ffi::{OsStr, OsString};
use std::io;
use std::process::{Command, ExitStatus};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

/// Terminal dimensions in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

/// Lifecycle state of a managed TTY session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtyState {
    Normal,
    Acquired,
    Lent,
    Suspended,
    Restored,
}

/// Bitmask of active terminal modes used to synthesize an exact, zero-allocation teardown sequence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModeFlags(u32);

impl ModeFlags {
    pub const NONE: Self = Self(0);
    pub const SYNC_OUTPUT: Self = Self(1 << 0);
    pub const MOUSE: Self = Self(1 << 1);
    pub const AUTOWRAP_DISABLED: Self = Self(1 << 2);
    pub const PROGRESS: Self = Self(1 << 3);
    pub const PROGRAM_STATUS: Self = Self(1 << 4);
    pub const BRACKETED_PASTE: Self = Self(1 << 5);
    pub const KITTY_KEYBOARD: Self = Self(1 << 6);
    pub const MODIFY_OTHER_KEYS: Self = Self(1 << 7);
    pub const CURSOR_SHAPE: Self = Self(1 << 8);
    pub const ALT_SCREEN: Self = Self(1 << 9);
    pub const CURSOR_HIDDEN: Self = Self(1 << 10);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// Result returned when returning from suspend (`SIGCONT`) or an external `$EDITOR` lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeOutcome {
    pub needs_full_redraw: bool,
    pub size: TerminalSize,
}

/// Error returned on invalid [`TtyState`] transitions or OS TTY operations.
#[derive(Debug)]
pub enum TtyError {
    InvalidTransition { from: TtyState, action: &'static str },
    Io(io::Error),
}

impl std::fmt::Display for TtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTransition { from, action } => {
                write!(f, "invalid TTY transition: cannot {action} from state {from:?}")
            }
            Self::Io(err) => write!(f, "TTY I/O error: {err}"),
        }
    }
}

impl std::error::Error for TtyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidTransition { .. } => None,
        }
    }
}

impl From<io::Error> for TtyError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Format the ordered teardown escape sequence into a stack buffer with zero heap allocation.
///
/// Order preserves Kitty's per-screen keyboard stack invariant: Kitty flags are popped (`\x1b[<u`)
/// before exiting the alternate screen (`\x1b[?1049l`).
pub fn format_teardown_sequence(flags: ModeFlags, buf: &mut [u8; 256]) -> &[u8] {
    let mut len = 0usize;
    let mut push = |bytes: &[u8]| {
        let end = len + bytes.len();
        debug_assert!(end <= buf.len());
        if end <= buf.len() {
            buf[len..end].copy_from_slice(bytes);
            len = end;
        }
    };

    if flags.contains(ModeFlags::SYNC_OUTPUT) {
        push(crate::writer::END_SYNCHRONIZED_OUTPUT.as_bytes());
    }
    if flags.contains(ModeFlags::MOUSE) {
        push(crate::writer::DISABLE_MOUSE.as_bytes());
    }
    if flags.contains(ModeFlags::AUTOWRAP_DISABLED) {
        push(crate::writer::ENABLE_AUTOWRAP.as_bytes());
    }
    if flags.contains(ModeFlags::PROGRESS) {
        push(b"\x1b]9;4;0\x07");
    }
    if flags.contains(ModeFlags::PROGRAM_STATUS) {
        push(b"\x1b]7501;state=clear\x1b\\");
    }
    if flags.contains(ModeFlags::BRACKETED_PASTE) {
        push(crate::writer::DISABLE_BRACKETED_PASTE.as_bytes());
    }
    if flags.contains(ModeFlags::KITTY_KEYBOARD) {
        push(crate::protocol::KITTY_KEYBOARD_PROTOCOL_POP.as_bytes());
    }
    if flags.contains(ModeFlags::MODIFY_OTHER_KEYS) {
        push(crate::protocol::MODIFY_OTHER_KEYS_DISABLE.as_bytes());
    }
    if flags.contains(ModeFlags::CURSOR_SHAPE) {
        push(b"\x1b[0 q");
    }
    if flags.contains(ModeFlags::ALT_SCREEN) {
        push(crate::writer::EXIT_ALT_SCREEN.as_bytes());
    }
    if flags.contains(ModeFlags::CURSOR_HIDDEN) {
        push(crate::writer::SHOW_CURSOR.as_bytes());
    }
    &buf[..len]
}

/// Platform-independent low-level TTY operations implemented by Unix, Windows, and test doubles.
pub trait TtyBackend {
    fn enter_raw_mode(&mut self) -> io::Result<()>;
    fn leave_raw_mode(&mut self) -> io::Result<()>;
    fn write_sync(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn read_bytes(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
    fn drain_input(&mut self, max_wait: Duration, idle: Duration) -> io::Result<()> {
        let deadline = std::time::Instant::now() + max_wait;
        let mut last_data = std::time::Instant::now();
        let mut discard = [0u8; 256];
        loop {
            let now = std::time::Instant::now();
            if now >= deadline || now.duration_since(last_data) >= idle {
                break;
            }
            let wait = idle.min(deadline.saturating_duration_since(now));
            match self.read_bytes(&mut discard, wait) {
                Ok(0) if std::time::Instant::now().duration_since(last_data) >= idle => break,
                Ok(0) => {}
                Ok(_) => last_data = std::time::Instant::now(),
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
    fn size(&self) -> io::Result<TerminalSize>;
    fn suspend_process(&mut self) -> io::Result<()>;
    fn run_external_command(&mut self, program: &OsStr, args: &[OsString]) -> io::Result<ExitStatus> {
        Command::new(program).args(args).status()
    }
}

/// Active global guard state for synchronous panic-hook recovery without allocations or locks.
static GUARD_ACTIVE: AtomicBool = AtomicBool::new(false);
static GUARD_MODES: AtomicU32 = AtomicU32::new(0);
static PANIC_HOOK_ONCE: Once = Once::new();

/// Install a process-wide panic hook that synchronously restores TTY modes before printing output.
pub fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            emergency_sync_restore();
            prev(info);
        }));
    });
}

/// Perform an idempotent, synchronous teardown directly via OS fd/handle calls.
pub fn emergency_sync_restore() {
    if !GUARD_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let flags = ModeFlags::from_bits(GUARD_MODES.swap(0, Ordering::AcqRel));
    let mut buf = [0u8; 256];
    let seq = format_teardown_sequence(flags, &mut buf);
    #[cfg(unix)]
    unix::emergency_restore_raw(seq);
    #[cfg(windows)]
    windows::emergency_restore_raw(seq);
    #[cfg(not(any(unix, windows)))]
    let _ = seq;
}

/// RAII terminal guard wrapping any [`TtyBackend`] with the `TtyState` lifecycle machine.
pub struct TerminalGuard<B: TtyBackend> {
    backend: B,
    state: TtyState,
    modes: ModeFlags,
    sync_global: bool,
}

impl<B: TtyBackend> TerminalGuard<B> {
    /// Create a guard in `TtyState::Normal` without modifying terminal settings yet.
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            state: TtyState::Normal,
            modes: ModeFlags::NONE,
            sync_global: false,
        }
    }

    /// Enable syncing mode flags to the global panic hook slot (used by the real OS backend).
    pub fn with_global_panic_restore(mut self) -> Self {
        install_panic_hook();
        self.sync_global = true;
        self
    }

    pub fn state(&self) -> TtyState {
        self.state
    }

    pub fn modes(&self) -> ModeFlags {
        self.modes
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Record active mode flags so `restore()` / panic teardown undoes them cleanly.
    pub fn add_modes(&mut self, flags: ModeFlags) {
        self.modes = self.modes.union(flags);
        if self.sync_global && self.state == TtyState::Acquired {
            GUARD_MODES.store(self.modes.bits(), Ordering::Release);
        }
    }

    /// Clear mode flags that were already explicitly disabled.
    pub fn remove_modes(&mut self, flags: ModeFlags) {
        self.modes = self.modes.difference(flags);
        if self.sync_global && self.state == TtyState::Acquired {
            GUARD_MODES.store(self.modes.bits(), Ordering::Release);
        }
    }

    /// Transition `Normal -> Acquired` and enable raw mode.
    pub fn acquire(&mut self) -> Result<(), TtyError> {
        if self.state != TtyState::Normal {
            return Err(TtyError::InvalidTransition { from: self.state, action: "acquire" });
        }
        self.backend.enter_raw_mode()?;
        self.state = TtyState::Acquired;
        if self.sync_global {
            GUARD_MODES.store(self.modes.bits(), Ordering::Release);
            GUARD_ACTIVE.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Synchronously restore terminal modes and leave raw mode.
    ///
    /// Idempotent: calling `restore()` from `Normal` or `Restored` succeeds as a no-op.
    pub fn restore(&mut self) -> Result<(), TtyError> {
        if matches!(self.state, TtyState::Normal | TtyState::Restored) {
            self.state = TtyState::Restored;
            return Ok(());
        }
        let mut first_err: Option<io::Error> = None;
        let mut buf = [0u8; 256];
        let seq = format_teardown_sequence(self.modes, &mut buf);
        if !seq.is_empty()
            && let Err(err) = self.backend.write_sync(seq)
        {
            first_err = Some(err);
        }
        if matches!(self.state, TtyState::Acquired)
            && let Err(err) = self.backend.leave_raw_mode()
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        self.modes = ModeFlags::NONE;
        self.state = TtyState::Restored;
        if self.sync_global {
            GUARD_ACTIVE.store(false, Ordering::Release);
            GUARD_MODES.store(0, Ordering::Release);
        }
        match first_err {
            Some(err) => Err(TtyError::Io(err)),
            None => Ok(()),
        }
    }

    /// Suspend (`Acquired -> Suspended -> Acquired`): restore TTY before `SIGTSTP`,
    /// re-acquire raw mode after `SIGCONT`, and signal a full redraw.
    ///
    /// Clears active mode tracking as soon as teardown sequences are written so a failed suspend,
    /// failed re-acquire, or panic cannot double-emit `\x1b[<u` or `\x1b[?1049l`. Callers must
    /// re-apply terminal modes after resuming.
    pub fn suspend_and_resume(&mut self) -> Result<ResumeOutcome, TtyError> {
        if self.state != TtyState::Acquired {
            return Err(TtyError::InvalidTransition { from: self.state, action: "suspend" });
        }
        let saved_modes = self.modes;
        let mut buf = [0u8; 256];
        let teardown = format_teardown_sequence(saved_modes, &mut buf);
        if !teardown.is_empty() {
            self.backend.write_sync(teardown)?;
        }
        // Modes have now been torn down on the terminal; clear tracking before yielding.
        self.modes = ModeFlags::NONE;
        if self.sync_global {
            GUARD_MODES.store(0, Ordering::Release);
        }
        self.backend.leave_raw_mode()?;
        self.state = TtyState::Suspended;
        if self.sync_global {
            GUARD_ACTIVE.store(false, Ordering::Release);
        }

        let suspend_res = self.backend.suspend_process();
        // Always attempt to reclaim raw mode on return before surfacing any suspend error.
        let reacquire_res = self.reacquire_after_yield();
        suspend_res?;
        reacquire_res?;
        Ok(ResumeOutcome { needs_full_redraw: true, size: self.backend.size().unwrap_or_default() })
    }

    fn reacquire_after_yield(&mut self) -> io::Result<()> {
        let res = self.backend.enter_raw_mode();
        if res.is_ok() {
            self.state = TtyState::Acquired;
            if self.sync_global {
                GUARD_MODES.store(self.modes.bits(), Ordering::Release);
                GUARD_ACTIVE.store(true, Ordering::Release);
            }
        }
        res
    }

    /// Lend the TTY (`Acquired -> Lent -> Acquired`) to run a closure (e.g. external `$EDITOR`)
    /// with the terminal fully restored. Drains pending input first so late escape bytes do not
    /// leak into the child process.
    ///
    /// Clears active mode tracking incrementally as teardown writes succeed so failures or panics
    /// inside `f` or `enter_raw_mode()` never double-emit teardown sequences in `Drop`.
    pub fn with_restored<T, F>(
        &mut self,
        drain_max: Duration,
        drain_idle: Duration,
        f: F,
    ) -> Result<(T, ResumeOutcome), TtyError>
    where
        F: FnOnce(&mut B) -> io::Result<T>,
    {
        if self.state != TtyState::Acquired {
            return Err(TtyError::InvalidTransition { from: self.state, action: "lend" });
        }
        let saved_modes = self.modes;
        // Disable Kitty / modifyOtherKeys before draining so late key-releases don't keep arriving.
        let mut pre_buf = [0u8; 256];
        let pre_flags = saved_modes.difference(ModeFlags::ALT_SCREEN);
        let pre_seq = format_teardown_sequence(pre_flags, &mut pre_buf);
        if !pre_seq.is_empty() {
            let _ = self.backend.write_sync(pre_seq);
        }
        self.modes = saved_modes.difference(pre_flags);
        if self.sync_global {
            GUARD_MODES.store(self.modes.bits(), Ordering::Release);
        }
        if !drain_max.is_zero() {
            let _ = self.backend.drain_input(drain_max, drain_idle);
        }
        if self.modes.contains(ModeFlags::ALT_SCREEN) {
            let _ = self.backend.write_sync(b"\x1b[?1049l\x1b[?25h");
        }
        self.modes = ModeFlags::NONE;
        if self.sync_global {
            GUARD_MODES.store(0, Ordering::Release);
        }
        self.backend.leave_raw_mode()?;
        self.state = TtyState::Lent;
        if self.sync_global {
            GUARD_ACTIVE.store(false, Ordering::Release);
        }

        let action_res = f(&mut self.backend);
        let reacquire_res = self.reacquire_after_yield();
        let value = action_res?;
        reacquire_res?;
        Ok((value, ResumeOutcome { needs_full_redraw: true, size: self.backend.size().unwrap_or_default() }))
    }

    /// Run an external command (such as `$EDITOR`) with strict argv execution — never via a shell.
    pub fn run_editor_command(
        &mut self,
        program: &OsStr,
        args: &[OsString],
    ) -> Result<(ExitStatus, ResumeOutcome), TtyError> {
        self.with_restored(Duration::from_millis(200), Duration::from_millis(30), |backend| {
            backend.run_external_command(program, args)
        })
    }
}

impl<B: TtyBackend> Drop for TerminalGuard<B> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Split an `$EDITOR` / `$VISUAL` string into `(program, prefix_args)` without invoking a shell.
///
/// Supports simple single/double-quoted tokens and backslash escaping inside double quotes or
/// unquoted words, while rejecting empty inputs.
pub fn parse_editor_argv(editor: &str) -> Option<(OsString, Vec<OsString>)> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let mut chars = editor.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\'
                && let Some(&next) = chars.peek()
                && matches!(next, '"' | '\\')
            {
                current.push(chars.next().unwrap_or(ch));
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    has_token = true;
                }
            }
            c if c.is_whitespace() => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    let mut iter = tokens.into_iter();
    let program = iter.next()?;
    if program.is_empty() {
        return None;
    }
    Some((OsString::from(program), iter.map(OsString::from).collect()))
}

/// Default native platform TTY backend for the current OS.
#[cfg(unix)]
pub type NativeTty = unix::UnixTty;

/// Default native platform TTY backend for the current OS.
#[cfg(windows)]
pub type NativeTty = windows::WindowsTty;

/// Parse fallback terminal dimensions from `COLUMNS` / `LINES` environment variables.
pub(crate) fn env_fallback_size() -> TerminalSize {
    let cols = std::env::var("COLUMNS").ok().and_then(|s| s.parse::<u16>().ok()).filter(|&n| n > 0).unwrap_or(80);
    let rows = std::env::var("LINES").ok().and_then(|s| s.parse::<u16>().ok()).filter(|&n| n > 0).unwrap_or(24);
    TerminalSize { cols, rows }
}
