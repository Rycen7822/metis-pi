//! Unix TTY backend: raw `termios`, `TIOCGWINSZ`, `SIGWINCH`, `SIGTSTP`/`SIGCONT`, sync `write`.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::RawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{TerminalSize, TtyBackend, env_fallback_size};

static RESIZE_PENDING: AtomicBool = AtomicBool::new(false);
static JOB_RESUMED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct SavedUnixTty {
    stdin_fd: RawFd,
    stdout_fd: RawFd,
    termios: libc::termios,
}

static EMERGENCY_STATE: Mutex<Option<SavedUnixTty>> = Mutex::new(None);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    RESIZE_PENDING.store(true, Ordering::Release);
}

extern "C" fn handle_sigcont(_sig: libc::c_int) {
    JOB_RESUMED.store(true, Ordering::Release);
}

/// Install the `SIGWINCH` signal handler so [`take_resize_pending`] reports terminal resizes.
pub fn install_sigwinch_handler() -> io::Result<()> {
    // SAFETY: `sigaction` is zero-initialized before populating valid handler fields.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_sigwinch as *const () as usize;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: `action` is a valid initialized `libc::sigaction` struct.
    let rc = unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut())
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Returns `true` once if `SIGWINCH` was received since the last call.
pub fn take_resize_pending() -> bool {
    RESIZE_PENDING.swap(false, Ordering::AcqRel)
}

/// Best-effort refresh of terminal dimensions via `SIGWINCH` (ignores `EACCES` under seccomp).
pub fn refresh_terminal_dimensions() {
    // SAFETY: `getpid` and `kill` with `SIGWINCH` to self are standard POSIX syscalls.
    unsafe {
        let pid = libc::getpid();
        if pid > 0 {
            let _ = libc::kill(pid, libc::SIGWINCH);
        }
    }
}

/// Write all bytes synchronously to a raw Unix fd, retrying on `EINTR`.
pub fn write_all_raw_fd(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: `data` points to `data.len()` readable bytes; `fd` is caller-supplied.
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n > 0 {
            data = &data[n as usize..];
        } else if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "zero-byte write to TTY"));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Called from the panic hook to synchronously write teardown bytes and restore `termios`.
pub(crate) fn emergency_restore_raw(teardown_seq: &[u8]) {
    let saved = EMERGENCY_STATE.try_lock().ok().and_then(|mut g| g.take());
    let stdout_fd = saved.map_or(libc::STDOUT_FILENO, |s| s.stdout_fd);
    if !teardown_seq.is_empty() {
        let _ = write_all_raw_fd(stdout_fd, teardown_seq);
    }
    if let Some(state) = saved {
        // SAFETY: `state.termios` was saved from `tcgetattr` on `state.stdin_fd`.
        unsafe {
            let _ = libc::tcsetattr(state.stdin_fd, libc::TCSANOW, &state.termios);
        }
    }
}

/// Thin Unix TTY handle wrapping `stdin_fd` and `stdout_fd`.
pub struct UnixTty {
    stdin_fd: RawFd,
    stdout_fd: RawFd,
    saved_termios: Option<libc::termios>,
}

impl UnixTty {
    /// Open standard I/O (`STDIN_FILENO` / `STDOUT_FILENO`).
    pub fn stdio() -> Self {
        Self {
            stdin_fd: libc::STDIN_FILENO,
            stdout_fd: libc::STDOUT_FILENO,
            saved_termios: None,
        }
    }

    /// Construct from explicit raw descriptors (useful for PTY integration tests).
    pub fn from_fds(stdin_fd: RawFd, stdout_fd: RawFd) -> Self {
        Self { stdin_fd, stdout_fd, saved_termios: None }
    }

    pub fn is_tty(&self) -> bool {
        // SAFETY: `isatty` only inspects descriptors.
        unsafe { libc::isatty(self.stdin_fd) != 0 && libc::isatty(self.stdout_fd) != 0 }
    }

    pub fn stdin_fd(&self) -> RawFd {
        self.stdin_fd
    }

    pub fn stdout_fd(&self) -> RawFd {
        self.stdout_fd
    }
}

impl TtyBackend for UnixTty {
    fn enter_raw_mode(&mut self) -> io::Result<()> {
        let mut orig = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `orig` is valid writable storage for `tcgetattr`.
        if unsafe { libc::tcgetattr(self.stdin_fd, orig.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `tcgetattr` succeeded and initialized `orig`.
        let orig = unsafe { orig.assume_init() };
        let mut raw = orig;
        // SAFETY: `raw` is an initialized `termios` struct.
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        // Preserve blocking 1-byte reads; callers use `poll(2)` for bounded timeouts.
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;

        // SAFETY: `raw` is valid and `self.stdin_fd` is a live TTY descriptor.
        if unsafe { libc::tcsetattr(self.stdin_fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.saved_termios = Some(orig);
        if let Ok(mut slot) = EMERGENCY_STATE.lock() {
            *slot = Some(SavedUnixTty {
                stdin_fd: self.stdin_fd,
                stdout_fd: self.stdout_fd,
                termios: orig,
            });
        }
        let _ = install_sigwinch_handler();
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        if let Ok(mut slot) = EMERGENCY_STATE.lock() {
            *slot = None;
        }
        let Some(orig) = self.saved_termios.take() else {
            return Ok(());
        };
        // SAFETY: `orig` was captured from `tcgetattr` on `self.stdin_fd`.
        if unsafe { libc::tcsetattr(self.stdin_fd, libc::TCSANOW, &orig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn write_sync(&mut self, bytes: &[u8]) -> io::Result<()> {
        write_all_raw_fd(self.stdout_fd, bytes)
    }

    fn read_bytes(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd { fd: self.stdin_fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` is a valid 1-element `pollfd` array.
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(err);
        }
        if ready == 0 || (pfd.revents & (libc::POLLIN | libc::POLLHUP)) == 0 {
            return Ok(0);
        }
        // SAFETY: `buf` is valid writable memory of `buf.len()` bytes.
        let n = unsafe { libc::read(self.stdin_fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                return Ok(0);
            }
            return Err(err);
        }
        Ok(n as usize)
    }

    fn drain_input(&mut self, max_wait: Duration, idle: Duration) -> io::Result<()> {
        let deadline = Instant::now() + max_wait;
        let mut last_data = Instant::now();
        let mut discard = [0u8; 256];
        loop {
            let now = Instant::now();
            if now >= deadline || now.duration_since(last_data) >= idle {
                break;
            }
            let wait = idle.min(deadline.saturating_duration_since(now));
            match self.read_bytes(&mut discard, wait) {
                Ok(0) => {
                    if Instant::now().duration_since(last_data) >= idle {
                        break;
                    }
                }
                Ok(_) => {
                    last_data = Instant::now();
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn size(&self) -> io::Result<TerminalSize> {
        let mut ws = MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: `TIOCGWINSZ` writes a `libc::winsize` into `ws`.
        let rc = unsafe { libc::ioctl(self.stdout_fd, libc::TIOCGWINSZ, ws.as_mut_ptr()) };
        if rc == 0 {
            // SAFETY: `ioctl` succeeded and populated `ws`.
            let ws = unsafe { ws.assume_init() };
            if ws.ws_col > 0 && ws.ws_row > 0 {
                return Ok(TerminalSize { cols: ws.ws_col, rows: ws.ws_row });
            }
        }
        Ok(env_fallback_size())
    }

    fn suspend_process(&mut self) -> io::Result<()> {
        // Verify we have a controlling terminal before sending SIGTSTP.
        // SAFETY: `tcgetpgrp` only queries foreground process group of `stdin_fd`.
        if unsafe { libc::tcgetpgrp(self.stdin_fd) } == -1 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: zero-initializing `sigaction` and `sigset_t` before syscall population.
        let (mut action, mut prev_action): (libc::sigaction, libc::sigaction) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        let (mut cont_set, mut prev_mask): (libc::sigset_t, libc::sigset_t) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        action.sa_sigaction = handle_sigcont as *const () as usize;
        action.sa_flags = libc::SA_RESTART;

        // SAFETY: valid initialized structs passed to POSIX signal APIs.
        let installed = unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGCONT, &action, &mut prev_action) == 0
        };
        if !installed {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: valid initialized signal sets.
        let unblock_rc = unsafe {
            libc::sigemptyset(&mut cont_set);
            libc::sigaddset(&mut cont_set, libc::SIGCONT);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &cont_set, &mut prev_mask)
        };
        let suspend_res = if unblock_rc != 0 {
            Err(io::Error::from_raw_os_error(unblock_rc))
        } else {
            JOB_RESUMED.store(false, Ordering::Release);
            // SAFETY: send `SIGTSTP` to current process group (`pid = 0`).
            if unsafe { libc::kill(0, libc::SIGTSTP) } != 0 {
                Err(io::Error::last_os_error())
            } else {
                // Bounded wait: while stopped by the kernel the loop does not advance; if SIGTSTP
                // is ignored (`SIG_IGN`) this returns `TimedOut` instead of hanging forever.
                for _ in 0..1000 {
                    if JOB_RESUMED.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                if JOB_RESUMED.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(io::Error::from(io::ErrorKind::TimedOut))
                }
            }
        };

        // Always restore previous signal mask and SIGCONT disposition.
        if unblock_rc == 0 {
            // SAFETY: `prev_mask` was initialized by `pthread_sigmask` above.
            unsafe {
                let _ = libc::pthread_sigmask(libc::SIG_SETMASK, &prev_mask, std::ptr::null_mut());
            }
        }
        // SAFETY: `prev_action` was initialized by `sigaction` above.
        unsafe {
            let _ = libc::sigaction(libc::SIGCONT, &prev_action, std::ptr::null_mut());
        }

        // Handle `bg` followed by `fg`: wait until our pgrp regains the controlling terminal.
        // SAFETY: `getpgrp` and `tcgetpgrp` are plain process-group queries.
        if suspend_res.is_ok() {
            let job_pgrp = unsafe { libc::getpgrp() };
            loop {
                let fg = unsafe { libc::tcgetpgrp(self.stdin_fd) };
                if fg == job_pgrp {
                    break;
                }
                if fg == -1 {
                    let err = io::Error::last_os_error();
                    if matches!(
                        err.raw_os_error(),
                        Some(libc::ENOTTY | libc::EBADF | libc::EIO | libc::ENXIO)
                    ) {
                        return Err(err);
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }

        suspend_res
    }
}
