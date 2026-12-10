use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use metis_tui_protocol::NotifyLevel;
#[cfg(unix)]
use metis_tui_tty::platform::unix::WakePipe;
#[cfg(windows)]
use metis_tui_tty::platform::TtyBackend;
use metis_tui_tty::platform::{NativeTty, TerminalSize, parse_editor_argv};
use metis_tui_tty::writer::EnvLookup;
use metis_tui_tty::TtySession;
use tokio::sync::mpsc;

use crate::app::AppState;

pub(super) struct StdinPauseGate {
    paused: AtomicBool,
    in_read: Mutex<bool>,
    cv: Condvar,
    #[cfg(unix)]
    wake_pipe: Option<Arc<WakePipe>>,
}

impl StdinPauseGate {
    pub(super) fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            in_read: Mutex::new(false),
            cv: Condvar::new(),
            #[cfg(unix)]
            wake_pipe: WakePipe::new().ok().map(Arc::new),
        }
    }

    pub(super) fn wake(&self) {
        #[cfg(unix)]
        if let Some(pipe) = &self.wake_pipe {
            pipe.wake();
        }
    }

    fn drain_wake(&self) {
        #[cfg(unix)]
        if let Some(pipe) = &self.wake_pipe {
            pipe.drain();
        }
    }

    pub(super) fn pause_and_wait(&self) {
        self.paused.store(true, Ordering::Release);
        self.wake();
        if let Ok(mut guard) = self.in_read.lock() {
            while *guard {
                guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    pub(super) fn resume(&self) {
        self.drain_wake();
        let _guard = self.in_read.lock();
        self.paused.store(false, Ordering::Release);
        self.cv.notify_all();
    }

    pub(super) fn stop_and_resume(&self, stop: &AtomicBool) {
        self.drain_wake();
        let _guard = self.in_read.lock();
        stop.store(true, Ordering::Release);
        self.paused.store(false, Ordering::Release);
        self.cv.notify_all();
    }
}

pub(super) enum StdinMsg {
    Bytes(Vec<u8>),
    Resize,
    #[cfg(unix)]
    Terminate(i32),
}

pub(super) fn spawn_stdin_reader_thread(
    tx: mpsc::Sender<StdinMsg>,
    stop: Arc<AtomicBool>,
    gate: Arc<StdinPauseGate>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("metis-stdin-rx".into())
        .spawn(move || {
            #[cfg(unix)]
            let mut reader = NativeTty::stdio();
            #[cfg(windows)]
            let Ok(mut reader) = NativeTty::stdio() else {
                return;
            };
            #[cfg(windows)]
            let mut last_win_size = reader.size().ok();
            #[cfg(unix)]
            let wake_fd = gate.wake_pipe.as_ref().map(|p| p.read_fd());
            let mut buf = [0u8; 4096];
            while !stop.load(Ordering::Acquire) {
                if gate.paused.load(Ordering::Acquire) {
                    if let Ok(mut guard) = gate.in_read.lock() {
                        while gate.paused.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
                            guard = gate.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    continue;
                }
                #[cfg(unix)]
                if let Some(sig) = metis_tui_tty::platform::unix::take_terminate_signal() {
                    let _ = tx.blocking_send(StdinMsg::Terminate(sig));
                    break;
                }
                #[cfg(unix)]
                if metis_tui_tty::platform::unix::take_resize_pending()
                    && tx.blocking_send(StdinMsg::Resize).is_err()
                {
                    break;
                }
                #[cfg(windows)]
                if let Ok(cur_sz) = reader.size()
                    && last_win_size != Some(cur_sz)
                {
                    last_win_size = Some(cur_sz);
                    if tx.blocking_send(StdinMsg::Resize).is_err() {
                        break;
                    }
                }
                let entered = if let Ok(mut guard) = gate.in_read.lock() {
                    if stop.load(Ordering::Acquire) || gate.paused.load(Ordering::Acquire) {
                        false
                    } else {
                        *guard = true;
                        true
                    }
                } else {
                    false
                };
                if !entered {
                    continue;
                }
                #[cfg(unix)]
                let read_res = {
                    let timeout = if wake_fd.is_some() {
                        None
                    } else {
                        Some(Duration::from_millis(12))
                    };
                    reader.read_bytes_interruptible(&mut buf, wake_fd, timeout)
                };
                #[cfg(windows)]
                let read_res = reader.read_bytes(&mut buf, Duration::from_millis(12));
                if let Ok(mut guard) = gate.in_read.lock() {
                    *guard = false;
                    gate.cv.notify_all();
                }
                match read_res {
                    Ok(0) => {}
                    Ok(n) => {
                        if tx.blocking_send(StdinMsg::Bytes(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        #[cfg(unix)]
                        if let Some(sig) = metis_tui_tty::platform::unix::take_terminate_signal() {
                            let _ = tx.blocking_send(StdinMsg::Terminate(sig));
                        }
                        break;
                    }
                }
            }
        })
        .expect("spawn stdin reader thread")
}

pub(super) fn run_external_editor_lease(
    state: &mut AppState,
    tty: &mut TtySession<NativeTty>,
    env: &impl EnvLookup,
) -> io::Result<TerminalSize> {
    let initial = state.composer.expand_text();
    let (edited, new_size) = run_external_editor_for_text(state, tty, env, &initial)?;
    if let Some(updated) = edited {
        state.composer.set_text(updated);
    }
    Ok(new_size)
}

pub(super) fn run_external_editor_for_text(
    state: &mut AppState,
    tty: &mut TtySession<NativeTty>,
    env: &impl EnvLookup,
    initial_text: &str,
) -> io::Result<(Option<String>, TerminalSize)> {
    let editor_str = state
        .external_editor
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env.get("VISUAL").filter(|s| !s.trim().is_empty()))
        .or_else(|| env.get("EDITOR").filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| if cfg!(windows) { "notepad.exe".into() } else { "vi".into() });
    let Some((program, mut args)) = parse_editor_argv(&editor_str) else {
        state
            .store
            .push_notification(NotifyLevel::Error, format!("Invalid $EDITOR command: {editor_str}"));
        return Ok((None, tty.size()?));
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = std::env::temp_dir().join(format!("metis-draft-{}-{nanos:x}.md", std::process::id()));
    write_private_temp(&tmp_path, initial_text.as_bytes())?;
    args.push(tmp_path.clone().into_os_string());

    match tty.run_editor_command(env, &program, &args) {
        Ok((status, resumed)) => {
            let edited = if status.success()
                && let Ok(updated) = fs::read_to_string(&tmp_path)
            {
                Some(updated.trim_end_matches('\n').to_string())
            } else {
                None
            };
            let _ = fs::remove_file(&tmp_path);
            let _ = tty.set_title("metis");
            Ok((edited, resumed.size))
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            state
                .store
                .push_notification(NotifyLevel::Error, format!("External editor failed: {err}"));
            Ok((None, tty.size()?))
        }
    }
}

pub(super) fn try_load_clipboard_image_path(raw: &str) -> Option<metis_tui_visual::PastedImageFile> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| trimmed.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(trimmed);
    let cleaned = unquoted.strip_prefix("file://").unwrap_or(unquoted);
    let path = PathBuf::from(cleaned);
    if !path.is_file() {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        return None;
    }
    let meta = fs::metadata(&path).ok()?;
    if meta.len() == 0 || meta.len() > 24 * 1024 * 1024 {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let (_, dimensions) = metis_tui_visual::parse_image_dimensions(&bytes, None)?;
    Some(metis_tui_visual::PastedImageFile {
        path,
        dimensions,
        byte_len: bytes.len(),
    })
}

fn write_private_temp(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        f.write_all(bytes)
    }
}

fn try_spawn_browser(program: &str, args: &[&str]) -> bool {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    cmd.current_dir("/");
    cmd.spawn().is_ok()
}

pub(super) fn open_url_in_browser(url: &str) {
    let clean = url.trim();
    if !(clean.starts_with("https://") || clean.starts_with("http://") || clean.starts_with("mailto:"))
        || clean.chars().any(|c| c.is_control() || c.is_whitespace() || c == '"')
    {
        return;
    }
    if cfg!(target_os = "macos") {
        let _ = try_spawn_browser("open", &[clean]);
    } else if cfg!(target_os = "windows") {
        let _ = try_spawn_browser("rundll32.exe", &["url.dll,FileProtocolHandler", clean]);
    } else {
        let is_wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::env::var_os("WSL_INTEROP").is_some();
        if is_wsl {
            if try_spawn_browser("wslview", &[clean]) {
                return;
            }
            if try_spawn_browser("rundll32.exe", &["url.dll,FileProtocolHandler", clean]) {
                return;
            }
        }
        let _ = try_spawn_browser("xdg-open", &[clean]);
    }
}
