use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode};

const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    Normal,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalPolicy {
    Wal,
    DeleteNfs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum QuickCheckOutcome {
    Pending = 0,
    Ok = 1,
    Incomplete = 2,
    Corrupted = 3,
    Skipped = 4,
}

impl QuickCheckOutcome {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Pending,
            1 => Self::Ok,
            2 => Self::Incomplete,
            3 => Self::Corrupted,
            _ => Self::Skipped,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ok => "ok",
            Self::Incomplete => "incomplete",
            Self::Corrupted => "corrupted",
            Self::Skipped => "skipped",
        }
    }
}

static CHECKED_INODES: OnceLock<Mutex<HashMap<(u64, u64), QuickCheckOutcome>>> = OnceLock::new();

fn checked_inodes() -> &'static Mutex<HashMap<(u64, u64), QuickCheckOutcome>> {
    CHECKED_INODES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn is_sqlite_session_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("db"))
}

pub fn is_sqlite_file(path: &Path) -> bool {
    if is_sqlite_session_path(path) {
        return true;
    }
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 16];
    f.read_exact(&mut magic).is_ok() && &magic == SQLITE_HEADER_MAGIC
}

#[cfg(unix)]
pub fn file_inode(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path)?;
    Ok((m.dev(), m.ino()))
}

#[cfg(not(unix))]
pub fn file_inode(_path: &Path) -> io::Result<(u64, u64)> {
    Ok((0, 0))
}

pub fn is_nfs_dir(dir: &Path) -> bool {
    if std::env::var("METIS_SIMULATE_NFS").ok().as_deref() == Some("1") {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) {
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
            if rc == 0 {
                return (st.f_type as i64) == (libc::NFS_SUPER_MAGIC as i64);
            }
        }
    }
    false
}

pub fn restrict_db_permissions(db_path: &Path, create_if_missing: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if create_if_missing && !db_path.exists() {
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(db_path)?;
        }
        let perms = fs::Permissions::from_mode(0o600);
        if db_path.exists() {
            let _ = fs::set_permissions(db_path, perms.clone());
        }
        for suffix in ["-wal", "-shm"] {
            let mut s = db_path.as_os_str().to_os_string();
            s.push(suffix);
            let sidecar = Path::new(&s);
            if sidecar.exists() {
                let _ = fs::set_permissions(sidecar, perms.clone());
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (db_path, create_if_missing);
    }
    Ok(())
}

pub fn quick_check_budgeted(
    conn: &Connection,
    db_path: &Path,
    budget: Duration,
    force: bool,
) -> rusqlite::Result<QuickCheckOutcome> {
    let inode_key = file_inode(db_path).ok().filter(|&k| k != (0, 0));
    if !force && let Some(key) = inode_key {
        let guard = checked_inodes().lock().unwrap();
        match guard.get(&key).copied() {
            Some(QuickCheckOutcome::Ok) => return Ok(QuickCheckOutcome::Skipped),
            Some(QuickCheckOutcome::Corrupted) => return Ok(QuickCheckOutcome::Corrupted),
            _ => {}
        }
    }

    let deadline = Instant::now() + budget;
    let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = interrupted.clone();
    conn.progress_handler(
        250,
        Some(move || {
            if Instant::now() >= deadline {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                true
            } else {
                false
            }
        }),
    );

    let res: rusqlite::Result<String> =
        conn.query_row("PRAGMA quick_check(entries)", [], |row| row.get(0));
    conn.progress_handler(0, None::<fn() -> bool>);

    let outcome = match res {
        Ok(s) if s == "ok" => QuickCheckOutcome::Ok,
        Ok(_) => QuickCheckOutcome::Corrupted,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if err.code == ErrorCode::OperationInterrupted
                || interrupted.load(std::sync::atomic::Ordering::Relaxed) =>
        {
            QuickCheckOutcome::Incomplete
        }
        Err(rusqlite::Error::SqliteFailure(err, _))
            if err.code == ErrorCode::DatabaseCorrupt || err.code == ErrorCode::NotADatabase =>
        {
            QuickCheckOutcome::Corrupted
        }
        Err(e) => return Err(e),
    };

    if let Some(key) = inode_key {
        let mut guard = checked_inodes().lock().unwrap();
        match outcome {
            QuickCheckOutcome::Ok | QuickCheckOutcome::Corrupted => {
                guard.insert(key, outcome);
            }
            QuickCheckOutcome::Incomplete => {
                guard.remove(&key);
            }
            _ => {}
        }
    }

    Ok(outcome)
}
