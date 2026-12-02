#[cfg(not(windows))]
use std::collections::HashSet;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct GitExecRequest {
    pub args: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub replace_env: bool,
    pub timeout_ms: u64,
    pub max_buffer: usize,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct GitExecResult {
    pub ok: bool,
    pub stdout: String,
    pub code: Option<i32>,
}

impl GitExecResult {
    fn failed() -> Self {
        Self {
            ok: false,
            stdout: String::new(),
            code: None,
        }
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    #[repr(C)]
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
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(job: *mut c_void, class: u32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub struct JobHandle(usize);

    impl JobHandle {
        pub fn attach(child: &Child) -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok_set = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok_set == 0 {
                    CloseHandle(job);
                    return None;
                }
                let ok_assign = AssignProcessToJobObject(job, child.as_raw_handle().cast::<c_void>());
                if ok_assign == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self(job as usize))
            }
        }

        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0 as *mut c_void, 1);
            }
        }
    }

    // SAFETY: Win32 job handles are kernel objects safe to terminate/close across threads.
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    CloseHandle(self.0 as *mut c_void);
                }
            }
        }
    }
}

#[derive(Default)]
pub struct ActiveChildren {
    #[cfg(not(windows))]
    pids: Mutex<HashSet<u32>>,
    #[cfg(windows)]
    jobs: Mutex<HashMap<u32, Arc<win_job::JobHandle>>>,
}

impl ActiveChildren {
    #[cfg(not(windows))]
    pub fn insert(&self, pid: u32) {
        if let Ok(mut guard) = self.pids.lock() {
            guard.insert(pid);
        }
    }

    #[cfg(windows)]
    pub fn insert(&self, pid: u32, job: Option<Arc<win_job::JobHandle>>) {
        if let Some(job) = job {
            if let Ok(mut guard) = self.jobs.lock() {
                guard.insert(pid, job);
            }
        }
    }

    pub fn remove(&self, pid: u32) {
        #[cfg(not(windows))]
        if let Ok(mut guard) = self.pids.lock() {
            guard.remove(&pid);
        }
        #[cfg(windows)]
        if let Ok(mut guard) = self.jobs.lock() {
            guard.remove(&pid);
        }
    }

    pub fn kill_all(&self) {
        #[cfg(not(windows))]
        {
            let pids: Vec<u32> = match self.pids.lock() {
                Ok(mut guard) => guard.drain().collect(),
                Err(_) => return,
            };
            for pid in pids {
                kill_process_tree(pid);
            }
        }
        #[cfg(windows)]
        {
            let handles: Vec<Arc<win_job::JobHandle>> = match self.jobs.lock() {
                Ok(mut guard) => guard.drain().map(|(_, h)| h).collect(),
                Err(_) => return,
            };
            for job in handles {
                job.terminate();
            }
        }
    }
}

#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    let pgid = -(pid as i32);
    // SAFETY: `kill` with SIGKILL on a process group we spawned in its own PGID is safe.
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_tree(_pid: u32) {}

#[cfg(windows)]
fn kill_and_reap(child: &mut Child, pid: u32, job: Option<&win_job::JobHandle>) {
    if let Some(j) = job {
        j.terminate();
    }
    kill_process_tree(pid);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(windows))]
fn kill_and_reap(child: &mut Child, pid: u32) {
    kill_process_tree(pid);
    let _ = child.kill();
    let _ = child.wait();
}

fn resolve_git_from_env(env_map: &HashMap<String, String>) -> PathBuf {
    let path_val = env_map
        .iter()
        .find(|(k, _)| {
            #[cfg(windows)]
            {
                k.eq_ignore_ascii_case("PATH")
            }
            #[cfg(not(windows))]
            {
                k.as_str() == "PATH"
            }
        })
        .map(|(_, v)| v.as_str());
    let Some(path_str) = path_val else {
        return PathBuf::from("git");
    };
    #[cfg(windows)]
    let candidates = ["git.exe", "git.cmd", "git.bat", "git"];
    #[cfg(not(windows))]
    let candidates = ["git"];
    for dir in std::env::split_paths(path_str) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in candidates {
            let full = dir.join(name);
            if full.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = std::fs::metadata(&full) {
                        if meta.permissions().mode() & 0o111 != 0 {
                            return full;
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    return full;
                }
            }
        }
    }
    PathBuf::from("git")
}

pub fn run_git_exec(req: GitExecRequest, active: &Arc<ActiveChildren>) -> GitExecResult {
    let program = if req.replace_env {
        req.env
            .as_ref()
            .map(resolve_git_from_env)
            .unwrap_or_else(|| PathBuf::from("git"))
    } else {
        PathBuf::from("git")
    };
    let mut cmd = Command::new(&program);
    cmd.arg("--no-optional-locks")
        .args(&req.args)
        .current_dir(&req.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    if req.replace_env {
        cmd.env_clear();
    }
    if let Some(ref env_map) = req.env {
        cmd.envs(env_map);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return GitExecResult::failed(),
    };

    let pid = child.id();
    #[cfg(windows)]
    let job = win_job::JobHandle::attach(&child).map(Arc::new);
    #[cfg(windows)]
    active.insert(pid, job.clone());
    #[cfg(not(windows))]
    active.insert(pid);

    let reap = |child: &mut Child| {
        #[cfg(windows)]
        kill_and_reap(child, pid, job.as_deref());
        #[cfg(not(windows))]
        kill_and_reap(child, pid);
    };

    let Some(mut stdout_pipe) = child.stdout.take() else {
        reap(&mut child);
        active.remove(pid);
        return GitExecResult::failed();
    };

    struct ReadState {
        done: bool,
        overflow: bool,
        buf: Vec<u8>,
    }

    let read_pair = Arc::new((
        Mutex::new(ReadState {
            done: false,
            overflow: false,
            buf: Vec::new(),
        }),
        Condvar::new(),
    ));
    let reader_pair = Arc::clone(&read_pair);
    let max_buffer = req.max_buffer;

    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut overflow = false;
        loop {
            match stdout_pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > max_buffer {
                        overflow = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        drop(stdout_pipe);
        let (lock, cv) = &*reader_pair;
        if let Ok(mut state) = lock.lock() {
            state.done = true;
            state.overflow = overflow;
            state.buf = buf;
            cv.notify_one();
        }
    });

    let timeout = Duration::from_millis(req.timeout_ms.max(1));
    let deadline = Instant::now() + timeout;

    let (timed_out, overflow, buf) = {
        let (lock, cv) = &*read_pair;
        let mut state = match lock.lock() {
            Ok(g) => g,
            Err(_) => {
                reap(&mut child);
                active.remove(pid);
                let _ = reader.join();
                return GitExecResult::failed();
            }
        };
        while !state.done {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (guard, wait_res) = match cv.wait_timeout(state, wait_for) {
                Ok(pair) => pair,
                Err(_) => {
                    reap(&mut child);
                    active.remove(pid);
                    let _ = reader.join();
                    return GitExecResult::failed();
                }
            };
            state = guard;
            if wait_res.timed_out() && !state.done {
                break;
            }
        }
        let done = state.done;
        let overflow = state.overflow;
        let buf = std::mem::take(&mut state.buf);
        (!done, overflow, buf)
    };

    if timed_out || overflow {
        reap(&mut child);
        active.remove(pid);
        let _ = reader.join();
        return GitExecResult::failed();
    }

    let _ = reader.join();

    // Wait for process exit while respecting remaining timeout budget.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    reap(&mut child);
                    break None;
                }
                let sleep_for = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(5));
                thread::sleep(sleep_for);
            }
            Err(_) => {
                reap(&mut child);
                break None;
            }
        }
    };

    active.remove(pid);

    let Some(status) = status else {
        return GitExecResult::failed();
    };

    let code = status.code();
    let ok = status.success();
    let stdout = String::from_utf8_lossy(&buf).into_owned();
    GitExecResult { ok, stdout, code }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn runs_git_and_captures_stdout_and_exit_code() {
        let active = Arc::new(ActiveChildren::default());
        let dir = std::env::temp_dir().join(format!(
            "metis-helper-git-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let init = run_git_exec(
            GitExecRequest {
                args: vec!["init".into(), "-q".into()],
                cwd: dir.to_string_lossy().into_owned(),
                env: None,
                replace_env: false,
                timeout_ms: 5_000,
                max_buffer: 1024 * 1024,
            },
            &active,
        );
        assert!(init.ok);
        assert_eq!(init.code, Some(0));

        // Unborn HEAD returns exit code 1 with empty stdout
        let head = run_git_exec(
            GitExecRequest {
                args: vec![
                    "rev-parse".into(),
                    "--verify".into(),
                    "--quiet".into(),
                    "HEAD".into(),
                ],
                cwd: dir.to_string_lossy().into_owned(),
                env: None,
                replace_env: false,
                timeout_ms: 5_000,
                max_buffer: 1024 * 1024,
            },
            &active,
        );
        assert!(!head.ok);
        assert_eq!(head.code, Some(1));
        assert_eq!(head.stdout, "");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_max_buffer_and_timeout() {
        let active = Arc::new(ActiveChildren::default());
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();

        // Exceed tiny max_buffer using `git --version` (> 10 bytes)
        let overflow = run_git_exec(
            GitExecRequest {
                args: vec!["--version".into()],
                cwd: cwd.clone(),
                env: None,
                replace_env: false,
                timeout_ms: 5_000,
                max_buffer: 4,
            },
            &active,
        );
        assert!(!overflow.ok);
        assert_eq!(overflow.code, None);
        assert_eq!(overflow.stdout, "");

        // Nonexistent cwd fails cleanly
        let missing = run_git_exec(
            GitExecRequest {
                args: vec!["status".into()],
                cwd: "/nonexistent/metis-helper-missing-dir".into(),
                env: None,
                replace_env: false,
                timeout_ms: 5_000,
                max_buffer: 1024,
            },
            &active,
        );
        assert!(!missing.ok);
        assert_eq!(missing.code, None);

        // Hard timeout via git alias sleeping 5s
        let started = Instant::now();
        let timed = run_git_exec(
            GitExecRequest {
                args: vec![
                    "-c".into(),
                    "alias.hang=!sleep 5".into(),
                    "hang".into(),
                ],
                cwd,
                env: None,
                replace_env: false,
                timeout_ms: 150,
                max_buffer: 1024,
            },
            &active,
        );
        assert!(!timed.ok);
        assert_eq!(timed.code, None);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn replace_env_uses_caller_path_and_clears_inherited_env() {
        use std::os::unix::fs::PermissionsExt;

        let active = Arc::new(ActiveChildren::default());
        let dir = std::env::temp_dir().join(format!(
            "metis-helper-git-env-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("git");
        fs::write(&wrapper, "#!/bin/sh\nprintf 'wrapper:%s:%s' \"$CALLER_TAG\" \"$DAEMON_ONLY\"\n").unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        unsafe { std::env::set_var("DAEMON_ONLY", "leaked") };
        let mut caller_env = HashMap::new();
        caller_env.insert("PATH".into(), dir.to_string_lossy().into_owned());
        caller_env.insert("CALLER_TAG".into(), "second-process".into());
        let res = run_git_exec(
            GitExecRequest {
                args: vec!["status".into()],
                cwd: dir.to_string_lossy().into_owned(),
                env: Some(caller_env),
                replace_env: true,
                timeout_ms: 5_000,
                max_buffer: 1024,
            },
            &active,
        );
        unsafe { std::env::remove_var("DAEMON_ONLY") };
        let _ = fs::remove_dir_all(&dir);
        assert!(res.ok);
        assert_eq!(res.stdout, "wrapper:second-process:");
    }
}
