use std::ffi::{OsStr, c_void};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::Arc;
use std::thread;

use crate::IdleTracker;
use crate::server::{IpcServerConfig, emit_ready_line, handle_already_running};

const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
const INVALID_HANDLE_VALUE: isize = -1;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_BROKEN_PIPE: u32 = 109;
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
    fn CloseHandle(h_object: *mut c_void) -> i32;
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
            CloseHandle(self.handle as *mut c_void);
        }
    }
}

struct OverlappedPipeIo {
    pipe: Arc<SharedPipeHandle>,
    event: isize,
}

unsafe impl Send for OverlappedPipeIo {}

impl OverlappedPipeIo {
    fn new(pipe: Arc<SharedPipeHandle>) -> io::Result<Self> {
        let event = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
        if event == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { pipe, event })
    }
}

impl Drop for OverlappedPipeIo {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.event as *mut c_void);
        }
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
            h_event: self.event,
        };
        let mut transferred: u32 = 0;
        unsafe {
            ResetEvent(self.event);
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
            h_event: self.event,
        };
        let mut transferred: u32 = 0;
        unsafe {
            ResetEvent(self.event);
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
