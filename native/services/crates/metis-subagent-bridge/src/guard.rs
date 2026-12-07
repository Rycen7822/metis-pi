use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

#[cfg(unix)]
use crate::process::{
    atomic_json, is_truthy, live_identity, open_lock_file, owner_from_previous_boot,
    process_identity, try_lock,
};
#[cfg(windows)]
use crate::process::{
    atomic_json, is_truthy, live_identity, open_lock_file, owner_from_previous_boot,
    process_identity,
};

#[cfg(unix)]
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(unix)]
static SIG_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn handle_stop_signal(sig: libc::c_int) {
    STOP_SIGNAL.store(sig, Ordering::SeqCst);
    let fd = SIG_PIPE_WR.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = sig as u8;
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
        }
    }
}

#[cfg(unix)]
extern "C" fn handle_sigchld(_sig: libc::c_int) {
    let fd = SIG_PIPE_WR.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 0;
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
        }
    }
}

#[cfg(unix)]
fn install_signal_handler(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) -> io::Result<()> {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        // No SA_RESTART so blocking syscalls wake cleanly if needed; we poll the self-pipe.
        sa.sa_flags = 0;
        if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_signal_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(unix)]
fn drain_pipe(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

#[cfg(unix)]
fn wait_status_to_exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

pub fn check_previous(owner_path: &Path) -> Result<(), String> {
    let text = match fs::read_to_string(owner_path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Cannot read {}: {e}", owner_path.display())),
    };
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid owner record {}: {e}", owner_path.display()))?;
    let old = parsed
        .as_object()
        .ok_or_else(|| "Owner record must be a JSON object".to_string())?;
    if owner_from_previous_boot(old) {
        return Ok(());
    }
    if is_truthy(old.get("spawning")) {
        return Err("Previous writer launch is unverified; manual reconciliation required".to_string());
    }
    let cleanup_ok = match old.get("descendants_cleanup") {
        None => true,
        Some(v) => v.as_str() == Some("verified"),
    };
    if !cleanup_ok {
        return Err("Previous descendant cleanup is unverified; manual reconciliation required".to_string());
    }
    for kind in ["guard", "pi"] {
        let pid_key = format!("{kind}_pid");
        let id_key = format!("{kind}_identity");
        let live = live_identity(old.get(&pid_key), old.get(&id_key))?;
        if live != Some(false) {
            return Err("Previous session owner is still live or unverifiable".to_string());
        }
    }
    Ok(())
}

/// Reap and stop all direct and adopted orphan children via `/proc/<pid>/task/<pid>/children`.
/// Must be called on a single-threaded guard process where no other thread calls `waitpid`.
#[cfg(unix)]
pub fn stop_children() -> &'static str {
    let my_pid = std::process::id();
    let children_path = format!("/proc/{my_pid}/task/{my_pid}/children");
    for (sig, wait_ms) in [(libc::SIGTERM, 400_u64), (libc::SIGKILL, 800_u64)] {
        let until = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            loop {
                let mut status: libc::c_int = 0;
                let r = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                if r > 0 {
                    continue;
                }
                if r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            let raw = match fs::read_to_string(&children_path) {
                Ok(s) => s,
                Err(_) => return "unknown",
            };
            let mut pids = Vec::new();
            for tok in raw.split_whitespace() {
                match tok.parse::<libc::pid_t>() {
                    Ok(pid) => pids.push(pid),
                    Err(_) => return "unknown",
                }
            }
            if pids.is_empty() {
                return "verified";
            }
            for pid in pids {
                unsafe {
                    let _ = libc::kill(pid, sig);
                }
            }
            if Instant::now() >= until {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    "unknown"
}

struct LaunchSpec {
    argv: Vec<String>,
    cwd: String,
    env: BTreeMap<String, String>,
    generation: Value,
}

fn parse_spec(spec_path: &Path) -> Result<LaunchSpec, String> {
    let raw = fs::read_to_string(spec_path)
        .map_err(|e| format!("Cannot read spec {}: {e}", spec_path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid spec JSON {}: {e}", spec_path.display()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "Launch spec must be a JSON object".to_string())?;
    let argv_val = obj
        .get("argv")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Launch spec missing argv array".to_string())?;
    if argv_val.is_empty() {
        return Err("Launch spec argv must be non-empty".to_string());
    }
    let mut argv = Vec::with_capacity(argv_val.len());
    for item in argv_val {
        let s = item
            .as_str()
            .ok_or_else(|| "Launch spec argv elements must be strings".to_string())?;
        argv.push(s.to_string());
    }
    let cwd = obj
        .get("cwd")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Launch spec missing cwd string".to_string())?
        .to_string();
    let mut env = BTreeMap::new();
    if let Some(env_val) = obj.get("env") {
        let env_obj = env_val
            .as_object()
            .ok_or_else(|| "Launch spec env must be an object".to_string())?;
        for (k, v) in env_obj {
            let vs = v
                .as_str()
                .ok_or_else(|| format!("Launch spec env[{k}] must be a string"))?;
            env.insert(k.clone(), vs.to_string());
        }
    }
    let generation = obj
        .get("generation")
        .cloned()
        .ok_or_else(|| "Launch spec missing generation".to_string())?;
    Ok(LaunchSpec {
        argv,
        cwd,
        env,
        generation,
    })
}

/// Entry point for `metis_subagent_bridge worker-guard <spec_path>`.
/// Returns `Ok(exit_code)` for normal/signal child completion, or `Err(msg)` which exits 75.
#[cfg(unix)]
pub fn run_worker_guard(spec_path: &Path) -> Result<i32, String> {
    let spec = parse_spec(spec_path)?;
    let dir = spec_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    // 1. Acquire exclusive non-blocking session.lock (with O_CLOEXEC so child never inherits it).
    let lock_fd = open_lock_file(&dir.join("session.lock"))
        .map_err(|e| format!("Cannot open session.lock: {e}"))?;
    let locked = try_lock(lock_fd.as_raw_fd())
        .map_err(|e| format!("Cannot lock session.lock: {e}"))?;
    if !locked {
        return Err("Session lease is already owned".to_string());
    }

    // 2. Become child subreaper (Linux 3.4+).
    let pr = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    if pr != 0 {
        let err = io::Error::last_os_error();
        return Err(format!("Cannot enable managed child reaping: {err}"));
    }

    // 3. Validate previous owner record.
    let owner_path = dir.join("owner.json");
    check_previous(&owner_path)?;

    // 4. Write initial owner.json atomically before spawn.
    let my_pid = std::process::id() as i32;
    let mut owner = Map::new();
    owner.insert("guard_pid".to_string(), json!(my_pid));
    owner.insert(
        "guard_identity".to_string(),
        match process_identity(my_pid) {
            Some(id) => Value::String(id),
            None => Value::Null,
        },
    );
    owner.insert("generation".to_string(), spec.generation);
    owner.insert("spawning".to_string(), Value::Bool(true));
    owner.insert("descendants_cleanup".to_string(), Value::String("pending".to_string()));
    atomic_json(&owner_path, &Value::Object(owner.clone())).map_err(|e| e.to_string())?;

    // 5. Build child environment: current env + spec.env + PI_AGENTS_MANAGED_CHILD=1.
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (k, v) in spec.env {
        env.insert(OsString::from(k), OsString::from(v));
    }
    env.insert(OsString::from("PI_AGENTS_MANAGED_CHILD"), OsString::from("1"));

    // 6. Set up self-pipe & POSIX signal handlers before spawn.
    STOP_SIGNAL.store(0, Ordering::SeqCst);
    let (sig_rd, sig_wr) = create_signal_pipe().map_err(|e| format!("Cannot create signal pipe: {e}"))?;
    SIG_PIPE_WR.store(sig_wr.as_raw_fd(), Ordering::Release);

    let install_res = (|| -> io::Result<()> {
        install_signal_handler(libc::SIGTERM, handle_stop_signal)?;
        install_signal_handler(libc::SIGINT, handle_stop_signal)?;
        install_signal_handler(libc::SIGHUP, handle_stop_signal)?;
        install_signal_handler(libc::SIGCHLD, handle_sigchld)?;
        Ok(())
    })();

    // Execute spawn + wait, always running the finally block to reap descendants and update owner.json.
    let run_result: Result<i32, String> = (|| {
        install_res.map_err(|e| format!("Cannot install signal handlers: {e}"))?;

        let early_sig = STOP_SIGNAL.load(Ordering::SeqCst);
        if early_sig != 0 {
            return Ok(128 + early_sig);
        }

        let child = Command::new(&spec.argv[0])
            .args(&spec.argv[1..])
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("Cannot spawn child {}: {e}", spec.argv[0]))?;

        let child_pid = child.id() as libc::pid_t;
        owner.insert("pi_pid".to_string(), json!(child_pid));
        owner.insert(
            "pi_identity".to_string(),
            match process_identity(child_pid) {
                Some(id) => Value::String(id),
                None => Value::Null,
            },
        );
        owner.insert("spawning".to_string(), Value::Bool(false));
        atomic_json(&owner_path, &Value::Object(owner.clone())).map_err(|e| e.to_string())?;

        // Wait for direct child while forwarding SIGTERM/SIGINT/SIGHUP with 400ms SIGKILL escalation.
        let mut force_deadline: Option<Instant> = None;
        let mut killed = false;
        let code = loop {
            drain_pipe(sig_rd.as_raw_fd());

            let mut status: libc::c_int = 0;
            let wp = unsafe { libc::waitpid(child_pid, &mut status, libc::WNOHANG) };
            if wp == child_pid {
                break wait_status_to_exit_code(status);
            } else if wp < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if err.raw_os_error() == Some(libc::ECHILD) {
                    break 1;
                }
                return Err(format!("waitpid failed: {err}"));
            }

            let sig = STOP_SIGNAL.swap(0, Ordering::SeqCst);
            if sig != 0 {
                if force_deadline.is_none() {
                    force_deadline = Some(Instant::now() + Duration::from_millis(400));
                }
                unsafe {
                    let _ = libc::kill(child_pid, sig);
                }
            }

            if let Some(deadline) = force_deadline {
                if !killed && Instant::now() >= deadline {
                    killed = true;
                    unsafe {
                        let _ = libc::kill(child_pid, libc::SIGKILL);
                    }
                }
            }

            let timeout_ms: libc::c_int = match (force_deadline, killed) {
                (Some(deadline), false) => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        continue;
                    }
                    (rem.as_millis().min(i32::MAX as u128) as libc::c_int).max(1)
                }
                _ => -1,
            };

            let mut pfd = libc::pollfd {
                fd: sig_rd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let _ = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        };

        // Child has already been reaped via libc::waitpid; drop handle safely.
        drop(child);
        Ok(code)
    })();

    // Finally: stop & reap any remaining/adopted descendants, publish cleanup proof.
    SIG_PIPE_WR.store(-1, Ordering::Release);
    drop(sig_rd);
    drop(sig_wr);

    let cleanup = stop_children();
    owner.insert(
        "descendants_cleanup".to_string(),
        Value::String(cleanup.to_string()),
    );
    if cleanup == "verified" {
        owner.insert("spawning".to_string(), Value::Bool(false));
    }
    let write_res = atomic_json(&owner_path, &Value::Object(owner)).map_err(|e| e.to_string());

    // Keep session.lock held until after final owner.json write completes.
    drop(lock_fd);

    match (run_result, write_res) {
        (Ok(code), Ok(())) => Ok(code),
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e),
    }
}

#[cfg(windows)]
pub fn run_worker_guard(spec_path: &Path) -> Result<i32, String> {
    let spec = parse_spec(spec_path)?;
    let dir = spec_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let lock_file = open_lock_file(&dir.join("session.lock"))
        .map_err(|e| format!("Cannot open session.lock: {e}"))?;
    let locked = crate::win_os::try_lock_file(&lock_file)
        .map_err(|e| format!("Cannot lock session.lock: {e}"))?;
    if !locked {
        return Err("Session lease is already owned".to_string());
    }
    let owner_path = dir.join("owner.json");
    check_previous(&owner_path)?;

    let my_pid = std::process::id();
    let mut owner = Map::new();
    owner.insert("guard_pid".to_string(), json!(my_pid as i32));
    owner.insert(
        "guard_identity".to_string(),
        process_identity(my_pid as i32)
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    owner.insert("generation".to_string(), spec.generation);
    owner.insert("spawning".to_string(), Value::Bool(true));
    owner.insert("descendants_cleanup".to_string(), Value::String("pending".to_string()));
    atomic_json(&owner_path, &Value::Object(owner.clone())).map_err(|e| e.to_string())?;

    let job = crate::win_os::JobObject::create_named_for_self(my_pid)
        .map_err(|e| format!("Cannot enable managed child reaping: {e}"))?;

    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (k, v) in spec.env {
        env.insert(OsString::from(k), OsString::from(v));
    }
    env.insert(OsString::from("PI_AGENTS_MANAGED_CHILD"), OsString::from("1"));

    let run_result: Result<i32, String> = (|| {
        let mut child = Command::new(&spec.argv[0])
            .args(&spec.argv[1..])
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("Cannot spawn child {}: {e}", spec.argv[0]))?;
        let child_pid = child.id() as i32;
        owner.insert("pi_pid".to_string(), json!(child_pid));
        owner.insert(
            "pi_identity".to_string(),
            crate::win_os::handle_identity(child.as_raw_handle().cast())
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        owner.insert("spawning".to_string(), Value::Bool(false));
        atomic_json(&owner_path, &Value::Object(owner.clone())).map_err(|e| e.to_string())?;
        let status = child.wait().map_err(|e| format!("wait failed: {e}"))?;
        Ok(status.code().unwrap_or(1))
    })();

    let cleanup = match job.members() {
        Ok(pids) if pids.iter().all(|&p| p == my_pid) => "verified",
        _ => "pending",
    };
    owner.insert("descendants_cleanup".to_string(), Value::String(cleanup.to_string()));
    if cleanup == "verified" {
        owner.insert("spawning".to_string(), Value::Bool(false));
    }
    let write_res = atomic_json(&owner_path, &Value::Object(owner)).map_err(|e| e.to_string());
    drop(lock_file);

    match (run_result, write_res) {
        (Ok(rc), Ok(())) => {
            let code = if rc >= 0 { rc } else { 128 - rc };
            job.terminate(code as u32);
            std::mem::forget(job);
            Ok(code)
        }
        (Err(e), _) | (Ok(_), Err(e)) => {
            use std::io::Write;
            let _ = writeln!(io::stderr(), "metis-subagent worker guard: {e}");
            let _ = io::stderr().flush();
            job.terminate(75);
            std::mem::forget(job);
            std::process::exit(75);
        }
    }
}
