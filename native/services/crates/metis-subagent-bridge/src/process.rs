use std::ffi::OsString;
use std::fs::{self, OpenOptions};
#[cfg(not(unix))]
use std::fs::File;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const MAX_FRAME: usize = 8 * 1024 * 1024;
pub const PROTOCOL_VERSION: u64 = 4;
pub const DEFAULT_WAIT_SECONDS: u64 = 600;
pub const MAX_WAIT_SECONDS: u64 = 3_600;
pub const TEXT_MAX_BYTES: usize = 65_536;
pub const LABEL_MAX_CHARS: usize = 128;

#[derive(Debug, Clone)]
pub struct AgentError {
    pub code: String,
    pub message: String,
    pub extra: Map<String, Value>,
}

impl AgentError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    pub fn from_json(obj: &Map<String, Value>) -> Self {
        let code = obj
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("protocol_error")
            .to_string();
        let message = obj
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Invalid reply")
            .to_string();
        let mut extra = Map::new();
        for (k, v) in obj {
            if k != "code" && k != "message" {
                extra.insert(k.clone(), v.clone());
            }
        }
        Self {
            code,
            message,
            extra,
        }
    }

    pub fn as_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("code".to_string(), Value::String(self.code.clone()));
        out.insert("message".to_string(), Value::String(self.message.clone()));
        for (k, v) in &self.extra {
            out.insert(k.clone(), v.clone());
        }
        Value::Object(out)
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AgentError {}

#[cfg(unix)]
pub fn expand_user(path: &Path) -> PathBuf {
    let raw = path.as_os_str().as_bytes();
    if raw == b"~" {
        if let Some(home) = home_dir() {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix(b"~/") {
        if let Some(home) = home_dir() {
            return home.join(Path::new(std::ffi::OsStr::from_bytes(rest)));
        }
    }
    path.to_path_buf()
}

#[cfg(windows)]
pub fn expand_user(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        if s == "~" {
            if let Some(home) = home_dir() {
                return home;
            }
        } else if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
            if let Some(home) = home_dir() {
                return home.join(rest);
            }
        }
    }
    path.to_path_buf()
}

#[cfg(unix)]
pub fn home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    // Fallback to passwd entry if HOME is unset.
    unsafe {
        let uid = libc::getuid();
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let cstr = std::ffi::CStr::from_ptr((*pw).pw_dir);
            return Some(PathBuf::from(std::ffi::OsStr::from_bytes(cstr.to_bytes())));
        }
    }
    None
}

#[cfg(windows)]
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

#[cfg(windows)]
fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

/// Resolve a path like Python's `Path.resolve(strict=False)`: resolve symlinks on the longest
/// existing prefix and lexically normalize remaining non-existent components.
pub fn resolve_path(path: &Path) -> io::Result<PathBuf> {
    let expanded = expand_user(path);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        #[cfg(windows)]
        return Ok(strip_windows_verbatim(canon));
        #[cfg(not(windows))]
        return Ok(canon);
    }

    // Walk up until we find an existing ancestor to canonicalize, collecting trailing segments.
    let mut tail: Vec<OsString> = Vec::new();
    let mut cur = abs.as_path();
    let base = loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            break canon;
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                match cur.parent() {
                    Some(parent) => cur = parent,
                    None => break PathBuf::from("/"),
                }
            }
            None => break PathBuf::from("/"),
        }
    };

    let mut out = base;
    for seg in tail.into_iter().rev() {
        for comp in Path::new(&seg).components() {
            match comp {
                Component::Normal(c) => out.push(c),
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                Component::RootDir | Component::Prefix(_) => {}
            }
        }
    }
    #[cfg(windows)]
    return Ok(strip_windows_verbatim(out));
    #[cfg(not(windows))]
    Ok(out)
}

#[cfg(unix)]
pub fn private_dir(path: &Path) -> Result<(), AgentError> {
    fs::create_dir_all(path)
        .map_err(|e| AgentError::new("unsafe_path", format!("Cannot create directory {}: {e}", path.display())))?;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| AgentError::new("unsafe_path", format!("Cannot stat directory {}: {e}", path.display())))?;
    let uid = unsafe { libc::getuid() };
    if !meta.file_type().is_dir() || meta.uid() != uid {
        return Err(AgentError::new(
            "unsafe_path",
            format!("Not an owned directory: {}", path.display()),
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| AgentError::new("unsafe_path", format!("Cannot chmod directory {}: {e}", path.display())))?;
    Ok(())
}

#[cfg(windows)]
pub fn private_dir(path: &Path) -> Result<(), AgentError> {
    fs::create_dir_all(path)
        .map_err(|e| AgentError::new("unsafe_path", format!("Cannot create directory {}: {e}", path.display())))?;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| AgentError::new("unsafe_path", format!("Cannot stat directory {}: {e}", path.display())))?;
    if !meta.file_type().is_dir() || crate::win_os::is_reparse_point(path) {
        return Err(AgentError::new(
            "unsafe_path",
            format!("Not an owned directory: {}", path.display()),
        ));
    }
    Ok(())
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_hex_16() -> String {
    #[cfg(unix)]
    {
        let mut bytes = [0u8; 16];
        let filled = unsafe {
            libc::getrandom(
                bytes.as_mut_ptr() as *mut libc::c_void,
                bytes.len(),
                0,
            )
        };
        if filled == bytes.len() as isize {
            return hex_lower(&bytes);
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("{pid:08x}{nanos:016x}{seq:08x}")
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), AgentError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    private_dir(parent)?;

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| AgentError::new("unsafe_path", format!("Invalid file name: {}", path.display())))?;
    let tmp = parent.join(format!("{name}.{}.tmp", random_hex_16()));

    struct TmpGuard<'a>(&'a Path, bool);
    impl Drop for TmpGuard<'_> {
        fn drop(&mut self) {
            if self.1 {
                let _ = fs::remove_file(self.0);
            }
        }
    }

    let mut guard = TmpGuard(&tmp, true);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts
        .open(&tmp)
        .map_err(|e| AgentError::new("io_error", format!("Cannot create temp file: {e}")))?;
    file.write_all(data)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
        .map_err(|e| AgentError::new("io_error", format!("Cannot write temp file: {e}")))?;
    drop(file);

    #[cfg(windows)]
    {
        for attempt in 0..40 {
            match fs::rename(&tmp, path) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < 39 => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(e) => {
                    return Err(AgentError::new("io_error", format!("Cannot replace {}: {e}", path.display())));
                }
            }
        }
    }
    #[cfg(not(windows))]
    fs::rename(&tmp, path)
        .map_err(|e| AgentError::new("io_error", format!("Cannot replace {}: {e}", path.display())))?;
    guard.1 = false;

    #[cfg(unix)]
    {
        // fsync parent directory matching common.py:161-163
        let parent_c = std::ffi::CString::new(parent.as_os_str().as_bytes())
            .map_err(|_| AgentError::new("unsafe_path", "Parent path contains NUL"))?;
        let dir_fd = unsafe {
            libc::open(
                parent_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dir_fd >= 0 {
            let rc = unsafe { libc::fsync(dir_fd) };
            let err = io::Error::last_os_error();
            unsafe { libc::close(dir_fd) };
            if rc != 0 {
                return Err(AgentError::new("io_error", format!("Cannot fsync directory: {err}")));
            }
        }
    }
    Ok(())
}

pub fn atomic_json(path: &Path, value: &Value) -> Result<(), AgentError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| AgentError::new("io_error", format!("Cannot serialize JSON: {e}")))?;
    atomic_write(path, &bytes)
}

#[cfg(unix)]
pub fn socket_path(home: &Path) -> Result<PathBuf, AgentError> {
    let runtime_root = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(val) => PathBuf::from(val),
        None => PathBuf::from("/tmp"),
    };
    let uid = unsafe { libc::getuid() };
    let base = runtime_root.join(format!("metis-subagent-{uid}"));
    private_dir(&base)?;
    let mut hasher = Sha256::new();
    hasher.update(home.as_os_str().as_bytes());
    let digest = hex_lower(&hasher.finalize());
    Ok(base.join(format!("{}.sock", &digest[..20])))
}

#[cfg(windows)]
pub fn pipe_address(home: &Path) -> Result<String, AgentError> {
    let resolved = resolve_path(home).unwrap_or_else(|_| strip_windows_verbatim(home.to_path_buf()));
    let mut hasher = Sha256::new();
    hasher.update(resolved.to_string_lossy().as_bytes());
    let digest = hex_lower(&hasher.finalize());
    Ok(format!(r"\\.\pipe\metis-subagent-{}", &digest[..24]))
}

#[cfg(unix)]
pub fn open_lock_file(path: &Path) -> io::Result<OwnedFd> {
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "lock path contains NUL"))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(windows)]
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).open(path)
}

#[cfg(unix)]
pub fn try_lock(fd: RawFd) -> io::Result<bool> {
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::WouldBlock {
        return Ok(false);
    }
    Err(err)
}

#[cfg(unix)]
pub fn unlock(fd: RawFd) -> io::Result<()> {
    let rc = unsafe { libc::flock(fd, libc::LOCK_UN) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn parse_canonical_uuid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex: String = trimmed.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let lower = hex.to_ascii_lowercase();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &lower[0..8],
        &lower[8..12],
        &lower[12..16],
        &lower[16..20],
        &lower[20..32]
    ))
}

pub fn is_lower_canonical_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !(ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch)) {
            return false;
        }
    }
    true
}

pub fn linux_boot_id() -> Option<String> {
    let raw = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    parse_canonical_uuid(&raw)
}

/// Exact parity with `metis_subagent.common.process_identity(pid)`.
/// Returns `None` if process does not exist or is zombie (`Z`), `Some("<boot_id>:<starttime>")`
/// when verifiable, or `Some("unknown")` when unreadable/unparseable.
#[cfg(unix)]
pub fn process_identity(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let raw = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => s,
        Err(e) => {
            if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) {
                return None;
            }
            return Some("unknown".to_string());
        }
    };
    let close = match raw.rfind(')') {
        Some(idx) if idx + 2 <= raw.len() => idx,
        _ => return Some("unknown".to_string()),
    };
    let mut parts = raw[close + 2..].split_whitespace();
    let state = match parts.next() {
        Some(s) => s,
        None => return Some("unknown".to_string()),
    };
    if state == "Z" {
        return None;
    }
    // Index 0 was `state`, so index 19 is the 19th item after `state` (nth(18)).
    let starttime = match parts.nth(18) {
        Some(s) => s,
        None => return Some("unknown".to_string()),
    };
    match linux_boot_id() {
        Some(boot) => Some(format!("{boot}:{starttime}")),
        None => Some("unknown".to_string()),
    }
}

#[cfg(windows)]
pub fn process_identity(pid: i32) -> Option<String> {
    crate::win_os::process_identity(pid)
}

/// Exact parity with `metis_subagent.common.live_identity(pid, identity)`.
/// Returns `Some(true)` if live and matching, `Some(false)` if provably gone or mismatched,
/// `None` if unverifiable.
pub fn live_identity(pid_val: Option<&Value>, identity_val: Option<&Value>) -> Result<Option<bool>, String> {
    let pid = match pid_val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(Some(false)),
        Some(Value::Number(n)) => {
            let v = n.as_i64().ok_or_else(|| "Invalid pid in owner record".to_string())?;
            if v == 0 {
                return Ok(Some(false));
            }
            i32::try_from(v).map_err(|_| "PID out of range in owner record".to_string())?
        }
        Some(Value::Bool(true)) => 1,
        Some(Value::String(s)) => {
            if s.is_empty() {
                return Ok(Some(false));
            }
            s.trim()
                .parse::<i32>()
                .map_err(|_| "Invalid pid string in owner record".to_string())?
        }
        Some(_) => return Err("Invalid pid type in owner record".to_string()),
    };

    let current = match process_identity(pid) {
        None => return Ok(Some(false)),
        Some(c) => c,
    };
    if current == "unknown" {
        return Ok(None);
    }
    match identity_val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(None),
        Some(Value::String(id)) if id.is_empty() => Ok(None),
        Some(Value::String(id)) => Ok(Some(current == *id)),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Ok(None),
        Some(Value::Array(a)) if a.is_empty() => Ok(None),
        Some(Value::Object(m)) if m.is_empty() => Ok(None),
        Some(_) => Ok(Some(false)),
    }
}

/// Exact parity with `metis_subagent.common.owner_from_previous_boot(record)`.
pub fn owner_from_previous_boot(record: &Map<String, Value>) -> bool {
    let guard = match record.get("guard_identity").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => return false,
    };
    let guard_pid_ok = record
        .get("guard_pid")
        .and_then(|v| v.as_i64())
        .is_some_and(|p| p > 0);
    if !guard_pid_ok {
        return false;
    }
    let (boot, start) = match guard.split_once(':') {
        Some(pair) => pair,
        None => return false,
    };
    if !is_lower_canonical_uuid(boot) || start.is_empty() || !start.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if let Some(pi_val) = record.get("pi_identity") {
        if !pi_val.is_null() {
            let pi = match pi_val.as_str() {
                Some(s) => s,
                None => return false,
            };
            let rest = match pi.strip_prefix(boot).and_then(|r| r.strip_prefix(':')) {
                Some(r) => r,
                None => return false,
            };
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
    }
    match linux_boot_id() {
        Some(current) => boot != current,
        None => false,
    }
}

pub fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}
