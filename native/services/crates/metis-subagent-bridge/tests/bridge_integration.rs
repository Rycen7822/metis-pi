use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const BIN: &str = env!("CARGO_BIN_EXE_metis_subagent_bridge");

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("metis-bridge-{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn socket_path_for(home: &Path) -> PathBuf {
    let runtime_root = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(val) => PathBuf::from(val),
        None => PathBuf::from("/tmp"),
    };
    let uid = unsafe { libc::getuid() };
    let base = runtime_root.join(format!("metis-subagent-{uid}"));
    fs::create_dir_all(&base).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
    let canon = fs::canonicalize(home).unwrap();
    let mut h = Sha256::new();
    h.update(canon.to_str().unwrap().as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    base.join(format!("{}.sock", &hex[..20]))
}

fn read_boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_ascii_lowercase()
}

fn read_process_identity(pid: u32) -> Option<String> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.rfind(')')?;
    let parts: Vec<&str> = raw[close + 2..].split_whitespace().collect();
    if parts.first().copied() == Some("Z") {
        return None;
    }
    Some(format!("{}:{}", read_boot_id(), parts[19]))
}

#[test]
fn worker_guard_normal_exit_env_and_owner_json() {
    let tmp = TempDir::new("guard-ok");
    let spec_path = tmp.path().join("launch.json");
    let spec = json!({
        "argv": ["/bin/sh", "-c", "printf '%s|%s' \"$PI_AGENTS_MANAGED_CHILD\" \"$CUSTOM_VAR\"; exit 42"],
        "cwd": tmp.path().to_str().unwrap(),
        "env": { "CUSTOM_VAR": "hello-guard" },
        "generation": 7
    });
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();

    let output = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(42), "stderr={}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1|hello-guard");

    let owner: Value = serde_json::from_str(&fs::read_to_string(tmp.path().join("owner.json")).unwrap()).unwrap();
    assert_eq!(owner["generation"], json!(7));
    assert_eq!(owner["spawning"], json!(false));
    assert_eq!(owner["descendants_cleanup"], json!("verified"));
    let boot = read_boot_id();
    let guard_id = owner["guard_identity"].as_str().unwrap();
    let pi_id = owner["pi_identity"].as_str().unwrap();
    assert!(guard_id.starts_with(&format!("{boot}:")), "guard_id={guard_id}");
    assert!(pi_id.starts_with(&format!("{boot}:")), "pi_id={pi_id}");
    assert!(guard_id.split(':').nth(1).unwrap().chars().all(|c| c.is_ascii_digit()));
    assert!(pi_id.split(':').nth(1).unwrap().chars().all(|c| c.is_ascii_digit()));
}

#[test]
fn worker_guard_reaps_detached_orphan_grandchild_via_subreaper() {
    let tmp = TempDir::new("guard-orphan");
    let pid_file = tmp.path().join("orphan.pid");
    let spec_path = tmp.path().join("launch.json");
    let script = format!(
        "import os, subprocess, sys; \
         p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], \
         start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); \
         open({:?}, 'w').write(str(p.pid))",
        pid_file.to_str().unwrap()
    );
    let spec = json!({
        "argv": ["python3", "-c", script],
        "cwd": tmp.path().to_str().unwrap(),
        "env": {},
        "generation": 1
    });
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();

    let output = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&output.stderr));

    let orphan_pid: u32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert!(
        read_process_identity(orphan_pid).is_none(),
        "detached grandchild pid {orphan_pid} survived subreaper cleanup"
    );

    let owner: Value = serde_json::from_str(&fs::read_to_string(tmp.path().join("owner.json")).unwrap()).unwrap();
    assert_eq!(owner["descendants_cleanup"], json!("verified"));
    assert_eq!(owner["spawning"], json!(false));
}

#[test]
fn worker_guard_forwards_sigterm_and_escalates_to_sigkill() {
    let tmp = TempDir::new("guard-sigterm");
    let ready_file = tmp.path().join("ready");
    let spec_path = tmp.path().join("launch.json");
    let script = format!(
        "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); \
         open({:?}, 'w').write('ok'); time.sleep(30)",
        ready_file.to_str().unwrap()
    );
    let spec = json!({
        "argv": ["python3", "-c", script],
        "cwd": tmp.path().to_str().unwrap(),
        "env": {},
        "generation": 2
    });
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();

    let child = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let start = Instant::now();
    while !ready_file.exists() && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(ready_file.exists(), "child did not reach ready state");

    let send_at = Instant::now();
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let output = child.wait_with_output().unwrap();
    let elapsed = send_at.elapsed();
    assert_eq!(output.status.code(), Some(128 + libc::SIGKILL), "stderr={}", String::from_utf8_lossy(&output.stderr));
    assert!(elapsed >= Duration::from_millis(350), "escalated too fast: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "escalation took too long: {elapsed:?}");

    let owner: Value = serde_json::from_str(&fs::read_to_string(tmp.path().join("owner.json")).unwrap()).unwrap();
    assert_eq!(owner["descendants_cleanup"], json!("verified"));
}

#[test]
fn worker_guard_rejects_lock_contention_and_unverified_owners() {
    let tmp = TempDir::new("guard-reject");
    let spec_path = tmp.path().join("launch.json");
    let spec = json!({
        "argv": ["/bin/true"],
        "cwd": tmp.path().to_str().unwrap(),
        "env": {},
        "generation": 3
    });
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();

    // 1. Lock contention
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(tmp.path().join("session.lock"))
        .unwrap();
    assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

    let out = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Session lease is already owned"));
    drop(lock_file);

    // 2. Previous spawning=true
    let owner_path = tmp.path().join("owner.json");
    let boot = read_boot_id();
    fs::write(
        &owner_path,
        serde_json::to_vec(&json!({
            "guard_pid": 999999,
            "guard_identity": format!("{boot}:1"),
            "generation": 2,
            "spawning": true,
            "descendants_cleanup": "verified"
        }))
        .unwrap(),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Previous writer launch is unverified"));

    // 3. Previous descendants_cleanup="pending"
    fs::write(
        &owner_path,
        serde_json::to_vec(&json!({
            "guard_pid": 999999,
            "guard_identity": format!("{boot}:1"),
            "generation": 2,
            "spawning": false,
            "descendants_cleanup": "pending"
        }))
        .unwrap(),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Previous descendant cleanup is unverified"));

    // 4. Live previous owner
    let my_pid = std::process::id();
    let my_id = read_process_identity(my_pid).unwrap();
    fs::write(
        &owner_path,
        serde_json::to_vec(&json!({
            "guard_pid": my_pid,
            "guard_identity": my_id,
            "generation": 2,
            "spawning": false,
            "descendants_cleanup": "verified"
        }))
        .unwrap(),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Previous session owner is still live"));

    // 5. Previous boot owner with pending cleanup IS allowed!
    let prev_boot = if boot == "a5dcbea1-a225-4f2d-b3cf-a6a086a2e177" {
        "b5dcbea1-a225-4f2d-b3cf-a6a086a2e177"
    } else {
        "a5dcbea1-a225-4f2d-b3cf-a6a086a2e177"
    };
    fs::write(
        &owner_path,
        serde_json::to_vec(&json!({
            "guard_pid": my_pid,
            "guard_identity": format!("{prev_boot}:12345"),
            "pi_pid": my_pid,
            "pi_identity": format!("{prev_boot}:12346"),
            "generation": 2,
            "spawning": true,
            "descendants_cleanup": "pending"
        }))
        .unwrap(),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["worker-guard", spec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let updated: Value = serde_json::from_str(&fs::read_to_string(&owner_path).unwrap()).unwrap();
    assert_eq!(updated["generation"], json!(3));
    assert_eq!(updated["descendants_cleanup"], json!("verified"));
}

#[test]
fn pi_host_framing_handoff_cancel_and_detach() {
    let tmp = TempDir::new("pi-host");
    let sock = socket_path_for(tmp.path());
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

    let host_rev = "a".repeat(64);
    let old_rev = "b".repeat(64);

    // Spawn mock daemon thread over real AF_UNIX socket.
    let srv_host_rev = host_rev.clone();
    let srv_old_rev = old_rev.clone();
    let srv_sock = sock.clone();
    let server = thread::spawn(move || {
        let mut current_rev = srv_old_rev;
        let mut ops: Vec<String> = Vec::new();
        listener.set_nonblocking(false).unwrap();
        for conn in listener.incoming() {
            let mut stream = match conn {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            if reader.read_line(&mut line).unwrap() == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let op = req["op"].as_str().unwrap().to_string();
            ops.push(op.clone());

            let reply = match op.as_str() {
                "ping" => json!({
                    "ok": true,
                    "result": {
                        "pi_host": 1,
                        "pid": 4242,
                        "runtime_revision": current_rev,
                        "idle_shutdown": 1
                    }
                }),
                "shutdown" => {
                    assert_eq!(req["params"]["if_idle"], json!(true));
                    assert_eq!(req["params"]["expected_pid"], json!(4242));
                    current_rev = srv_host_rev.clone();
                    json!({ "ok": true, "result": { "shutdown": "requested", "pid": 4242 } })
                }
                "scope_open" => json!({ "ok": true, "result": { "scope": "scope_rust_test", "cwd": "/tmp" } }),
                "wait" => {
                    // Delay so client can cancel this request cleanly while another request runs.
                    thread::sleep(Duration::from_millis(600));
                    json!({
                        "ok": true,
                        "result": {
                            "scope": "scope_rust_test", "timed_out": true, "reason": "timeout",
                            "runs": [], "questions": []
                        }
                    })
                }
                "list" => json!({ "ok": true, "result": { "agents": [], "total": 0 } }),
                "pi_detach" => {
                    let out = json!({ "ok": true, "result": {} });
                    let _ = writeln!(stream, "{}", serde_json::to_string(&out).unwrap());
                    break;
                }
                _ => json!({ "ok": true, "result": {} }),
            };
            let _ = writeln!(stream, "{}", serde_json::to_string(&reply).unwrap());
            let _ = stream.flush();
        }
        let _ = fs::remove_file(&srv_sock);
        ops
    });

    let mut host = Command::new(BIN)
        .args([
            "--home",
            tmp.path().to_str().unwrap(),
            "--runtime-revision",
            &host_rev,
            "pi-host",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = host.stdin.take().unwrap();
    let mut stdout = BufReader::new(host.stdout.take().unwrap());

    // 1. Initialize triggers idle handoff (old_rev -> shutdown(if_idle) -> new rev -> scope_open).
    let init_req = json!({
        "id": "1",
        "operation": "initialize",
        "params": { "cwd": tmp.path().to_str().unwrap() },
        "source": {
            "env": {},
            "parent": { "kind": "pi", "session_id": "s1", "lease": "l1", "model": null }
        }
    });
    writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let init_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(init_resp["id"], json!("1"));
    assert_eq!(init_resp["ok"], json!(true), "init_resp={init_resp}");
    assert_eq!(init_resp["result"]["scope"], json!("scope_rust_test"));
    assert_eq!(init_resp["result"]["boot_timeout"], json!(90));

    // 2. Start slow wait, cancel it, and send concurrent list request.
    let wait_req = json!({
        "id": "slow-wait",
        "operation": "subagents_wait_agent",
        "params": { "timeout_seconds": 10 }
    });
    writeln!(stdin, "{}", serde_json::to_string(&wait_req).unwrap()).unwrap();
    let cancel_req = json!({ "cancel": "slow-wait" });
    writeln!(stdin, "{}", serde_json::to_string(&cancel_req).unwrap()).unwrap();
    let list_req = json!({
        "id": "2",
        "operation": "subagents_list_agents",
        "params": {}
    });
    writeln!(stdin, "{}", serde_json::to_string(&list_req).unwrap()).unwrap();
    stdin.flush().unwrap();

    line.clear();
    stdout.read_line(&mut line).unwrap();
    let list_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(list_resp["id"], json!("2"));
    assert_eq!(list_resp["ok"], json!(true));

    // 3. Close stdin -> host sends pi_detach and exits 0.
    drop(stdin);
    let status = host.wait().unwrap();
    assert_eq!(status.code(), Some(0));

    let ops = server.join().unwrap();
    assert!(ops.contains(&"shutdown".to_string()), "ops={ops:?}");
    assert!(ops.contains(&"scope_open".to_string()), "ops={ops:?}");
    assert!(ops.contains(&"list".to_string()), "ops={ops:?}");
    assert!(ops.contains(&"pi_detach".to_string()), "ops={ops:?}");
}

#[test]
fn runtime_revision_matches_python_implementation() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let backend_dir = repo_root.join("src/subagents/backend");
    let main_py = backend_dir.join("main.py");

    let py_out = Command::new("python3")
        .args([
            "-I",
            "-B",
            "-c",
            "import sys; sys.path.insert(0, sys.argv[1]); from metis_subagent import RUNTIME_REVISION; print(RUNTIME_REVISION)",
            backend_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(py_out.status.success(), "stderr={}", String::from_utf8_lossy(&py_out.stderr));
    let py_rev = String::from_utf8(py_out.stdout).unwrap().trim().to_string();
    assert_eq!(py_rev.len(), 64);

    // Start pi-host with --backend-main (WITHOUT --runtime-revision) and verify ping with py_rev succeeds!
    let tmp = TempDir::new("rev-parity");
    let sock = socket_path_for(tmp.path());
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

    let expected_rev = py_rev.clone();
    let srv_sock = sock.clone();
    let server = thread::spawn(move || {
        for conn in listener.incoming().take(3) {
            let mut stream = conn.unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = match req["op"].as_str().unwrap() {
                "ping" => json!({ "ok": true, "result": { "pi_host": 1, "pid": 1, "runtime_revision": expected_rev, "idle_shutdown": 1 } }),
                "scope_open" => json!({ "ok": true, "result": { "scope": "scope_rev_ok" } }),
                _ => json!({ "ok": true, "result": {} }),
            };
            writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            stream.flush().unwrap();
        }
        let _ = fs::remove_file(&srv_sock);
    });

    let mut host = Command::new(BIN)
        .args([
            "--home",
            tmp.path().to_str().unwrap(),
            "--backend-main",
            main_py.to_str().unwrap(),
            "pi-host",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = host.stdin.take().unwrap();
    let mut stdout = BufReader::new(host.stdout.take().unwrap());

    let init_req = json!({
        "id": "rev",
        "operation": "initialize",
        "params": { "cwd": tmp.path().to_str().unwrap() },
        "source": { "env": {}, "parent": { "kind": "pi", "session_id": "s", "lease": "l", "model": null } }
    });
    writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["ok"], json!(true), "Rust RUNTIME_REVISION disagreed with Python {py_rev}: {resp}");
    assert_eq!(resp["result"]["scope"], json!("scope_rev_ok"));

    drop(stdin);
    assert_eq!(host.wait().unwrap().code(), Some(0));
    server.join().unwrap();
}
