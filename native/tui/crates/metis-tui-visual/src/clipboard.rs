//! Cross-platform clipboard copy/paste and image paste for Metis TUI:
//! - Deterministic `METIS_CLIPBOARD_SINK` atomic file sink (highest priority for PTY tests)
//! - Native Windows raw Win32 FFI (`OpenClipboard` retry 10x5ms, `HWND_MESSAGE` owner,
//!   `CF_UNICODETEXT`, `PNG` / `CF_DIBV5` / `CF_DIB` -> PNG)
//! - WSL reusable warmed PowerShell STA bridge + `clip.exe` / PowerShell fallbacks
//! - Linux Wayland (`wl-copy`/`wl-paste`) and X11 (`xclip`/`xsel`) non-blocking tools
//! - tmux buffer (`tmux load-buffer -w -`) and OSC 52 fallback (100 KiB raw cap +
//!   tmux/screen DCS passthrough)
//! - Session-managed pasted image temp file store with explicit cleanup (`PastedImageStore`)

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::{ImageBuffer, ImageFormat, Rgba};

#[cfg(target_os = "linux")]
use crate::kitty_image::transcode_to_png;
use crate::kitty_image::{
    ImageDecodeLimits, ImageDimensions, ImageFormatKind, validate_image_budget,
};

/// Environment variable overriding clipboard delivery for deterministic PTY testing.
pub const CLIPBOARD_SINK_ENV: &str = "METIS_CLIPBOARD_SINK";

/// Maximum raw UTF-8 byte length sent via tmux buffer or OSC 52 (100 KiB).
pub const OSC52_MAX_RAW_BYTES: usize = 100 * 1024;

/// Maximum pasted image file size (32 MiB encoded).
pub const MAX_PASTED_IMAGE_BYTES: usize = 32 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// OSC 52 framing target for direct terminals, tmux passthrough, or GNU screen chunked DCS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Osc52Target {
    /// Emit `\x1b]52;c;<base64>\x07` directly.
    Direct,
    /// Wrap inside tmux DCS passthrough (`\x1bPtmux;...\x1b\\`) with doubled ESC bytes.
    TmuxPassthrough,
    /// Wrap inside GNU screen 252-byte chunked DCS segments (`\x1bP...\x1b\\`).
    ScreenPassthrough,
}

/// Which clipboard backend handled a copy operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyBackend {
    FileSink,
    Win32Native,
    WslBridge,
    Wayland,
    X11,
    TmuxBuffer,
    Osc52,
}

/// Delivery confirmation status for a clipboard copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyOutcome {
    /// Confirmed written to a local file sink or OS clipboard.
    Confirmed(CopyBackend),
    /// Sent to terminal/multiplexer without delivery acknowledgement (e.g. OSC 52 / tmux).
    Unconfirmed(CopyBackend),
}

/// Errors returned by clipboard copy and paste operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardError {
    EmptySelection,
    PayloadTooLarge { actual: usize, limit: usize },
    NoContent,
    Unavailable(String),
    ImageDecode(String),
    Io(String),
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySelection => write!(f, "nothing to copy: selection is empty"),
            Self::PayloadTooLarge { actual, limit } => {
                write!(f, "clipboard payload too large ({actual} bytes; max {limit})")
            }
            Self::NoContent => write!(f, "clipboard has no matching content"),
            Self::Unavailable(msg) => write!(f, "clipboard unavailable: {msg}"),
            Self::ImageDecode(msg) => write!(f, "clipboard image error: {msg}"),
            Self::Io(msg) => write!(f, "clipboard I/O error: {msg}"),
        }
    }
}

impl std::error::Error for ClipboardError {}

/// Detected runtime environment influencing clipboard routing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardEnv {
    pub sink_path: Option<PathBuf>,
    pub is_wsl: bool,
    pub is_windows: bool,
    pub is_ssh: bool,
    pub has_wayland: bool,
    pub has_x11: bool,
    pub in_tmux: bool,
    pub in_screen: bool,
    pub force_osc52: bool,
}

impl ClipboardEnv {
    /// Inspect current process environment variables and OS markers.
    pub fn detect() -> Self {
        let sink_path = std::env::var_os(CLIPBOARD_SINK_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let is_windows = cfg!(windows);
        let is_wsl = detect_wsl();
        let is_ssh = std::env::var_os("SSH_TTY").is_some()
            || std::env::var_os("SSH_CONNECTION").is_some()
            || std::env::var_os("SSH_CLIENT").is_some()
            || std::env::var_os("MOSH_CONNECTION").is_some();
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let term = std::env::var("TERM").unwrap_or_default().to_ascii_lowercase();
        let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty()) || term.starts_with("tmux");
        let in_screen = !in_tmux && (std::env::var_os("STY").is_some() || term.starts_with("screen"));
        let force_osc52 = std::env::var("PI_CLIPBOARD_OSC52").ok().as_deref() == Some("1");
        Self {
            sink_path,
            is_wsl,
            is_windows,
            is_ssh,
            has_wayland,
            has_x11,
            in_tmux,
            in_screen,
            force_osc52,
        }
    }

    pub fn osc52_target(&self) -> Osc52Target {
        if self.in_tmux {
            Osc52Target::TmuxPassthrough
        } else if self.in_screen {
            Osc52Target::ScreenPassthrough
        } else {
            Osc52Target::Direct
        }
    }
}

fn detect_wsl() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(ver) = std::fs::read_to_string("/proc/version") {
            let lower = ver.to_ascii_lowercase();
            if lower.contains("microsoft") || lower.contains("wsl") {
                return true;
            }
        }
        std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

// ---------------------------------------------------------------------------
// Atomic File Sink (`METIS_CLIPBOARD_SINK`)
// ---------------------------------------------------------------------------

/// Atomically write UTF-8 clipboard text to `sink_path` via sibling temp file + sync + rename.
pub fn write_atomic_sink(sink_path: &Path, text: &str) -> Result<(), ClipboardError> {
    let parent = sink_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| ClipboardError::Io(format!("create sink dir {}: {e}", parent.display())))?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = sink_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clipboard-sink");
    let tmp_path = parent.join(format!(".{base}.tmp.{pid}.{seq}"));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ClipboardError::Io(format!("write temp sink {}: {err}", tmp_path.display())));
    }

    if let Err(err) = std::fs::rename(&tmp_path, sink_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ClipboardError::Io(format!(
            "atomic rename {} -> {}: {err}",
            tmp_path.display(),
            sink_path.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// OSC 52 Formatting & Delivery (100 KiB cap + tmux/screen DCS passthrough)
// ---------------------------------------------------------------------------

/// Format an OSC 52 clipboard sequence with a 100 KiB raw byte cap and optional DCS passthrough.
pub fn format_osc52(text: &str, target: Osc52Target) -> Result<String, ClipboardError> {
    if text.len() > OSC52_MAX_RAW_BYTES {
        return Err(ClipboardError::PayloadTooLarge {
            actual: text.len(),
            limit: OSC52_MAX_RAW_BYTES,
        });
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let osc = format!("\x1b]52;c;{encoded}\x07");
    Ok(match target {
        Osc52Target::Direct => osc,
        Osc52Target::TmuxPassthrough => wrap_tmux_dcs(&osc),
        Osc52Target::ScreenPassthrough => wrap_screen_dcs(&osc),
    })
}

/// Wrap an escape sequence in tmux DCS passthrough (`\x1bPtmux;...\x1b\\`), doubling internal ESC bytes.
pub fn wrap_tmux_dcs(seq: &str) -> String {
    let mut out = String::with_capacity(seq.len() + 16);
    out.push_str("\x1bPtmux;");
    for ch in seq.chars() {
        if ch == '\x1b' {
            out.push('\x1b');
        }
        out.push(ch);
    }
    out.push_str("\x1b\\");
    out
}

/// Wrap an ASCII escape sequence in GNU screen 252-byte chunked DCS segments.
pub fn wrap_screen_dcs(seq: &str) -> String {
    const CHUNK_SIZE: usize = 252;
    let mut out = String::with_capacity(seq.len() + (seq.len() / CHUNK_SIZE + 1) * 4);
    for chunk in seq.as_bytes().chunks(CHUNK_SIZE) {
        out.push_str("\x1bP");
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str("\x1b\\");
    }
    out
}

/// Write an OSC 52 sequence to `/dev/tty` on Unix (falling back to stdout) or stdout on Windows.
pub fn write_osc52_terminal(sequence: &str) -> Result<(), ClipboardError> {
    #[cfg(unix)]
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty")
        && tty.write_all(sequence.as_bytes()).is_ok()
        && tty.flush().is_ok()
    {
        return Ok(());
    }
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(sequence.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| ClipboardError::Io(format!("OSC 52 write failed: {e}")))
}

// ---------------------------------------------------------------------------
// Pure Dependency-Injectable Routing Engine (unit-testable across all modes)
// ---------------------------------------------------------------------------

/// Abstract copy transport hooks for testing deterministic routing across all backends.
pub trait CopyTransports {
    fn write_sink(&mut self, path: &Path, text: &str) -> Result<(), ClipboardError>;
    fn copy_win32(&mut self, text: &str) -> Result<(), ClipboardError>;
    fn copy_wsl(&mut self, text: &str) -> Result<(), ClipboardError>;
    fn copy_wayland(&mut self, text: &str) -> Result<(), ClipboardError>;
    fn copy_x11(&mut self, text: &str) -> Result<(), ClipboardError>;
    fn copy_tmux(&mut self, text: &str) -> Result<(), ClipboardError>;
    fn copy_osc52(&mut self, text: &str, target: Osc52Target) -> Result<(), ClipboardError>;
}

/// Route a clipboard copy according to `env` priority:
/// 1. `METIS_CLIPBOARD_SINK` atomic file sink (deterministic PTY testing)
/// 2. Forced OSC 52 (when `PI_CLIPBOARD_OSC52=1`)
/// 3. Native OS / WSL fast path (Win32 FFI, WSL warmed bridge, Linux Wayland/X11)
/// 4. tmux buffer (`tmux load-buffer -w -`)
/// 5. OSC 52 terminal fallback (with tmux/screen DCS passthrough)
pub fn route_copy_with(
    text: &str,
    env: &ClipboardEnv,
    transports: &mut dyn CopyTransports,
) -> Result<CopyOutcome, ClipboardError> {
    if text.is_empty() {
        return Err(ClipboardError::EmptySelection);
    }

    // 1. Deterministic file sink always wins when configured.
    if let Some(sink) = &env.sink_path {
        transports.write_sink(sink, text)?;
        return Ok(CopyOutcome::Confirmed(CopyBackend::FileSink));
    }

    // 2. Explicit OSC 52 override.
    if env.force_osc52 {
        transports.copy_osc52(text, env.osc52_target())?;
        return Ok(CopyOutcome::Unconfirmed(CopyBackend::Osc52));
    }

    let mut errors: Vec<String> = Vec::new();
    let mut native_ok: Option<CopyBackend> = None;

    // 3. Native / WSL clipboard backends.
    if env.is_windows {
        match transports.copy_win32(text) {
            Ok(()) => native_ok = Some(CopyBackend::Win32Native),
            Err(e) => errors.push(format!("win32: {e}")),
        }
    } else if env.is_wsl && !(env.is_ssh && env.has_x11) {
        match transports.copy_wsl(text) {
            Ok(()) => native_ok = Some(CopyBackend::WslBridge),
            Err(e) => {
                errors.push(format!("wsl: {e}"));
                if env.has_wayland {
                    match transports.copy_wayland(text) {
                        Ok(()) => native_ok = Some(CopyBackend::Wayland),
                        Err(we) => errors.push(format!("wayland: {we}")),
                    }
                } else if env.has_x11 {
                    match transports.copy_x11(text) {
                        Ok(()) => native_ok = Some(CopyBackend::X11),
                        Err(xe) => errors.push(format!("x11: {xe}")),
                    }
                }
            }
        }
    } else {
        if env.has_wayland {
            match transports.copy_wayland(text) {
                Ok(()) => native_ok = Some(CopyBackend::Wayland),
                Err(e) => errors.push(format!("wayland: {e}")),
            }
        }
        if native_ok.is_none() && env.has_x11 {
            match transports.copy_x11(text) {
                Ok(()) => native_ok = Some(CopyBackend::X11),
                Err(e) => errors.push(format!("x11: {e}")),
            }
        }
    }

    // In tmux/SSH, forward to tmux/OSC 52 even when native succeeded so attached remote clients get it.
    let should_forward = env.in_tmux || env.is_ssh || native_ok.is_none();
    let mut terminal_ok: Option<CopyBackend> = None;
    if should_forward {
        if env.in_tmux {
            if text.len() <= OSC52_MAX_RAW_BYTES {
                match transports.copy_tmux(text) {
                    Ok(()) => terminal_ok = Some(CopyBackend::TmuxBuffer),
                    Err(e) => errors.push(format!("tmux: {e}")),
                }
            } else {
                errors.push(format!(
                    "tmux: payload {} exceeds {}",
                    text.len(),
                    OSC52_MAX_RAW_BYTES
                ));
            }
        }
        if terminal_ok.is_none() {
            match transports.copy_osc52(text, env.osc52_target()) {
                Ok(()) => terminal_ok = Some(CopyBackend::Osc52),
                Err(e) => errors.push(format!("osc52: {e}")),
            }
        }
    }

    if let Some(backend) = native_ok {
        return Ok(CopyOutcome::Confirmed(backend));
    }
    if let Some(backend) = terminal_ok {
        return Ok(CopyOutcome::Unconfirmed(backend));
    }
    Err(ClipboardError::Unavailable(errors.join("; ")))
}

// ---------------------------------------------------------------------------
// Session-Managed Clipboard & Pasted Image Temp File Store
// ---------------------------------------------------------------------------

/// Metadata returned when an image is pasted from the clipboard and stored on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PastedImageFile {
    pub path: PathBuf,
    pub dimensions: ImageDimensions,
    pub byte_len: usize,
}

/// Manages temporary PNG files written from clipboard image pastes with explicit cleanup.
#[derive(Debug)]
pub struct PastedImageStore {
    base_dir: PathBuf,
    owned_dir: bool,
    files: Mutex<HashSet<PathBuf>>,
}

impl Default for PastedImageStore {
    fn default() -> Self {
        Self::new(std::env::temp_dir().join(format!("metis-tui-paste-{}", std::process::id())), true)
    }
}

impl PastedImageStore {
    /// Create a store rooted at `base_dir`. When `owned_dir` is `true`, `cleanup()` / `Drop`
    /// also attempts to remove `base_dir` once empty.
    pub fn new(base_dir: PathBuf, owned_dir: bool) -> Self {
        Self {
            base_dir,
            owned_dir,
            files: Mutex::new(HashSet::new()),
        }
    }

    /// Persist validated PNG bytes into a unique session-managed temp file.
    pub fn save_png(
        &self,
        png_bytes: &[u8],
        dims: ImageDimensions,
    ) -> Result<PastedImageFile, ClipboardError> {
        if png_bytes.len() > MAX_PASTED_IMAGE_BYTES {
            return Err(ClipboardError::PayloadTooLarge {
                actual: png_bytes.len(),
                limit: MAX_PASTED_IMAGE_BYTES,
            });
        }
        std::fs::create_dir_all(&self.base_dir).map_err(|e| {
            ClipboardError::Io(format!("create paste dir {}: {e}", self.base_dir.display()))
        })?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = self.base_dir.join(format!("metis-paste-{pid}-{seq}.png"));

        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|e| ClipboardError::Io(format!("create {}: {e}", path.display())))?;
        file.write_all(png_bytes)
            .and_then(|()| file.flush())
            .map_err(|e| {
                let _ = std::fs::remove_file(&path);
                ClipboardError::Io(format!("write {}: {e}", path.display()))
            })?;

        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.clone());

        Ok(PastedImageFile {
            path,
            dimensions: dims,
            byte_len: png_bytes.len(),
        })
    }

    /// Detach a submitted image path so it persists past session cleanup.
    pub fn keep(&self, path: &Path) -> bool {
        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(path)
    }

    /// Number of temp files currently tracked for cleanup.
    pub fn tracked_count(&self) -> usize {
        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Explicitly delete all unkept temporary pasted image files.
    pub fn cleanup(&self) {
        let paths: Vec<PathBuf> = {
            let mut guard = self
                .files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().collect()
        };
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
        if self.owned_dir {
            let _ = std::fs::remove_dir(&self.base_dir);
        }
    }
}

impl Drop for PastedImageStore {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Stateful session clipboard handle retaining any warmed WSL helper and pasted image store.
pub struct ClipboardSession {
    env: ClipboardEnv,
    limits: ImageDecodeLimits,
    pasted_images: PastedImageStore,
    #[cfg(target_os = "linux")]
    wsl_bridge: Option<linux_backend::WslClipboardBridge>,
}

impl Default for ClipboardSession {
    fn default() -> Self {
        Self::new(ClipboardEnv::detect())
    }
}

impl ClipboardSession {
    pub fn new(env: ClipboardEnv) -> Self {
        Self {
            env,
            limits: ImageDecodeLimits::default(),
            pasted_images: PastedImageStore::default(),
            #[cfg(target_os = "linux")]
            wsl_bridge: None,
        }
    }

    pub fn with_image_store(mut self, store: PastedImageStore) -> Self {
        self.pasted_images = store;
        self
    }

    pub fn with_decode_limits(mut self, limits: ImageDecodeLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn pasted_images(&self) -> &PastedImageStore {
        &self.pasted_images
    }

    /// Copy UTF-8 text using the platform routing chain.
    pub fn copy_text(&mut self, text: &str) -> Result<CopyOutcome, ClipboardError> {
        let env = self.env.clone();
        route_copy_with(text, &env, self)
    }

    /// Read plain UTF-8 text from the active clipboard (or `METIS_CLIPBOARD_SINK` if configured).
    pub fn paste_text(&self) -> Result<String, ClipboardError> {
        if let Some(sink) = &self.env.sink_path {
            return std::fs::read_to_string(sink).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ClipboardError::NoContent
                } else {
                    ClipboardError::Io(format!("read sink {}: {e}", sink.display()))
                }
            });
        }
        #[cfg(windows)]
        {
            win32_backend::read_text()
        }
        #[cfg(target_os = "linux")]
        {
            linux_backend::read_text(&self.env)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Err(ClipboardError::Unavailable("unsupported platform".to_string()))
        }
    }

    /// Read an image from the clipboard, convert to PNG under `ImageDecodeLimits`, and save
    /// it into the session's `PastedImageStore`.
    pub fn paste_image(&self) -> Result<PastedImageFile, ClipboardError> {
        let (png_bytes, dims) = self.read_image_png()?;
        self.pasted_images.save_png(&png_bytes, dims)
    }

    /// Read clipboard image bytes normalized to PNG (without touching disk).
    pub fn read_image_png(&self) -> Result<(Vec<u8>, ImageDimensions), ClipboardError> {
        #[cfg(windows)]
        {
            win32_backend::read_image_png(&self.limits)
        }
        #[cfg(target_os = "linux")]
        {
            linux_backend::read_image_png(&self.env, &self.limits)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Err(ClipboardError::Unavailable("unsupported platform".to_string()))
        }
    }
}

impl CopyTransports for ClipboardSession {
    fn write_sink(&mut self, path: &Path, text: &str) -> Result<(), ClipboardError> {
        write_atomic_sink(path, text)
    }

    fn copy_win32(&mut self, _text: &str) -> Result<(), ClipboardError> {
        #[cfg(windows)]
        {
            win32_backend::write_text(_text)
        }
        #[cfg(not(windows))]
        {
            Err(ClipboardError::Unavailable("not running on Windows".to_string()))
        }
    }

    fn copy_wsl(&mut self, _text: &str) -> Result<(), ClipboardError> {
        #[cfg(target_os = "linux")]
        {
            if self.wsl_bridge.is_none() {
                self.wsl_bridge = linux_backend::WslClipboardBridge::spawn().ok();
            }
            if let Some(bridge) = self.wsl_bridge.as_mut() {
                if bridge.copy(_text, Duration::from_secs(5)).is_ok() {
                    return Ok(());
                }
                // Warmed bridge failed or timed out; reap cleanly before falling back.
                self.wsl_bridge = None;
            }
            linux_backend::wsl_copy_fallback(_text, Duration::from_secs(5))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(ClipboardError::Unavailable("WSL bridge only on Linux".to_string()))
        }
    }

    fn copy_wayland(&mut self, _text: &str) -> Result<(), ClipboardError> {
        #[cfg(target_os = "linux")]
        {
            linux_backend::wayland_copy(_text)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(ClipboardError::Unavailable("Wayland only on Linux".to_string()))
        }
    }

    fn copy_x11(&mut self, _text: &str) -> Result<(), ClipboardError> {
        #[cfg(target_os = "linux")]
        {
            linux_backend::x11_copy(_text)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(ClipboardError::Unavailable("X11 only on Linux".to_string()))
        }
    }

    fn copy_tmux(&mut self, _text: &str) -> Result<(), ClipboardError> {
        #[cfg(unix)]
        {
            run_stdin_tool("tmux", &["load-buffer", "-w", "-"], _text.as_bytes(), Duration::from_secs(2))
        }
        #[cfg(not(unix))]
        {
            Err(ClipboardError::Unavailable("tmux unavailable on Windows".to_string()))
        }
    }

    fn copy_osc52(&mut self, text: &str, target: Osc52Target) -> Result<(), ClipboardError> {
        let seq = format_osc52(text, target)?;
        write_osc52_terminal(&seq)
    }
}

/// Prepare single-line printable ASCII input for `clip.exe` (works around Windows `clip.exe`
/// guessing UTF-16LE for even-length ASCII payloads by appending a harmless trailing NUL).
pub fn prepare_clip_exe_input(text: &str) -> Option<Cow<'_, str>> {
    let ok = text
        .bytes()
        .all(|b| b.is_ascii_graphic() || matches!(b, b' ' | b'\t'));
    ok.then(|| {
        if text.len().is_multiple_of(2) {
            Cow::Owned(format!("{text}\0"))
        } else {
            Cow::Borrowed(text)
        }
    })
}

/// Encode a PowerShell script as UTF-16LE Base64 for `-EncodedCommand`.
pub fn encode_powershell_command(script: &str) -> String {
    let mut utf16_bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(utf16_bytes)
}

// ---------------------------------------------------------------------------
// Pure-Rust Windows CF_DIB / CF_DIBV5 -> PNG Decoder (tested on Linux & Win32)
// ---------------------------------------------------------------------------

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

/// Decode a Windows clipboard `CF_DIB` or `CF_DIBV5` memory block into PNG bytes,
/// strictly enforcing `ImageDecodeLimits` before allocating pixel buffers.
pub fn dib_to_png(
    dib: &[u8],
    limits: &ImageDecodeLimits,
) -> Result<(Vec<u8>, ImageDimensions), ClipboardError> {
    if dib.len() < 40 {
        return Err(ClipboardError::ImageDecode("DIB header shorter than 40 bytes".to_string()));
    }
    let header_size = read_u32_le(dib, 0)? as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err(ClipboardError::ImageDecode(format!("invalid DIB header size {header_size}")));
    }

    let raw_w = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let raw_h = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    if raw_w <= 0 || raw_h == 0 {
        return Err(ClipboardError::ImageDecode("non-positive DIB dimensions".to_string()));
    }
    let width = raw_w as u32;
    let height = raw_h.unsigned_abs();
    let top_down = raw_h < 0;

    let dims = ImageDimensions {
        width_px: width,
        height_px: height,
    };
    if width > limits.max_dimension || height > limits.max_dimension {
        return Err(ClipboardError::ImageDecode(format!(
            "DIB dimensions {width}x{height} exceed limit {}",
            limits.max_dimension
        )));
    }
    if dims.pixel_count() > limits.max_pixels || dims.decoded_rgba_bytes() > limits.max_decoded_bytes {
        return Err(ClipboardError::ImageDecode(format!(
            "DIB pixel budget exceeded ({width}x{height})"
        )));
    }

    let bpp = read_u16_le(dib, 14)?;
    let compression = read_u32_le(dib, 16)?;
    let clr_used = read_u32_le(dib, 32)? as usize;

    let (r_mask, g_mask, b_mask, a_mask, extra_masks_bytes) =
        if compression == BI_BITFIELDS || compression == BI_ALPHABITFIELDS {
            if header_size >= 56 {
                let rm = read_u32_le(dib, 40)?;
                let gm = read_u32_le(dib, 44)?;
                let bm = read_u32_le(dib, 48)?;
                let am = read_u32_le(dib, 52)?;
                (rm, gm, bm, am, 0usize)
            } else if header_size == 40 {
                let mask_count = if compression == BI_ALPHABITFIELDS { 4 } else { 3 };
                let need = 40 + mask_count * 4;
                if dib.len() < need {
                    return Err(ClipboardError::ImageDecode("truncated DIB bitfields".to_string()));
                }
                let rm = read_u32_le(dib, 40)?;
                let gm = read_u32_le(dib, 44)?;
                let bm = read_u32_le(dib, 48)?;
                let am = if mask_count == 4 { read_u32_le(dib, 52)? } else { 0 };
                (rm, gm, bm, am, mask_count * 4)
            } else {
                (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000, 0)
            }
        } else {
            (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000, 0)
        };

    let color_table_entries = if clr_used > 0 {
        clr_used
    } else if bpp <= 8 {
        1usize << bpp
    } else {
        0
    };
    let mut pixel_offset = header_size
        .checked_add(extra_masks_bytes)
        .and_then(|v| v.checked_add(color_table_entries.saturating_mul(4)))
        .ok_or_else(|| ClipboardError::ImageDecode("DIB pixel offset overflow".to_string()))?;

    let bytes_per_pixel = match bpp {
        24 => 3usize,
        32 => 4usize,
        16 => 2usize,
        other => {
            return Err(ClipboardError::ImageDecode(format!(
                "unsupported DIB bit depth {other}"
            )));
        }
    };
    if compression != BI_RGB && compression != BI_BITFIELDS && compression != BI_ALPHABITFIELDS {
        return Err(ClipboardError::ImageDecode(format!(
            "unsupported DIB compression {compression}"
        )));
    }

    let stride = (width as usize)
        .checked_mul(bytes_per_pixel)
        .and_then(|row| row.checked_add(3))
        .map(|row| row & !3)
        .ok_or_else(|| ClipboardError::ImageDecode("DIB stride overflow".to_string()))?;
    let required_pixels = stride
        .checked_mul(height as usize)
        .ok_or_else(|| ClipboardError::ImageDecode("DIB buffer size overflow".to_string()))?;

    // Handle Windows CF_DIBV5 producers that append redundant 12-byte bitfields after V5 header.
    if header_size == 124
        && compression == BI_BITFIELDS
        && let Some(mask_end) = pixel_offset.checked_add(12)
        && let Some(total_end) = mask_end.checked_add(required_pixels)
        && total_end <= dib.len()
        && dib[pixel_offset..mask_end] == dib[40..52]
    {
        pixel_offset = mask_end;
    }

    let pixel_end = pixel_offset
        .checked_add(required_pixels)
        .ok_or_else(|| ClipboardError::ImageDecode("DIB pixel range overflow".to_string()))?;
    let pixel_data = dib
        .get(pixel_offset..pixel_end)
        .ok_or_else(|| ClipboardError::ImageDecode("truncated DIB pixel data".to_string()))?;

    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut any_nonzero_alpha = false;

    for y in 0..height as usize {
        let src_row = if top_down { y } else { (height as usize - 1) - y };
        let row_bytes = &pixel_data[src_row * stride..src_row * stride + (width as usize) * bytes_per_pixel];
        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];

        match (bpp, compression) {
            (24, BI_RGB) => {
                for x in 0..width as usize {
                    let s = x * 3;
                    let d = x * 4;
                    dst_row[d] = row_bytes[s + 2];
                    dst_row[d + 1] = row_bytes[s + 1];
                    dst_row[d + 2] = row_bytes[s];
                    dst_row[d + 3] = 255;
                }
                any_nonzero_alpha = true;
            }
            (32, BI_RGB) => {
                for x in 0..width as usize {
                    let s = x * 4;
                    let d = x * 4;
                    let a = row_bytes[s + 3];
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_row[d] = row_bytes[s + 2];
                    dst_row[d + 1] = row_bytes[s + 1];
                    dst_row[d + 2] = row_bytes[s];
                    dst_row[d + 3] = a;
                }
            }
            (32, BI_BITFIELDS | BI_ALPHABITFIELDS) => {
                for x in 0..width as usize {
                    let s = x * 4;
                    let d = x * 4;
                    let px = u32::from_le_bytes(row_bytes[s..s + 4].try_into().unwrap());
                    let a = if a_mask != 0 { extract_channel(px, a_mask) } else { 255 };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_row[d] = extract_channel(px, r_mask);
                    dst_row[d + 1] = extract_channel(px, g_mask);
                    dst_row[d + 2] = extract_channel(px, b_mask);
                    dst_row[d + 3] = a;
                }
            }
            (16, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) => {
                let (rm, gm, bm) = if compression == BI_RGB {
                    (0x7C00, 0x03E0, 0x001F)
                } else {
                    (r_mask, g_mask, b_mask)
                };
                for x in 0..width as usize {
                    let s = x * 2;
                    let d = x * 4;
                    let px = u32::from(u16::from_le_bytes([row_bytes[s], row_bytes[s + 1]]));
                    dst_row[d] = extract_channel(px, rm);
                    dst_row[d + 1] = extract_channel(px, gm);
                    dst_row[d + 2] = extract_channel(px, bm);
                    dst_row[d + 3] = 255;
                }
                any_nonzero_alpha = true;
            }
            _ => {
                return Err(ClipboardError::ImageDecode("unsupported DIB format".to_string()));
            }
        }
    }

    // Many Windows producers leave alpha=0 across all pixels in 32-bit BI_RGB/BI_BITFIELDS DIBs.
    if !any_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(width, height, rgba)
        .ok_or_else(|| ClipboardError::ImageDecode("failed to construct RGBA buffer".to_string()))?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .map_err(|e| ClipboardError::ImageDecode(format!("PNG encode failed: {e}")))?;
    Ok((out.into_inner(), dims))
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, ClipboardError> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| ClipboardError::ImageDecode("truncated DIB header".to_string()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, ClipboardError> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| ClipboardError::ImageDecode("truncated DIB header".to_string()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn extract_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let val = (pixel & mask) >> shift;
    if max_val == 255 {
        val as u8
    } else if max_val == 0 {
        0
    } else {
        ((u64::from(val) * 255 + u64::from(max_val) / 2) / u64::from(max_val)) as u8
    }
}

// ---------------------------------------------------------------------------
// Shared bounded CLI execution helper (Unix)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn run_stdin_tool(program: &str, args: &[&str], input: &[u8], timeout: Duration) -> Result<(), ClipboardError> {
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ClipboardError::Unavailable(format!("{program}: {e}")))?;

    // Write stdin on a dedicated thread so a stalled child cannot block past `timeout`,
    // and guarantee the child is always reaped on every error or timeout path.
    let write_rx = if let Some(mut stdin) = child.stdin.take() {
        let payload = input.to_vec();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let res = stdin.write_all(&payload).and_then(|()| stdin.flush());
            drop(stdin);
            let _ = tx.send(res);
        });
        Some(rx)
    } else {
        None
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ClipboardError::Unavailable(format!("{program} timed out")));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ClipboardError::Io(format!("{program} wait: {e}")));
            }
        }
    };

    if let Some(rx) = write_rx
        && let Ok(Err(err)) = rx.recv_timeout(Duration::from_millis(50))
        && status.success()
    {
        return Err(ClipboardError::Io(format!("{program} stdin: {err}")));
    }

    if status.success() {
        Ok(())
    } else {
        Err(ClipboardError::Unavailable(format!("{program} exited with {status}")))
    }
}

#[cfg(target_os = "linux")]
fn run_stdout_tool(program: &str, args: &[&str], timeout: Duration) -> Result<Vec<u8>, ClipboardError> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ClipboardError::Unavailable(format!("{program}: {e}")))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ClipboardError::Io(format!("{program}: missing stdout")))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = stdout.take((MAX_PASTED_IMAGE_BYTES + 1) as u64);
        let res = limited.read_to_end(&mut buf).map(|_| buf);
        let _ = tx.send(res);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ClipboardError::Unavailable(format!("{program} timed out")));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ClipboardError::Io(format!("{program} wait: {e}")));
            }
        }
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    let data = rx
        .recv_timeout(remaining.max(Duration::from_millis(100)))
        .map_err(|_| ClipboardError::Unavailable(format!("{program} stdout read timed out")))?
        .map_err(|e| ClipboardError::Io(format!("{program} stdout: {e}")))?;

    if data.len() > MAX_PASTED_IMAGE_BYTES {
        return Err(ClipboardError::PayloadTooLarge {
            actual: data.len(),
            limit: MAX_PASTED_IMAGE_BYTES,
        });
    }
    if !status.success() {
        return Err(ClipboardError::NoContent);
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// Linux & WSL Backends (Wayland, X11, Warmed PowerShell STA Bridge)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux_backend {
    use super::*;
    use std::io::Read;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc;

    pub(super) const WSL_WARM_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
try {
  Add-Type -AssemblyName System.Windows.Forms
  [Console]::Out.Write('R')
  [Console]::Out.Flush()
  while ($null -ne ($line = [Console]::ReadLine())) {
    $text = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($line))
    if ($text.Length -eq 0) {
      $cleared = $false
      for ($i = 0; $i -lt 10; $i++) {
        try { [System.Windows.Forms.Clipboard]::Clear(); $cleared = $true; break }
        catch { Start-Sleep -Milliseconds 5 }
      }
      if (-not $cleared) { throw 'clipboard clear failed' }
    } else {
      [System.Windows.Forms.Clipboard]::SetDataObject($text, $true, 10, 5)
    }
    [Console]::Out.Write('K')
    [Console]::Out.Flush()
  }
} catch {
  exit 1
}
"#;

    pub(super) const WSL_IMAGE_PASTE_PS_SCRIPT: &str = "\
$ErrorActionPreference = 'Stop'; \
Add-Type -AssemblyName System.Drawing; \
Add-Type -AssemblyName System.Windows.Forms; \
$img = [System.Windows.Forms.Clipboard]::GetImage(); \
if ($null -eq $img) { exit 1 }; \
$ms = New-Object System.IO.MemoryStream; \
$img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
$ms.WriteTo([Console]::OpenStandardOutput())";

    /// Reusable warmed Windows PowerShell STA clipboard writer for fast WSL copies.
    pub(super) struct WslClipboardBridge {
        child: Child,
        stdin: Option<ChildStdin>,
        acks: mpsc::Receiver<u8>,
        ready: bool,
    }

    impl WslClipboardBridge {
        pub(super) fn spawn() -> Result<Self, ClipboardError> {
            let encoded = encode_powershell_command(WSL_WARM_PS_SCRIPT);
            let mut child = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-STA", "-EncodedCommand", &encoded])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| ClipboardError::Unavailable(format!("powershell.exe: {e}")))?;

            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| ClipboardError::Unavailable("missing powershell stdin".to_string()))?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| ClipboardError::Unavailable("missing powershell stdout".to_string()))?;

            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut byte = [0u8; 1];
                while stdout.read_exact(&mut byte).is_ok() {
                    if tx.send(byte[0]).is_err() {
                        break;
                    }
                }
            });

            Ok(Self {
                child,
                stdin: Some(stdin),
                acks: rx,
                ready: false,
            })
        }

        pub(super) fn copy(&mut self, text: &str, timeout: Duration) -> Result<(), ClipboardError> {
            let deadline = Instant::now() + timeout;
            if !self.ready {
                let rem = deadline.saturating_duration_since(Instant::now());
                match self.acks.recv_timeout(rem) {
                    Ok(b'R') => self.ready = true,
                    _ => return Err(ClipboardError::Unavailable("WSL bridge ready timeout".to_string())),
                }
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            let stdin = self
                .stdin
                .as_mut()
                .ok_or_else(|| ClipboardError::Unavailable("WSL bridge closed".to_string()))?;
            writeln!(stdin, "{b64}")
                .and_then(|()| stdin.flush())
                .map_err(|e| ClipboardError::Io(format!("WSL bridge write: {e}")))?;

            let rem = deadline.saturating_duration_since(Instant::now());
            match self.acks.recv_timeout(rem) {
                Ok(b'K') => Ok(()),
                _ => Err(ClipboardError::Unavailable("WSL bridge ack timeout".to_string())),
            }
        }
    }

    impl Drop for WslClipboardBridge {
        fn drop(&mut self) {
            drop(self.stdin.take());
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    pub(super) fn wsl_copy_fallback(text: &str, timeout: Duration) -> Result<(), ClipboardError> {
        if let Some(clip_in) = prepare_clip_exe_input(text)
            && run_stdin_tool("clip.exe", &[], clip_in.as_bytes(), Duration::from_secs(1)).is_ok()
        {
            return Ok(());
        }
        let script = "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; \
                      $ErrorActionPreference = 'Stop'; \
                      $text = [Console]::In.ReadToEnd(); Set-Clipboard -Value $text";
        run_stdin_tool(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", script],
            text.as_bytes(),
            timeout,
        )
    }

    pub(super) fn wayland_copy(text: &str) -> Result<(), ClipboardError> {
        run_stdin_tool("wl-copy", &[], text.as_bytes(), Duration::from_secs(2))
    }

    pub(super) fn x11_copy(text: &str) -> Result<(), ClipboardError> {
        run_stdin_tool(
            "xclip",
            &["-selection", "clipboard", "-i"],
            text.as_bytes(),
            Duration::from_secs(2),
        )
        .or_else(|_| {
            run_stdin_tool(
                "xsel",
                &["--clipboard", "--input"],
                text.as_bytes(),
                Duration::from_secs(2),
            )
        })
    }

    pub(super) fn read_text(env: &ClipboardEnv) -> Result<String, ClipboardError> {
        if env.is_wsl && !(env.is_ssh && env.has_x11) {
            let script = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Get-Clipboard -Raw";
            if let Ok(bytes) = run_stdout_tool(
                "powershell.exe",
                &["-NoProfile", "-NonInteractive", "-Command", script],
                Duration::from_secs(4),
            ) {
                let s = String::from_utf8_lossy(&bytes).into_owned();
                let cleaned = s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n')).unwrap_or(&s);
                return Ok(cleaned.to_string());
            }
        }
        if env.has_wayland
            && let Ok(bytes) = run_stdout_tool("wl-paste", &["--no-newline"], Duration::from_secs(2))
        {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        if env.has_x11 {
            let bytes = run_stdout_tool(
                "xclip",
                &["-selection", "clipboard", "-o"],
                Duration::from_secs(2),
            )
            .or_else(|_| {
                run_stdout_tool("xsel", &["--clipboard", "--output"], Duration::from_secs(2))
            })?;
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        Err(ClipboardError::Unavailable("no Linux/WSL clipboard paste tool available".to_string()))
    }

    pub(super) fn read_image_png(
        env: &ClipboardEnv,
        limits: &ImageDecodeLimits,
    ) -> Result<(Vec<u8>, ImageDimensions), ClipboardError> {
        // Match `route_copy_with` and `read_text`: prioritize Windows host clipboard on WSL
        // (unless X11 is forwarded over SSH), falling through cleanly to Wayland/X11 if absent.
        if env.is_wsl
            && !(env.is_ssh && env.has_x11)
            && let Ok(data) = run_stdout_tool(
                "powershell.exe",
                &["-NoProfile", "-NonInteractive", "-STA", "-Command", WSL_IMAGE_PASTE_PS_SCRIPT],
                Duration::from_secs(5),
            )
            && let Ok((_, dims)) = validate_image_budget(&data, Some(ImageFormatKind::Png), limits)
        {
            return Ok((data, dims));
        }
        if env.has_wayland
            && let Ok(types_raw) = run_stdout_tool("wl-paste", &["--list-types"], Duration::from_secs(2))
        {
            let types = String::from_utf8_lossy(&types_raw);
            if let Some((mime, fmt)) = pick_image_mime(&types)
                && let Ok(data) = run_stdout_tool("wl-paste", &["--type", mime], Duration::from_secs(4))
                && let Ok(result) = transcode_to_png(&data, Some(fmt), limits)
            {
                return Ok(result);
            }
        }
        if env.has_x11
            && let Ok(targets_raw) = run_stdout_tool(
                "xclip",
                &["-selection", "clipboard", "-t", "TARGETS", "-o"],
                Duration::from_secs(2),
            )
        {
            let targets = String::from_utf8_lossy(&targets_raw);
            if let Some((mime, fmt)) = pick_image_mime(&targets)
                && let Ok(data) = run_stdout_tool(
                    "xclip",
                    &["-selection", "clipboard", "-t", mime, "-o"],
                    Duration::from_secs(4),
                )
                && let Ok(result) = transcode_to_png(&data, Some(fmt), limits)
            {
                return Ok(result);
            }
        }
        Err(ClipboardError::NoContent)
    }

    fn pick_image_mime(list: &str) -> Option<(&'static str, ImageFormatKind)> {
        let candidates = [
            ("image/png", ImageFormatKind::Png),
            ("image/jpeg", ImageFormatKind::Jpeg),
            ("image/webp", ImageFormatKind::Webp),
            ("image/gif", ImageFormatKind::Gif),
        ];
        for (mime, fmt) in candidates {
            if list.lines().any(|l| l.trim().eq_ignore_ascii_case(mime)) {
                return Some((mime, fmt));
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Native Windows Raw Win32 FFI Backend (ZERO C/external crates!)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win32_backend {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    type Hwnd = *mut c_void;
    type Hglobal = *mut c_void;
    type Hinstance = *mut c_void;

    const HWND_MESSAGE: Hwnd = (-3isize) as Hwnd;
    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIBV5: u32 = 17;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const OPEN_CLIPBOARD_ATTEMPTS: usize = 10;
    const OPEN_CLIPBOARD_RETRY_MS: u32 = 5;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: Hwnd,
            h_menu: *mut c_void,
            h_instance: Hinstance,
            lp_param: *mut c_void,
        ) -> Hwnd;
        fn DestroyWindow(h_wnd: Hwnd) -> i32;
        fn OpenClipboard(h_wnd_new_owner: Hwnd) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: Hglobal) -> Hglobal;
        fn GetClipboardData(u_format: u32) -> Hglobal;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> Hglobal;
        fn GlobalLock(h_mem: Hglobal) -> *mut c_void;
        fn GlobalUnlock(h_mem: Hglobal) -> i32;
        fn GlobalSize(h_mem: Hglobal) -> usize;
        fn GlobalFree(h_mem: Hglobal) -> Hglobal;
        fn Sleep(dw_milliseconds: u32);
    }

    struct ClipboardGuard {
        owner: Hwnd,
    }

    impl ClipboardGuard {
        fn open(needs_owner: bool) -> Result<Self, ClipboardError> {
            let owner = if needs_owner {
                let class_name: [u16; 7] = [
                    b'S' as u16,
                    b'T' as u16,
                    b'A' as u16,
                    b'T' as u16,
                    b'I' as u16,
                    b'C' as u16,
                    0,
                ];
                // SAFETY: Creating a message-only STATIC window with valid NUL-terminated UTF-16 class name.
                let hwnd = unsafe {
                    let hinst = GetModuleHandleW(null());
                    CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        null_mut(),
                        hinst,
                        null_mut(),
                    )
                };
                if hwnd.is_null() {
                    return Err(ClipboardError::Unavailable(
                        "CreateWindowExW(HWND_MESSAGE) failed".to_string(),
                    ));
                }
                hwnd
            } else {
                null_mut()
            };

            let mut opened = false;
            for _ in 0..OPEN_CLIPBOARD_ATTEMPTS {
                // SAFETY: `owner` is either NULL or a valid HWND created on this thread.
                if unsafe { OpenClipboard(owner) } != 0 {
                    opened = true;
                    break;
                }
                // SAFETY: Short sleep between OpenClipboard contention retries.
                unsafe { Sleep(OPEN_CLIPBOARD_RETRY_MS) };
            }
            if !opened {
                if !owner.is_null() {
                    // SAFETY: Destroy the owner window we created on this thread.
                    unsafe { DestroyWindow(owner) };
                }
                return Err(ClipboardError::Unavailable(
                    "OpenClipboard failed after 10x5ms retries".to_string(),
                ));
            }
            Ok(Self { owner })
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: Clipboard was opened by this guard and owner belongs to this thread.
            unsafe {
                CloseClipboard();
                if !self.owner.is_null() {
                    DestroyWindow(self.owner);
                }
            }
        }
    }

    pub(super) fn write_text(text: &str) -> Result<(), ClipboardError> {
        let _guard = ClipboardGuard::open(true)?;
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        utf16.push(0);
        let byte_len = utf16.len() * std::mem::size_of::<u16>();

        // SAFETY: Allocate moveable HGLOBAL, copy UTF-16 + NUL, hand ownership to Windows via SetClipboardData.
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if handle.is_null() {
                return Err(ClipboardError::Io("GlobalAlloc failed".to_string()));
            }
            let ptr = GlobalLock(handle) as *mut u16;
            if ptr.is_null() {
                GlobalFree(handle);
                return Err(ClipboardError::Io("GlobalLock failed".to_string()));
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
            GlobalUnlock(handle);

            if EmptyClipboard() == 0 || SetClipboardData(CF_UNICODETEXT, handle).is_null() {
                GlobalFree(handle);
                return Err(ClipboardError::Unavailable("SetClipboardData failed".to_string()));
            }
        }
        Ok(())
    }

    pub(super) fn read_text() -> Result<String, ClipboardError> {
        let _guard = ClipboardGuard::open(false)?;
        // SAFETY: Clipboard is open; verify format, lock HGLOBAL, bound scan by GlobalSize, unlock.
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return Err(ClipboardError::NoContent);
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return Err(ClipboardError::NoContent);
            }
            let cap_units = GlobalSize(handle) / std::mem::size_of::<u16>();
            let ptr = GlobalLock(handle) as *const u16;
            if ptr.is_null() || cap_units == 0 {
                if !ptr.is_null() {
                    GlobalUnlock(handle);
                }
                return Err(ClipboardError::NoContent);
            }
            let slice = std::slice::from_raw_parts(ptr, cap_units);
            let len = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
            let result = String::from_utf16_lossy(&slice[..len]);
            GlobalUnlock(handle);
            Ok(result)
        }
    }

    fn copy_hglobal_bytes(format: u32) -> Option<Vec<u8>> {
        // SAFETY: Caller holds an open ClipboardGuard.
        unsafe {
            if IsClipboardFormatAvailable(format) == 0 {
                return None;
            }
            let handle = GetClipboardData(format);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            let ptr = GlobalLock(handle) as *const u8;
            if ptr.is_null() || size == 0 {
                if !ptr.is_null() {
                    GlobalUnlock(handle);
                }
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
            GlobalUnlock(handle);
            Some(bytes)
        }
    }

    pub(super) fn read_image_png(
        limits: &ImageDecodeLimits,
    ) -> Result<(Vec<u8>, ImageDimensions), ClipboardError> {
        let _guard = ClipboardGuard::open(false)?;
        let png_name: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
        // SAFETY: Valid NUL-terminated UTF-16 clipboard format name.
        let png_fmt = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };

        if png_fmt != 0
            && let Some(png_bytes) = copy_hglobal_bytes(png_fmt)
        {
            let (_, dims) = validate_image_budget(&png_bytes, Some(ImageFormatKind::Png), limits)
                .map_err(|e| ClipboardError::ImageDecode(e.to_string()))?;
            return Ok((png_bytes, dims));
        }
        if let Some(dib_v5) = copy_hglobal_bytes(CF_DIBV5) {
            return dib_to_png(&dib_v5, limits);
        }
        if let Some(dib) = copy_hglobal_bytes(CF_DIB) {
            return dib_to_png(&dib, limits);
        }
        Err(ClipboardError::NoContent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockTransports {
        calls: Vec<&'static str>,
        last_osc52: Option<String>,
        fail_wsl: bool,
        fail_wayland: bool,
        fail_tmux: bool,
    }

    impl CopyTransports for MockTransports {
        fn write_sink(&mut self, path: &Path, text: &str) -> Result<(), ClipboardError> {
            self.calls.push("sink");
            write_atomic_sink(path, text)
        }
        fn copy_win32(&mut self, _text: &str) -> Result<(), ClipboardError> {
            self.calls.push("win32");
            Ok(())
        }
        fn copy_wsl(&mut self, _text: &str) -> Result<(), ClipboardError> {
            self.calls.push("wsl");
            if self.fail_wsl {
                Err(ClipboardError::Unavailable("ps failed".to_string()))
            } else {
                Ok(())
            }
        }
        fn copy_wayland(&mut self, _text: &str) -> Result<(), ClipboardError> {
            self.calls.push("wayland");
            if self.fail_wayland {
                Err(ClipboardError::Unavailable("wl-copy failed".to_string()))
            } else {
                Ok(())
            }
        }
        fn copy_x11(&mut self, _text: &str) -> Result<(), ClipboardError> {
            self.calls.push("x11");
            Ok(())
        }
        fn copy_tmux(&mut self, _text: &str) -> Result<(), ClipboardError> {
            self.calls.push("tmux");
            if self.fail_tmux {
                Err(ClipboardError::Unavailable("tmux failed".to_string()))
            } else {
                Ok(())
            }
        }
        fn copy_osc52(&mut self, text: &str, target: Osc52Target) -> Result<(), ClipboardError> {
            self.calls.push("osc52");
            let seq = format_osc52(text, target)?;
            self.last_osc52 = Some(seq);
            Ok(())
        }
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("metis-visual-test-{label}-{}-{seq}", std::process::id()))
    }

    #[test]
    fn sink_has_first_priority_and_writes_atomically() {
        let dir = unique_temp_dir("sink");
        let sink = dir.join("clip.txt");
        let env = ClipboardEnv {
            sink_path: Some(sink.clone()),
            is_wsl: true,
            in_tmux: true,
            ..ClipboardEnv::default()
        };
        let mut mock = MockTransports::default();
        let outcome = route_copy_with("hello metis\nline 2", &env, &mut mock).unwrap();
        assert_eq!(outcome, CopyOutcome::Confirmed(CopyBackend::FileSink));
        assert_eq!(mock.calls, vec!["sink"]);
        assert_eq!(std::fs::read_to_string(&sink).unwrap(), "hello metis\nline 2");

        // Overwriting atomically replaces contents cleanly with no temp leftovers.
        route_copy_with("second copy", &env, &mut mock).unwrap();
        assert_eq!(std::fs::read_to_string(&sink).unwrap(), "second copy");
        let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn osc52_enforces_100kib_cap_and_formats_tmux_and_screen_passthrough() {
        let direct = format_osc52("hello", Osc52Target::Direct).unwrap();
        assert_eq!(direct, "\x1b]52;c;aGVsbG8=\x07");

        let tmux = format_osc52("hello", Osc52Target::TmuxPassthrough).unwrap();
        assert_eq!(tmux, "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\");

        // Screen chunks long sequences into <= 252-byte DCS packets.
        let medium = "a".repeat(300);
        let screen = format_osc52(&medium, Osc52Target::ScreenPassthrough).unwrap();
        assert!(screen.starts_with("\x1bP\x1b]52;c;"));
        assert!(screen.matches("\x1bP").count() >= 2);
        assert_eq!(screen.matches("\x1bP").count(), screen.matches("\x1b\\").count());

        // Rejects payloads > 100 KiB raw.
        let oversized = "x".repeat(OSC52_MAX_RAW_BYTES + 1);
        let err = format_osc52(&oversized, Osc52Target::Direct).unwrap_err();
        assert!(matches!(err, ClipboardError::PayloadTooLarge { .. }));
    }

    #[test]
    fn routing_covers_wsl_tmux_ssh_and_empty_selection() {
        let mut mock = MockTransports::default();
        let env = ClipboardEnv::default();
        assert_eq!(
            route_copy_with("", &env, &mut mock),
            Err(ClipboardError::EmptySelection)
        );

        // Local WSL uses WSL bridge and skips OSC 52 on success.
        let wsl_env = ClipboardEnv {
            is_wsl: true,
            ..ClipboardEnv::default()
        };
        let mut m1 = MockTransports::default();
        assert_eq!(
            route_copy_with("hi", &wsl_env, &mut m1).unwrap(),
            CopyOutcome::Confirmed(CopyBackend::WslBridge)
        );
        assert_eq!(m1.calls, vec!["wsl"]);

        // WSL failure inside tmux falls back to tmux, and if tmux fails, OSC 52 tmux passthrough.
        let wsl_tmux = ClipboardEnv {
            is_wsl: true,
            in_tmux: true,
            ..ClipboardEnv::default()
        };
        let mut m2 = MockTransports {
            fail_wsl: true,
            fail_tmux: true,
            ..MockTransports::default()
        };
        assert_eq!(
            route_copy_with("hi", &wsl_tmux, &mut m2).unwrap(),
            CopyOutcome::Unconfirmed(CopyBackend::Osc52)
        );
        assert_eq!(m2.calls, vec!["wsl", "tmux", "osc52"]);
        assert_eq!(
            m2.last_osc52.as_deref(),
            Some("\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\")
        );
    }

    #[test]
    fn decodes_win32_cf_dib_and_cf_dibv5_to_png_and_rejects_bombs() {
        // Construct a 2x2 32-bit bottom-up CF_DIB (40-byte header + 16 bytes BGRA).
        let mut dib = vec![0u8; 40 + 16];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
        // Bottom row (y=1): blue, green; Top row (y=0): red, white (alpha=0 -> normalized to 255).
        dib[40..44].copy_from_slice(&[255, 0, 0, 0]); // B=255
        dib[44..48].copy_from_slice(&[0, 255, 0, 0]); // G=255
        dib[48..52].copy_from_slice(&[0, 0, 255, 0]); // R=255
        dib[52..56].copy_from_slice(&[255, 255, 255, 0]); // White

        let (png, dims) = dib_to_png(&dib, &ImageDecodeLimits::default()).unwrap();
        assert_eq!(dims, ImageDimensions { width_px: 2, height_px: 2 });
        assert_eq!(ImageFormatKind::detect(&png), Some(ImageFormatKind::Png));
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(*decoded.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        assert_eq!(*decoded.get_pixel(0, 1), Rgba([0, 0, 255, 255]));

        // Forged 30000x30000 DIB rejected before allocating pixels.
        let mut bomb = vec![0u8; 40];
        bomb[0..4].copy_from_slice(&40u32.to_le_bytes());
        bomb[4..8].copy_from_slice(&30_000i32.to_le_bytes());
        bomb[8..12].copy_from_slice(&30_000i32.to_le_bytes());
        bomb[14..16].copy_from_slice(&32u16.to_le_bytes());
        assert!(dib_to_png(&bomb, &ImageDecodeLimits::default()).is_err());
    }

    #[test]
    fn pasted_image_store_persists_and_cleans_up_unkept_files() {
        let dir = unique_temp_dir("paste-store");
        let store = PastedImageStore::new(dir.clone(), true);
        let dims = ImageDimensions { width_px: 1, height_px: 1 };
        let f1 = store.save_png(&[0x89, b'P', b'N', b'G'], dims).unwrap();
        let f2 = store.save_png(&[0x89, b'P', b'N', b'G'], dims).unwrap();
        assert!(f1.path.exists() && f2.path.exists());
        assert_eq!(store.tracked_count(), 2);

        assert!(store.keep(&f1.path));
        assert_eq!(store.tracked_count(), 1);
        drop(store);

        assert!(f1.path.exists(), "kept image must survive cleanup");
        assert!(!f2.path.exists(), "unkept image must be deleted on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clip_exe_helper_pads_even_ascii_and_rejects_multiline_or_unicode() {
        assert_eq!(prepare_clip_exe_input("abcd").as_deref(), Some("abcd\0"));
        assert_eq!(prepare_clip_exe_input("abc").as_deref(), Some("abc"));
        assert_eq!(prepare_clip_exe_input("a\nb"), None);
        assert_eq!(prepare_clip_exe_input("你好"), None);
    }

    #[test]
    fn dib_rejects_forged_huge_clr_used_without_overflow() {
        let mut dib = vec![0u8; 124 + 16];
        dib[0..4].copy_from_slice(&124u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        dib[32..36].copy_from_slice(&u32::MAX.to_le_bytes()); // huge forged clr_used
        assert!(dib_to_png(&dib, &ImageDecodeLimits::default()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn run_stdin_tool_bounds_stalled_writes_and_reaps_failing_child() {
        // Immediate exit with EPIPE on large write returns cleanly without hanging or leaking zombie.
        let big = vec![b'x'; 256 * 1024];
        let err = run_stdin_tool("false", &[], &big, Duration::from_secs(1)).unwrap_err();
        assert!(matches!(err, ClipboardError::Unavailable(_)), "{err:?}");

        // Stalled child that ignores stdin is killed and reaped right at timeout.
        let start = Instant::now();
        let err2 = run_stdin_tool("sleep", &["5"], &big, Duration::from_millis(80)).unwrap_err();
        assert!(matches!(err2, ClipboardError::Unavailable(_)), "{err2:?}");
        assert!(start.elapsed() < Duration::from_secs(2), "timeout took too long: {:?}", start.elapsed());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_powershell_scripts_include_retry_and_system_drawing() {
        assert!(linux_backend::WSL_WARM_PS_SCRIPT.contains("SetDataObject($text, $true, 10, 5)"));
        assert!(linux_backend::WSL_IMAGE_PASTE_PS_SCRIPT.contains("Add-Type -AssemblyName System.Drawing"));
        assert!(linux_backend::WSL_IMAGE_PASTE_PS_SCRIPT.contains("Add-Type -AssemblyName System.Windows.Forms"));
    }
}
