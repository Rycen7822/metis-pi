//! Windows Console TTY backend using minimal raw Win32 `kernel32` FFI (zero C/external crates).

use std::ffi::c_void;
use std::io;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{TerminalSize, TtyBackend, env_fallback_size};

type Handle = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;

const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
const ENABLE_LINE_INPUT: u32 = 0x0002;
const ENABLE_ECHO_INPUT: u32 = 0x0004;
const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
const DISABLE_NEWLINE_AUTO_RETURN: u32 = 0x0008;

const CP_UTF8: u32 = 65001;
const WAIT_OBJECT_0: u32 = 0;
const KEY_EVENT: u16 = 0x0001;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct InputRecord {
    event_type: u16,
    _pad: u16,
    /// Union payload (`KEY_EVENT_RECORD` = 16 bytes: bKeyDown: i32, wRepeatCount/wVirtualKeyCode,
    /// wVirtualScanCode/uChar, dwControlKeyState).
    event: [u32; 4],
}

impl InputRecord {
    /// Returns `true` when this console input record produces bytes readable by `ReadFile`.
    /// Non-byte records (focus, menu, window resize, modifier-only or key-up events) satisfy
    /// `WaitForSingleObject` but would cause `ReadFile` to block indefinitely past `timeout`.
    fn produces_vt_bytes(&self) -> bool {
        if self.event_type != KEY_EVENT {
            return false;
        }
        let key_down = self.event[0] != 0;
        let unicode_char = (self.event[2] >> 16) as u16;
        key_down && unicode_char != 0
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SmallRect {
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ConsoleScreenBufferInfo {
    dw_size: Coord,
    dw_cursor_position: Coord,
    w_attributes: u16,
    sr_window: SmallRect,
    dw_maximum_window_size: Coord,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetStdHandle(n_std_handle: u32) -> Handle;
    fn GetConsoleMode(h_console_handle: Handle, lp_mode: *mut u32) -> i32;
    fn SetConsoleMode(h_console_handle: Handle, dw_mode: u32) -> i32;
    fn GetConsoleCP() -> u32;
    fn SetConsoleCP(w_code_page_id: u32) -> i32;
    fn GetConsoleOutputCP() -> u32;
    fn SetConsoleOutputCP(w_code_page_id: u32) -> i32;
    fn GetConsoleScreenBufferInfo(
        h_console_output: Handle,
        lp_console_screen_buffer_info: *mut ConsoleScreenBufferInfo,
    ) -> i32;
    fn WriteFile(
        h_file: Handle,
        lp_buffer: *const u8,
        n_number_of_bytes_to_write: u32,
        lp_number_of_bytes_written: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;
    fn ReadFile(
        h_file: Handle,
        lp_buffer: *mut u8,
        n_number_of_bytes_to_read: u32,
        lp_number_of_bytes_read: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;
    fn PeekConsoleInputW(
        h_console_input: Handle,
        lp_buffer: *mut InputRecord,
        n_length: u32,
        lp_number_of_events_read: *mut u32,
    ) -> i32;
    fn ReadConsoleInputW(
        h_console_input: Handle,
        lp_buffer: *mut InputRecord,
        n_length: u32,
        lp_number_of_events_read: *mut u32,
    ) -> i32;
    fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
}

#[derive(Clone, Copy)]
struct SavedWindowsConsole {
    in_handle_raw: usize,
    out_handle_raw: usize,
    in_mode: u32,
    out_mode: u32,
    in_cp: u32,
    out_cp: u32,
}

static EMERGENCY_STATE: Mutex<Option<SavedWindowsConsole>> = Mutex::new(None);

/// Re-assert UTF-8 console code pages (CP 65001) before writing so child processes cannot cause
/// OEM mojibake. A reading of 0 indicates no attached console and is left unchanged.
pub fn ensure_utf8_code_pages() {
    // SAFETY: plain Win32 console code-page queries/setters without pointers.
    unsafe {
        let out_cp = GetConsoleOutputCP();
        if out_cp != 0 && out_cp != CP_UTF8 {
            let _ = SetConsoleOutputCP(CP_UTF8);
        }
        let in_cp = GetConsoleCP();
        if in_cp != 0 && in_cp != CP_UTF8 {
            let _ = SetConsoleCP(CP_UTF8);
        }
    }
}

/// Synchronously write `data` via Win32 `WriteFile` in ConPTY-safe chunks (`<= 16 KiB` on row/UTF-8
/// boundaries), re-asserting UTF-8 code pages before each write.
pub(crate) fn write_all_console(handle: Handle, data: &[u8]) -> io::Result<()> {
    for chunk in crate::writer::split_conpty_chunks(data) {
        let mut offset = 0usize;
        while offset < chunk.len() {
            ensure_utf8_code_pages();
            let slice = &chunk[offset..];
            let mut written = 0u32;
            // SAFETY: `handle` is a valid console handle, `slice` is initialized, synchronous call.
            let ok = unsafe {
                WriteFile(
                    handle,
                    slice.as_ptr(),
                    slice.len() as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "zero-byte WriteFile to console",
                ));
            }
            offset += written as usize;
        }
    }
    Ok(())
}

/// Called from the panic hook to synchronously emit teardown bytes and restore Win32 console state.
pub(crate) fn emergency_restore_raw(teardown_seq: &[u8]) {
    let saved = EMERGENCY_STATE.try_lock().ok().and_then(|mut g| g.take());
    let out_handle = saved
        .map(|s| s.out_handle_raw as Handle)
        // SAFETY: standard handle query.
        .unwrap_or_else(|| unsafe { GetStdHandle(STD_OUTPUT_HANDLE) });
    if !teardown_seq.is_empty() && !out_handle.is_null() && out_handle != INVALID_HANDLE_VALUE {
        let _ = write_all_console(out_handle, teardown_seq);
    }
    if let Some(s) = saved {
        // SAFETY: saved handles and modes came from `GetStdHandle` / `GetConsoleMode`.
        unsafe {
            let _ = SetConsoleMode(s.in_handle_raw as Handle, s.in_mode);
            let _ = SetConsoleMode(s.out_handle_raw as Handle, s.out_mode);
            if s.in_cp != 0 {
                let _ = SetConsoleCP(s.in_cp);
            }
            if s.out_cp != 0 {
                let _ = SetConsoleOutputCP(s.out_cp);
            }
        }
    }
}

/// Thin Windows Console TTY backend using `ENABLE_VIRTUAL_TERMINAL_INPUT` and VT output.
pub struct WindowsTty {
    in_handle: Handle,
    out_handle: Handle,
    saved: Option<SavedWindowsConsole>,
}

// SAFETY: Windows console handles are process-global kernel objects safe to move across threads.
unsafe impl Send for WindowsTty {}

impl WindowsTty {
    /// Open standard console input and output handles.
    pub fn stdio() -> io::Result<Self> {
        // SAFETY: plain standard handle queries.
        let in_handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let out_handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if in_handle.is_null()
            || in_handle == INVALID_HANDLE_VALUE
            || out_handle.is_null()
            || out_handle == INVALID_HANDLE_VALUE
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { in_handle, out_handle, saved: None })
    }

    pub fn is_tty(&self) -> bool {
        let mut in_mode = 0u32;
        let mut out_mode = 0u32;
        // SAFETY: `GetConsoleMode` returns nonzero iff the handle is a console.
        unsafe {
            GetConsoleMode(self.in_handle, &mut in_mode) != 0
                && GetConsoleMode(self.out_handle, &mut out_mode) != 0
        }
    }
}

impl TtyBackend for WindowsTty {
    fn enter_raw_mode(&mut self) -> io::Result<()> {
        let mut in_mode = 0u32;
        let mut out_mode = 0u32;
        // SAFETY: valid console handles and stack-allocated mode pointers.
        if unsafe { GetConsoleMode(self.in_handle, &mut in_mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { GetConsoleMode(self.out_handle, &mut out_mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: plain console code-page queries.
        let in_cp = unsafe { GetConsoleCP() };
        let out_cp = unsafe { GetConsoleOutputCP() };

        let raw_in = (in_mode
            & !(ENABLE_ECHO_INPUT
                | ENABLE_LINE_INPUT
                | ENABLE_PROCESSED_INPUT
                | ENABLE_QUICK_EDIT_MODE))
            | ENABLE_VIRTUAL_TERMINAL_INPUT
            | ENABLE_EXTENDED_FLAGS;
        let raw_out = out_mode
            | ENABLE_PROCESSED_OUTPUT
            | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            | DISABLE_NEWLINE_AUTO_RETURN;

        // SAFETY: live console handles with documented Win32 mode flags.
        if unsafe { SetConsoleMode(self.in_handle, raw_in) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { SetConsoleMode(self.out_handle, raw_out) } == 0 {
            let fallback_out = out_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            if unsafe { SetConsoleMode(self.out_handle, fallback_out) } == 0 {
                let err = io::Error::last_os_error();
                let _ = unsafe { SetConsoleMode(self.in_handle, in_mode) };
                return Err(err);
            }
        }
        ensure_utf8_code_pages();

        let saved = SavedWindowsConsole {
            in_handle_raw: self.in_handle as usize,
            out_handle_raw: self.out_handle as usize,
            in_mode,
            out_mode,
            in_cp,
            out_cp,
        };
        self.saved = Some(saved);
        if let Ok(mut slot) = EMERGENCY_STATE.lock() {
            *slot = Some(saved);
        }
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        if let Ok(mut slot) = EMERGENCY_STATE.lock() {
            *slot = None;
        }
        let Some(s) = self.saved.take() else {
            return Ok(());
        };
        let mut first_err: Option<io::Error> = None;
        // SAFETY: restoring previously saved console modes and code pages.
        unsafe {
            if SetConsoleMode(self.in_handle, s.in_mode) == 0 {
                first_err = Some(io::Error::last_os_error());
            }
            if SetConsoleMode(self.out_handle, s.out_mode) == 0 && first_err.is_none() {
                first_err = Some(io::Error::last_os_error());
            }
            if s.in_cp != 0 {
                let _ = SetConsoleCP(s.in_cp);
            }
            if s.out_cp != 0 {
                let _ = SetConsoleOutputCP(s.out_cp);
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn write_sync(&mut self, bytes: &[u8]) -> io::Result<()> {
        write_all_console(self.out_handle, bytes)
    }

    fn read_bytes(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
            // SAFETY: waiting on live console input handle.
            let waited = unsafe { WaitForSingleObject(self.in_handle, wait_ms) };
            if waited != WAIT_OBJECT_0 {
                return Ok(0);
            }

            // Inspect the next console record before calling ReadFile: non-byte records (focus,
            // menu, resize, or key-up/modifier-only events) wake WaitForSingleObject but would
            // cause ReadFile to block indefinitely past `timeout`.
            let mut rec = InputRecord::default();
            let mut peeked = 0u32;
            // SAFETY: `rec` and `peeked` are valid initialized stack storage.
            let peek_ok = unsafe { PeekConsoleInputW(self.in_handle, &mut rec, 1, &mut peeked) };
            if peek_ok != 0 {
                if peeked == 0 {
                    if Instant::now() >= deadline {
                        return Ok(0);
                    }
                    continue;
                }
                if !rec.produces_vt_bytes() {
                    let mut discarded = 0u32;
                    // SAFETY: consume the non-byte record so WaitForSingleObject doesn't spin.
                    let _ = unsafe {
                        ReadConsoleInputW(self.in_handle, &mut rec, 1, &mut discarded)
                    };
                    if Instant::now() >= deadline {
                        return Ok(0);
                    }
                    continue;
                }
            }

            let mut read = 0u32;
            let to_read = buf.len().min(u32::MAX as usize) as u32;
            // SAFETY: `buf` is valid writable memory of `to_read` bytes.
            let ok = unsafe {
                ReadFile(self.in_handle, buf.as_mut_ptr(), to_read, &mut read, std::ptr::null_mut())
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(read as usize);
        }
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
        let mut info = ConsoleScreenBufferInfo::default();
        // SAFETY: valid console handle and initialized struct pointer.
        if unsafe { GetConsoleScreenBufferInfo(self.out_handle, &mut info) } != 0 {
            let cols = info.sr_window.right.saturating_sub(info.sr_window.left).saturating_add(1);
            let rows = info.sr_window.bottom.saturating_sub(info.sr_window.top).saturating_add(1);
            if cols > 0 && rows > 0 {
                return Ok(TerminalSize { cols: cols as u16, rows: rows as u16 });
            }
        }
        Ok(env_fallback_size())
    }

    fn suspend_process(&mut self) -> io::Result<()> {
        // Windows does not have POSIX SIGTSTP job control.
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "SIGTSTP suspend is not supported on Windows consoles",
        ))
    }
}
