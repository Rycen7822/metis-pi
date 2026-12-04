//! Cross-platform clipboard copy/paste and image paste for Metis TUI:
//! - Deterministic `METIS_CLIPBOARD_SINK` atomic file sink (highest priority for PTY tests)
//! - Native Windows raw Win32 FFI (`OpenClipboard` retry 10x5ms, `HWND_MESSAGE` owner,
//!   `CF_UNICODETEXT`, `PNG` / `CF_DIBV5` / `CF_DIB` -> PNG)
//! - WSL reusable warmed PowerShell STA bridge + `clip.exe` / PowerShell fallbacks
//! - Linux Wayland (`wl-copy`/`wl-paste`) and X11 (`xclip`/`xsel`) non-blocking tools
//! - tmux buffer (`tmux load-buffer -w -`) and OSC 52 fallback (100 KiB raw cap +
//!   tmux/screen DCS passthrough)
//! - Session-managed pasted image temp file store with explicit cleanup (`PastedImageStore`)

mod dib;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod win32;

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

use base64::Engine as _;

use crate::kitty_image::{ImageDecodeLimits, ImageDimensions};

pub use dib::dib_to_png;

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

fn try_linux_display_copy(
    text: &str,
    env: &ClipboardEnv,
    transports: &mut dyn CopyTransports,
    errors: &mut Vec<String>,
    fallthrough_to_x11: bool,
) -> Option<CopyBackend> {
    if env.has_wayland {
        match transports.copy_wayland(text) {
            Ok(()) => return Some(CopyBackend::Wayland),
            Err(e) => errors.push(format!("wayland: {e}")),
        }
        if !fallthrough_to_x11 {
            return None;
        }
    }
    if env.has_x11 {
        match transports.copy_x11(text) {
            Ok(()) => return Some(CopyBackend::X11),
            Err(e) => errors.push(format!("x11: {e}")),
        }
    }
    None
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
                native_ok = try_linux_display_copy(text, env, transports, &mut errors, false);
            }
        }
    } else {
        native_ok = try_linux_display_copy(text, env, transports, &mut errors, true);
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
        Self::new(
            std::env::temp_dir().join(format!("metis-tui-paste-{}", std::process::id())),
            true,
        )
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
    wsl_bridge: Option<linux::WslClipboardBridge>,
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
            win32::read_text()
        }
        #[cfg(target_os = "linux")]
        {
            linux::read_text(&self.env)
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
            win32::read_image_png(&self.limits)
        }
        #[cfg(target_os = "linux")]
        {
            linux::read_image_png(&self.env, &self.limits)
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
            win32::write_text(_text)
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
                self.wsl_bridge = linux::WslClipboardBridge::spawn().ok();
            }
            if let Some(bridge) = self.wsl_bridge.as_mut() {
                if bridge.copy(_text, Duration::from_secs(5)).is_ok() {
                    return Ok(());
                }
                // Warmed bridge failed or timed out; reap cleanly before falling back.
                self.wsl_bridge = None;
            }
            linux::wsl_copy_fallback(_text, Duration::from_secs(5))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(ClipboardError::Unavailable("WSL bridge only on Linux".to_string()))
        }
    }

    fn copy_wayland(&mut self, _text: &str) -> Result<(), ClipboardError> {
        #[cfg(target_os = "linux")]
        {
            linux::wayland_copy(_text)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(ClipboardError::Unavailable("Wayland only on Linux".to_string()))
        }
    }

    fn copy_x11(&mut self, _text: &str) -> Result<(), ClipboardError> {
        #[cfg(target_os = "linux")]
        {
            linux::x11_copy(_text)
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
// Shared bounded CLI execution helpers (Unix)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn wait_child_with_timeout(
    child: &mut std::process::Child,
    program: &str,
    deadline: Instant,
) -> Result<std::process::ExitStatus, ClipboardError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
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
    }
}

#[cfg(unix)]
pub(super) fn run_stdin_tool(
    program: &str,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
) -> Result<(), ClipboardError> {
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

    let status = wait_child_with_timeout(&mut child, program, Instant::now() + timeout)?;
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
pub(super) fn run_stdout_tool(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<Vec<u8>, ClipboardError> {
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
    let status = wait_child_with_timeout(&mut child, program, deadline)?;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kitty_image::ImageFormatKind;
    use dib::{BI_BITFIELDS, BI_RGB};
    use image::Rgba;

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

        let medium = "a".repeat(300);
        let screen = format_osc52(&medium, Osc52Target::ScreenPassthrough).unwrap();
        assert!(screen.starts_with("\x1bP\x1b]52;c;"));
        assert!(screen.matches("\x1bP").count() >= 2);
        assert_eq!(screen.matches("\x1bP").count(), screen.matches("\x1b\\").count());

        let oversized = "x".repeat(OSC52_MAX_RAW_BYTES + 1);
        let err = format_osc52(&oversized, Osc52Target::Direct).unwrap_err();
        assert!(matches!(err, ClipboardError::PayloadTooLarge { .. }));
    }

    #[test]
    fn routing_covers_wsl_tmux_ssh_and_empty_selection() {
        let mut mock = MockTransports::default();
        let env = ClipboardEnv::default();
        assert_eq!(route_copy_with("", &env, &mut mock), Err(ClipboardError::EmptySelection));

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
        let mut dib = vec![0u8; 40 + 16];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
        dib[40..44].copy_from_slice(&[255, 0, 0, 0]);
        dib[44..48].copy_from_slice(&[0, 255, 0, 0]);
        dib[48..52].copy_from_slice(&[0, 0, 255, 0]);
        dib[52..56].copy_from_slice(&[255, 255, 255, 0]);

        let (png, dims) = dib_to_png(&dib, &ImageDecodeLimits::default()).unwrap();
        assert_eq!(dims, ImageDimensions { width_px: 2, height_px: 2 });
        assert_eq!(ImageFormatKind::detect(&png), Some(ImageFormatKind::Png));
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(*decoded.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        assert_eq!(*decoded.get_pixel(0, 1), Rgba([0, 0, 255, 255]));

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
        dib[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(dib_to_png(&dib, &ImageDecodeLimits::default()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn run_stdin_tool_bounds_stalled_writes_and_reaps_failing_child() {
        let big = vec![b'x'; 256 * 1024];
        let err = run_stdin_tool("false", &[], &big, Duration::from_secs(1)).unwrap_err();
        assert!(matches!(err, ClipboardError::Unavailable(_)), "{err:?}");

        let start = Instant::now();
        let err2 = run_stdin_tool("sleep", &["5"], &big, Duration::from_millis(80)).unwrap_err();
        assert!(matches!(err2, ClipboardError::Unavailable(_)), "{err2:?}");
        assert!(start.elapsed() < Duration::from_secs(2), "timeout took too long: {:?}", start.elapsed());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_powershell_scripts_include_retry_and_system_drawing() {
        assert!(linux::WSL_WARM_PS_SCRIPT.contains("SetDataObject($text, $true, 10, 5)"));
        assert!(linux::WSL_IMAGE_PASTE_PS_SCRIPT.contains("Add-Type -AssemblyName System.Drawing"));
        assert!(linux::WSL_IMAGE_PASTE_PS_SCRIPT.contains("Add-Type -AssemblyName System.Windows.Forms"));
    }
}
