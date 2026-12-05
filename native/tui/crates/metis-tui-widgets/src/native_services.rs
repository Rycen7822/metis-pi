//! Lightweight, strictly non-blocking IPC clients for `metis_serve_ipc` (footer git summary)
//! and `metis_search_daemon` (instant `@` fuzzy file autocomplete) over Unix domain sockets
//! and Windows local named pipes (`\\.\pipe\...`).
//!
//! Endpoint hashing matches `src/native-helper/client.ts` (`sharedServeIpcEndpoint`) and
//! `src/neural-search/native/daemon-client.ts` (`resolveSharedSearchEndpoint`).
//! UI calls (`request_*` / `poll_*`) never block: I/O runs on a single coalescing worker
//! thread with short timeouts and graceful `Unavailable` fallback when daemons are absent.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::chrome::GitChangeSummary;

const DEFAULT_IO_TIMEOUT: Duration = Duration::from_millis(800);
const MAX_RESPONSE_LINE_BYTES: usize = 4 * 1024 * 1024;

fn sha256_hex_prefix(input: &str, hex_len: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(hex_len);
    for byte in digest {
        if out.len() >= hex_len {
            break;
        }
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out.truncate(hex_len);
    out
}

/// Computes the exact binary version tag (`"{path}:{size}:{mtime_ms}"` or path fallback)
/// matching `client.ts` and `daemon-client.ts`.
pub fn binary_version_tag(binary_path: &str) -> String {
    match fs::metadata(binary_path) {
        Ok(meta) => {
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0u128, |d| d.as_millis());
            format!("{binary_path}:{}:{mtime_ms}", meta.len())
        }
        Err(_) => binary_path.to_string(),
    }
}

fn shared_endpoint_for(
    service: &str,
    version_tag: &str,
    is_windows: bool,
    xdg_runtime_dir: Option<&str>,
    username: Option<&str>,
    uid: Option<u32>,
    tmp_dir: &Path,
) -> String {
    let hash = sha256_hex_prefix(version_tag, 12);
    if is_windows {
        let user = username.filter(|s| !s.is_empty()).unwrap_or("user");
        let user_hash = sha256_hex_prefix(user, 8);
        return format!(r"\\.\pipe\metis-pi-{service}-{user_hash}-{hash}");
    }
    let base = match xdg_runtime_dir.filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("metis-pi"),
        None => {
            let suffix = uid.map_or_else(|| "user".to_string(), |u| u.to_string());
            tmp_dir.join(format!("metis-pi-{suffix}"))
        }
    };
    base.join(format!("{service}-{hash}.sock"))
        .to_string_lossy()
        .into_owned()
}

fn shared_endpoint_from_env(service: &str, binary_path: &str) -> String {
    let tag = binary_version_tag(binary_path);
    let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
    let user = std::env::var("USERNAME")
        .ok()
        .or_else(|| std::env::var("USER").ok());
    let tmp = std::env::temp_dir();
    shared_endpoint_for(
        service,
        &tag,
        cfg!(windows),
        xdg.as_deref(),
        user.as_deref(),
        current_uid(),
        &tmp,
    )
}

pub fn shared_serve_ipc_endpoint_for(
    version_tag: &str,
    is_windows: bool,
    xdg_runtime_dir: Option<&str>,
    username: Option<&str>,
    uid: Option<u32>,
    tmp_dir: &Path,
) -> String {
    shared_endpoint_for("serve-ipc", version_tag, is_windows, xdg_runtime_dir, username, uid, tmp_dir)
}

pub fn shared_search_daemon_endpoint_for(
    version_tag: &str,
    is_windows: bool,
    xdg_runtime_dir: Option<&str>,
    username: Option<&str>,
    uid: Option<u32>,
    tmp_dir: &Path,
) -> String {
    shared_endpoint_for("search", version_tag, is_windows, xdg_runtime_dir, username, uid, tmp_dir)
}

pub fn shared_serve_ipc_endpoint(binary_path: &str) -> Option<String> {
    if std::env::var("METIS_SERVE_IPC_NO_DAEMON").ok().as_deref() == Some("1")
        || std::env::var_os("METIS_SERVE_IPC_BIN").is_some()
    {
        return None;
    }
    Some(shared_endpoint_from_env("serve-ipc", binary_path))
}

pub fn shared_search_daemon_endpoint(binary_path: &str) -> String {
    shared_endpoint_from_env("search", binary_path)
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    // SAFETY: `geteuid()` is a standard lock-free POSIX syscall with no preconditions.
    Some(unsafe { libc::geteuid() })
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

/// Verify a Windows named pipe endpoint strictly targets the local machine (`\\.\pipe\...`).
pub fn is_local_named_pipe(endpoint: &str) -> bool {
    let lower = endpoint.to_ascii_lowercase();
    (lower.starts_with(r"\\.\pipe\") || lower.starts_with("//./pipe/")) && endpoint.len() > 9
}

/// Walk upward from `cwd` to find a `.git` repo root and parse `.git/HEAD` branch name
/// without spawning any external git subprocess.
pub fn find_git_root_and_branch(cwd: &Path) -> Option<(PathBuf, Option<String>)> {
    let mut cur = cwd;
    loop {
        let dot_git = cur.join(".git");
        if dot_git.exists() {
            let git_dir = if dot_git.is_dir() {
                dot_git
            } else {
                parse_gitdir_file(&dot_git, cur).unwrap_or(dot_git)
            };
            let branch = read_head_branch(&git_dir);
            return Some((cur.to_path_buf(), branch));
        }
        cur = cur.parent()?;
    }
}

fn parse_gitdir_file(dot_git_file: &Path, repo_root: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(dot_git_file).ok()?;
    let target = raw.trim().strip_prefix("gitdir:")?.trim();
    let path = PathBuf::from(target);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(repo_root.join(path))
    }
}

fn read_head_branch(git_dir: &Path) -> Option<String> {
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let line = head.lines().next()?.trim();
    if let Some(ref_path) = line.strip_prefix("ref:") {
        let r = ref_path.trim();
        return Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string());
    }
    let short: String = line.chars().take(7).collect();
    if short.chars().count() == 7 {
        return Some(short);
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceOutcome<T> {
    Ready(T),
    /// Daemon is absent, stopped, timed out, or returned an error (graceful fallback).
    Unavailable(String),
}

/// Raw `metis_serve_ipc` `git_changes` response payload (`native/services/crates/metis-helper/src/git_changes.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ServeGitChangesPayload {
    Sample {
        rev: Option<String>,
        stat: ServeGitChangeStat,
    },
    Error,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeGitChangeStat {
    pub additions: u64,
    pub deletions: u64,
    pub files: usize,
}

#[derive(Debug, Deserialize)]
struct HelperRpcResponse {
    id: Value,
    ok: bool,
    result: Option<Value>,
    error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchFileCandidate {
    pub relative_path: String,
    #[serde(default)]
    pub git_status: String,
    #[serde(default)]
    pub total_frecency_score: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAutocompleteResult {
    pub generation: u64,
    pub query: String,
    pub items: Vec<SearchFileCandidate>,
    pub total_matched: u32,
    pub total_files: u32,
}

#[derive(Debug, Deserialize)]
struct SearchWireResponse {
    request_id: u64,
    ok: bool,
    data: Option<Value>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchCreateData {
    handle: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchFilesData {
    #[serde(default)]
    items: Vec<SearchFileCandidate>,
    #[serde(default)]
    total_matched: u32,
    #[serde(default)]
    total_files: u32,
}

#[derive(Clone)]
struct CancelSignal {
    stopped: Arc<AtomicBool>,
    #[cfg(windows)]
    event: Arc<windows_pipe::WinEvent>,
}

impl CancelSignal {
    fn new() -> Self {
        Self {
            stopped: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            event: Arc::new(windows_pipe::WinEvent::new_or_null()),
        }
    }

    fn signal(&self) {
        self.stopped.store(true, Ordering::Release);
        #[cfg(windows)]
        self.event.signal();
    }

    fn is_signaled(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    #[cfg(windows)]
    fn event_handle(&self) -> isize {
        self.event.handle()
    }
}

#[cfg(windows)]
mod windows_pipe {
    use super::{CancelSignal, is_local_named_pipe};
    use std::ffi::{OsStr, c_void};
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::time::{Duration, Instant};

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_IO_PENDING: u32 = 997;
    const WAIT_OBJECT_0: u32 = 0;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: isize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        fn SetNamedPipeHandleState(
            h_named_pipe: isize,
            lp_mode: *const u32,
            lp_max_collection_count: *const u32,
            lp_collect_data_timeout: *const u32,
        ) -> i32;
        fn CreateEventW(
            lp_event_attributes: *mut c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
        fn ResetEvent(h_event: isize) -> i32;
        fn SetEvent(h_event: isize) -> i32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const isize,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        fn GetOverlappedResult(
            h_file: isize,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CancelIoEx(h_file: isize, lp_overlapped: *mut Overlapped) -> i32;
        fn ReadFile(
            h_file: isize,
            lp_buffer: *mut u8,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            h_file: isize,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    pub(super) struct WinEvent {
        handle: isize,
    }

    // SAFETY: Win32 event handles are thread-safe kernel objects closed once on drop.
    unsafe impl Send for WinEvent {}
    unsafe impl Sync for WinEvent {}

    impl WinEvent {
        fn new() -> io::Result<Self> {
            // SAFETY: creates an anonymous manual-reset non-signaled Win32 event.
            let handle = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
            if handle == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub(super) fn new_or_null() -> Self {
            Self::new().unwrap_or(Self { handle: 0 })
        }

        pub(super) fn handle(&self) -> isize {
            self.handle
        }

        pub(super) fn signal(&self) {
            if self.handle != 0 {
                // SAFETY: `self.handle` is a live Win32 event owned by `self`.
                unsafe {
                    let _ = SetEvent(self.handle);
                }
            }
        }
    }

    impl Drop for WinEvent {
        fn drop(&mut self) {
            if self.handle != 0 {
                // SAFETY: `self.handle` is owned by `self` and closed once on drop.
                unsafe {
                    let _ = CloseHandle(self.handle as *mut c_void);
                }
            }
        }
    }

    pub(super) struct OverlappedPipe {
        handle: isize,
        io_event: WinEvent,
        cancel: CancelSignal,
        timeout: Duration,
        deadline: Option<Instant>,
    }

    // SAFETY: `OverlappedPipe` owns its Win32 pipe and event handles exclusively.
    unsafe impl Send for OverlappedPipe {}

    impl Drop for OverlappedPipe {
        fn drop(&mut self) {
            // SAFETY: cancel any remaining I/O and close the owned Win32 pipe handle once.
            unsafe {
                let _ = CancelIoEx(self.handle, ptr::null_mut());
                let _ = CloseHandle(self.handle as *mut c_void);
            }
        }
    }

    fn cancel_error(msg: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionAborted, msg)
    }

    fn timeout_error(msg: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, msg)
    }

    impl OverlappedPipe {
        pub(super) fn connect(endpoint: &str, timeout: Duration, cancel: CancelSignal) -> io::Result<Self> {
            if !is_local_named_pipe(endpoint) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing non-local Windows named pipe endpoint",
                ));
            }
            let wide: Vec<u16> = OsStr::new(endpoint).encode_wide().chain(Some(0)).collect();
            let connect_deadline = Instant::now() + timeout;
            let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
            loop {
                if cancel.is_signaled() {
                    return Err(cancel_error("named pipe connect cancelled"));
                }
                // SAFETY: `wide` is NUL-terminated UTF-16 and flags request an overlapped local pipe.
                let handle = unsafe {
                    CreateFileW(
                        wide.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null_mut(),
                        OPEN_EXISTING,
                        flags,
                        0,
                    )
                };
                if handle != INVALID_HANDLE_VALUE {
                    let mode = PIPE_READMODE_BYTE;
                    // SAFETY: `handle` is a valid opened named pipe handle.
                    unsafe {
                        let _ = SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null());
                    }
                    let io_event = match WinEvent::new() {
                        Ok(ev) => ev,
                        Err(err) => {
                            // SAFETY: close the newly opened pipe handle on event creation failure.
                            unsafe {
                                let _ = CloseHandle(handle as *mut c_void);
                            }
                            return Err(err);
                        }
                    };
                    return Ok(Self {
                        handle,
                        io_event,
                        cancel,
                        timeout,
                        deadline: None,
                    });
                }
                // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_BUSY {
                    let rem = connect_deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(timeout_error("named pipe busy timeout"));
                    }
                    let wait_ms = rem.min(Duration::from_millis(50)).as_millis().max(1) as u32;
                    // SAFETY: `wide` is NUL-terminated UTF-16 and `wait_ms` is a bounded timeout.
                    unsafe {
                        let _ = WaitNamedPipeW(wide.as_ptr(), wait_ms);
                    }
                    continue;
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }

        pub(super) fn set_deadline(&mut self, deadline: Instant) {
            self.deadline = Some(deadline);
        }

        fn new_overlapped(&self) -> Overlapped {
            Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: self.io_event.handle(),
            }
        }

        fn remaining_timeout(&self) -> io::Result<Duration> {
            if self.cancel.is_signaled() {
                return Err(cancel_error("named pipe I/O cancelled"));
            }
            let Some(deadline) = self.deadline else {
                return Ok(self.timeout);
            };
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(timeout_error("named pipe I/O timed out"));
            }
            Ok(rem)
        }

        fn finish_overlapped(
            &self,
            ov: &mut Overlapped,
            wait_limit: Duration,
            broken_pipe_is_eof: bool,
        ) -> io::Result<usize> {
            let wait_ms = wait_limit.as_millis().min((u32::MAX - 1) as u128) as u32;
            let cancel_handle = self.cancel.event_handle();
            let handles = [self.io_event.handle(), cancel_handle];
            let count = if cancel_handle != 0 { 2 } else { 1 };
            // SAFETY: `handles[..count]` are valid live Win32 event handles owned for this call.
            let wait_rc = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, wait_ms) };
            let mut transferred = 0u32;
            if wait_rc == WAIT_OBJECT_0 {
                // SAFETY: `ov` is live on stack and its event was just signaled by the kernel.
                let ok = unsafe { GetOverlappedResult(self.handle, ov, &mut transferred, 1) };
                if ok != 0 {
                    return Ok(transferred as usize);
                }
                // SAFETY: `GetLastError` reads the error for the failed `GetOverlappedResult`.
                let gerr = unsafe { GetLastError() };
                return if broken_pipe_is_eof && gerr == ERROR_BROKEN_PIPE {
                    Ok(0)
                } else {
                    Err(io::Error::from_raw_os_error(gerr as i32))
                };
            }
            let cancelled = wait_rc == WAIT_OBJECT_0 + 1 || self.cancel.is_signaled();
            // SAFETY: cancel and await IRP completion before releasing stack `ov` and caller buffer.
            let completed = unsafe {
                let _ = CancelIoEx(self.handle, ov);
                GetOverlappedResult(self.handle, ov, &mut transferred, 1) != 0
            };
            if completed && !cancelled {
                return Ok(transferred as usize);
            }
            Err(if cancelled {
                cancel_error("named pipe I/O cancelled")
            } else {
                timeout_error("named pipe I/O timed out")
            })
        }

        fn complete_io(
            &self,
            ok: i32,
            err: u32,
            transferred: u32,
            ov: &mut Overlapped,
            wait_limit: Duration,
            broken_pipe_is_eof: bool,
        ) -> io::Result<usize> {
            if ok != 0 {
                return Ok(transferred as usize);
            }
            if err != ERROR_IO_PENDING {
                return if broken_pipe_is_eof && err == ERROR_BROKEN_PIPE {
                    Ok(0)
                } else {
                    Err(io::Error::from_raw_os_error(err as i32))
                };
            }
            self.finish_overlapped(ov, wait_limit, broken_pipe_is_eof)
        }
    }

    impl Read for OverlappedPipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let wait_limit = self.remaining_timeout()?;
            let to_read = buf.len().min(u32::MAX as usize) as u32;
            let mut ov = self.new_overlapped();
            let mut transferred = 0u32;
            // SAFETY: `self.handle`, `buf`, and `ov` stay live until `finish_overlapped` completes.
            let (ok, err) = unsafe {
                let _ = ResetEvent(self.io_event.handle());
                let ok = ReadFile(self.handle, buf.as_mut_ptr(), to_read, &mut transferred, &mut ov);
                let err = if ok == 0 { GetLastError() } else { 0 };
                (ok, err)
            };
            self.complete_io(ok, err, transferred, &mut ov, wait_limit, true)
        }
    }

    impl Write for OverlappedPipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let wait_limit = self.remaining_timeout()?;
            let to_write = buf.len().min(u32::MAX as usize) as u32;
            let mut ov = self.new_overlapped();
            let mut transferred = 0u32;
            // SAFETY: `self.handle`, `buf`, and `ov` stay live until `finish_overlapped` completes.
            let (ok, err) = unsafe {
                let _ = ResetEvent(self.io_event.handle());
                let ok = WriteFile(self.handle, buf.as_ptr(), to_write, &mut transferred, &mut ov);
                let err = if ok == 0 { GetLastError() } else { 0 };
                (ok, err)
            };
            self.complete_io(ok, err, transferred, &mut ov, wait_limit, false)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

enum IpcStream {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    #[cfg(windows)]
    Pipe(windows_pipe::OverlappedPipe),
}

impl IpcStream {
    fn connect(endpoint: &str, timeout: Duration, cancel: CancelSignal) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let _ = cancel;
            let stream = std::os::unix::net::UnixStream::connect(endpoint)?;
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));
            Ok(Self::Unix(stream))
        }
        #[cfg(windows)]
        {
            Ok(Self::Pipe(windows_pipe::OverlappedPipe::connect(endpoint, timeout, cancel)?))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (endpoint, timeout, cancel);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "IPC streams unsupported on this platform",
            ))
        }
    }

    fn set_deadline(&mut self, deadline: Instant) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1));
                let _ = s.set_read_timeout(Some(rem));
                let _ = s.set_write_timeout(Some(rem));
            }
            #[cfg(windows)]
            Self::Pipe(p) => p.set_deadline(deadline),
        }
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            #[cfg(windows)]
            Self::Pipe(f) => f.read(buf),
        }
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            #[cfg(windows)]
            Self::Pipe(f) => f.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            #[cfg(windows)]
            Self::Pipe(f) => f.flush(),
        }
    }
}

fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> io::Result<String> {
    let mut raw = Vec::new();
    let mut total = 0usize;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if raw.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "IPC closed"));
            }
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if total + pos > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC response exceeded max line size",
                ));
            }
            raw.extend_from_slice(&chunk[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = chunk.len();
        if total + len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC response exceeded max line size",
            ));
        }
        raw.extend_from_slice(chunk);
        total += len;
        reader.consume(len);
    }
    String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_ndjson_line(writer: &mut impl Write, payload: &Value) -> Result<(), String> {
    let mut wire = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    wire.push('\n');
    writer
        .write_all(wire.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|e| e.to_string())
}

fn serialize_process_env_json() -> String {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    serde_json::to_string(&env_map).unwrap_or_else(|_| "{}".to_string())
}

/// Perform a single `git_changes` JSON-NDJSON round-trip over `endpoint` (called on worker thread).
pub fn fetch_git_changes_once(
    endpoint: &str,
    cwd: &Path,
    timeout: Duration,
) -> ServiceOutcome<GitChangeSummary> {
    let env_json = serialize_process_env_json();
    let mut wire_buf = Vec::new();
    fetch_git_changes_with_cancel(endpoint, cwd, timeout, &CancelSignal::new(), &env_json, &mut wire_buf)
}

fn fetch_git_changes_with_cancel(
    endpoint: &str,
    cwd: &Path,
    timeout: Duration,
    cancel: &CancelSignal,
    env_json: &str,
    wire_buf: &mut Vec<u8>,
) -> ServiceOutcome<GitChangeSummary> {
    let Some((root, branch)) = find_git_root_and_branch(cwd) else {
        return ServiceOutcome::Unavailable("not a git repository".to_string());
    };
    let deadline = Instant::now() + timeout;
    let Ok(mut stream) = IpcStream::connect(endpoint, timeout, cancel.clone()) else {
        return ServiceOutcome::Unavailable("metis_serve_ipc daemon unavailable".to_string());
    };
    stream.set_deadline(deadline);
    wire_buf.clear();
    wire_buf.extend_from_slice(br#"{"id":1,"op":"git_changes","cwd":"#);
    if let Err(e) = serde_json::to_writer(&mut *wire_buf, &*cwd.to_string_lossy()) {
        return ServiceOutcome::Unavailable(e.to_string());
    }
    wire_buf.extend_from_slice(br#","root":"#);
    if let Err(e) = serde_json::to_writer(&mut *wire_buf, &*root.to_string_lossy()) {
        return ServiceOutcome::Unavailable(e.to_string());
    }
    wire_buf.extend_from_slice(br#","env":"#);
    wire_buf.extend_from_slice(env_json.as_bytes());
    wire_buf.extend_from_slice(b"}\n");
    if let Err(e) = stream.write_all(wire_buf).and_then(|()| stream.flush()) {
        return ServiceOutcome::Unavailable(e.to_string());
    }
    let mut reader = BufReader::new(stream);
    let line = match read_bounded_line(&mut reader, MAX_RESPONSE_LINE_BYTES) {
        Ok(l) => l,
        Err(e) => return ServiceOutcome::Unavailable(e.to_string()),
    };
    let resp: HelperRpcResponse = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => return ServiceOutcome::Unavailable(format!("invalid helper JSON: {e}")),
    };
    if resp.id != json!(1) || !resp.ok {
        return ServiceOutcome::Unavailable(
            resp.error.unwrap_or_else(|| "git_changes failed".to_string()),
        );
    }
    let Some(result_val) = resp.result else {
        return ServiceOutcome::Unavailable("missing git_changes result".to_string());
    };
    match serde_json::from_value::<ServeGitChangesPayload>(result_val) {
        Ok(ServeGitChangesPayload::Sample { stat, .. }) => ServiceOutcome::Ready(GitChangeSummary {
            branch,
            additions: stat.additions,
            deletions: stat.deletions,
            modified_files: stat.files,
        }),
        Ok(ServeGitChangesPayload::Error) => {
            ServiceOutcome::Unavailable("git_changes returned error".to_string())
        }
        Err(e) => ServiceOutcome::Unavailable(format!("invalid git_changes payload: {e}")),
    }
}

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

struct CoalescingWorker<Req: Send + 'static, Res: Send + 'static> {
    slot: Arc<(Mutex<Option<Req>>, Condvar)>,
    cancel: CancelSignal,
    rx: mpsc::Receiver<Res>,
    wake_cb: Arc<Mutex<Option<WakeCallback>>>,
    worker: Option<JoinHandle<()>>,
}

impl<Req: Send + 'static, Res: Send + 'static> CoalescingWorker<Req, Res> {
    fn spawn<S, F, C>(
        thread_name: &str,
        init_state: impl FnOnce(CancelSignal) -> S + Send + 'static,
        mut handle: F,
        on_exit: C,
    ) -> Self
    where
        F: FnMut(&mut S, Req) -> Res + Send + 'static,
        C: FnOnce(&mut S) + Send + 'static,
    {
        let slot = Arc::new((Mutex::new(None::<Req>), Condvar::new()));
        let cancel = CancelSignal::new();
        let (tx, rx) = mpsc::channel();
        let wake_cb: Arc<Mutex<Option<WakeCallback>>> = Arc::new(Mutex::new(None));
        let slot_bg = Arc::clone(&slot);
        let cancel_bg = cancel.clone();
        let wake_bg = Arc::clone(&wake_cb);

        let worker = thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                let mut state = init_state(cancel_bg.clone());
                while !cancel_bg.is_signaled() {
                    let req = {
                        let (lock, cvar) = &*slot_bg;
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        while guard.is_none() && !cancel_bg.is_signaled() {
                            let Ok(g) = cvar.wait(guard) else {
                                on_exit(&mut state);
                                return;
                            };
                            guard = g;
                        }
                        if cancel_bg.is_signaled() {
                            break;
                        }
                        guard.take()
                    };
                    if let Some(item) = req {
                        let res = handle(&mut state, item);
                        if tx.send(res).is_err() {
                            break;
                        }
                        let cb = wake_bg.lock().ok().and_then(|g| g.as_ref().cloned());
                        if let Some(cb) = cb {
                            cb();
                        }
                    }
                }
                on_exit(&mut state);
            })
            .ok();

        Self {
            slot,
            cancel,
            rx,
            wake_cb,
            worker,
        }
    }

    fn set_wake_cb(&self, cb: Option<WakeCallback>) {
        if let Ok(mut guard) = self.wake_cb.lock() {
            *guard = cb;
        }
    }

    fn enqueue(&self, req: Req) {
        let (lock, cvar) = &*self.slot;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(req);
            cvar.notify_one();
        }
    }

    fn poll_latest(&self) -> Option<Res> {
        let mut latest = None;
        while let Ok(item) = self.rx.try_recv() {
            latest = Some(item);
        }
        latest
    }
}

impl<Req: Send + 'static, Res: Send + 'static> Drop for CoalescingWorker<Req, Res> {
    fn drop(&mut self) {
        self.cancel.signal();
        let (lock, cvar) = &*self.slot;
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct ServeWorkerState {
    cancel: CancelSignal,
    env_json: String,
    wire_buf: Vec<u8>,
}

/// Non-blocking coalescing client for `metis_serve_ipc` git summary queries.
pub struct ServeIpcClient {
    worker: CoalescingWorker<PathBuf, ServiceOutcome<GitChangeSummary>>,
}

impl ServeIpcClient {
    pub fn new(endpoint: String) -> Self {
        Self::with_timeout(endpoint, DEFAULT_IO_TIMEOUT)
    }

    pub fn with_timeout(endpoint: String, timeout: Duration) -> Self {
        let env_json = serialize_process_env_json();
        let worker = CoalescingWorker::spawn(
            "metis-serve-ipc-client",
            move |cancel| ServeWorkerState {
                cancel,
                env_json,
                wire_buf: Vec::with_capacity(4096),
            },
            move |state, path: PathBuf| {
                fetch_git_changes_with_cancel(
                    &endpoint,
                    &path,
                    timeout,
                    &state.cancel,
                    &state.env_json,
                    &mut state.wire_buf,
                )
            },
            |_| {},
        );
        Self { worker }
    }

    pub fn set_wake_cb(&self, cb: Option<WakeCallback>) {
        self.worker.set_wake_cb(cb);
    }

    pub fn with_wake_cb(self, cb: WakeCallback) -> Self {
        self.worker.set_wake_cb(Some(cb));
        self
    }

    /// Schedule a non-blocking git summary refresh for `cwd` (latest-wins coalescing).
    pub fn request_git_changes(&self, cwd: PathBuf) {
        self.worker.enqueue(cwd);
    }

    /// Non-blocking poll for the latest completed git summary (drains stale updates).
    pub fn poll_git_changes(&self) -> Option<ServiceOutcome<GitChangeSummary>> {
        self.worker.poll_latest()
    }
}

#[derive(Debug, Clone)]
struct SearchJob {
    generation: u64,
    base_path: PathBuf,
    query: String,
    limit: u32,
}

/// Non-blocking coalescing client for `metis_search_daemon` instant `@` file autocomplete.
pub struct SearchDaemonClient {
    worker: CoalescingWorker<SearchJob, ServiceOutcome<FileAutocompleteResult>>,
    next_gen: AtomicU64,
}

impl SearchDaemonClient {
    pub fn new(endpoint: String) -> Self {
        Self::with_timeout(endpoint, DEFAULT_IO_TIMEOUT)
    }

    pub fn with_timeout(endpoint: String, timeout: Duration) -> Self {
        let worker = CoalescingWorker::spawn(
            "metis-search-daemon-client",
            move |cancel| SearchWorkerConn::new(endpoint, timeout, cancel),
            |conn, job| conn.query_files(&job),
            SearchWorkerConn::destroy_handle,
        );
        Self {
            worker,
            next_gen: AtomicU64::new(1),
        }
    }

    pub fn set_wake_cb(&self, cb: Option<WakeCallback>) {
        self.worker.set_wake_cb(cb);
    }

    pub fn with_wake_cb(self, cb: WakeCallback) -> Self {
        self.worker.set_wake_cb(Some(cb));
        self
    }

    /// Enqueue an asynchronous `@` fuzzy file search (never blocks; supersedes older unstarted query).
    /// Returns the monotonic generation number for stale-result filtering.
    pub fn request_file_search(&self, base_path: PathBuf, query: String, limit: u32) -> u64 {
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        self.worker.enqueue(SearchJob {
            generation,
            base_path,
            query,
            limit: limit.clamp(1, 200),
        });
        generation
    }

    /// Non-blocking poll for the latest completed autocomplete result.
    pub fn poll_file_search(&self) -> Option<ServiceOutcome<FileAutocompleteResult>> {
        self.worker.poll_latest()
    }
}

struct SearchWorkerConn {
    endpoint: String,
    timeout: Duration,
    cancel: CancelSignal,
    reader: Option<BufReader<IpcStream>>,
    active_handle: Option<(PathBuf, u64)>,
    req_id: u64,
}

impl SearchWorkerConn {
    fn new(endpoint: String, timeout: Duration, cancel: CancelSignal) -> Self {
        Self {
            endpoint,
            timeout,
            cancel,
            reader: None,
            active_handle: None,
            req_id: 1,
        }
    }

    fn reset(&mut self) {
        self.reader = None;
        self.active_handle = None;
    }

    fn next_id(&mut self) -> u64 {
        let id = self.req_id;
        self.req_id = self.req_id.saturating_add(1);
        id
    }

    fn send_and_recv(&mut self, op: &str, params: Value) -> Result<Option<Value>, String> {
        if self.cancel.is_signaled() {
            self.reset();
            return Err("metis_search_daemon cancelled".to_string());
        }
        let deadline = Instant::now() + self.timeout;
        if self.reader.is_none() {
            let stream = IpcStream::connect(&self.endpoint, self.timeout, self.cancel.clone())
                .map_err(|_| "metis_search_daemon unavailable".to_string())?;
            self.reader = Some(BufReader::new(stream));
        }
        let id = self.next_id();
        let req = json!({ "request_id": id, "op": op, "params": params });
        let Some(reader) = self.reader.as_mut() else {
            return Err("metis_search_daemon disconnected".to_string());
        };
        reader.get_mut().set_deadline(deadline);
        if let Err(e) = write_ndjson_line(reader.get_mut(), &req) {
            self.reset();
            return Err(e);
        }
        let resp_line = match read_bounded_line(reader, MAX_RESPONSE_LINE_BYTES) {
            Ok(l) => l,
            Err(e) => {
                self.reset();
                return Err(e.to_string());
            }
        };
        let resp: SearchWireResponse = serde_json::from_str(&resp_line)
            .map_err(|e| format!("invalid search daemon JSON: {e}"))?;
        if resp.request_id != id {
            self.reset();
            return Err("mismatched search daemon request_id".to_string());
        }
        if !resp.ok {
            return Err(resp.error.unwrap_or_else(|| "search daemon error".to_string()));
        }
        Ok(resp.data)
    }

    fn ensure_handle(&mut self, base_path: &Path) -> Result<u64, String> {
        if let Some((ref cur_path, handle)) = self.active_handle
            && cur_path == base_path
        {
            return Ok(handle);
        }
        self.destroy_handle();
        let data = self
            .send_and_recv("create", json!({ "basePath": base_path.to_string_lossy() }))?
            .ok_or_else(|| "missing create data".to_string())?;
        let parsed: SearchCreateData =
            serde_json::from_value(data).map_err(|e| format!("invalid create data: {e}"))?;
        self.active_handle = Some((base_path.to_path_buf(), parsed.handle));
        Ok(parsed.handle)
    }

    fn destroy_handle(&mut self) {
        if self.cancel.is_signaled() {
            self.reset();
            return;
        }
        if let Some((_, handle)) = self.active_handle.take()
            && self.reader.is_some()
        {
            let _ = self.send_and_recv("destroy", json!({ "handle": handle }));
        }
    }

    fn query_files(&mut self, job: &SearchJob) -> ServiceOutcome<FileAutocompleteResult> {
        let handle = match self.ensure_handle(&job.base_path) {
            Ok(h) => h,
            Err(e) => return ServiceOutcome::Unavailable(e),
        };
        let data = match self.send_and_recv(
            "files",
            json!({
                "handle": handle,
                "query": job.query,
                "offset": 0,
                "pageSize": job.limit,
            }),
        ) {
            Ok(Some(v)) => v,
            Ok(None) => return ServiceOutcome::Unavailable("empty files response".to_string()),
            Err(e) => return ServiceOutcome::Unavailable(e),
        };
        match serde_json::from_value::<SearchFilesData>(data) {
            Ok(parsed) => ServiceOutcome::Ready(FileAutocompleteResult {
                generation: job.generation,
                query: job.query.clone(),
                items: parsed.items,
                total_matched: parsed.total_matched,
                total_files: parsed.total_files,
            }),
            Err(e) => ServiceOutcome::Unavailable(format!("invalid files payload: {e}")),
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::ffi::{OsStr, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_PIPE_CONNECTED: u32 = 535;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut c_void,
        ) -> isize;
        fn ConnectNamedPipe(h_named_pipe: isize, lp_overlapped: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: isize) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    #[test]
    fn windows_pipe_write_all_aborts_without_retrying_when_cancelled() {
        let pipe_name = format!(r"\\.\pipe\metis-test-write-cancel-{}", std::process::id());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let srv_name = pipe_name.clone();
        let srv = thread::spawn(move || {
            let wide: Vec<u16> = OsStr::new(&srv_name).encode_wide().chain(Some(0)).collect();
            let pipe = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    64,
                    64,
                    0,
                    ptr::null_mut(),
                )
            };
            assert_ne!(pipe, INVALID_HANDLE_VALUE);
            let _ = ready_tx.send(());
            let connected = unsafe {
                ConnectNamedPipe(pipe, ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED
            };
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            if connected {
                unsafe {
                    let _ = DisconnectNamedPipe(pipe);
                }
            }
            unsafe {
                let _ = CloseHandle(pipe as *mut c_void);
            }
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).expect("pipe ready");

        let cancel = CancelSignal::new();
        let mut pipe = windows_pipe::OverlappedPipe::connect(
            &pipe_name,
            Duration::from_secs(5),
            cancel.clone(),
        )
        .expect("connect overlapped pipe");
        pipe.set_deadline(Instant::now() + Duration::from_secs(5));

        let cancel_bg = cancel.clone();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            cancel_bg.signal();
        });

        let payload = vec![b'a'; 256 * 1024];
        let start = Instant::now();
        let err = pipe.write_all(&payload).expect_err("blocked write_all must abort on cancel");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(start.elapsed() < Duration::from_secs(1));
        let _ = trigger.join();

        let pre_start = Instant::now();
        let pre_err = write_ndjson_line(&mut pipe, &json!({ "op": "git_changes" }))
            .expect_err("pre-cancelled write_ndjson_line must not retry");
        assert!(pre_err.contains("cancelled"), "unexpected error: {pre_err}");
        assert!(pre_start.elapsed() < Duration::from_millis(200));

        drop(pipe);
        let _ = release_tx.send(());
        let _ = srv.join();
    }
}
