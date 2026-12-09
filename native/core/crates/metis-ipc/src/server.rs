use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use crate::IdleTracker;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlreadyRunningPolicy {
    EmitReadyAndExit,
    ReturnAddrInUse,
}

#[derive(Debug, Clone)]
pub struct IpcServerConfig {
    pub endpoint: String,
    pub idle_ms: u64,
    pub poll_interval: Duration,
    pub ready_line: Option<String>,
    pub already_running: AlreadyRunningPolicy,
    pub thread_name: Option<String>,
    pub read_buf_cap: usize,
    pub write_buf_cap: usize,
    pub service_name: String,
}

impl IpcServerConfig {
    pub fn new(endpoint: impl Into<String>, idle_ms: u64, service_name: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            idle_ms,
            poll_interval: Duration::from_millis(100),
            ready_line: None,
            already_running: AlreadyRunningPolicy::EmitReadyAndExit,
            thread_name: None,
            read_buf_cap: 8 * 1024,
            write_buf_cap: 8 * 1024,
            service_name: service_name.into(),
        }
    }
}

pub fn emit_ready_line(ready_line: Option<&str>) {
    let Some(line) = ready_line else {
        return;
    };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

#[cfg(unix)]
pub fn verify_peer_uid(stream: &std::os::unix::net::UnixStream) -> bool {
    #[cfg(target_os = "linux")]
    {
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
                (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
                &mut len,
            )
        };
        rc == 0 && cred.uid == unsafe { libc::geteuid() }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        true
    }
}

#[cfg(unix)]
pub struct IpcListener {
    config: IpcServerConfig,
    listener: std::os::unix::net::UnixListener,
    socket_path: std::path::PathBuf,
    lock_path: std::path::PathBuf,
    bound_socket_id: Option<(u64, u64)>,
}

#[cfg(unix)]
impl IpcListener {
    pub fn bind(config: IpcServerConfig) -> io::Result<Option<Self>> {
        use std::fs;
        use std::os::fd::AsRawFd;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::path::{Path, PathBuf};

        let path = Path::new(&config.endpoint);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            metis_sys::ensure_private_dir(parent)?;
        }

        let lock_path = {
            let mut s = path.as_os_str().to_os_string();
            s.push(".lock");
            PathBuf::from(s)
        };
        let startup_lock = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .ok();
        if let Some(ref f) = startup_lock {
            let _ = metis_sys::set_private_file_permissions(&lock_path);
            let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        }

        if path.exists() {
            if UnixStream::connect(path).is_ok() {
                return handle_already_running(&config);
            }
            let _ = fs::remove_file(path);
        }

        let listener = match UnixListener::bind(path) {
            Ok(l) => l,
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                if UnixStream::connect(path).is_ok() {
                    return handle_already_running(&config);
                }
                let _ = fs::remove_file(path);
                UnixListener::bind(path)?
            }
            Err(err) => return Err(err),
        };
        let _ = metis_sys::set_private_file_permissions(path);
        let bound_socket_id = metis_sys::file_dev_ino(path);
        drop(startup_lock);
        listener.set_nonblocking(true)?;

        Ok(Some(Self {
            socket_path: path.to_path_buf(),
            lock_path,
            bound_socket_id,
            listener,
            config,
        }))
    }

    pub fn serve<Q, S, H>(&mut self, is_quiescent: Q, should_stop: S, handle_conn: H)
    where
        Q: Fn() -> bool + Send + Sync + 'static,
        S: Fn() -> bool + Send + Sync + 'static,
        H: Fn(Box<dyn BufRead + Send>, Box<dyn Write + Send>, Arc<IdleTracker>)
            + Send
            + Sync
            + 'static,
    {
        use std::io::{BufReader, BufWriter};
        use std::thread;

        emit_ready_line(self.config.ready_line.as_deref());

        let tracker = Arc::new(IdleTracker::new());
        let handler = Arc::new(handle_conn);

        loop {
            if should_stop() || tracker.is_idle_expired_when(self.config.idle_ms, &is_quiescent) {
                break;
            }
            match self.listener.accept() {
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
                            Box::new(BufReader::with_capacity(rcap, stream));
                        let writer: Box<dyn Write + Send> =
                            Box::new(BufWriter::with_capacity(wcap, write_stream));
                        h(reader, writer, Arc::clone(&tr));
                        tr.on_disconnect();
                    });
                    if spawned.is_err() {
                        tracker.on_disconnect();
                    }
                }
                Err(_) => {
                    if should_stop()
                        || tracker.is_idle_expired_when(self.config.idle_ms, &is_quiescent)
                    {
                        break;
                    }
                    thread::sleep(self.config.poll_interval);
                }
            }
        }
    }
}

#[cfg(unix)]
impl Drop for IpcListener {
    fn drop(&mut self) {
        use std::fs;
        use std::os::fd::AsRawFd;

        let shutdown_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.lock_path)
            .ok();
        if let Some(ref f) = shutdown_lock {
            let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        }
        if let Some(expected_id) = self.bound_socket_id
            && metis_sys::file_dev_ino(&self.socket_path) == Some(expected_id)
        {
            let _ = fs::remove_file(&self.socket_path);
        }
        drop(shutdown_lock);
    }
}

#[cfg(windows)]
pub struct IpcListener {
    inner: crate::windows_pipe::WindowsPipeListener,
}

#[cfg(windows)]
impl IpcListener {
    pub fn bind(config: IpcServerConfig) -> io::Result<Option<Self>> {
        crate::windows_pipe::WindowsPipeListener::bind(config)
            .map(|opt| opt.map(|inner| Self { inner }))
    }

    pub fn serve<Q, S, H>(&mut self, is_quiescent: Q, should_stop: S, handle_conn: H)
    where
        Q: Fn() -> bool + Send + Sync + 'static,
        S: Fn() -> bool + Send + Sync + 'static,
        H: Fn(Box<dyn BufRead + Send>, Box<dyn Write + Send>, Arc<IdleTracker>)
            + Send
            + Sync
            + 'static,
    {
        self.inner.serve(is_quiescent, should_stop, handle_conn);
    }
}

pub(crate) fn handle_already_running<T>(config: &IpcServerConfig) -> io::Result<Option<T>> {
    match config.already_running {
        AlreadyRunningPolicy::EmitReadyAndExit => {
            emit_ready_line(config.ready_line.as_deref());
            Ok(None)
        }
        AlreadyRunningPolicy::ReturnAddrInUse => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "another {} daemon is already serving {}",
                config.service_name, config.endpoint
            ),
        )),
    }
}
