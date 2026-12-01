use std::collections::{HashMap, HashSet};
use std::io::Read;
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

#[derive(Default)]
pub struct ActiveChildren {
    pids: Mutex<HashSet<u32>>,
}

impl ActiveChildren {
    pub fn insert(&self, pid: u32) {
        if let Ok(mut guard) = self.pids.lock() {
            guard.insert(pid);
        }
    }

    pub fn remove(&self, pid: u32) {
        if let Ok(mut guard) = self.pids.lock() {
            guard.remove(&pid);
        }
    }

    pub fn kill_all(&self) {
        let pids: Vec<u32> = match self.pids.lock() {
            Ok(mut guard) => guard.drain().collect(),
            Err(_) => return,
        };
        for pid in pids {
            kill_process_tree(pid);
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

fn kill_and_reap(child: &mut Child, pid: u32) {
    kill_process_tree(pid);
    let _ = child.kill();
    let _ = child.wait();
}

pub fn run_git_exec(req: GitExecRequest, active: &Arc<ActiveChildren>) -> GitExecResult {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks")
        .args(&req.args)
        .current_dir(&req.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    if let Some(ref env_map) = req.env {
        cmd.envs(env_map);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return GitExecResult::failed(),
    };

    let pid = child.id();
    active.insert(pid);

    let Some(mut stdout_pipe) = child.stdout.take() else {
        kill_and_reap(&mut child, pid);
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
                kill_and_reap(&mut child, pid);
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
                    kill_and_reap(&mut child, pid);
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
        kill_and_reap(&mut child, pid);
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
                    kill_and_reap(&mut child, pid);
                    break None;
                }
                let sleep_for = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(5));
                thread::sleep(sleep_for);
            }
            Err(_) => {
                kill_and_reap(&mut child, pid);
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
                timeout_ms: 150,
                max_buffer: 1024,
            },
            &active,
        );
        assert!(!timed.ok);
        assert_eq!(timed.code, None);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
