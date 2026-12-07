use std::io::{self, BufReader, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::protocol::{MAX_LINE_BYTES, Request, Response};
use crate::{
    ConnContext, DaemonState, ReadLineStatus, SharedWriter, WorkQueue, dispatch_request,
    read_bounded_line, send_response, spawn_workers,
};

#[cfg(unix)]
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn emit_ready(notify_ready: bool) {
    if !notify_ready {
        return;
    }
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let _ = out.write_all(b"READY\n");
    let _ = out.flush();
}

struct IpcConnections {
    active_conns: AtomicUsize,
    last_activity: Mutex<Instant>,
}

impl IpcConnections {
    fn new() -> Self {
        Self {
            active_conns: AtomicUsize::new(0),
            last_activity: Mutex::new(Instant::now()),
        }
    }

    fn touch(&self) {
        *self.last_activity.lock() = Instant::now();
    }

    fn on_connect(&self) {
        self.active_conns.fetch_add(1, Ordering::SeqCst);
        self.touch();
    }

    fn on_disconnect(&self) {
        self.active_conns.fetch_sub(1, Ordering::SeqCst);
        self.touch();
    }

    fn is_idle_expired(&self, state: &DaemonState, idle_timeout_ms: u64) -> bool {
        if idle_timeout_ms == 0 || self.active_conns.load(Ordering::SeqCst) > 0 {
            return false;
        }
        if !state.is_quiescent() {
            return false;
        }
        self.last_activity.lock().elapsed() >= Duration::from_millis(idle_timeout_ms)
    }
}

fn serve_ipc_connection<R, W>(
    mut reader: R,
    writer: W,
    state: Arc<DaemonState>,
    queue: Arc<WorkQueue>,
    conns: Arc<IpcConnections>,
) where
    R: io::BufRead,
    W: Write + Send + 'static,
{
    let shared_writer: SharedWriter = Arc::new(Mutex::new(Box::new(writer)));
    let conn_ctx = Arc::new(ConnContext::new_ipc());

    loop {
        match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
            Ok(ReadLineStatus::Eof) => break,
            Ok(ReadLineStatus::TooLong) => {
                send_response(
                    &shared_writer,
                    &state,
                    &Response::err(0, "Request exceeds maximum frame size"),
                    false,
                );
            }
            Ok(ReadLineStatus::Line(line)) => {
                conns.touch();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match Request::parse(trimmed) {
                    Ok(req) => {
                        if !dispatch_request(req, &state, &queue, &shared_writer, Some(&conn_ctx)) {
                            break;
                        }
                    }
                    Err((request_id, error)) => {
                        send_response(
                            &shared_writer,
                            &state,
                            &Response::err(request_id, error),
                            false,
                        );
                    }
                }
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::InvalidData {
                    send_response(
                        &shared_writer,
                        &state,
                        &Response::err(0, error.to_string()),
                        false,
                    );
                    continue;
                }
                break;
            }
        }
    }

    // Atomically mark this connection closed and release any owned handles so
    // an in-flight `Create` finishing later will immediately detach its handle.
    let leaked = conn_ctx.close_and_drain();
    for handle in leaked {
        if let Some(instance) = state.detach_instance(handle) {
            instance.close_resources();
        }
    }
    conns.on_disconnect();
}

#[cfg(unix)]
pub fn run_ipc_server(
    endpoint: &str,
    idle_timeout_ms: u64,
    cache_budget_mb: u64,
    notify_ready: bool,
) -> Result<(), String> {
    use std::fs;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    let path = Path::new(endpoint);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create socket directory {}: {e}", parent.display()))?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }

    let lock_path = {
        let mut s = path.as_os_str().to_os_string();
        s.push(".lock");
        std::path::PathBuf::from(s)
    };
    let startup_lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .ok();
    if let Some(ref f) = startup_lock {
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
        let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
    }

    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            emit_ready(notify_ready);
            return Ok(());
        }
        let _ = fs::remove_file(path);
    }

    let listener = match UnixListener::bind(path) {
        Ok(l) => l,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                emit_ready(notify_ready);
                return Ok(());
            }
            let _ = fs::remove_file(path);
            UnixListener::bind(path)
                .map_err(|e| format!("Failed to bind search daemon UDS {}: {e}", path.display()))?
        }
        Err(err) => {
            return Err(format!("Failed to bind search daemon UDS {}: {err}", path.display()));
        }
    };
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    let bound_socket_id = fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()));
    drop(startup_lock);
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to set UDS nonblocking: {e}"))?;

    let state = Arc::new(DaemonState::new(cache_budget_mb));
    let queue = Arc::new(WorkQueue::new());
    let workers = spawn_workers(&queue);
    let conns = Arc::new(IpcConnections::new());

    emit_ready(notify_ready);

    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if !verify_peer_uid(&stream) {
                    continue;
                }
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let Ok(write_stream) = stream.try_clone() else {
                    continue;
                };
                conns.on_connect();
                let st = Arc::clone(&state);
                let q = Arc::clone(&queue);
                let c = Arc::clone(&conns);
                thread::spawn(move || {
                    serve_ipc_connection(BufReader::new(stream), BufWriter::new(write_stream), st, q, c);
                });
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if conns.is_idle_expired(&state, idle_timeout_ms) {
                    break;
                }
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(_) => {
                if conns.is_idle_expired(&state, idle_timeout_ms) {
                    break;
                }
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }

    state.request_shutdown(None);
    state.close_all_handles();
    queue.close();
    for worker in workers {
        let _ = worker.join();
    }
    state.wait_for_in_flight_zero(Duration::from_secs(2));
    let shutdown_lock = fs::OpenOptions::new().read(true).write(true).open(&lock_path).ok();
    if let Some(ref f) = shutdown_lock {
        let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
    }
    if let Some(expected_id) = bound_socket_id {
        let current_id = fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()));
        if current_id == Some(expected_id) {
            let _ = fs::remove_file(path);
        }
    }
    drop(shutdown_lock);
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_peer_uid(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    rc == 0 && cred.uid == unsafe { libc::geteuid() }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn verify_peer_uid(_stream: &std::os::unix::net::UnixStream) -> bool {
    true
}

#[cfg(windows)]
pub fn run_ipc_server(
    endpoint: &str,
    idle_timeout_ms: u64,
    cache_budget_mb: u64,
    notify_ready: bool,
) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_IO_PENDING: u32 = 997;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: isize,
    }

    unsafe extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut core::ffi::c_void,
        ) -> isize;
        fn ConnectNamedPipe(h_named_pipe: isize, lp_overlapped: *mut Overlapped) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: isize) -> i32;
        fn CreateEventW(
            lp_event_attributes: *mut core::ffi::c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
        fn ResetEvent(h_event: isize) -> i32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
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
        fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }

    struct SharedPipeHandle {
        handle: isize,
    }
    unsafe impl Send for SharedPipeHandle {}
    unsafe impl Sync for SharedPipeHandle {}
    impl Drop for SharedPipeHandle {
        fn drop(&mut self) {
            unsafe {
                DisconnectNamedPipe(self.handle);
                CloseHandle(self.handle as *mut core::ffi::c_void);
            }
        }
    }

    struct OverlappedPipeIo {
        pipe: Arc<SharedPipeHandle>,
        event: isize,
    }
    unsafe impl Send for OverlappedPipeIo {}
    impl OverlappedPipeIo {
        fn new(pipe: Arc<SharedPipeHandle>) -> Result<Self, String> {
            let event = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
            if event == 0 {
                return Err("CreateEventW failed".to_owned());
            }
            Ok(Self { pipe, event })
        }
    }
    impl Drop for OverlappedPipeIo {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.event as *mut core::ffi::c_void); }
        }
    }
    impl Read for OverlappedPipeIo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let to_read = buf.len().min(u32::MAX as usize) as u32;
            let mut ov = Overlapped {
                internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: self.event,
            };
            let mut transferred: u32 = 0;
            unsafe {
                ResetEvent(self.event);
                if ReadFile(self.pipe.handle, buf.as_mut_ptr(), to_read, &mut transferred, &mut ov) != 0 {
                    return Ok(transferred as usize);
                }
                let err = GetLastError();
                if err != ERROR_IO_PENDING {
                    return if err == 109 { Ok(0) } else { Err(io::Error::from_raw_os_error(err as i32)) };
                }
                if GetOverlappedResult(self.pipe.handle, &mut ov, &mut transferred, 1) != 0 {
                    Ok(transferred as usize)
                } else {
                    let gerr = GetLastError();
                    if gerr == 109 { Ok(0) } else { Err(io::Error::from_raw_os_error(gerr as i32)) }
                }
            }
        }
    }
    impl Write for OverlappedPipeIo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let to_write = buf.len().min(u32::MAX as usize) as u32;
            let mut ov = Overlapped {
                internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: self.event,
            };
            let mut transferred: u32 = 0;
            unsafe {
                ResetEvent(self.event);
                if WriteFile(self.pipe.handle, buf.as_ptr(), to_write, &mut transferred, &mut ov) != 0 {
                    return Ok(transferred as usize);
                }
                let err = GetLastError();
                if err != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
                if GetOverlappedResult(self.pipe.handle, &mut ov, &mut transferred, 1) != 0 {
                    Ok(transferred as usize)
                } else {
                    Err(io::Error::from_raw_os_error(GetLastError() as i32))
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    let wide_name: Vec<u16> = OsStr::new(endpoint).encode_wide().chain(Some(0)).collect();
    let create_instance = |first: bool| -> Result<Option<isize>, String> {
        let open_mode = PIPE_ACCESS_DUPLEX
            | FILE_FLAG_OVERLAPPED
            | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        let h = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(), open_mode, pipe_mode, PIPE_UNLIMITED_INSTANCES,
                65536, 65536, 0, ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            if first && err == ERROR_ACCESS_DENIED {
                return Ok(None);
            }
            return Err(format!("CreateNamedPipeW failed for {endpoint}: win32 error {err}"));
        }
        Ok(Some(h))
    };

    let Some(mut pipe_handle) = create_instance(true)? else {
        emit_ready(notify_ready);
        return Ok(());
    };

    let state = Arc::new(DaemonState::new(cache_budget_mb));
    let queue = Arc::new(WorkQueue::new());
    let workers = spawn_workers(&queue);
    let conns = Arc::new(IpcConnections::new());

    emit_ready(notify_ready);

    let connect_event = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
    if connect_event == 0 {
        unsafe { CloseHandle(pipe_handle as *mut core::ffi::c_void); }
        return Err("CreateEventW failed for connect loop".to_owned());
    }

    loop {
        let mut ov = Overlapped {
            internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: connect_event,
        };
        let connected = unsafe {
            ResetEvent(connect_event);
            if ConnectNamedPipe(pipe_handle, &mut ov) != 0 {
                true
            } else {
                let err = GetLastError();
                if err == ERROR_PIPE_CONNECTED {
                    true
                } else if err == ERROR_IO_PENDING {
                    let mut done = false;
                    loop {
                        let w = WaitForSingleObject(connect_event, 100);
                        if w == WAIT_OBJECT_0 {
                            let mut bytes: u32 = 0;
                            done = GetOverlappedResult(pipe_handle, &mut ov, &mut bytes, 0) != 0;
                            break;
                        }
                        if w == WAIT_TIMEOUT {
                            if conns.is_idle_expired(&state, idle_timeout_ms) {
                                CancelIoEx(pipe_handle, &mut ov);
                                let _ = WaitForSingleObject(connect_event, INFINITE);
                                break;
                            }
                            continue;
                        }
                        break;
                    }
                    done
                } else {
                    false
                }
            }
        };

        if !connected {
            unsafe { CloseHandle(pipe_handle as *mut core::ffi::c_void); }
            if conns.is_idle_expired(&state, idle_timeout_ms) {
                break;
            }
            match create_instance(false)? {
                Some(h) => { pipe_handle = h; continue; }
                None => break,
            }
        }

        let shared = Arc::new(SharedPipeHandle { handle: pipe_handle });
        let next_handle = create_instance(false)?;
        if let (Ok(r_io), Ok(w_io)) = (
            OverlappedPipeIo::new(Arc::clone(&shared)),
            OverlappedPipeIo::new(shared),
        ) {
            conns.on_connect();
            let st = Arc::clone(&state);
            let q = Arc::clone(&queue);
            let c = Arc::clone(&conns);
            thread::spawn(move || {
                serve_ipc_connection(BufReader::new(r_io), BufWriter::new(w_io), st, q, c);
            });
        }
        match next_handle {
            Some(h) => pipe_handle = h,
            None => break,
        }
    }

    unsafe { CloseHandle(connect_event as *mut core::ffi::c_void); }
    state.request_shutdown(None);
    state.close_all_handles();
    queue.close();
    for worker in workers {
        let _ = worker.join();
    }
    state.wait_for_in_flight_zero(Duration::from_secs(2));
    Ok(())
}
