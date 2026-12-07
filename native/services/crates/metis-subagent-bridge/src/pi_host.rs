use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Map, Value, json};
#[cfg(unix)]
use tokio::io::Interest;
#[cfg(unix)]
use tokio::io::unix::AsyncFd;
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task::JoinHandle;

use crate::config::{call_timeout, load_config};
use crate::ipc::{DaemonLauncher, ReadLineError, RequestError, request, request_simple};
use crate::process::{AgentError, MAX_FRAME, is_truthy};
use crate::schema::{
    DELIVERY_OPS, DIAGNOSTICS, HOST_OPS, resolve_and_validate_native_tool, validate_op,
    validate_question,
};

struct WriteAbortGuard<'a> {
    writer: &'a StdioWriter,
    armed: bool,
}

impl Drop for WriteAbortGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.writer.mark_closed();
        }
    }
}

#[cfg(unix)]
struct NonClosingFd(RawFd);

#[cfg(unix)]
impl AsRawFd for NonClosingFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

#[cfg(unix)]
fn get_fd_flags(fd: RawFd) -> io::Result<libc::c_int> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(flags)
    }
}

#[cfg(unix)]
fn set_fd_flags(fd: RawFd, flags: libc::c_int) -> io::Result<()> {
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
enum OutBackend {
    Async(AsyncFd<NonClosingFd>),
    Sync(RawFd),
}

#[cfg(unix)]
pub struct StdioWriter {
    fd: RawFd,
    orig_flags: Option<libc::c_int>,
    backend: OutBackend,
    lock: Mutex<()>,
    closed: AtomicBool,
    shutdown: Arc<Notify>,
}

#[cfg(unix)]
impl StdioWriter {
    pub fn open(fd: RawFd, shutdown: Arc<Notify>) -> io::Result<Self> {
        let orig = get_fd_flags(fd).ok();
        let backend = if let Some(flags) = orig {
            let _ = set_fd_flags(fd, flags | libc::O_NONBLOCK);
            match AsyncFd::with_interest(NonClosingFd(fd), Interest::WRITABLE) {
                Ok(afd) => OutBackend::Async(afd),
                Err(_) => {
                    // Regular files and /dev/null return EPERM from epoll_ctl; restore flags and write directly.
                    let _ = set_fd_flags(fd, flags);
                    OutBackend::Sync(fd)
                }
            }
        } else {
            OutBackend::Sync(fd)
        };
        Ok(Self {
            fd,
            orig_flags: orig,
            backend,
            lock: Mutex::new(()),
            closed: AtomicBool::new(false),
            shutdown,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn mark_closed(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.shutdown.notify_waiters();
        }
    }

    /// Write one complete JSONL frame. If cancelled while waiting to acquire `self.lock`,
    /// leaves the stream completely intact. If cancelled or errored mid-write after acquiring
    /// `self.lock`, marks the connection closed and wakes stdin EOF so no partial frame is ever followed.
    pub async fn output(&self, value: &Value, timeout: Duration) -> Result<(), RequestError> {
        let _guard = self.lock.lock().await;
        if self.is_closed() {
            return Err(RequestError::OutputClosed);
        }
        let mut data = match serde_json::to_vec(value) {
            Ok(v) => v,
            Err(_) => {
                self.mark_closed();
                return Err(RequestError::OutputClosed);
            }
        };
        data.push(b'\n');
        if data.len() > MAX_FRAME {
            self.mark_closed();
            return Err(RequestError::OutputClosed);
        }

        let mut abort_guard = WriteAbortGuard {
            writer: self,
            armed: true,
        };

        let write_res = tokio::time::timeout(timeout, self.write_all_bytes(&data)).await;
        match write_res {
            Ok(Ok(())) => {
                abort_guard.armed = false;
                Ok(())
            }
            Ok(Err(_)) | Err(_) => {
                // abort_guard drops armed -> marks closed and triggers shutdown.
                Err(RequestError::OutputClosed)
            }
        }
    }

    async fn write_all_bytes(&self, data: &[u8]) -> io::Result<()> {
        let mut written = 0;
        match &self.backend {
            OutBackend::Async(afd) => {
                while written < data.len() {
                    let mut guard = afd.writable().await?;
                    match guard.try_io(|inner| {
                        let n = unsafe {
                            libc::write(
                                inner.get_ref().0,
                                data[written..].as_ptr().cast::<libc::c_void>(),
                                data.len() - written,
                            )
                        };
                        if n < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(n as usize)
                        }
                    }) {
                        Ok(Ok(0)) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "stdout write returned 0",
                            ));
                        }
                        Ok(Ok(n)) => written += n,
                        Ok(Err(e)) => return Err(e),
                        Err(_would_block) => continue,
                    }
                }
                Ok(())
            }
            OutBackend::Sync(fd) => {
                while written < data.len() {
                    let n = unsafe {
                        libc::write(
                            *fd,
                            data[written..].as_ptr().cast::<libc::c_void>(),
                            data.len() - written,
                        )
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        return Err(err);
                    }
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "stdout write returned 0",
                        ));
                    }
                    written += n as usize;
                }
                Ok(())
            }
        }
    }
}

#[cfg(unix)]
impl Drop for StdioWriter {
    fn drop(&mut self) {
        if let Some(flags) = self.orig_flags {
            let _ = set_fd_flags(self.fd, flags);
        }
    }
}

#[cfg(unix)]
enum InBackend {
    Async(AsyncFd<NonClosingFd>),
    Sync(RawFd),
}

#[cfg(unix)]
pub struct StdioReader {
    fd: RawFd,
    orig_flags: Option<libc::c_int>,
    backend: InBackend,
    buf: Vec<u8>,
    eof: bool,
}

#[cfg(unix)]
impl StdioReader {
    pub fn open(fd: RawFd) -> io::Result<Self> {
        let orig = get_fd_flags(fd).ok();
        let backend = if let Some(flags) = orig {
            let _ = set_fd_flags(fd, flags | libc::O_NONBLOCK);
            match AsyncFd::with_interest(NonClosingFd(fd), Interest::READABLE) {
                Ok(afd) => InBackend::Async(afd),
                Err(_) => {
                    let _ = set_fd_flags(fd, flags);
                    InBackend::Sync(fd)
                }
            }
        } else {
            InBackend::Sync(fd)
        };
        Ok(Self {
            fd,
            orig_flags: orig,
            backend,
            buf: Vec::new(),
            eof: false,
        })
    }

    pub async fn read_line_bounded(&mut self, max_bytes: usize) -> Result<Option<Vec<u8>>, ReadLineError> {
        let mut tmp = [0u8; 65536];
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if take > max_bytes {
                    self.buf.drain(..take);
                    return Err(ReadLineError::TooLarge);
                }
                let line: Vec<u8> = self.buf.drain(..take).collect();
                return Ok(Some(line));
            }
            if self.buf.len() > max_bytes {
                self.buf.clear();
                return Err(ReadLineError::TooLarge);
            }
            if self.eof {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(&mut self.buf)));
            }

            let want = (max_bytes - self.buf.len() + 1).min(tmp.len());
            let read_n = match &self.backend {
                InBackend::Async(afd) => loop {
                    let mut guard = afd.readable().await.map_err(ReadLineError::Io)?;
                    match guard.try_io(|inner| {
                        let n = unsafe {
                            libc::read(
                                inner.get_ref().0,
                                tmp.as_mut_ptr().cast::<libc::c_void>(),
                                want,
                            )
                        };
                        if n < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(n as usize)
                        }
                    }) {
                        Ok(Ok(n)) => break n,
                        Ok(Err(e)) => return Err(ReadLineError::Io(e)),
                        Err(_would_block) => continue,
                    }
                },
                InBackend::Sync(fd) => loop {
                    let n = unsafe {
                        libc::read(*fd, tmp.as_mut_ptr().cast::<libc::c_void>(), want)
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        return Err(ReadLineError::Io(err));
                    }
                    break n as usize;
                },
            };

            if read_n == 0 {
                self.eof = true;
            } else {
                self.buf.extend_from_slice(&tmp[..read_n]);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for StdioReader {
    fn drop(&mut self) {
        if let Some(flags) = self.orig_flags {
            let _ = set_fd_flags(self.fd, flags);
        }
    }
}

#[cfg(windows)]
pub struct StdioWriter {
    lock: Mutex<()>,
    closed: AtomicBool,
    shutdown: Arc<Notify>,
}

#[cfg(windows)]
impl StdioWriter {
    pub fn open_stdio(shutdown: Arc<Notify>) -> io::Result<Self> {
        Ok(Self {
            lock: Mutex::new(()),
            closed: AtomicBool::new(false),
            shutdown,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn mark_closed(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.shutdown.notify_waiters();
        }
    }

    pub async fn output(&self, value: &Value, timeout: Duration) -> Result<(), RequestError> {
        let _guard = self.lock.lock().await;
        if self.is_closed() {
            return Err(RequestError::OutputClosed);
        }
        let mut data = match serde_json::to_vec(value) {
            Ok(v) => v,
            Err(_) => {
                self.mark_closed();
                return Err(RequestError::OutputClosed);
            }
        };
        data.push(b'\n');
        if data.len() > MAX_FRAME {
            self.mark_closed();
            return Err(RequestError::OutputClosed);
        }
        let mut abort_guard = WriteAbortGuard {
            writer: self,
            armed: true,
        };
        let res = tokio::time::timeout(timeout, tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let stdout = io::stdout();
            let mut lock = stdout.lock();
            lock.write_all(&data)?;
            lock.flush()
        }))
        .await;
        match res {
            Ok(Ok(Ok(()))) => {
                abort_guard.armed = false;
                Ok(())
            }
            _ => Err(RequestError::OutputClosed),
        }
    }
}

#[cfg(windows)]
pub struct StdioReader {
    rx: tokio::sync::mpsc::Receiver<Result<Option<Vec<u8>>, ReadLineError>>,
}

#[cfg(windows)]
impl StdioReader {
    pub fn open_stdio(max_bytes: usize) -> io::Result<Self> {
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        std::thread::spawn(move || {
            use std::io::BufRead;
            let stdin = io::stdin();
            let mut reader = io::BufReader::with_capacity(64 * 1024, stdin.lock());
            loop {
                let mut buf = Vec::new();
                let res = loop {
                    let available = match reader.fill_buf() {
                        Ok(a) => a,
                        Err(e) => break Err(ReadLineError::Io(e)),
                    };
                    if available.is_empty() {
                        break Ok(if buf.is_empty() { None } else { Some(buf) });
                    }
                    if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                        let take = pos + 1;
                        if buf.len() + take > max_bytes {
                            reader.consume(take);
                            break Err(ReadLineError::TooLarge);
                        }
                        buf.extend_from_slice(&available[..take]);
                        reader.consume(take);
                        break Ok(Some(buf));
                    }
                    let len = available.len();
                    if buf.len() + len > max_bytes {
                        break Err(ReadLineError::TooLarge);
                    }
                    buf.extend_from_slice(available);
                    reader.consume(len);
                };
                let done = matches!(res, Ok(None) | Err(_));
                if tx.blocking_send(res).is_err() || done {
                    break;
                }
            }
        });
        Ok(Self { rx })
    }

    pub async fn read_line_bounded(&mut self, _max_bytes: usize) -> Result<Option<Vec<u8>>, ReadLineError> {
        match self.rx.recv().await {
            Some(item) => item,
            None => Ok(None),
        }
    }
}

pub struct PiHostConfig {
    pub home: PathBuf,
    pub runtime_revision: String,
    pub launcher: DaemonLauncher,
}

struct TaskEntry {
    cancel: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

struct HostState {
    source: Option<Value>,
    scope: Option<String>,
    tasks: HashMap<String, TaskEntry>,
}

fn format_val_or_q(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "?".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn prefix_12(s: &str) -> String {
    s.chars().take(12).collect()
}

fn extract_delivery_receipts(value: &Value) -> Option<Vec<String>> {
    let delivery = value.get("_pi_delivery")?.as_object()?;
    let receipts_arr = delivery.get("receipts")?.as_array()?;
    let mut receipts = Vec::with_capacity(receipts_arr.len());
    for item in receipts_arr {
        if let Some(s) = item.as_str() {
            receipts.push(s.to_string());
        }
    }
    if receipts.is_empty() {
        None
    } else {
        Some(receipts)
    }
}

async fn version_mismatch_error(
    cfg: &PiHostConfig,
    ping: &Map<String, Value>,
    reason: &str,
) -> AgentError {
    let empty = Map::new();
    let doctor_val = match request_simple(&cfg.home, "doctor", &empty, 5, false, None, &cfg.launcher).await {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let pid_str = format_val_or_q(ping.get("pid"));
    let ping_rev = prefix_12(&format_val_or_q(ping.get("runtime_revision")));
    let host_rev = prefix_12(&cfg.runtime_revision);
    let active_runs = format_val_or_q(doctor_val.get("active_runs"));
    let resident_agents = format_val_or_q(doctor_val.get("resident_agents"));
    let quarantined_agents = format_val_or_q(doctor_val.get("quarantined_agents"));
    AgentError::new(
        "version_mismatch",
        format!(
            "Subagent daemon PID {pid_str} runtime {ping_rev} differs from host {host_rev}. \
             {reason} Active runs={active_runs}, resident agents={resident_agents}, \
             quarantined agents={quarantined_agents}. Background work has not been interrupted."
        ),
    )
}

async fn backend_call(
    cfg: &PiHostConfig,
    op: &str,
    params: &Map<String, Value>,
    passive: bool,
    source: Option<&Value>,
    delivery_ctx: Option<(Rc<StdioWriter>, String, Rc<RefCell<Option<Vec<String>>>>)>,
) -> Result<Value, RequestError> {
    let empty = Map::new();
    for attempt in 0..2 {
        let step: Result<Value, RequestError> = async {
            let ping_val =
                request_simple(&cfg.home, "ping", &empty, 45, !passive, None, &cfg.launcher).await?;
            let ping = ping_val.as_object().ok_or_else(|| {
                RequestError::Agent(AgentError::new("protocol_error", "Invalid ping reply"))
            })?;
            if ping.get("pi_host").and_then(|v| v.as_i64()) != Some(1) {
                return Err(RequestError::Agent(AgentError::new(
                    "version_mismatch",
                    "Running daemon lacks Pi host support; drain and restart it explicitly",
                )));
            }
            let daemon_rev = ping.get("runtime_revision").and_then(|v| v.as_str());
            if daemon_rev != Some(cfg.runtime_revision.as_str()) {
                if ping.get("idle_shutdown").and_then(|v| v.as_i64()) != Some(1) {
                    return Err(RequestError::Agent(
                        version_mismatch_error(
                            cfg,
                            ping,
                            "Daemon lacks safe idle handoff; a controlled one-time restart is required. Reload alone cannot replace it.",
                        )
                        .await,
                    ));
                }
                if passive || attempt > 0 {
                    return Err(RequestError::Agent(
                        version_mismatch_error(
                            cfg,
                            ping,
                            "No idle handoff from passive watch, or handoff already attempted.",
                        )
                        .await,
                    ));
                }
                let mut shut_params = Map::new();
                shut_params.insert("if_idle".to_string(), Value::Bool(true));
                if let Some(pid) = ping.get("pid") {
                    shut_params.insert("expected_pid".to_string(), pid.clone());
                }
                if let Some(rev) = ping.get("runtime_revision") {
                    shut_params.insert("runtime_revision".to_string(), rev.clone());
                }
                match request_simple(&cfg.home, "shutdown", &shut_params, 45, false, None, &cfg.launcher).await {
                    Ok(_) => return Err(RequestError::Agent(AgentError::new("__handoff_continue", ""))),
                    Err(RequestError::Agent(err)) if err.code == "daemon_busy" => {
                        return Err(RequestError::Agent(
                            version_mismatch_error(
                                cfg,
                                ping,
                                "Safe idle handoff refused: work or another admitted operation remains.",
                            )
                            .await,
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }

            let timeout_secs = call_timeout(op, params, cfg.launcher.package_dir.as_deref());
            if let Some((ref stdio, ref rid, ref prepared_slot)) = delivery_ctx {
                let stdio = Rc::clone(stdio);
                let rid = rid.clone();
                let prepared_slot = Rc::clone(prepared_slot);
                request(
                    &cfg.home,
                    op,
                    params,
                    timeout_secs,
                    false,
                    source,
                    &cfg.launcher,
                    Some(move |value: Value| async move {
                        if let Some(receipts) = extract_delivery_receipts(&value) {
                            *prepared_slot.borrow_mut() = Some(receipts);
                        }
                        let frame = json!({ "id": rid, "ok": true, "result": value });
                        stdio.output(&frame, Duration::from_secs(45)).await
                    }),
                )
                .await
            } else {
                request_simple(&cfg.home, op, params, timeout_secs, false, source, &cfg.launcher).await
            }
        }
        .await;

        match step {
            Ok(val) => return Ok(val),
            Err(RequestError::Agent(e)) if e.code == "__handoff_continue" => continue,
            Err(RequestError::Agent(e))
                if matches!(
                    e.code.as_str(),
                    "daemon_unavailable" | "daemon_idle" | "daemon_changed"
                ) =>
            {
                if passive {
                    return Err(RequestError::Agent(AgentError::new(
                        "daemon_idle",
                        "No active daemon; background synchronization is parked",
                    )));
                }
                if attempt > 0 {
                    return Err(RequestError::Agent(e));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(RequestError::Agent(AgentError::new(
        "daemon_unavailable",
        "Daemon is not running",
    )))
}

async fn send_receipt_op(
    cfg: &PiHostConfig,
    op: &str,
    scope: &str,
    receipts: &[String],
    source: Option<&Value>,
) {
    for receipt in receipts {
        let mut params = Map::new();
        params.insert("scope".to_string(), Value::String(scope.to_string()));
        params.insert("receipt".to_string(), Value::String(receipt.clone()));
        let _ = request_simple(&cfg.home, op, &params, 5, false, source, &cfg.launcher).await;
    }
}

async fn dispatch_inner(
    cfg: &PiHostConfig,
    state: &Rc<RefCell<HostState>>,
    stdio: &Rc<StdioWriter>,
    msg: Map<String, Value>,
    rid: &str,
    prepared_slot: &Rc<RefCell<Option<Vec<String>>>>,
) -> Result<(), RequestError> {
    let op_raw = msg.get("operation").and_then(|v| v.as_str());
    let mut p = match msg.get("params") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(RequestError::Agent(AgentError::new(
                "invalid_argument",
                "params must be an object",
            )));
        }
    };
    let passive = match msg.get("passive") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(RequestError::Agent(AgentError::new(
                "invalid_argument",
                "passive must be a boolean",
            )));
        }
    };

    let result = if let Some(op) = op_raw.filter(|o| DIAGNOSTICS.contains(o)) {
        validate_op(op, &p)?;
        request_simple(&cfg.home, op, &p, 45, false, None, &cfg.launcher).await?
    } else if op_raw == Some("initialize") {
        if state.borrow().source.is_some() {
            return Err(RequestError::Agent(AgentError::new(
                "already_initialized",
                "Pi bridge is already bound",
            )));
        }
        let candidate_raw = msg.get("source").and_then(|v| v.as_object());
        let valid_candidate = candidate_raw.is_some_and(|c| {
            c.get("env").is_some_and(|v| v.is_object())
                && c.get("parent")
                    .and_then(|v| v.as_object())
                    .and_then(|p| p.get("kind"))
                    .and_then(|v| v.as_str())
                    == Some("pi")
        });
        if !valid_candidate {
            return Err(RequestError::Agent(AgentError::new(
                "invalid_parent",
                "Trusted Pi initialization is required",
            )));
        }
        let mut candidate = candidate_raw.unwrap().clone();
        let config = load_config(cfg.launcher.package_dir.as_deref())?;
        if let Some(env_map) = candidate.get_mut("env").and_then(|v| v.as_object_mut()) {
            for k in &config.child_env {
                if let Ok(val) = std::env::var(k) {
                    env_map.insert(k.clone(), Value::String(val));
                }
            }
        }
        let reconnect = match msg.get("reconnect") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(RequestError::Agent(AgentError::new(
                    "invalid_argument",
                    "reconnect must be a boolean",
                )));
            }
        };
        if reconnect && !is_truthy(p.get("scope")) {
            return Err(RequestError::Agent(AgentError::new(
                "invalid_argument",
                "reconnect requires an existing scope",
            )));
        }
        candidate.insert("reconnect".to_string(), Value::Bool(reconnect));
        let candidate_val = Value::Object(candidate);

        let mut res = backend_call(cfg, "scope_open", &p, passive, Some(&candidate_val), None).await?;
        let boot_timeout = call_timeout("spawn", &Map::new(), cfg.launcher.package_dir.as_deref());
        let new_scope = res
            .as_object()
            .and_then(|o| o.get("scope"))
            .and_then(|v| v.as_str())
            .map(String::from);
        if let Some(obj) = res.as_object_mut() {
            obj.insert("boot_timeout".to_string(), json!(boot_timeout));
        }
        let mut st = state.borrow_mut();
        st.source = Some(candidate_val);
        st.scope = new_scope;
        res
    } else {
        let (mut current_source, current_scope) = {
            let st = state.borrow();
            match (&st.source, &st.scope) {
                (Some(src), Some(sc)) => (src.clone(), sc.clone()),
                _ => {
                    return Err(RequestError::Agent(AgentError::new(
                        "uninitialized",
                        "Initialize Pi host first",
                    )));
                }
            }
        };
        if let Some(passed_scope) = p.get("scope") {
            if passed_scope.as_str() != Some(current_scope.as_str()) {
                return Err(RequestError::Agent(AgentError::new(
                    "scope_mismatch",
                    "Native tools belong to the current Pi session scope",
                )));
            }
        }

        let op: &str = match op_raw {
            Some(name) => {
                if let Some(mapped) = resolve_and_validate_native_tool(name, &p)? {
                    mapped
                } else if name == "pi_confirm_cleanup" {
                    if !p.contains_key("confirm_cleanup") {
                        return Err(RequestError::Agent(AgentError::new(
                            "invalid_argument",
                            "Cleanup confirmation requires an inspected generation",
                        )));
                    }
                    "close"
                } else if HOST_OPS.contains(&name) {
                    name
                } else {
                    return Err(RequestError::Agent(AgentError::new(
                        "unknown_operation",
                        "Unknown native Pi operation",
                    )));
                }
            }
            None => {
                return Err(RequestError::Agent(AgentError::new(
                    "unknown_operation",
                    "Unknown native Pi operation",
                )));
            }
        };

        p.insert("scope".to_string(), Value::String(current_scope));
        validate_op(op, &p)?;

        if let Some(model_val) = msg.get("model") {
            let mut st = state.borrow_mut();
            if let Some(src_obj) = st.source.as_mut().and_then(|v| v.as_object_mut()) {
                if let Some(parent_obj) = src_obj.get_mut("parent").and_then(|v| v.as_object_mut()) {
                    parent_obj.insert("model".to_string(), model_val.clone());
                }
            }
            if let Some(updated) = st.source.as_ref() {
                current_source = updated.clone();
            }
        }
        if let Some(trust_val) = msg.get("project_trust") {
            if !matches!(op, "spawn" | "message" | "followup") {
                return Err(RequestError::Agent(AgentError::new(
                    "invalid_argument",
                    "Project trust applies only to child launches",
                )));
            }
            if let Some(src_obj) = current_source.as_object_mut() {
                src_obj.insert("project_trust".to_string(), trust_val.clone());
            }
        }
        if let Some(q_val) = msg.get("question") {
            if op != "answer" {
                return Err(RequestError::Agent(AgentError::new(
                    "invalid_argument",
                    "Question identity applies only to answers",
                )));
            }
            validate_question(q_val)?;
            if let Some(src_obj) = current_source.as_object_mut() {
                src_obj.insert("question".to_string(), q_val.clone());
            }
        }

        let consume = msg.get("consume") != Some(&Value::Bool(false));
        if DELIVERY_OPS.contains(&op) && consume {
            backend_call(
                cfg,
                op,
                &p,
                passive,
                Some(&current_source),
                Some((Rc::clone(stdio), rid.to_string(), Rc::clone(prepared_slot))),
            )
            .await?;
            return Ok(());
        }
        backend_call(cfg, op, &p, passive, Some(&current_source), None).await?
    };

    let frame = json!({ "id": rid, "ok": true, "result": result });
    stdio.output(&frame, Duration::from_secs(45)).await
}

fn write_stderr_sanitized(kind: &str) {
    use std::io::Write;
    let msg = format!("metis subagent bridge: {kind}\n");
    let _ = io::stderr().write_all(msg.as_bytes());
}

async fn run_dispatch_task(
    cfg: Rc<PiHostConfig>,
    state: Rc<RefCell<HostState>>,
    stdio: Rc<StdioWriter>,
    msg: Map<String, Value>,
    rid: String,
    cancel_rx: oneshot::Receiver<()>,
) {
    let prepared_slot: Rc<RefCell<Option<Vec<String>>>> = Rc::new(RefCell::new(None));

    let outcome = tokio::select! {
        biased;
        _ = cancel_rx => None,
        res = dispatch_inner(&cfg, &state, &stdio, msg, &rid, &prepared_slot) => Some(res),
    };

    match outcome {
        None => {
            // Cancelled: release any prepared delivery receipts so pending attention returns.
            let receipts = prepared_slot.borrow_mut().take();
            if let Some(receipts) = receipts {
                let (scope, source) = {
                    let st = state.borrow();
                    (st.scope.clone(), st.source.clone())
                };
                if let Some(scope) = scope {
                    send_receipt_op(&cfg, "pi_release", &scope, &receipts, source.as_ref()).await;
                }
            }
        }
        Some(Ok(())) => {}
        Some(Err(RequestError::Agent(e))) => {
            let frame = json!({ "id": rid, "ok": false, "error": e.as_json() });
            let _ = stdio.output(&frame, Duration::from_secs(45)).await;
        }
        Some(Err(RequestError::OutputClosed)) => {
            let receipts = prepared_slot.borrow_mut().take();
            if let Some(receipts) = receipts {
                let (scope, source) = {
                    let st = state.borrow();
                    (st.scope.clone(), st.source.clone())
                };
                if let Some(scope) = scope {
                    send_receipt_op(&cfg, "pi_uncertain", &scope, &receipts, source.as_ref()).await;
                }
            }
        }
        Some(Err(RequestError::Io(_))) => {
            write_stderr_sanitized("OSError");
            let frame = json!({
                "id": rid,
                "ok": false,
                "error": {
                    "code": "runtime_error",
                    "message": "Runtime failure; inspect the operation before retrying a mutation",
                }
            });
            let _ = stdio.output(&frame, Duration::from_secs(45)).await;
        }
        Some(Err(RequestError::Json(_))) => {
            write_stderr_sanitized("JSONDecodeError");
            let frame = json!({
                "id": rid,
                "ok": false,
                "error": {
                    "code": "runtime_error",
                    "message": "Runtime failure; inspect the operation before retrying a mutation",
                }
            });
            let _ = stdio.output(&frame, Duration::from_secs(45)).await;
        }
    }

    state.borrow_mut().tasks.remove(&rid);
}

#[cfg(unix)]
pub async fn serve_pi_on_fds(cfg: PiHostConfig, stdin_fd: RawFd, stdout_fd: RawFd) -> io::Result<()> {
    // Ignore SIGPIPE so closed stdout pipes return EPIPE and trigger clean pi_uncertain/pi_detach.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let shutdown = Arc::new(Notify::new());
    let stdio = Rc::new(StdioWriter::open(stdout_fd, Arc::clone(&shutdown))?);
    let reader = StdioReader::open(stdin_fd)?;
    serve_pi_loop(cfg, shutdown, stdio, reader).await
}

#[cfg(windows)]
pub async fn serve_pi(cfg: PiHostConfig) -> io::Result<()> {
    crate::win_os::disable_stdio_inheritance();
    let shutdown = Arc::new(Notify::new());
    let stdio = Rc::new(StdioWriter::open_stdio(Arc::clone(&shutdown))?);
    let reader = StdioReader::open_stdio(MAX_FRAME)?;
    serve_pi_loop(cfg, shutdown, stdio, reader).await
}

async fn serve_pi_loop(
    cfg: PiHostConfig,
    shutdown: Arc<Notify>,
    stdio: Rc<StdioWriter>,
    mut reader: StdioReader,
) -> io::Result<()> {
    let cfg = Rc::new(cfg);
    let state = Rc::new(RefCell::new(HostState {
        source: None,
        scope: None,
        tasks: HashMap::new(),
    }));
    let mut parked = false;

    loop {
        if stdio.is_closed() {
            break;
        }
        let line_res = tokio::select! {
            biased;
            _ = shutdown.notified() => break,
            res = reader.read_line_bounded(MAX_FRAME) => res,
        };
        let line = match line_res {
            Ok(Some(bytes)) => bytes,
            Ok(None) | Err(_) => break,
        };
        let msg_val: Value = match serde_json::from_slice(&line) {
            Ok(v) => v,
            Err(_) => break,
        };
        let Some(msg) = msg_val.as_object().cloned() else {
            break;
        };

        if msg.len() == 1 && msg.get("park") == Some(&Value::Bool(true)) {
            parked = true;
            continue;
        }
        if let Some(cancel_val) = msg.get("cancel") {
            if let Some(key) = cancel_val.as_str() {
                if let Some(entry) = state.borrow_mut().tasks.get_mut(key) {
                    if let Some(tx) = entry.cancel.take() {
                        let _ = tx.send(());
                    }
                }
            }
            // Let cancelled task drop its future (and close stdout if mid-write) before reading next line.
            tokio::task::yield_now().await;
            continue;
        }

        let rid = match msg.get("id").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() && s.chars().count() <= 128 => s.to_string(),
            _ => break,
        };
        {
            let st = state.borrow();
            if st.tasks.contains_key(&rid) || st.tasks.len() >= 64 {
                break;
            }
        }

        let (cancel_tx, cancel_rx) = oneshot::channel();
        let cfg_c = Rc::clone(&cfg);
        let state_c = Rc::clone(&state);
        let stdio_c = Rc::clone(&stdio);
        let rid_c = rid.clone();
        let join = tokio::task::spawn_local(async move {
            run_dispatch_task(cfg_c, state_c, stdio_c, msg, rid_c, cancel_rx).await;
        });
        state.borrow_mut().tasks.insert(
            rid,
            TaskEntry {
                cancel: Some(cancel_tx),
                join: Some(join),
            },
        );
    }

    // Finally: close output, cancel and drain all in-flight tasks, then pi_detach unless parked.
    stdio.mark_closed();
    drop(reader);

    let pending: Vec<JoinHandle<()>> = {
        let mut st = state.borrow_mut();
        st.tasks
            .drain()
            .filter_map(|(_, mut entry)| {
                if let Some(tx) = entry.cancel.take() {
                    let _ = tx.send(());
                }
                entry.join.take()
            })
            .collect()
    };
    for handle in pending {
        let _ = handle.await;
    }

    let detach_info = {
        let st = state.borrow();
        match (&st.source, &st.scope) {
            (Some(src), Some(sc)) if !parked => Some((src.clone(), sc.clone())),
            _ => None,
        }
    };
    if let Some((source, scope)) = detach_info {
        let mut params = Map::new();
        params.insert("scope".to_string(), Value::String(scope));
        let _ = request_simple(&cfg.home, "pi_detach", &params, 2, false, Some(&source), &cfg.launcher).await;
    }

    Ok(())
}

#[cfg(unix)]
pub async fn serve_pi(cfg: PiHostConfig) -> io::Result<()> {
    serve_pi_on_fds(cfg, 0, 1).await
}
