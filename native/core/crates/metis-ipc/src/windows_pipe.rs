use std::ffi::{OsStr, c_void};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::server::{IpcServerConfig, emit_ready_line, handle_already_running};
use crate::{IdleTracker, is_local_named_pipe};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
const INVALID_HANDLE_VALUE: isize = -1;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_PIPE_BUSY: u32 = 231;
const ERROR_NO_DATA: u32 = 232;
const ERROR_PIPE_CONNECTED: u32 = 535;
const ERROR_IO_PENDING: u32 = 997;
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
    fn ConnectNamedPipe(h_named_pipe: isize, lp_overlapped: *mut Overlapped) -> i32;
    fn DisconnectNamedPipe(h_named_pipe: isize) -> i32;
    fn CreateEventW(
        lp_event_attributes: *mut c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> isize;
    fn ResetEvent(h_event: isize) -> i32;
    fn SetEvent(h_event: isize) -> i32;
    fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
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

pub struct WinEvent {
    handle: isize,
}

unsafe impl Send for WinEvent {}
unsafe impl Sync for WinEvent {}

impl WinEvent {
    pub fn new() -> io::Result<Self> {
        let handle = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
        if handle == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }

    pub fn new_or_null() -> Self {
        Self::new().unwrap_or(Self { handle: 0 })
    }

    pub fn handle(&self) -> isize {
        self.handle
    }

    pub fn signal(&self) {
        if self.handle != 0 {
            unsafe {
                let _ = SetEvent(self.handle);
            }
        }
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                let _ = CloseHandle(self.handle as *mut c_void);
            }
        }
    }
}

pub struct SharedPipeHandle {
    handle: isize,
    disconnect_on_drop: bool,
}

unsafe impl Send for SharedPipeHandle {}
unsafe impl Sync for SharedPipeHandle {}

impl SharedPipeHandle {
    pub fn cancel_io(&self) {
        unsafe {
            let _ = CancelIoEx(self.handle, ptr::null_mut());
        }
    }
}

impl Drop for SharedPipeHandle {
    fn drop(&mut self) {
        unsafe {
            if self.disconnect_on_drop {
                DisconnectNamedPipe(self.handle);
            } else {
                let _ = CancelIoEx(self.handle, ptr::null_mut());
            }
            CloseHandle(self.handle as *mut c_void);
        }
    }
}

pub struct OverlappedPipeIo {
    pipe: Arc<SharedPipeHandle>,
    event: WinEvent,
}

unsafe impl Send for OverlappedPipeIo {}

impl OverlappedPipeIo {
    pub fn new(pipe: Arc<SharedPipeHandle>) -> io::Result<Self> {
        Ok(Self {
            pipe,
            event: WinEvent::new()?,
        })
    }
}

impl Read for OverlappedPipeIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let to_read = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: self.event.handle(),
        };
        let mut transferred: u32 = 0;
        unsafe {
            ResetEvent(self.event.handle());
            if ReadFile(
                self.pipe.handle,
                buf.as_mut_ptr(),
                to_read,
                &mut transferred,
                &mut ov,
            ) != 0
            {
                return Ok(transferred as usize);
            }
            let err = GetLastError();
            if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                return Ok(0);
            }
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            if GetOverlappedResult(self.pipe.handle, &mut ov, &mut transferred, 1) != 0 {
                Ok(transferred as usize)
            } else {
                let gerr = GetLastError();
                if gerr == ERROR_BROKEN_PIPE || gerr == ERROR_NO_DATA {
                    Ok(0)
                } else {
                    Err(io::Error::from_raw_os_error(gerr as i32))
                }
            }
        }
    }
}

impl Write for OverlappedPipeIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let to_write = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: self.event.handle(),
        };
        let mut transferred: u32 = 0;
        unsafe {
            ResetEvent(self.event.handle());
            if WriteFile(
                self.pipe.handle,
                buf.as_ptr(),
                to_write,
                &mut transferred,
                &mut ov,
            ) != 0
            {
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

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn open_client_pipe(
    endpoint: &str,
    busy_retries: Option<u32>,
    timeout: Option<Duration>,
    is_cancelled: impl Fn() -> bool,
) -> io::Result<Arc<SharedPipeHandle>> {
    if !is_local_named_pipe(endpoint) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-local Windows named pipe endpoint: {endpoint}"),
        ));
    }
    let wide: Vec<u16> = OsStr::new(endpoint).encode_wide().chain(Some(0)).collect();
    let deadline = timeout.map(|d| Instant::now() + d);
    let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    let mut attempts = 0u32;
    loop {
        if is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "named pipe connect cancelled",
            ));
        }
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
            unsafe {
                let _ = SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null());
            }
            return Ok(Arc::new(SharedPipeHandle {
                handle,
                disconnect_on_drop: false,
            }));
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_BUSY {
            attempts += 1;
            if let Some(limit) = busy_retries
                && attempts >= limit
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "named pipe remained busy",
                ));
            }
            let wait_ms = if let Some(dl) = deadline {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "named pipe busy timeout",
                    ));
                }
                rem.min(Duration::from_millis(50)).as_millis().max(1) as u32
            } else {
                100
            };
            unsafe {
                let _ = WaitNamedPipeW(wide.as_ptr(), wait_ms);
            }
            continue;
        }
        return Err(io::Error::from_raw_os_error(err as i32));
    }
}

pub struct CancellablePipe {
    pipe: Arc<SharedPipeHandle>,
    io_event: WinEvent,
    cancel_stopped: Arc<AtomicBool>,
    cancel_event: Arc<WinEvent>,
    timeout: Duration,
    deadline: Option<Instant>,
}

unsafe impl Send for CancellablePipe {}

impl CancellablePipe {
    pub fn connect(
        endpoint: &str,
        timeout: Duration,
        cancel_stopped: Arc<AtomicBool>,
        cancel_event: Arc<WinEvent>,
    ) -> io::Result<Self> {
        let pipe = open_client_pipe(endpoint, None, Some(timeout), || {
            cancel_stopped.load(Ordering::Acquire)
        })?;
        let io_event = WinEvent::new()?;
        Ok(Self {
            pipe,
            io_event,
            cancel_stopped,
            cancel_event,
            timeout,
            deadline: None,
        })
    }

    pub fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    fn is_cancelled(&self) -> bool {
        self.cancel_stopped.load(Ordering::Acquire)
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
        if self.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "named pipe I/O cancelled",
            ));
        }
        let Some(deadline) = self.deadline else {
            return Ok(self.timeout);
        };
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe I/O timed out",
            ));
        }
        Ok(rem)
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
        let wait_ms = wait_limit.as_millis().min((u32::MAX - 1) as u128) as u32;
        let cancel_handle = self.cancel_event.handle();
        let handles = [self.io_event.handle(), cancel_handle];
        let count = if cancel_handle != 0 { 2 } else { 1 };
        let wait_rc = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, wait_ms) };
        let mut done_bytes = 0u32;
        if wait_rc == WAIT_OBJECT_0 {
            let res = unsafe { GetOverlappedResult(self.pipe.handle, ov, &mut done_bytes, 1) };
            if res != 0 {
                return Ok(done_bytes as usize);
            }
            let gerr = unsafe { GetLastError() };
            return if broken_pipe_is_eof && gerr == ERROR_BROKEN_PIPE {
                Ok(0)
            } else {
                Err(io::Error::from_raw_os_error(gerr as i32))
            };
        }
        let cancelled = wait_rc == WAIT_OBJECT_0 + 1 || self.is_cancelled();
        let completed = unsafe {
            let _ = CancelIoEx(self.pipe.handle, ov);
            GetOverlappedResult(self.pipe.handle, ov, &mut done_bytes, 1) != 0
        };
        if completed && !cancelled {
            return Ok(done_bytes as usize);
        }
        Err(if cancelled {
            io::Error::new(io::ErrorKind::ConnectionAborted, "named pipe I/O cancelled")
        } else {
            io::Error::new(io::ErrorKind::TimedOut, "named pipe I/O timed out")
        })
    }
}

impl Read for CancellablePipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let wait_limit = self.remaining_timeout()?;
        let to_read = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = self.new_overlapped();
        let mut transferred = 0u32;
        let (ok, err) = unsafe {
            let _ = ResetEvent(self.io_event.handle());
            let ok = ReadFile(
                self.pipe.handle,
                buf.as_mut_ptr(),
                to_read,
                &mut transferred,
                &mut ov,
            );
            let err = if ok == 0 { GetLastError() } else { 0 };
            (ok, err)
        };
        self.complete_io(ok, err, transferred, &mut ov, wait_limit, true)
    }
}

impl Write for CancellablePipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let wait_limit = self.remaining_timeout()?;
        let to_write = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = self.new_overlapped();
        let mut transferred = 0u32;
        let (ok, err) = unsafe {
            let _ = ResetEvent(self.io_event.handle());
            let ok = WriteFile(
                self.pipe.handle,
                buf.as_ptr(),
                to_write,
                &mut transferred,
                &mut ov,
            );
            let err = if ok == 0 { GetLastError() } else { 0 };
            (ok, err)
        };
        self.complete_io(ok, err, transferred, &mut ov, wait_limit, false)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn create_pipe_instance(wide_name: &[u16], first: bool) -> io::Result<Option<isize>> {
    let open_mode = PIPE_ACCESS_DUPLEX
        | FILE_FLAG_OVERLAPPED
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let h = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            65536,
            65536,
            0,
            ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        if first && err == ERROR_ACCESS_DENIED {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    Ok(Some(h))
}

pub(crate) struct WindowsPipeListener {
    config: IpcServerConfig,
    wide_name: Vec<u16>,
    pipe_handle: isize,
}

impl WindowsPipeListener {
    pub(crate) fn bind(config: IpcServerConfig) -> io::Result<Option<Self>> {
        let wide_name: Vec<u16> = OsStr::new(&config.endpoint)
            .encode_wide()
            .chain(Some(0))
            .collect();
        let Some(pipe_handle) = create_pipe_instance(&wide_name, true)? else {
            return handle_already_running(&config);
        };
        Ok(Some(Self {
            config,
            wide_name,
            pipe_handle,
        }))
    }

    pub(crate) fn serve<Q, S, H>(&mut self, is_quiescent: Q, should_stop: S, handle_conn: H)
    where
        Q: Fn() -> bool + Send + Sync + 'static,
        S: Fn() -> bool + Send + Sync + 'static,
        H: Fn(Box<dyn BufRead + Send>, Box<dyn Write + Send>, Arc<IdleTracker>)
            + Send
            + Sync
            + 'static,
    {
        emit_ready_line(self.config.ready_line.as_deref());

        let connect_event = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
        if connect_event == 0 {
            return;
        }

        let tracker = Arc::new(IdleTracker::new());
        let handler = Arc::new(handle_conn);
        let wait_ms = self.config.poll_interval.as_millis().clamp(1, u32::MAX as u128) as u32;

        loop {
            if should_stop() || tracker.is_idle_expired_when(self.config.idle_ms, &is_quiescent) {
                break;
            }
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: connect_event,
            };
            let connected = unsafe {
                ResetEvent(connect_event);
                if ConnectNamedPipe(self.pipe_handle, &mut ov) != 0 {
                    true
                } else {
                    match GetLastError() {
                        ERROR_PIPE_CONNECTED => true,
                        ERROR_IO_PENDING => loop {
                            let w = WaitForSingleObject(connect_event, wait_ms);
                            if w == WAIT_OBJECT_0 {
                                let mut bytes: u32 = 0;
                                break GetOverlappedResult(
                                    self.pipe_handle,
                                    &mut ov,
                                    &mut bytes,
                                    0,
                                ) != 0;
                            }
                            if w == WAIT_TIMEOUT {
                                if should_stop()
                                    || tracker.is_idle_expired_when(
                                        self.config.idle_ms,
                                        &is_quiescent,
                                    )
                                {
                                    CancelIoEx(self.pipe_handle, &mut ov);
                                    let _ = WaitForSingleObject(connect_event, INFINITE);
                                    break false;
                                }
                                continue;
                            }
                            CancelIoEx(self.pipe_handle, &mut ov);
                            let _ = WaitForSingleObject(connect_event, INFINITE);
                            break false;
                        },
                        _ => false,
                    }
                }
            };

            if !connected {
                unsafe {
                    CloseHandle(self.pipe_handle as *mut c_void);
                }
                self.pipe_handle = INVALID_HANDLE_VALUE;
                if should_stop()
                    || tracker.is_idle_expired_when(self.config.idle_ms, &is_quiescent)
                {
                    break;
                }
                match create_pipe_instance(&self.wide_name, false) {
                    Ok(Some(h)) => {
                        self.pipe_handle = h;
                        continue;
                    }
                    _ => break,
                }
            }

            let shared = Arc::new(SharedPipeHandle {
                handle: self.pipe_handle,
                disconnect_on_drop: true,
            });
            self.pipe_handle = INVALID_HANDLE_VALUE;
            let next_handle = match create_pipe_instance(&self.wide_name, false) {
                Ok(h) => h,
                Err(_) => None,
            };

            if let (Ok(r_io), Ok(w_io)) = (
                OverlappedPipeIo::new(Arc::clone(&shared)),
                OverlappedPipeIo::new(shared),
            ) {
                tracker.on_connect();
                let tr = Arc::clone(&tracker);
                let h = Arc::clone(&handler);
                let rcap = self.config.read_buf_cap;
                let wcap = self.config.write_buf_cap;
                let mut builder = thread::Builder::new();
                if let Some(ref name) = self.config.thread_name {
                    builder = builder.name(name.clone());
                }
                let spawned = builder.spawn(move || {
                    let reader: Box<dyn BufRead + Send> =
                        Box::new(BufReader::with_capacity(rcap, r_io));
                    let writer: Box<dyn Write + Send> =
                        Box::new(BufWriter::with_capacity(wcap, w_io));
                    h(reader, writer, Arc::clone(&tr));
                    tr.on_disconnect();
                });
                if spawned.is_err() {
                    tracker.on_disconnect();
                }
            }

            match next_handle {
                Some(h) => self.pipe_handle = h,
                None => break,
            }
        }

        unsafe {
            CloseHandle(connect_event as *mut c_void);
        }
    }
}

impl Drop for WindowsPipeListener {
    fn drop(&mut self) {
        if self.pipe_handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.pipe_handle as *mut c_void);
            }
            self.pipe_handle = INVALID_HANDLE_VALUE;
        }
    }
}
