//! Isolated headless Node backend supervisor.
//!
//! Enforces OS-level FD and process isolation:
//! - Unix: spawns host in its own session/process group (`setsid`) with no controlling TTY,
//!   marks all non-stdio descriptors (`fd >= 3`) `FD_CLOEXEC`, holds `stdin` open as an EOF
//!   lifetime lease, and drains `stdout`/`stderr` into a bounded 64 KiB diagnostic ring buffer.
//! - Windows: spawns detached (`CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`) inside a Win32
//!   Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) + `stdin` EOF lease + bounded ring buffer.
//! - Always strips `OSC7577_TOKEN` from the host environment so resume credentials stay private.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use metis_tui_protocol::{HostShutdownPayload, Message};
use metis_tui_tty::writer::{EnvLookup, PROGRAM_RESUME_TOKEN_ENV};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin, Command};

use crate::cli::PairedCommand;
use crate::ipc::{IpcClient, IpcEndpoint, IpcError};

pub const DIAG_RING_BUFFER_BYTES: usize = 64 * 1024;
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(2500);
pub const ENV_METIS_NODE_V8_ARGS: &str = "METIS_NODE_V8_ARGS";
pub const ENV_METIS_CONTROLLED_GC: &str = "METIS_CONTROLLED_GC";
pub const ENV_NODE_COMPILE_CACHE: &str = "NODE_COMPILE_CACHE";
pub const DEFAULT_NODE_V8_ARGS: &[&str] = &[
    "--max-semi-space-size=8",
    "--expose-gc",
];

#[derive(Debug, Clone)]
pub struct DiagRingBuffer {
    cap: usize,
    inner: Arc<Mutex<VecDeque<u8>>>,
}

impl Default for DiagRingBuffer {
    fn default() -> Self {
        Self::new(DIAG_RING_BUFFER_BYTES)
    }
}

impl DiagRingBuffer {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(256);
        Self {
            cap,
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(cap.min(4096)))),
        }
    }

    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if bytes.len() >= self.cap {
            guard.clear();
            guard.extend(&bytes[bytes.len() - self.cap..]);
            return;
        }
        let overflow = (guard.len() + bytes.len()).saturating_sub(self.cap);
        if overflow > 0 {
            guard.drain(..overflow);
        }
        guard.extend(bytes);
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn snapshot_utf8(&self) -> String {
        let bytes: Vec<u8> = match self.inner.lock() {
            Ok(guard) => guard.iter().copied().collect(),
            Err(_) => return String::new(),
        };
        // Skip up to 3 leading UTF-8 continuation bytes if ring eviction cut a multi-byte char.
        let mut start = 0usize;
        while start < bytes.len() && start < 3 && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }
}

#[derive(Debug, Clone)]
pub struct BackendLaunchConfig {
    pub command: PairedCommand,
    pub endpoint: IpcEndpoint,
    pub release: String,
    pub cwd: PathBuf,
    pub passthrough_args: Vec<OsString>,
    pub extra_env: Vec<(OsString, OsString)>,
    pub connect_timeout: Duration,
    pub shutdown_timeout: Duration,
}

impl BackendLaunchConfig {
    pub fn new(
        command: PairedCommand,
        endpoint: IpcEndpoint,
        release: String,
        cwd: PathBuf,
        passthrough_args: Vec<OsString>,
    ) -> Self {
        Self {
            command,
            endpoint,
            release,
            cwd,
            passthrough_args,
            extra_env: Vec::new(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }

    pub fn apply_runtime_tuning(&mut self, env: &impl EnvLookup) {
        if is_node_binary(&self.command.program) && !self.command.prefix_args.is_empty() {
            let v8_args = resolve_node_v8_args(env);
            if !v8_args.is_empty() {
                let mut merged = Vec::with_capacity(v8_args.len() + self.command.prefix_args.len());
                merged.extend(v8_args);
                merged.extend(std::mem::take(&mut self.command.prefix_args));
                self.command.prefix_args = merged;
            }
        }
        self.set_env_if_unset(env, ENV_METIS_CONTROLLED_GC, OsString::from("1"));
        if let Some(agent_dir) = resolve_agent_dir_for_spawn(&self.passthrough_args, env) {
            let cache_dir = agent_dir.join("cache").join("node-compile-cache");
            self.set_env_if_unset(env, ENV_NODE_COMPILE_CACHE, cache_dir.into_os_string());
        }
        #[cfg(target_os = "linux")]
        {
            self.set_env_if_unset(env, "MALLOC_ARENA_MAX", OsString::from("2"));
            self.set_env_if_unset(env, "MALLOC_MMAP_THRESHOLD_", OsString::from("131072"));
            self.set_env_if_unset(env, "MALLOC_TRIM_THRESHOLD_", OsString::from("131072"));
        }
    }

    fn set_env_if_unset(&mut self, env: &impl EnvLookup, key: &str, value: OsString) {
        if env.get(key).is_some() {
            return;
        }
        if self.extra_env.iter().any(|(k, _)| k.to_str() == Some(key)) {
            return;
        }
        self.extra_env.push((OsString::from(key), value));
    }
}

fn is_node_binary(program: &std::path::Path) -> bool {
    let Some(stem) = program.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = stem.to_ascii_lowercase();
    lower == "node" || lower.starts_with("node-") || lower.starts_with("node2")
}

fn resolve_node_v8_args(env: &impl EnvLookup) -> Vec<OsString> {
    match env.get(ENV_METIS_NODE_V8_ARGS) {
        None => DEFAULT_NODE_V8_ARGS.iter().map(OsString::from).collect(),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || matches!(trimmed.to_ascii_lowercase().as_str(), "none" | "off" | "0")
            {
                Vec::new()
            } else {
                trimmed.split_whitespace().map(OsString::from).collect()
            }
        }
    }
}

pub(crate) fn resolve_agent_dir_for_spawn(passthrough_args: &[OsString], env: &impl EnvLookup) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < passthrough_args.len() {
        let Some(tok) = passthrough_args[i].to_str() else {
            i += 1;
            continue;
        };
        if tok == "--agent-dir" {
            if let Some(val) = passthrough_args.get(i + 1).and_then(|s| s.to_str()) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(PathBuf::from(trimmed));
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = tok.strip_prefix("--agent-dir=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        i += 1;
    }
    if let Some(dir) = env.get("PI_CODING_AGENT_DIR").filter(|s| !s.trim().is_empty()) {
        return Some(PathBuf::from(dir.trim()));
    }
    let home = env.get("HOME").or_else(|| env.get("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".pi").join("agent"))
}

#[derive(Debug)]
pub enum BackendError {
    SpawnFailed(io::Error),
    ExitedEarly { code: Option<i32>, diagnostics: String },
    ConnectTimeout { diagnostics: String },
    Ipc(IpcError),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed(err) => write!(f, "failed to spawn headless host: {err}"),
            Self::ExitedEarly { code, diagnostics } => {
                write!(f, "headless host exited early (code={code:?})")?;
                if !diagnostics.trim().is_empty() {
                    write!(f, ": {}", diagnostics.trim())?;
                }
                Ok(())
            }
            Self::ConnectTimeout { diagnostics } => {
                write!(f, "timed out waiting for headless host IPC socket")?;
                if !diagnostics.trim().is_empty() {
                    write!(f, ": {}", diagnostics.trim())?;
                }
                Ok(())
            }
            Self::Ipc(err) => write!(f, "host IPC error: {err}"),
        }
    }
}

impl std::error::Error for BackendError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    pub clean_exit: bool,
    pub exit_code: Option<i32>,
    pub forced_kill: bool,
}

pub struct BackendSupervisor {
    child: Child,
    stdin_lease: Option<ChildStdin>,
    endpoint: IpcEndpoint,
    diagnostics: DiagRingBuffer,
    diag_drains: Vec<tokio::task::JoinHandle<()>>,
    shutdown_timeout: Duration,
    #[cfg(unix)]
    child_pgid: Option<i32>,
    #[cfg(windows)]
    _job: Option<win_job::WinJobObject>,
}

impl BackendSupervisor {
    pub async fn spawn_and_connect(config: BackendLaunchConfig) -> Result<(Self, IpcClient), BackendError> {
        let mut cmd = Command::new(&config.command.program);
        let (ep_flag, ep_val) = config.endpoint.cli_flag_and_value();
        cmd.args(&config.command.prefix_args)
            .arg(ep_flag)
            .arg(&ep_val)
            .arg("--release")
            .arg(&config.release);
        if !config.passthrough_args.is_empty() {
            cmd.arg("--").args(&config.passthrough_args);
        }
        cmd.current_dir(&config.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &config.extra_env {
            cmd.env(k, v);
        }
        // Always strip OSC7577_TOKEN last so neither inherited env nor extra_env can leak it.
        cmd.env_remove(PROGRAM_RESUME_TOKEN_ENV);

        #[cfg(unix)]
        {
            let max_fd = compute_close_fd_ceiling();
            // SAFETY: `pre_exec` runs only async-signal-safe syscalls (`setsid` and `fcntl`).
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    mark_extra_fds_cloexec(max_fd);
                    Ok(())
                });
            }
        }

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        }

        let mut child = cmd.spawn().map_err(BackendError::SpawnFailed)?;

        #[cfg(unix)]
        let child_pgid = child.id().and_then(|pid| i32::try_from(pid).ok());

        #[cfg(windows)]
        let job = child
            .raw_handle()
            .and_then(|raw| win_job::WinJobObject::assign_kill_on_close(raw).ok());

        let stdin_lease = child.stdin.take();
        let diagnostics = DiagRingBuffer::default();
        let mut diag_drains = Vec::with_capacity(2);
        if let Some(stdout) = child.stdout.take() {
            diag_drains.push(spawn_diag_drain(stdout, diagnostics.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            diag_drains.push(spawn_diag_drain(stderr, diagnostics.clone()));
        }

        let mut supervisor = Self {
            child,
            stdin_lease,
            endpoint: config.endpoint,
            diagnostics,
            diag_drains,
            shutdown_timeout: config.shutdown_timeout,
            #[cfg(unix)]
            child_pgid,
            #[cfg(windows)]
            _job: job,
        };

        let client = supervisor.wait_and_connect(config.connect_timeout).await?;
        Ok((supervisor, client))
    }

    async fn wait_and_connect(&mut self, timeout: Duration) -> Result<IpcClient, BackendError> {
        let deadline = Instant::now() + timeout;
        let mut backoff = Duration::from_millis(10);

        loop {
            match IpcClient::connect(&self.endpoint).await {
                Ok(client) => return Ok(client),
                Err(IpcError::InvalidEndpoint(msg)) => return Err(BackendError::Ipc(IpcError::InvalidEndpoint(msg))),
                Err(_) => {}
            }

            if let Ok(Some(status)) = self.child.try_wait() {
                let drains = std::mem::take(&mut self.diag_drains);
                let _ = tokio::time::timeout(Duration::from_millis(200), async move {
                    for handle in drains {
                        let _ = handle.await;
                    }
                })
                .await;
                self.endpoint.cleanup();
                return Err(BackendError::ExitedEarly {
                    code: status.code(),
                    diagnostics: self.diagnostics.snapshot_utf8(),
                });
            }

            if Instant::now() >= deadline {
                let diag = self.diagnostics.snapshot_utf8();
                let _ = self.graceful_shutdown(None, "connect_timeout").await;
                return Err(BackendError::ConnectTimeout { diagnostics: diag });
            }

            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_millis(50));
        }
    }

    pub fn diagnostics(&self) -> DiagRingBuffer {
        self.diagnostics.clone()
    }

    pub fn diagnostics_snapshot(&self) -> String {
        self.diagnostics.snapshot_utf8()
    }

    pub async fn flush_diagnostics_snapshot(&mut self, timeout: Duration) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        for handle in self.diag_drains.drain(..) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(remaining, handle).await;
        }
        self.diagnostics.snapshot_utf8()
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn try_wait_exit(&mut self) -> Option<Option<i32>> {
        self.child.try_wait().ok().flatten().map(|s| s.code())
    }

    pub async fn graceful_shutdown(
        &mut self,
        ipc: Option<&IpcClient>,
        reason: &str,
    ) -> ShutdownReport {
        if let Some(client) = ipc {
            let _ = client.try_send_control(
                None,
                Message::HostShutdown(HostShutdownPayload {
                    reason: Some(reason.to_string()),
                }),
            );
        }

        // Closing the stdin lease notifies `NativeHostTransport.attachStdinLease` to run host shutdown.
        let _ = self.stdin_lease.take();

        let deadline = Instant::now() + self.shutdown_timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.endpoint.cleanup();
                    return ShutdownReport {
                        clean_exit: status.success(),
                        exit_code: status.code(),
                        forced_kill: false,
                    };
                }
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        self.force_terminate().await;
        let code = self.child.wait().await.ok().and_then(|s| s.code());
        self.endpoint.cleanup();
        ShutdownReport {
            clean_exit: false,
            exit_code: code,
            forced_kill: true,
        }
    }

    async fn force_terminate(&mut self) {
        #[cfg(unix)]
        {
            if let Some(pgid) = self.child_pgid
                && pgid > 0
            {
                // SAFETY: `kill(-pgid, SIGTERM)` targets strictly the host's `setsid` process group.
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGTERM);
                }
                let term_deadline = Instant::now() + Duration::from_millis(400);
                while Instant::now() < term_deadline {
                    let _ = self.child.try_wait();
                    if !unix_pgid_alive(pgid) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                // SAFETY: `kill(-pgid, SIGKILL)` forcefully terminates the isolated host process group.
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGKILL);
                }
                let _ = self.child.try_wait();
                return;
            }
        }
        let _ = self.child.kill().await;
    }
}

impl Drop for BackendSupervisor {
    fn drop(&mut self) {
        let _ = self.stdin_lease.take();
        #[cfg(unix)]
        if let Some(pgid) = self.child_pgid
            && pgid > 0
        {
            let _ = self.child.try_wait();
            if unix_pgid_alive(pgid) {
                // SAFETY: best-effort cleanup of the host's isolated process group on abrupt drop.
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGTERM);
                }
            }
        }
        self.endpoint.cleanup();
    }
}

#[cfg(unix)]
fn unix_pgid_alive(pgid: i32) -> bool {
    // SAFETY: `kill(-pgid, 0)` only probes process-group existence without delivering a signal.
    let rc = unsafe { libc::kill(-pgid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn spawn_diag_drain<R>(mut reader: R, ring: DiagRingBuffer) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
            ring.push(&buf[..n]);
        }
    })
}

#[cfg(unix)]
fn compute_close_fd_ceiling() -> i32 {
    let mut rlim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `getrlimit` writes into valid `libc::rlimit` storage.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
    if rc == 0 && rlim.rlim_cur > 3 {
        rlim.rlim_cur.min(4096) as i32
    } else {
        1024
    }
}

#[cfg(unix)]
fn mark_extra_fds_cloexec(max_fd: i32) {
    // Mark all inherited non-stdio fds `FD_CLOEXEC` (async-signal-safe, preserves Rust's internal
    // CLOEXEC exec-error reporting pipe until `execve` completes).
    for fd in 3..max_fd {
        // SAFETY: `fcntl(F_GETFD/F_SETFD)` on integer fd is POSIX async-signal-safe.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && (flags & libc::FD_CLOEXEC) == 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::io;
    use std::ptr;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub(super) struct WinJobObject {
        handle: *mut c_void,
    }

    // SAFETY: Win32 kernel Job Object handle can be transferred across threads safely.
    unsafe impl Send for WinJobObject {}
    unsafe impl Sync for WinJobObject {}

    impl WinJobObject {
        pub(super) fn assign_kill_on_close(process_handle: *mut c_void) -> io::Result<Self> {
            // SAFETY: creating an anonymous Win32 Job Object and setting KILL_ON_JOB_CLOSE.
            let handle = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self { handle };
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&info as *const JobObjectExtendedLimitInformation).cast(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let assigned = unsafe { AssignProcessToJobObject(job.handle, process_handle) };
            if assigned == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    impl Drop for WinJobObject {
        fn drop(&mut self) {
            // SAFETY: closing the Job Object handle triggers `KILL_ON_JOB_CLOSE` for any surviving descendants.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diag_ring_buffer_caps_bytes_and_handles_utf8_boundaries() {
        let ring = DiagRingBuffer::new(256);
        ring.push("你好世界".repeat(40).as_bytes());
        assert_eq!(ring.len(), 256);
        let text = ring.snapshot_utf8();
        assert!(!text.is_empty());
        assert!(!text.starts_with('\u{FFFD}'));

        ring.push(b"tail-marker");
        assert!(ring.snapshot_utf8().ends_with("tail-marker"));
        assert_eq!(ring.len(), 256);
    }

    struct MapEnv(std::collections::HashMap<String, String>);
    impl EnvLookup for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    #[test]
    fn runtime_tuning_applies_c11_v8_args_and_env_defaults_with_overrides() {
        let mut env_map = std::collections::HashMap::new();
        env_map.insert("PI_CODING_AGENT_DIR".into(), "/tmp/agent-dir".into());
        let env = MapEnv(env_map);
        let cmd = PairedCommand {
            program: PathBuf::from("/usr/bin/node"),
            prefix_args: vec![OsString::from("/opt/metis-tui-host.mjs")],
        };
        let mut cfg = BackendLaunchConfig::new(
            cmd,
            IpcEndpoint::Unix(PathBuf::from("/tmp/test.sock")),
            "0.25.0".into(),
            PathBuf::from("/tmp"),
            Vec::new(),
        );
        cfg.apply_runtime_tuning(&env);
        assert_eq!(
            cfg.command.prefix_args,
            vec![
                OsString::from("--max-semi-space-size=8"),
                OsString::from("--expose-gc"),
                OsString::from("/opt/metis-tui-host.mjs"),
            ]
        );
        assert!(cfg.extra_env.iter().any(|(k, v)| k == "METIS_CONTROLLED_GC" && v == "1"));
        assert!(cfg.extra_env.iter().any(|(k, v)| {
            k == "NODE_COMPILE_CACHE"
                && std::path::Path::new(v) == PathBuf::from("/tmp/agent-dir").join("cache").join("node-compile-cache")
        }));
        #[cfg(target_os = "linux")]
        {
            assert!(cfg.extra_env.iter().any(|(k, v)| k == "MALLOC_ARENA_MAX" && v == "2"));
            assert!(cfg.extra_env.iter().any(|(k, v)| k == "MALLOC_MMAP_THRESHOLD_" && v == "131072"));
            assert!(cfg.extra_env.iter().any(|(k, v)| k == "MALLOC_TRIM_THRESHOLD_" && v == "131072"));
        }

        let mut custom_map = std::collections::HashMap::new();
        custom_map.insert("METIS_NODE_V8_ARGS".into(), "--max-semi-space-size=16".into());
        custom_map.insert("METIS_CONTROLLED_GC".into(), "0".into());
        custom_map.insert("NODE_COMPILE_CACHE".into(), "/custom/cache".into());
        let custom_env = MapEnv(custom_map);
        let mut custom_cfg = BackendLaunchConfig::new(
            PairedCommand {
                program: PathBuf::from("node.exe"),
                prefix_args: vec![OsString::from("metis-tui-host.mjs")],
            },
            IpcEndpoint::Unix(PathBuf::from("/tmp/test2.sock")),
            "0.25.0".into(),
            PathBuf::from("/tmp"),
            Vec::new(),
        );
        custom_cfg.apply_runtime_tuning(&custom_env);
        assert_eq!(
            custom_cfg.command.prefix_args,
            vec![
                OsString::from("--max-semi-space-size=16"),
                OsString::from("metis-tui-host.mjs"),
            ]
        );
        assert!(!custom_cfg.extra_env.iter().any(|(k, _)| k == "METIS_CONTROLLED_GC"));
        assert!(!custom_cfg.extra_env.iter().any(|(k, _)| k == "NODE_COMPILE_CACHE"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_force_terminate_escalates_sigterm_ignoring_descendant_after_leader_exits() {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("sh -c 'trap \"\" TERM; sleep 30' & child=$!; trap 'exit 0' TERM; while true; do sleep 0.1; done")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: `setsid()` is async-signal-safe and isolates the test process group.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn test process group");
        let pgid = child.id().expect("child pid") as i32;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(unix_pgid_alive(pgid), "test process group must be alive before force_terminate");

        let mut sup = BackendSupervisor {
            child,
            stdin_lease: None,
            child_pgid: Some(pgid),
            endpoint: IpcEndpoint::Unix(std::env::temp_dir().join(format!("metis-pgid-test-{pgid}.sock"))),
            diagnostics: DiagRingBuffer::new(256),
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            diag_drains: Vec::new(),
            #[cfg(windows)]
            _win_job: None,
        };
        sup.force_terminate().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !unix_pgid_alive(pgid),
            "force_terminate must escalate to SIGKILL for SIGTERM-ignoring descendants after leader exits"
        );
    }
}
