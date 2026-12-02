//! Same-user shared IPC server for `metis_web_worker`.
//!
//! - Unix (Linux / WSL2): Unix Domain Socket (`0o700` dir, `0o600` socket) + `SO_PEERCRED`.
//! - Windows: Overlapped Named Pipe with `PIPE_REJECT_REMOTE_CLIENTS`.

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::{
    ConcurrentDispatcher, MAX_REQUEST_LINE_BYTES, StdinEvent, WORKER_CONCURRENCY,
    read_line_bounded, write_json_line,
};

struct IpcTracker {
    active_conns: AtomicUsize,
    shutdown: AtomicBool,
    last_activity: Mutex<Instant>,
}

impl IpcTracker {
    fn new() -> Self {
        Self {
            active_conns: AtomicUsize::new(0),
            shutdown: AtomicBool::new(false),
            last_activity: Mutex::new(Instant::now()),
        }
    }

    fn touch(&self) {
        if let Ok(mut guard) = self.last_activity.lock() {
            *guard = Instant::now();
        }
    }

    fn is_idle_expired(&self, idle_ms: u64) -> bool {
        if idle_ms == 0 || self.active_conns.load(Ordering::Acquire) > 0 {
            return false;
        }
        self.last_activity
            .lock()
            .map(|t| t.elapsed() >= Duration::from_millis(idle_ms))
            .unwrap_or(false)
    }
}

fn serve_connection<R: BufRead, W: Write + Send + 'static>(
    mut reader: R,
    writer: W,
    tracker: &Arc<IpcTracker>,
) {
    tracker.active_conns.fetch_add(1, Ordering::AcqRel);
    tracker.touch();

    let shared_writer = Arc::new(Mutex::new(writer));
    let on_done_tracker = Arc::clone(tracker);
    let dispatcher = ConcurrentDispatcher::new(
        Arc::clone(&shared_writer),
        WORKER_CONCURRENCY,
        Some(Arc::new(move || on_done_tracker.touch())),
    );

    loop {
        if tracker.shutdown.load(Ordering::Acquire) || dispatcher.should_stop() {
            break;
        }
        match read_line_bounded(&mut reader, MAX_REQUEST_LINE_BYTES) {
            Ok(StdinEvent::Eof) | Ok(StdinEvent::IoError) | Err(_) => break,
            Ok(StdinEvent::TooLong) => {
                tracker.touch();
                let resp = serde_json::json!({
                    "id": null,
                    "ok": false,
                    "error": format!(
                        "Request exceeds maximum line limit ({MAX_REQUEST_LINE_BYTES} bytes)"
                    ),
                });
                let failed = match shared_writer.lock() {
                    Ok(mut w) => write_json_line(&mut *w, &resp).is_err(),
                    Err(_) => true,
                };
                if failed {
                    break;
                }
            }
            Ok(StdinEvent::Line(line)) => {
                tracker.touch();
                if !dispatcher.submit(line) {
                    break;
                }
            }
        }
    }

    let shutdown_req = dispatcher.shutdown_requested();
    dispatcher.finish();
    if shutdown_req {
        tracker.shutdown.store(true, Ordering::Release);
    }
    tracker.touch();
    tracker.active_conns.fetch_sub(1, Ordering::AcqRel);
}

#[cfg(unix)]
pub fn serve_ipc(endpoint: &str, idle_ms: u64, notify_ready: bool) -> io::Result<()> {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    let path = Path::new(endpoint);
    if let Some(parent) = path.parent() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent)?;
    }

    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another metis_web_worker daemon is already serving {endpoint}"),
                ));
            }
            Err(_) => {
                let _ = fs::remove_file(path);
            }
        }
    }

    let listener = UnixListener::bind(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;

    if notify_ready {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "READY {}", std::process::id());
        let _ = stdout.flush();
    }

    let tracker = Arc::new(IpcTracker::new());
    let my_uid = unsafe { libc::geteuid() };

    loop {
        if tracker.shutdown.load(Ordering::Acquire) || tracker.is_idle_expired(idle_ms) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if !verify_peer_uid(stream.as_raw_fd(), my_uid) {
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let writer_stream = match stream.try_clone() {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let conn_tracker = Arc::clone(&tracker);
                let _ = thread::Builder::new()
                    .name("web-ipc-conn".into())
                    .spawn(move || {
                        let reader = BufReader::with_capacity(64 * 1024, stream);
                        let writer = BufWriter::with_capacity(64 * 1024, writer_stream);
                        serve_connection(reader, writer, &conn_tracker);
                    });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    let _ = fs::remove_file(path);
    Ok(())
}

#[cfg(unix)]
fn verify_peer_uid(fd: std::os::unix::io::RawFd, expected_uid: libc::uid_t) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
                &mut len,
            )
        };
        rc == 0 && cred.uid == expected_uid
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, expected_uid);
        true
    }
}

#[cfg(windows)]
pub fn serve_ipc(endpoint: &str, idle_ms: u64, notify_ready: bool) -> io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::ptr;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    const ERROR_IO_PENDING: u32 = 997;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buf: u32,
            in_buf: u32,
            default_timeout: u32,
            security: *mut c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut Overlapped) -> i32;
        fn CancelIo(handle: *mut c_void) -> i32;
        fn CreateEventW(
            attrs: *mut c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn GetLastError() -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    let wide_name: Vec<u16> = std::ffi::OsStr::new(endpoint)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let create_pipe = || -> io::Result<*mut c_void> {
        let h = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                ptr::null_mut(),
            )
        };
        if h.is_null() || h as isize == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(h)
        }
    };

    let mut next_pipe = create_pipe()?;
    if notify_ready {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "READY {}", std::process::id());
        let _ = stdout.flush();
    }

    let tracker = Arc::new(IpcTracker::new());

    loop {
        if tracker.shutdown.load(Ordering::Acquire) || tracker.is_idle_expired(idle_ms) {
            unsafe {
                CloseHandle(next_pipe);
            }
            break;
        }

        let event = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
        if event.is_null() {
            unsafe {
                CloseHandle(next_pipe);
            }
            return Err(io::Error::last_os_error());
        }

        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: event,
        };

        let ok = unsafe { ConnectNamedPipe(next_pipe, &mut ov) };
        let connected = if ok != 0 {
            true
        } else {
            match unsafe { GetLastError() } {
                ERROR_PIPE_CONNECTED => true,
                ERROR_IO_PENDING => loop {
                    if tracker.shutdown.load(Ordering::Acquire)
                        || tracker.is_idle_expired(idle_ms)
                    {
                        unsafe {
                            CancelIo(next_pipe);
                        }
                        break false;
                    }
                    let wait = unsafe { WaitForSingleObject(event, 50) };
                    if wait == WAIT_OBJECT_0 {
                        break true;
                    }
                    if wait != WAIT_TIMEOUT {
                        unsafe {
                            CancelIo(next_pipe);
                        }
                        break false;
                    }
                },
                _ => false,
            }
        };
        unsafe {
            CloseHandle(event);
        }

        if !connected {
            unsafe {
                CloseHandle(next_pipe);
            }
            break;
        }

        let client_pipe = next_pipe;
        next_pipe = match create_pipe() {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    CloseHandle(client_pipe);
                }
                break;
            }
        };

        let file = unsafe { std::fs::File::from_raw_handle(client_pipe as RawHandle) };
        let writer_file = match file.try_clone() {
            Ok(f) => f,
            Err(_) => continue,
        };
        let conn_tracker = Arc::clone(&tracker);
        let _ = thread::Builder::new()
            .name("web-ipc-conn".into())
            .spawn(move || {
                let reader = BufReader::with_capacity(64 * 1024, file);
                let writer = BufWriter::with_capacity(64 * 1024, writer_file);
                serve_connection(reader, writer, &conn_tracker);
            });
    }

    Ok(())
}
