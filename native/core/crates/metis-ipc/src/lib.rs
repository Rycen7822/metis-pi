mod server;
#[cfg(windows)]
mod windows_pipe;

use std::io::{self, BufRead, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub use server::{AlreadyRunningPolicy, IpcListener, IpcServerConfig, emit_ready_line};

#[cfg(unix)]
pub use server::verify_peer_uid;

pub struct IdleTracker {
    active_conns: AtomicUsize,
    last_activity: Mutex<Instant>,
}

impl Default for IdleTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleTracker {
    pub fn new() -> Self {
        Self {
            active_conns: AtomicUsize::new(0),
            last_activity: Mutex::new(Instant::now()),
        }
    }

    pub fn touch(&self) {
        if let Ok(mut guard) = self.last_activity.lock() {
            *guard = Instant::now();
        }
    }

    pub fn on_connect(&self) {
        self.active_conns.fetch_add(1, Ordering::SeqCst);
        self.touch();
    }

    pub fn on_disconnect(&self) {
        self.active_conns.fetch_sub(1, Ordering::SeqCst);
        self.touch();
    }

    pub fn active_conns(&self) -> usize {
        self.active_conns.load(Ordering::SeqCst)
    }

    pub fn is_idle_expired(&self, idle_ms: u64) -> bool {
        self.is_idle_expired_when(idle_ms, || true)
    }

    pub fn is_idle_expired_when<F: Fn() -> bool>(&self, idle_ms: u64, is_quiescent: F) -> bool {
        if idle_ms == 0 || self.active_conns.load(Ordering::SeqCst) > 0 {
            return false;
        }
        if !is_quiescent() {
            return false;
        }
        self.last_activity
            .lock()
            .map(|t| t.elapsed() >= Duration::from_millis(idle_ms))
            .unwrap_or(false)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadBytesStatus {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadLineStatus {
    Line(String),
    TooLong,
    Eof,
}

/// Reads a single raw line capped at `max_bytes` before `\n`.
/// When a line exceeds `max_bytes`, drains through `\n` (or EOF) and returns `TooLong`.
pub fn read_bounded_line_bytes<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<ReadBytesStatus> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(slice) => slice,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            if exceeded {
                return Ok(ReadBytesStatus::TooLong);
            }
            if buf.is_empty() {
                return Ok(ReadBytesStatus::Eof);
            }
            break;
        }

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !exceeded {
                if buf.len().saturating_add(pos) > max_bytes {
                    exceeded = true;
                } else {
                    buf.extend_from_slice(&available[..pos]);
                }
            }
            reader.consume(pos + 1);
            if exceeded {
                return Ok(ReadBytesStatus::TooLong);
            }
            break;
        }

        let len = available.len();
        if !exceeded {
            if buf.len().saturating_add(len) > max_bytes {
                exceeded = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }

    if buf.ends_with(b"\r") {
        buf.pop();
    }
    Ok(ReadBytesStatus::Line(buf))
}

/// Reads a single UTF-8 NDJSON line capped at `max_bytes`.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<ReadLineStatus> {
    match read_bounded_line_bytes(reader, max_bytes)? {
        ReadBytesStatus::Eof => Ok(ReadLineStatus::Eof),
        ReadBytesStatus::TooLong => Ok(ReadLineStatus::TooLong),
        ReadBytesStatus::Line(buf) => String::from_utf8(buf)
            .map(ReadLineStatus::Line)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "Request is not valid UTF-8")
            }),
    }
}

pub fn is_local_named_pipe(endpoint: &str) -> bool {
    const PREFIX: &[u8] = br"\\.\pipe\";
    const SLASH_PREFIX: &[u8] = b"//./pipe/";
    let bytes = endpoint.as_bytes();
    if bytes.len() <= PREFIX.len() {
        return false;
    }
    let head = &bytes[..PREFIX.len()];
    if !head.eq_ignore_ascii_case(PREFIX) && !head.eq_ignore_ascii_case(SLASH_PREFIX) {
        return false;
    }
    let rest = &bytes[PREFIX.len()..];
    !rest.is_empty() && !rest.contains(&b'\\') && !rest.contains(&b'/')
}

pub fn write_all_and_flush<W: Write>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_bounded_line_handles_exact_overflow_and_eof() {
        let mut cursor = Cursor::new(b"hello\n12345678\nok\r\n");
        assert_eq!(
            read_bounded_line(&mut cursor, 5).unwrap(),
            ReadLineStatus::Line("hello".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 5).unwrap(),
            ReadLineStatus::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 5).unwrap(),
            ReadLineStatus::Line("ok".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 5).unwrap(),
            ReadLineStatus::Eof
        );
    }

    #[test]
    fn local_named_pipe_rejects_remote_or_nested_paths() {
        assert!(is_local_named_pipe(r"\\.\pipe\metis-helper-1"));
        assert!(is_local_named_pipe(r"\\.\PIPE\metis-tui-2"));
        assert!(!is_local_named_pipe(r"\\evil-host\pipe\foo"));
        assert!(!is_local_named_pipe(r"\\.\pipe\"));
        assert!(!is_local_named_pipe(r"\\.\pipe\sub\bad"));
        assert!(!is_local_named_pipe("/tmp/not-a-pipe.sock"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_ipc_listener_serves_echo_and_cleans_up_socket() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;

        let dir = std::env::temp_dir().join(format!("metis-ipc-test-{}", std::process::id()));
        let sock = dir.join("echo.sock");
        let _ = std::fs::remove_dir_all(&dir);

        let mut cfg = IpcServerConfig::new(sock.to_string_lossy().into_owned(), 5_000, "test");
        cfg.poll_interval = Duration::from_millis(10);
        let mut listener = IpcListener::bind(cfg).unwrap().expect("bound listener");

        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            listener.serve(
                || true,
                move || stop_srv.load(Ordering::Acquire),
                |mut r, mut w, tr| {
                    if let Ok(ReadLineStatus::Line(line)) = read_bounded_line(&mut r, 1024) {
                        tr.touch();
                        let _ = writeln!(w, "echo:{line}");
                        let _ = w.flush();
                    }
                },
            );
        });

        let mut client = UnixStream::connect(&sock).unwrap();
        client.write_all(b"ping\n").unwrap();
        client.flush().unwrap();
        let mut resp = String::new();
        let mut br = io::BufReader::new(client);
        br.read_line(&mut resp).unwrap();
        assert_eq!(resp, "echo:ping\n");

        stop.store(true, Ordering::Release);
        handle.join().unwrap();
        assert!(!sock.exists(), "socket should be unlinked on listener drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_local_named_pipe_handles_non_ascii_safely() {
        assert!(!is_local_named_pipe(r"\\.\pip中"));
        assert!(is_local_named_pipe(r"\\.\pipe\中"));
        assert!(is_local_named_pipe("//./PIPE/test_pipe"));
        assert!(!is_local_named_pipe(r"\\server\pipe\test"));
    }
}
