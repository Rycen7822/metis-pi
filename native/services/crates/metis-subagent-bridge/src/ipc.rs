use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::process::Command;

use crate::config::boot_budget;
#[cfg(unix)]
use crate::process::{
    AgentError, MAX_FRAME, PROTOCOL_VERSION, open_lock_file, private_dir, socket_path, try_lock,
    unlock,
};
#[cfg(windows)]
use crate::process::{
    AgentError, MAX_FRAME, PROTOCOL_VERSION, open_lock_file, pipe_address, private_dir,
};
use crate::schema::DELIVERY_OPS;

#[derive(Debug)]
pub enum ReadLineError {
    TooLarge,
    Io(io::Error),
}

/// Bounded line reader that never buffers more than `max_bytes` (including trailing `\n`).
pub async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ReadLineError> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(ReadLineError::Io)?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(buf));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                reader.consume(take);
                return Err(ReadLineError::TooLarge);
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Some(buf));
        } else {
            let len = available.len();
            if buf.len() + len > max_bytes {
                return Err(ReadLineError::TooLarge);
            }
            buf.extend_from_slice(available);
            reader.consume(len);
        }
    }
}

pub async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Value>, RequestError> {
    let line = match read_line_bounded(reader, MAX_FRAME).await {
        Ok(None) => return Ok(None),
        Ok(Some(bytes)) => bytes,
        Err(ReadLineError::TooLarge) => {
            return Err(RequestError::Agent(AgentError::new(
                "frame_too_large",
                "JSONL record exceeds transport limit",
            )));
        }
        Err(ReadLineError::Io(e)) => return Err(RequestError::Io(e)),
    };
    let val: Value = serde_json::from_slice(&line).map_err(RequestError::Json)?;
    Ok(Some(val))
}

#[derive(Debug)]
#[allow(dead_code)]
pub enum RequestError {
    Agent(AgentError),
    OutputClosed,
    Io(io::Error),
    Json(serde_json::Error),
}

impl From<AgentError> for RequestError {
    fn from(e: AgentError) -> Self {
        Self::Agent(e)
    }
}

#[derive(Clone, Debug)]
pub struct DaemonLauncher {
    pub python: String,
    pub backend_main: Option<PathBuf>,
    pub package_dir: Option<PathBuf>,
}

#[cfg(unix)]
type IpcStream = UnixStream;
#[cfg(windows)]
type IpcStream = NamedPipeClient;

#[cfg(unix)]
pub fn check_peer_cred(stream: &UnixStream) -> Result<(), AgentError> {
    let cred = stream
        .peer_cred()
        .map_err(|_| AgentError::new("permission_denied", "Cannot identify the IPC peer"))?;
    let expected_uid = unsafe { libc::geteuid() };
    if cred.uid() != expected_uid {
        return Err(AgentError::new(
            "permission_denied",
            "IPC peer belongs to another user",
        ));
    }
    Ok(())
}

#[cfg(unix)]
async fn connect_once(home: &Path) -> Result<IpcStream, ConnectAttemptError> {
    let sock = socket_path(home).map_err(ConnectAttemptError::Agent)?;
    match UnixStream::connect(&sock).await {
        Ok(stream) => {
            check_peer_cred(&stream).map_err(ConnectAttemptError::Agent)?;
            Ok(stream)
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Err(ConnectAttemptError::Unavailable)
        }
        Err(e) => Err(ConnectAttemptError::Io(e)),
    }
}

#[cfg(windows)]
async fn connect_once(home: &Path) -> Result<IpcStream, ConnectAttemptError> {
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const ERROR_PIPE_BUSY: i32 = 231;
    let pipe = pipe_address(home).map_err(ConnectAttemptError::Agent)?;
    let mut attempts = 0usize;
    let client = loop {
        match ClientOptions::new()
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(&pipe)
        {
            Ok(c) => break c,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 20 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ConnectAttemptError::Unavailable);
            }
            Err(e) => return Err(ConnectAttemptError::Io(e)),
        }
    };
    let pid = crate::win_os::named_pipe_server_pid(client.as_raw_handle().cast())
        .map_err(|_| ConnectAttemptError::Agent(AgentError::new("permission_denied", "Cannot identify the IPC peer")))?;
    let server_sid = crate::win_os::process_sid(pid)
        .map_err(|_| ConnectAttemptError::Agent(AgentError::new("permission_denied", "Cannot identify the IPC peer")))?;
    let my_sid = crate::win_os::current_user_sid()
        .map_err(|_| ConnectAttemptError::Agent(AgentError::new("permission_denied", "Cannot identify the IPC peer")))?;
    if server_sid != my_sid {
        return Err(ConnectAttemptError::Agent(AgentError::new(
            "permission_denied",
            "IPC peer belongs to another user",
        )));
    }
    Ok(client)
}

enum ConnectAttemptError {
    Unavailable,
    Agent(AgentError),
    Io(io::Error),
}

fn spawn_daemon(
    home: &Path,
    log_path: &Path,
    launcher: &DaemonLauncher,
) -> Result<tokio::process::Child, RequestError> {
    let backend_main = launcher.backend_main.as_ref().ok_or_else(|| {
        AgentError::new(
            "daemon_start_failed",
            "Cannot autostart daemon without --backend-main",
        )
    })?;
    let mut log_opts = OpenOptions::new();
    log_opts.create(true).append(true);
    #[cfg(unix)]
    log_opts.mode(0o600);
    let log_out = log_opts.open(log_path).map_err(RequestError::Io)?;
    let log_err = log_out.try_clone().map_err(RequestError::Io)?;

    let mut cmd = Command::new(&launcher.python);
    cmd.arg(backend_main)
        .arg("--home")
        .arg(home)
        .arg("daemon")
        .current_dir(home)
        .env("PI_AGENTS_HOME", home)
        .env("PYTHONUTF8", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        .kill_on_drop(false);

    #[cfg(unix)]
    unsafe {
        // Equivalent to Python's start_new_session=True.
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    cmd.spawn().map_err(RequestError::Io)
}

pub async fn connect_daemon(
    home: &Path,
    autostart: bool,
    launcher: &DaemonLauncher,
) -> Result<IpcStream, RequestError> {
    match connect_once(home).await {
        Ok(stream) => return Ok(stream),
        Err(ConnectAttemptError::Agent(e)) => return Err(RequestError::Agent(e)),
        Err(ConnectAttemptError::Io(e)) => return Err(RequestError::Io(e)),
        Err(ConnectAttemptError::Unavailable) => {
            if !autostart {
                return Err(RequestError::Agent(AgentError::new(
                    "daemon_unavailable",
                    "Daemon is not running",
                )));
            }
        }
    }

    private_dir(home)?;
    let log_path = home.join("daemon.log");
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > 512 * 1024 {
            let _ = fs::rename(&log_path, home.join("daemon.previous.log"));
        }
    }

    let until = Instant::now() + Duration::from_secs(boot_budget(launcher.package_dir.as_deref()));
    let mut process: Option<tokio::process::Child> = None;

    let stream = loop {
        if process.is_none() {
            let lock_fd = open_lock_file(&home.join("daemon.lock")).map_err(RequestError::Io)?;
            #[cfg(unix)]
            let acquired = try_lock(lock_fd.as_raw_fd()).map_err(RequestError::Io)?;
            #[cfg(windows)]
            let acquired = crate::win_os::try_lock_file(&lock_fd).map_err(RequestError::Io)?;
            if acquired {
                // Probe only: release before spawn so the child acquires its own lease.
                #[cfg(unix)]
                let _ = unlock(lock_fd.as_raw_fd());
                #[cfg(windows)]
                let _ = crate::win_os::unlock_file(&lock_fd);
                process = Some(spawn_daemon(home, &log_path, launcher)?);
            }
            drop(lock_fd);
        }

        match connect_once(home).await {
            Ok(s) => break s,
            Err(ConnectAttemptError::Agent(e)) => return Err(RequestError::Agent(e)),
            Err(ConnectAttemptError::Io(e)) => return Err(RequestError::Io(e)),
            Err(ConnectAttemptError::Unavailable) => {
                if let Some(ref mut child) = process {
                    if let Some(status) = child.try_wait().map_err(RequestError::Io)? {
                        if status.code() != Some(0) {
                            let rc = match status.code() {
                                Some(c) => c,
                                None => {
                                    #[cfg(unix)]
                                    {
                                        use std::os::unix::process::ExitStatusExt;
                                        status.signal().map(|s| -s).unwrap_or(-1)
                                    }
                                    #[cfg(not(unix))]
                                    {
                                        -1
                                    }
                                }
                            };
                            return Err(RequestError::Agent(AgentError::new(
                                "daemon_start_failed",
                                format!("Daemon exited with code {rc}; inspect {}", log_path.display()),
                            )));
                        }
                    }
                }
                if Instant::now() > until {
                    return Err(RequestError::Agent(AgentError::new(
                        "daemon_start_failed",
                        format!("Cannot start daemon; inspect {}", log_path.display()),
                    )));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };

    // Reap detached daemon child asynchronously if it later exits while bridge is alive.
    if let Some(mut child) = process {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }

    Ok(stream)
}

pub async fn request<F, Fut>(
    home: &Path,
    op: &str,
    params: &Map<String, Value>,
    timeout_secs: u64,
    autostart: bool,
    source: Option<&Value>,
    launcher: &DaemonLauncher,
    on_result: Option<F>,
) -> Result<Value, RequestError>
where
    F: FnOnce(Value) -> Fut,
    Fut: Future<Output = Result<(), RequestError>>,
{
    let is_delivery = DELIVERY_OPS.contains(&op) && on_result.is_some();
    let deadline = Duration::from_secs(timeout_secs);

    let mut frame = Map::new();
    frame.insert("v".to_string(), json!(PROTOCOL_VERSION));
    frame.insert("op".to_string(), Value::String(op.to_string()));
    frame.insert("params".to_string(), Value::Object(params.clone()));
    if is_delivery {
        frame.insert("delivery_receipt".to_string(), Value::Bool(true));
    }
    if let Some(src) = source {
        frame.insert("source".to_string(), src.clone());
    }
    let mut wire = serde_json::to_vec(&Value::Object(frame)).map_err(RequestError::Json)?;
    wire.push(b'\n');

    let outcome = tokio::time::timeout(deadline, async {
        let stream = connect_daemon(home, autostart, launcher).await?;
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::with_capacity(64 * 1024, read_half);

        write_half.write_all(&wire).await.map_err(RequestError::Io)?;
        write_half.flush().await.map_err(RequestError::Io)?;

        let response = read_frame(&mut reader).await?;
        let Some(resp_val) = response else {
            return Err(RequestError::Agent(AgentError::new(
                "connection_lost",
                "No response; mutation may have committed. Retry the same request_id.",
            )));
        };
        let Some(resp_obj) = resp_val.as_object() else {
            return Err(RequestError::Agent(AgentError::new(
                "protocol_error",
                "Invalid reply",
            )));
        };
        if resp_obj.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let err = match resp_obj.get("error").and_then(|v| v.as_object()) {
                Some(eobj) => AgentError::from_json(eobj),
                None => AgentError::new("protocol_error", "Invalid reply"),
            };
            return Err(RequestError::Agent(err));
        }
        let result = resp_obj
            .get("result")
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(cb) = on_result {
            cb(result.clone()).await?;
        }
        Ok((result, write_half))
    })
    .await;

    let (result, mut write_half) = match outcome {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return Err(e),
        Err(_elapsed) => {
            return Err(RequestError::Agent(AgentError::new(
                "client_timeout",
                "Client stopped waiting. Pi was NOT cancelled; query state or retry the SAME mutation request_id.",
            )));
        }
    };

    if is_delivery {
        let receipt_timeout = Duration::from_secs(timeout_secs.min(1));
        let _ = tokio::time::timeout(receipt_timeout, async {
            let _ = write_half.write_all(b"{\"received\":true}\n").await;
            let _ = write_half.flush().await;
        })
        .await;
    }

    let _ = tokio::time::timeout(Duration::from_secs(1), write_half.shutdown()).await;
    Ok(result)
}

pub async fn request_simple(
    home: &Path,
    op: &str,
    params: &Map<String, Value>,
    timeout_secs: u64,
    autostart: bool,
    source: Option<&Value>,
    launcher: &DaemonLauncher,
) -> Result<Value, RequestError> {
    type NoCb = fn(Value) -> std::future::Ready<Result<(), RequestError>>;
    request::<NoCb, _>(home, op, params, timeout_secs, autostart, source, launcher, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn read_line_bounded_enforces_exact_byte_limit() {
        // Exact limit including LF is allowed.
        let mut cursor = Cursor::new(b"1234567\n".to_vec());
        let line = read_line_bounded(&mut cursor, 8).await.unwrap().unwrap();
        assert_eq!(line, b"1234567\n");
        assert!(read_line_bounded(&mut cursor, 8).await.unwrap().is_none());

        // One byte over limit (including LF) is rejected.
        let mut cursor = Cursor::new(b"12345678\n".to_vec());
        assert!(matches!(read_line_bounded(&mut cursor, 8).await, Err(ReadLineError::TooLarge)));

        // Oversized line without LF is rejected without buffering unboundedly.
        let mut cursor = Cursor::new(vec![b'x'; 64]);
        assert!(matches!(read_line_bounded(&mut cursor, 16).await, Err(ReadLineError::TooLarge)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn check_peer_cred_accepts_same_uid_unix_peer() {
        let (a, _b) = UnixStream::pair().unwrap();
        check_peer_cred(&a).expect("same-user unix peer must pass SO_PEERCRED");
    }
}
