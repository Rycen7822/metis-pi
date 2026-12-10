use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lru::LruCache;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};
use serde::Serialize;

use crate::attachments::{
    CODEC_ATTACH_RAW, CODEC_ATTACH_ZSTD, hex_decode_32, restore_base64_attachments,
    strip_base64_attachments,
};
use crate::codec::{CODEC_ZSTD, DEFAULT_PI_DICT_ID, ZstdCodecs, default_pi_dict};
use crate::metadata::{
    ETYPE_BRANCH_SUMMARY, ETYPE_COMPACTION, ETYPE_CONTEXT_EDIT, ETYPE_LABEL, ETYPE_MESSAGE,
    ETYPE_THINKING_LEVEL_CHANGE, ETYPE_USAGE, FLAG_CHAT_VISIBLE, FLAG_HAS_ATTACHMENT,
    FLAG_IS_COMPACTION, ROLE_ASSISTANT, ROLE_SYSTEM, ROLE_TOOL_RESULT, extract_meta_extra,
    parse_entry_meta,
};
use crate::safety::{
    JournalPolicy, QuickCheckOutcome, SyncMode, file_inode, is_nfs_dir, is_sqlite_file,
    quick_check_budgeted, restrict_db_permissions,
};

pub const STORAGE_HOT_SINGLE: i64 = 0;
pub const STORAGE_COLD_BLOCK: i64 = 1;
const MAX_DECOMPRESS_BYTES: usize = 128 * 1024 * 1024;

pub const DEFAULT_HOT_TAIL_KEEP: i64 = 256;
pub const DEFAULT_DICT_MAX_BYTES: usize = 8192;
pub const DEFAULT_COLD_LEVEL: i32 = 3;
pub const DEFAULT_COLD_MAX_ROWS: usize = 32;
pub const DEFAULT_COLD_MAX_RAW_BYTES: usize = 128 * 1024;
pub const DEFAULT_COLD_SKIP_RAW_BYTES: usize = 64 * 1024;
pub const DEFAULT_COLD_BLOCK_LRU_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_QUICK_CHECK_BUDGET_MS: u64 = 100;
pub const DEFAULT_WAL_IDLE_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_WAL_CAP_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct StoreOptions {
    pub sync_mode: SyncMode,
    pub zstd_level: i32,
    pub small_inline_cutoff: usize,
    pub dict_max_bytes: usize,
    pub dict_bytes: Option<Vec<u8>>,
    pub dict_id: String,
    pub use_default_dict: bool,
    pub strip_base64: bool,
    pub cold_level: i32,
    pub cold_max_rows: usize,
    pub cold_max_raw_bytes: usize,
    pub cold_skip_raw_bytes: usize,
    pub hot_tail_keep: i64,
    pub cold_lru_bytes: usize,
    pub read_only: bool,
    pub busy_timeout_ms: u64,
    pub quick_check_budget: Duration,
    pub skip_quick_check: bool,
    pub async_quick_check: bool,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            sync_mode: SyncMode::Normal,
            zstd_level: 1,
            small_inline_cutoff: 512,
            dict_max_bytes: DEFAULT_DICT_MAX_BYTES,
            dict_bytes: None,
            dict_id: String::new(),
            use_default_dict: true,
            strip_base64: true,
            cold_level: DEFAULT_COLD_LEVEL,
            cold_max_rows: DEFAULT_COLD_MAX_ROWS,
            cold_max_raw_bytes: DEFAULT_COLD_MAX_RAW_BYTES,
            cold_skip_raw_bytes: DEFAULT_COLD_SKIP_RAW_BYTES,
            hot_tail_keep: DEFAULT_HOT_TAIL_KEEP,
            cold_lru_bytes: DEFAULT_COLD_BLOCK_LRU_BYTES,
            read_only: false,
            busy_timeout_ms: 5000,
            quick_check_budget: Duration::from_millis(DEFAULT_QUICK_CHECK_BUDGET_MS),
            skip_quick_check: false,
            async_quick_check: true,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryRowMeta {
    pub seq: i64,
    pub id: String,
    pub parent_seq: i64,
    pub type_code: i64,
    pub role_code: i64,
    pub flags: i64,
    pub ts_ms: i64,
    pub raw_len: i64,
    pub storage_kind: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub header_line: Option<String>,
    pub entry_count: i64,
    pub message_count: i64,
    pub visible_count: i64,
    pub max_seq: i64,
    pub last_ts_ms: i64,
    pub first_ts_ms: i64,
    pub first_user_seq: Option<i64>,
    pub last_session_info_seq: Option<i64>,
    pub has_compaction: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageScanBatch {
    pub max_seq: i64,
    pub rewrite_gen: i64,
    pub header_line: Option<String>,
    pub lines: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportStats {
    pub count: i64,
    pub skipped_lines: usize,
    pub attachments_stored: usize,
    pub attachments_dedup_hits: usize,
    pub base64_raw_bytes_saved: usize,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrateStats {
    pub import: ImportStats,
    pub seal: SealStats,
    pub source_bytes: u64,
    pub target_bytes: u64,
    pub backup_preserved: bool,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SealStats {
    pub blocks_created: usize,
    pub entries_sealed: usize,
    pub raw_bytes_sealed: usize,
    pub compressed_bytes_sealed: usize,
    pub skipped_oversized: usize,
    pub sealed_through_seq: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStatRow {
    pub name: String,
    pub pagetype: String,
    pub pages: i64,
    pub payload_bytes: i64,
    pub unused_bytes: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbDepthRow {
    pub name: String,
    pub max_depth: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStatReport {
    pub page_size: i64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub entries_overflow: i64,
    pub hot_payloads_overflow: i64,
    pub cold_blocks_overflow: i64,
    pub attachments_overflow: i64,
    pub hot_payload_rows: i64,
    pub cold_block_rows: i64,
    pub attachment_rows: i64,
    pub summary: Vec<DbStatRow>,
    pub depths: Vec<DbDepthRow>,
}

struct ColdBlockCache {
    lru: LruCache<i64, Arc<Vec<u8>>>,
    bytes: usize,
    max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
}

impl ColdBlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            lru: LruCache::new(NonZeroUsize::new(512).unwrap()),
            bytes: 0,
            max_bytes,
            hits: 0,
            misses: 0,
        }
    }

    fn get(&mut self, block_id: i64) -> Option<Arc<Vec<u8>>> {
        if let Some(v) = self.lru.get(&block_id) {
            self.hits += 1;
            Some(Arc::clone(v))
        } else {
            self.misses += 1;
            None
        }
    }

    fn put(&mut self, block_id: i64, data: Arc<Vec<u8>>) {
        let len = data.len();
        if len > self.max_bytes {
            return;
        }
        while self.bytes + len > self.max_bytes {
            if let Some((_k, old)) = self.lru.pop_lru() {
                self.bytes = self.bytes.saturating_sub(old.len());
            } else {
                self.bytes = 0;
                break;
            }
        }
        if let Some((_k, prev)) = self.lru.push(block_id, data) {
            self.bytes = self.bytes.saturating_sub(prev.len());
        }
        self.bytes += len;
    }
}

struct PreparedEntryWrite {
    meta: crate::metadata::EntryMeta,
    attachments: Vec<crate::attachments::ExtractedAttachment>,
    codec: i64,
    stored_raw_len: usize,
    compressed: Vec<u8>,
}

pub struct SessionStore {
    pub db_path: PathBuf,
    pub opts: StoreOptions,
    pub journal_policy: JournalPolicy,
    quick_check_state: Arc<AtomicU8>,
    quick_check_thread: Option<JoinHandle<()>>,
    pub conn: Connection,
    pub codecs: ZstdCodecs,
    pub max_seq: i64,
    has_meta_extra: bool,
    cached_rewrite_gen: i64,
    id_to_seq: HashMap<String, i64>,
    cold_cache: ColdBlockCache,
}

fn backup_corrupt_db(db_path: &Path) {
    let Some(parent) = db_path.parent() else {
        return;
    };
    let Some(name) = db_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let backup_dir = parent.join("db-backups");
    if fs::create_dir_all(&backup_dir).is_err() {
        return;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dest = backup_dir.join(format!("{name}.corrupt-{stamp}"));
    if !dest.exists() {
        let _ = fs::copy(db_path, &dest);
    }
}

fn checked_decompress_len(raw_len: i64, label: &str) -> Result<usize, String> {
    let n = usize::try_from(raw_len)
        .map_err(|_| format!("invalid negative {label}: {raw_len}"))?;
    if n > MAX_DECOMPRESS_BYTES {
        return Err(format!(
            "{label} ({n} bytes) exceeds maximum allowed ({MAX_DECOMPRESS_BYTES} bytes)"
        ));
    }
    Ok(n)
}

fn remove_sqlite_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = db_path.as_os_str().to_os_string();
        s.push(suffix);
        let _ = fs::remove_file(Path::new(&s));
    }
}

fn same_existing_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b))
        && ca == cb
    {
        return true;
    }
    #[cfg(unix)]
    {
        if let (Ok(ia), Ok(ib)) = (file_inode(a), file_inode(b))
            && ia != (0, 0)
            && ia == ib
        {
            return true;
        }
    }
    false
}

fn same_or_sqlite_sidecar(base: &Path, target: &Path) -> bool {
    if same_existing_file(base, target) {
        return true;
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = base.as_os_str().to_os_string();
        s.push(suffix);
        if same_existing_file(Path::new(&s), target) {
            return true;
        }
    }
    false
}

fn spawn_async_quick_check(
    db_path: PathBuf,
    budget: Duration,
    state: Arc<AtomicU8>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let outcome = match Connection::open_with_flags(&db_path, flags) {
            Ok(conn) => {
                let _ = conn.busy_timeout(budget);
                let _ = conn.execute_batch("PRAGMA mmap_size = 0; PRAGMA temp_store = MEMORY;");
                match quick_check_budgeted(&conn, &db_path, budget, false) {
                    Ok(o) => o,
                    Err(rusqlite::Error::SqliteFailure(err, _))
                        if err.code == ErrorCode::DatabaseCorrupt
                            || err.code == ErrorCode::NotADatabase =>
                    {
                        QuickCheckOutcome::Corrupted
                    }
                    Err(_) => QuickCheckOutcome::Incomplete,
                }
            }
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == ErrorCode::DatabaseCorrupt
                    || err.code == ErrorCode::NotADatabase =>
            {
                QuickCheckOutcome::Corrupted
            }
            Err(_) => QuickCheckOutcome::Incomplete,
        };
        if outcome == QuickCheckOutcome::Corrupted {
            backup_corrupt_db(&db_path);
        }
        state.store(outcome as u8, Ordering::Release);
    })
}

impl SessionStore {
    pub fn open_read_only(db_path: &Path) -> Result<Self, String> {
        let opts = StoreOptions {
            read_only: true,
            ..Default::default()
        };
        Self::open_or_create(db_path, opts, false)
    }

    pub fn open_read_only_fast(db_path: &Path) -> Result<Self, String> {
        let opts = StoreOptions {
            read_only: true,
            skip_quick_check: true,
            ..Default::default()
        };
        Self::open_or_create(db_path, opts, false)
    }

    pub fn create_new(db_path: &Path, sync_mode: SyncMode) -> Result<Self, String> {
        let opts = StoreOptions {
            sync_mode,
            ..Default::default()
        };
        Self::open_or_create(db_path, opts, true)
    }

    pub fn open_or_create(
        db_path: &Path,
        mut opts: StoreOptions,
        create: bool,
    ) -> Result<Self, String> {
        if create {
            let _ = fs::remove_file(db_path);
            remove_sqlite_sidecars(db_path);
            if let Some(parent) = db_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|e| format!("create_dir_all: {e}"))?;
            }
            restrict_db_permissions(db_path, true).map_err(|e| format!("chmod create: {e}"))?;
            if opts.dict_bytes.is_none()
                && opts.use_default_dict
                && let Some(default_dict) = default_pi_dict()
            {
                opts.dict_bytes = Some(default_dict.to_vec());
                opts.dict_id = DEFAULT_PI_DICT_ID.to_string();
            }
        }

        let dir = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let nfs = is_nfs_dir(dir);
        let journal_policy = if nfs {
            JournalPolicy::DeleteNfs
        } else {
            JournalPolicy::Wal
        };

        let flags = if opts.read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
        };
        let conn = Connection::open_with_flags(db_path, flags)
            .map_err(|e| format!("sqlite open {}: {e}", db_path.display()))?;

        let timeout_ms = if journal_policy == JournalPolicy::DeleteNfs {
            opts.busy_timeout_ms.max(60_000)
        } else {
            opts.busy_timeout_ms
        };
        conn.busy_timeout(Duration::from_millis(timeout_ms))
            .map_err(|e| format!("busy_timeout: {e}"))?;

        let quick_check_state = Arc::new(AtomicU8::new(QuickCheckOutcome::Skipped as u8));
        let mut quick_check_thread = None;

        if create {
            conn.execute_batch("PRAGMA page_size = 16384; PRAGMA auto_vacuum = INCREMENTAL;")
                .map_err(|e| format!("pragma page_size/auto_vacuum: {e}"))?;
            match journal_policy {
                JournalPolicy::Wal => {
                    let sync_str = match opts.sync_mode {
                        SyncMode::Normal => "NORMAL",
                        SyncMode::Full => "FULL",
                    };
                    conn.execute_batch(&format!(
                        "PRAGMA journal_mode = WAL;
                         PRAGMA synchronous = {sync_str};
                         PRAGMA wal_autocheckpoint = 0;
                         PRAGMA mmap_size = 0;
                         PRAGMA temp_store = MEMORY;"
                    ))
                    .map_err(|e| format!("pragma wal init: {e}"))?;
                }
                JournalPolicy::DeleteNfs => {
                    let mode: String = conn
                        .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                        .map_err(|e| format!("pragma nfs delete init: {e}"))?;
                    if !mode.eq_ignore_ascii_case("delete") {
                        return Err(format!(
                            "NFS safety requires journal_mode=DELETE, got {mode} for {}",
                            db_path.display()
                        ));
                    }
                    conn.execute_batch(
                        "PRAGMA synchronous = EXTRA;
                         PRAGMA mmap_size = 0;
                         PRAGMA temp_store = MEMORY;",
                    )
                    .map_err(|e| format!("pragma nfs delete init: {e}"))?;
                }
            }
            Self::create_schema(&conn, &opts)?;
            let _ = restrict_db_permissions(db_path, false);
        } else {
            conn.execute_batch("PRAGMA mmap_size = 0; PRAGMA temp_store = MEMORY;")
                .map_err(|e| format!("pragma open: {e}"))?;
            if !opts.read_only {
                match journal_policy {
                    JournalPolicy::DeleteNfs => {
                        let mode: String = conn
                            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                            .map_err(|e| format!("pragma nfs delete open: {e}"))?;
                        if !mode.eq_ignore_ascii_case("delete") {
                            return Err(format!(
                                "NFS safety requires journal_mode=DELETE, got {mode} for {}",
                                db_path.display()
                            ));
                        }
                        conn.execute_batch("PRAGMA synchronous = EXTRA;")
                            .map_err(|e| format!("pragma nfs delete extra: {e}"))?;
                    }
                    JournalPolicy::Wal => {
                        let cur_journal: String = conn
                            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                            .map_err(|e| format!("read journal_mode: {e}"))?;
                        if cur_journal.eq_ignore_ascii_case("wal") {
                            let sync_str = match opts.sync_mode {
                                SyncMode::Normal => "NORMAL",
                                SyncMode::Full => "FULL",
                            };
                            conn.execute_batch(&format!(
                                "PRAGMA synchronous = {sync_str}; PRAGMA wal_autocheckpoint = 0;"
                            ))
                            .map_err(|e| format!("pragma wal sync: {e}"))?;
                        } else if cur_journal.eq_ignore_ascii_case("delete") {
                            conn.execute_batch("PRAGMA synchronous = EXTRA;")
                                .map_err(|e| format!("pragma delete extra: {e}"))?;
                        }
                    }
                }
                let _ = restrict_db_permissions(db_path, false);
            }

            if !opts.skip_quick_check {
                if opts.async_quick_check {
                    quick_check_state.store(QuickCheckOutcome::Pending as u8, Ordering::Release);
                    quick_check_thread = Some(spawn_async_quick_check(
                        db_path.to_path_buf(),
                        opts.quick_check_budget,
                        Arc::clone(&quick_check_state),
                    ));
                } else {
                    let outcome =
                        quick_check_budgeted(&conn, db_path, opts.quick_check_budget, false)
                            .map_err(|e| format!("quick_check: {e}"))?;
                    quick_check_state.store(outcome as u8, Ordering::Release);
                    if outcome == QuickCheckOutcome::Corrupted {
                        backup_corrupt_db(db_path);
                        return Err(format!(
                            "SQLite quick_check detected corruption in {}",
                            db_path.display()
                        ));
                    }
                }
            }

            if let Ok(Some(dict_blob)) = conn
                .query_row("SELECT v FROM meta WHERE k = 'zstd_dict'", [], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()
            {
                opts.dict_bytes = Some(dict_blob);
            }
            if let Ok(Some(lvl)) = conn
                .query_row("SELECT v FROM meta WHERE k = 'zstd_level'", [], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()
                && let Ok(s) = std::str::from_utf8(&lvl)
                && let Ok(n) = s.parse::<i32>()
            {
                opts.zstd_level = n;
            }
            if let Ok(Some(dm)) = conn
                .query_row("SELECT v FROM meta WHERE k = 'dict_max_bytes'", [], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()
                && let Ok(s) = std::str::from_utf8(&dm)
                && let Ok(n) = s.parse::<usize>()
            {
                opts.dict_max_bytes = n;
            }
        }

        let max_seq: i64 = conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
            .map_err(|e| format!("max_seq: {e}"))?;

        let mut has_meta_extra = if create {
            true
        } else {
            Self::table_has_column(&conn, "entries", "meta_extra")?
        };
        if !has_meta_extra && !opts.read_only {
            conn.execute_batch("ALTER TABLE entries ADD COLUMN meta_extra TEXT NOT NULL DEFAULT '';")
                .map_err(|e| format!("migrate add meta_extra: {e}"))?;
            has_meta_extra = true;
        }

        let codecs = ZstdCodecs::new(
            opts.zstd_level,
            opts.small_inline_cutoff,
            opts.dict_max_bytes,
            opts.dict_bytes.as_deref(),
        )
        .map_err(|e| format!("init zstd codecs: {e}"))?;

        let cached_rewrite_gen = Self::read_rewrite_gen(&conn);
        let cold_cache = ColdBlockCache::new(opts.cold_lru_bytes);
        Ok(Self {
            db_path: db_path.to_path_buf(),
            opts,
            journal_policy,
            quick_check_state,
            quick_check_thread,
            conn,
            codecs,
            max_seq,
            has_meta_extra,
            cached_rewrite_gen,
            id_to_seq: HashMap::new(),
            cold_cache,
        })
    }

    pub fn quick_check_status(&self) -> QuickCheckOutcome {
        QuickCheckOutcome::from_u8(self.quick_check_state.load(Ordering::Acquire))
    }

    pub fn wait_quick_check(&mut self) -> QuickCheckOutcome {
        if let Some(handle) = self.quick_check_thread.take() {
            let _ = handle.join();
        }
        self.quick_check_status()
    }

    pub fn quick_check_sync(&self, budget: Duration, force: bool) -> Result<QuickCheckOutcome, String> {
        let outcome = quick_check_budgeted(&self.conn, &self.db_path, budget, force)
            .map_err(|e| format!("quick_check: {e}"))?;
        self.quick_check_state.store(outcome as u8, Ordering::Release);
        if outcome == QuickCheckOutcome::Corrupted {
            backup_corrupt_db(&self.db_path);
        }
        Ok(outcome)
    }

    fn ensure_writable(&self) -> Result<(), String> {
        if self.opts.read_only {
            return Err("session store opened read-only".into());
        }
        if self.quick_check_status() == QuickCheckOutcome::Corrupted {
            return Err(format!(
                "session store {} marked corrupted by quick_check; writes blocked",
                self.db_path.display()
            ));
        }
        Ok(())
    }

    fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool, String> {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(|e| format!("pragma table_info({table}): {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("query table_info({table}): {e}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("next table_info({table}): {e}"))?
        {
            let name: String = row.get(1).map_err(|e| format!("col name: {e}"))?;
            if name == col {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn create_schema(conn: &Connection, opts: &StoreOptions) -> Result<(), String> {
        conn.execute_batch(
            "CREATE TABLE meta (
               k TEXT PRIMARY KEY,
               v BLOB NOT NULL
             ) STRICT;

             CREATE TABLE entries (
               seq          INTEGER PRIMARY KEY,
               id           TEXT    NOT NULL,
               parent_seq   INTEGER NOT NULL,
               type_code    INTEGER NOT NULL,
               role_code    INTEGER NOT NULL,
               flags        INTEGER NOT NULL,
               ts_ms        INTEGER NOT NULL,
               raw_len      INTEGER NOT NULL,
               storage_kind INTEGER NOT NULL,
               block_id     INTEGER NOT NULL DEFAULT 0,
               block_offset INTEGER NOT NULL DEFAULT 0,
               block_len    INTEGER NOT NULL DEFAULT 0,
               meta_extra   TEXT    NOT NULL DEFAULT ''
             ) STRICT;
             CREATE UNIQUE INDEX idx_entries_id         ON entries(id);
             CREATE INDEX        idx_entries_parent_seq ON entries(parent_seq);
             CREATE INDEX        idx_entries_compaction ON entries(seq) WHERE (flags & 2) != 0;

             CREATE TABLE hot_payloads (
               seq     INTEGER PRIMARY KEY,
               codec   INTEGER NOT NULL,
               raw_len INTEGER NOT NULL,
               body    BLOB    NOT NULL
             ) STRICT;

             CREATE TABLE cold_blocks (
               block_id    INTEGER PRIMARY KEY,
               start_seq   INTEGER NOT NULL,
               end_seq     INTEGER NOT NULL,
               entry_count INTEGER NOT NULL,
               raw_bytes   INTEGER NOT NULL,
               codec       INTEGER NOT NULL,
               body        BLOB    NOT NULL
             ) STRICT;

             CREATE TABLE attachments (
               sha256    BLOB    PRIMARY KEY,
               mime      TEXT    NOT NULL,
               raw_bytes INTEGER NOT NULL,
               codec     INTEGER NOT NULL,
               body      BLOB    NOT NULL
             ) STRICT;",
        )
        .map_err(|e| format!("create_schema: {e}"))?;

        conn.execute(
            "INSERT INTO meta(k, v) VALUES ('format_version', ?1), ('zstd_level', ?2),
             ('dict_max_bytes', ?3), ('sealed_through_seq', ?4)",
            params![
                b"1".as_slice(),
                opts.zstd_level.to_string().as_bytes(),
                opts.dict_max_bytes.to_string().as_bytes(),
                b"0".as_slice()
            ],
        )
        .map_err(|e| format!("seed meta: {e}"))?;

        if let Some(dict) = &opts.dict_bytes {
            conn.execute(
                "INSERT INTO meta(k, v) VALUES ('zstd_dict', ?1), ('zstd_dict_id', ?2)",
                params![dict.as_slice(), opts.dict_id.as_bytes()],
            )
            .map_err(|e| format!("seed dict meta: {e}"))?;
        }
        Ok(())
    }

    pub fn set_header(&mut self, raw_header_line: &[u8]) -> Result<(), String> {
        self.ensure_writable()?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO meta(k, v) VALUES ('session_header', ?1)",
                params![raw_header_line],
            )
            .map_err(|e| format!("set_header: {e}"))?;
        Ok(())
    }

    pub fn get_header(&self) -> Result<Option<Vec<u8>>, String> {
        self.conn
            .query_row("SELECT v FROM meta WHERE k = 'session_header'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| format!("get_header: {e}"))
    }

    fn read_meta_i64_on(conn: &Connection, key: &str) -> Result<Option<i64>, String> {
        let raw: Option<Vec<u8>> = conn
            .query_row("SELECT v FROM meta WHERE k = ?1", params![key], |r| r.get(0))
            .optional()
            .map_err(|e| format!("read meta {key}: {e}"))?;
        Ok(raw.and_then(|b| std::str::from_utf8(&b).ok().and_then(|s| s.parse().ok())))
    }

    fn read_rewrite_gen(conn: &Connection) -> i64 {
        Self::read_meta_i64_on(conn, "rewrite_gen")
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    fn with_read_savepoint<T>(
        &mut self,
        name: &str,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        self.conn
            .execute_batch(&format!("SAVEPOINT {name}"))
            .map_err(|e| format!("savepoint {name}: {e}"))?;
        let res = f(self);
        let _ = self.conn.execute_batch(&format!("RELEASE SAVEPOINT {name}"));
        res
    }

    fn with_immediate_tx<T>(
        &mut self,
        label: &str,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("{label} begin: {e}"))?;
        match f(self) {
            Ok(v) => {
                self.conn
                    .execute_batch("COMMIT")
                    .map_err(|e| format!("{label} commit: {e}"))?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn rewrite_generation(&self) -> i64 {
        Self::read_rewrite_gen(&self.conn)
    }

    pub fn read_prefix_stats(
        &self,
        through_seq: i64,
    ) -> Result<(i64, i64, i64, Option<String>), String> {
        let rewrite_gen = self.rewrite_generation();
        if through_seq <= 0 {
            return Ok((rewrite_gen, 0, 0, None));
        }
        let (cnt, sum_len): (i64, i64) = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(raw_len), 0) FROM entries WHERE seq <= ?1",
                params![through_seq],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| format!("read_prefix_stats: {e}"))?;
        let last_id = self
            .read_entry_meta_by_seq(through_seq)?
            .map(|m| m.id);
        Ok((rewrite_gen, cnt, sum_len, last_id))
    }

    pub fn read_latest_entry_by_type(&mut self, type_code: i64) -> Result<Option<Vec<u8>>, String> {
        let seq: Option<i64> = self
            .conn
            .query_row(
                "SELECT seq FROM entries WHERE type_code = ?1 ORDER BY seq DESC LIMIT 1",
                params![type_code],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("read_latest_entry_by_type: {e}"))?;
        match seq {
            Some(s) => self.read_entry_by_seq(s, false),
            None => Ok(None),
        }
    }

    pub fn read_latest_branch_entry_by_type(
        &mut self,
        leaf_id: Option<&str>,
        type_code: i64,
    ) -> Result<Option<Vec<u8>>, String> {
        let leaf_seq: i64 = if let Some(lid) = leaf_id {
            match self.lookup_seq_by_id(lid)? {
                Some(s) => s,
                None => self
                    .conn
                    .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                    .map_err(|e| format!("branch chrome leaf_seq: {e}"))?,
            }
        } else {
            self.conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .map_err(|e| format!("branch chrome leaf_seq: {e}"))?
        };
        if leaf_seq == 0 {
            return Ok(None);
        }
        let max_steps = self.max_seq.max(leaf_seq).max(1) as usize + 1;
        let mut cur = leaf_seq;
        let mut steps = 0usize;
        while cur > 0 && steps < max_steps {
            let row: Option<(i64, i64)> = {
                let mut stmt = self
                    .conn
                    .prepare_cached("SELECT parent_seq, type_code FROM entries WHERE seq = ?1")
                    .map_err(|e| format!("prepare branch type walk: {e}"))?;
                stmt.query_row(params![cur], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(|e| format!("branch type walk seq={cur}: {e}"))?
            };
            let Some((parent_seq, row_type)) = row else {
                break;
            };
            if row_type == type_code {
                return self.read_entry_by_seq(cur, false);
            }
            if parent_seq == cur {
                break;
            }
            cur = parent_seq;
            steps += 1;
        }
        Ok(None)
    }

    pub fn count_children_for_seqs(&self, seqs: &[i64]) -> Result<HashMap<i64, u32>, String> {
        let mut counts = HashMap::with_capacity(seqs.len());
        if seqs.is_empty() {
            return Ok(counts);
        }
        for chunk in seqs.chunks(250) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT parent_seq, COUNT(*) FROM entries WHERE parent_seq IN ({placeholders}) GROUP BY parent_seq"
            );
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| format!("prepare count_children: {e}"))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(|e| format!("query count_children: {e}"))?;
            for row in rows {
                let (pseq, cnt) = row.map_err(|e| format!("count_children row: {e}"))?;
                counts.insert(pseq, cnt.clamp(0, u32::MAX as i64) as u32);
            }
        }
        Ok(counts)
    }

    pub fn read_entry_labels(&mut self) -> Result<HashMap<String, String>, String> {
        let mut labels = HashMap::new();
        let label_rows: Vec<(i64, String)> = if self.has_meta_extra {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT seq, meta_extra FROM entries WHERE type_code = ?1 ORDER BY seq ASC",
                )
                .map_err(|e| format!("prepare read_entry_labels: {e}"))?;
            let rows = stmt
                .query_map(params![ETYPE_LABEL], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| format!("query read_entry_labels: {e}"))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| format!("label row: {e}"))?);
            }
            out
        } else {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT seq FROM entries WHERE type_code = ?1 ORDER BY seq ASC")
                .map_err(|e| format!("prepare read_entry_labels legacy: {e}"))?;
            let rows = stmt
                .query_map(params![ETYPE_LABEL], |r| r.get::<_, i64>(0))
                .map_err(|e| format!("query read_entry_labels legacy: {e}"))?;
            let mut out = Vec::new();
            for row in rows {
                out.push((row.map_err(|e| format!("label seq: {e}"))?, String::new()));
            }
            out
        };
        for (seq, extra) in label_rows {
            let parsed: Option<serde_json::Value> = if !extra.is_empty() {
                serde_json::from_str(&extra).ok()
            } else {
                self.read_entry_by_seq(seq, false)?
                    .and_then(|raw| serde_json::from_slice(&raw).ok())
            };
            let Some(val) = parsed else {
                continue;
            };
            let Some(target_id) = val.get("targetId").and_then(|v| v.as_str()) else {
                continue;
            };
            if target_id.is_empty() {
                continue;
            }
            match val.get("label").and_then(|v| v.as_str()) {
                Some(text) if !text.is_empty() => {
                    labels.insert(target_id.to_string(), text.to_string());
                }
                _ => {
                    labels.remove(target_id);
                }
            }
        }
        Ok(labels)
    }

    pub fn read_tree_window_for_leaf(
        &mut self,
        leaf_id: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<EntryRowMeta>, HashMap<i64, u32>), String> {
        let cap = limit.clamp(1, 512);
        let leaf_seq: i64 = if let Some(lid) = leaf_id {
            match self.lookup_seq_by_id(lid)? {
                Some(s) => s,
                None => self
                    .conn
                    .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                    .map_err(|e| format!("tree leaf_seq: {e}"))?,
            }
        } else {
            self.conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .map_err(|e| format!("tree leaf_seq: {e}"))?
        };
        if leaf_seq == 0 {
            return Ok((Vec::new(), HashMap::new()));
        }
        let max_steps = self.max_seq.max(leaf_seq).max(1) as usize + 1;
        let mut branch = Vec::with_capacity(cap.min(max_steps));
        let mut cur = leaf_seq;
        let mut steps = 0usize;
        while cur > 0 && steps < max_steps {
            let Some(meta) = self.read_entry_meta_by_seq(cur)? else {
                break;
            };
            let parent = meta.parent_seq;
            branch.push(meta);
            if parent == cur {
                break;
            }
            cur = parent;
            steps += 1;
        }
        branch.reverse();
        let branch_seqs: Vec<i64> = branch.iter().map(|r| r.seq).collect();
        let branch_set: std::collections::HashSet<i64> = branch_seqs.iter().copied().collect();
        let mut counts = self.count_children_for_seqs(&branch_seqs)?;
        let labels = self.read_entry_labels().unwrap_or_default();
        let tail_budget = branch.len().min(cap.saturating_mul(7) / 10).max(1);
        let keep_branch_start = branch.len().saturating_sub(tail_budget);
        let mut kept_indices = vec![false; branch.len()];
        let mut core_count = 0usize;
        let mut try_keep = |idx: usize| -> bool {
            if core_count >= cap || kept_indices[idx] {
                return core_count < cap;
            }
            kept_indices[idx] = true;
            core_count += 1;
            core_count < cap
        };
        for idx in (keep_branch_start..branch.len()).rev() {
            if !try_keep(idx) {
                break;
            }
        }
        if !branch.is_empty() {
            let _ = try_keep(0);
        }
        for idx in (0..keep_branch_start).rev() {
            let is_bp = counts.get(&branch[idx].seq).copied().unwrap_or(0) > 1;
            if (is_bp || labels.contains_key(&branch[idx].id)) && !try_keep(idx) {
                break;
            }
        }
        let mut side_budget = cap.saturating_sub(core_count);
        let mut side_by_parent: HashMap<i64, Vec<EntryRowMeta>> = HashMap::new();
        let mut side_seqs = Vec::new();
        if side_budget > 0 {
            for idx in (0..branch.len()).rev() {
                if side_budget == 0 {
                    break;
                }
                if !kept_indices[idx] {
                    continue;
                }
                let seq = branch[idx].seq;
                if counts.get(&seq).copied().unwrap_or(0) <= 1 {
                    continue;
                }
                let children = self.read_children_page(seq, 0, side_budget.saturating_add(1))?;
                let mut added = Vec::new();
                for child in children {
                    if side_budget == 0 {
                        break;
                    }
                    if !branch_set.contains(&child.seq) {
                        side_seqs.push(child.seq);
                        added.push(child);
                        side_budget -= 1;
                    }
                }
                if !added.is_empty() {
                    side_by_parent.insert(seq, added);
                }
            }
        }
        let mut out = Vec::with_capacity(cap);
        for (idx, row) in branch.into_iter().enumerate() {
            if !kept_indices[idx] {
                continue;
            }
            let seq = row.seq;
            out.push(row);
            if let Some(children) = side_by_parent.remove(&seq) {
                out.extend(children);
            }
        }
        if !side_seqs.is_empty() {
            counts.extend(self.count_children_for_seqs(&side_seqs)?);
        }
        Ok((out, counts))
    }

    pub fn read_summary(&self) -> Result<SessionSummary, String> {
        let header_line = self
            .get_header()?
            .and_then(|b| String::from_utf8(b).ok());
        let (entry_count, max_seq, first_ts_ms, last_ts_ms): (i64, i64, i64, i64) = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(seq), 0), COALESCE(MIN(ts_ms), 0),
                        COALESCE(MAX(ts_ms), 0)
                 FROM entries",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|e| format!("summary counts: {e}"))?;
        let message_count: i64 = self
            .conn
            .query_row(
                &format!("SELECT COUNT(*) FROM entries WHERE type_code = {ETYPE_MESSAGE}"),
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("summary messages: {e}"))?;
        let visible_count: i64 = self
            .conn
            .query_row(
                &format!("SELECT COUNT(*) FROM entries WHERE (flags & {FLAG_CHAT_VISIBLE}) != 0"),
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("summary visible: {e}"))?;
        let first_user_seq: Option<i64> = self
            .conn
            .query_row(
                "SELECT seq FROM entries WHERE type_code = 1 AND role_code = 1 ORDER BY seq ASC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("summary first user: {e}"))?;
        let last_session_info_seq: Option<i64> = self
            .conn
            .query_row(
                "SELECT seq FROM entries WHERE type_code = 11 ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("summary session_info: {e}"))?;
        let has_compaction: bool = self
            .conn
            .query_row(
                &format!(
                    "SELECT 1 FROM entries WHERE (flags & {FLAG_IS_COMPACTION}) != 0 LIMIT 1"
                ),
                [],
                |_| Ok(true),
            )
            .optional()
            .map_err(|e| format!("summary compaction: {e}"))?
            .unwrap_or(false);
        Ok(SessionSummary {
            header_line,
            entry_count,
            message_count,
            visible_count,
            max_seq,
            last_ts_ms,
            first_ts_ms,
            first_user_seq,
            last_session_info_seq,
            has_compaction,
        })
    }

    fn sync_rewrite_gen(&mut self) {
        let cur = self.rewrite_generation();
        if cur != self.cached_rewrite_gen {
            self.id_to_seq.clear();
            self.cold_cache = ColdBlockCache::new(self.opts.cold_lru_bytes);
            self.cached_rewrite_gen = cur;
        }
    }

    fn resolve_parent_seq(&mut self, parent_id: Option<&str>) -> Result<i64, String> {
        let Some(pid) = parent_id else {
            return Ok(0);
        };
        self.sync_rewrite_gen();
        if let Some(&s) = self.id_to_seq.get(pid) {
            return Ok(s);
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT seq FROM entries WHERE id = ?1")
            .map_err(|e| format!("prepare lookup id: {e}"))?;
        let found: Option<i64> = stmt
            .query_row(params![pid], |r| r.get(0))
            .optional()
            .map_err(|e| format!("lookup parent_id: {e}"))?;
        if let Some(s) = found {
            self.id_to_seq.insert(pid.to_string(), s);
            Ok(s)
        } else {
            Ok(0)
        }
    }

    fn prepare_entry_write(
        &mut self,
        raw_line: &[u8],
        seq_index: usize,
    ) -> Result<Option<PreparedEntryWrite>, String> {
        let Some(mut meta) = parse_entry_meta(raw_line, seq_index) else {
            return Ok(None);
        };
        if meta.is_header {
            return Ok(Some(PreparedEntryWrite {
                meta,
                attachments: Vec::new(),
                codec: 0,
                stored_raw_len: raw_line.len(),
                compressed: raw_line.to_vec(),
            }));
        }

        let (payload_to_store, attachments) = if self.opts.strip_base64 {
            if let Some((rewritten, atts)) =
                strip_base64_attachments(raw_line, self.opts.zstd_level)
            {
                meta.flags |= FLAG_HAS_ATTACHMENT;
                (std::borrow::Cow::Owned(rewritten), atts)
            } else {
                (std::borrow::Cow::Borrowed(raw_line), Vec::new())
            }
        } else {
            (std::borrow::Cow::Borrowed(raw_line), Vec::new())
        };

        let stored_raw_len = payload_to_store.len();
        let (codec, compressed) = self
            .codecs
            .compress_hot(&payload_to_store)
            .map_err(|e| format!("compress_hot: {e}"))?;
        Ok(Some(PreparedEntryWrite {
            meta,
            attachments,
            codec,
            stored_raw_len,
            compressed,
        }))
    }

    fn insert_prepared_entry(
        conn: &Connection,
        seq: i64,
        parent_seq: i64,
        raw_len: usize,
        item: &PreparedEntryWrite,
        mut import_stats: Option<&mut ImportStats>,
    ) -> Result<(), String> {
        if !item.attachments.is_empty() {
            let mut astmt = conn
                .prepare_cached(
                    "INSERT OR IGNORE INTO attachments(sha256, mime, raw_bytes, codec, body)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| format!("prepare insert attachment: {e}"))?;
            for att in &item.attachments {
                let changed = astmt
                    .execute(params![
                        att.sha256.as_slice(),
                        &att.mime,
                        att.raw_bytes as i64,
                        att.codec,
                        att.body.as_slice()
                    ])
                    .map_err(|e| format!("insert attachment: {e}"))?;
                if let Some(stats) = import_stats.as_deref_mut() {
                    if changed > 0 {
                        stats.attachments_stored += 1;
                    } else {
                        stats.attachments_dedup_hits += 1;
                    }
                    let b64_approx = att.raw_bytes.div_ceil(3) * 4;
                    stats.base64_raw_bytes_saved += b64_approx.saturating_sub(att.body.len());
                }
            }
        }
        let mut estmt = conn
            .prepare_cached(
                "INSERT INTO entries(seq, id, parent_seq, type_code, role_code, flags, ts_ms,
                                     raw_len, storage_kind, block_id, block_offset, block_len,
                                     meta_extra)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 0, 0, 0, ?9)",
            )
            .map_err(|e| format!("prepare insert entry: {e}"))?;
        estmt
            .execute(params![
                seq,
                &item.meta.id,
                parent_seq,
                item.meta.type_code,
                item.meta.role_code,
                item.meta.flags,
                item.meta.ts_ms,
                raw_len as i64,
                &item.meta.meta_extra
            ])
            .map_err(|e| format!("insert entry: {e}"))?;
        let mut pstmt = conn
            .prepare_cached(
                "INSERT INTO hot_payloads(seq, codec, raw_len, body) VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| format!("prepare insert hot_payload: {e}"))?;
        pstmt
            .execute(params![
                seq,
                item.codec,
                item.stored_raw_len as i64,
                item.compressed.as_slice()
            ])
            .map_err(|e| format!("insert hot_payload: {e}"))?;
        Ok(())
    }

    pub fn append_raw_line(&mut self, raw_line: &[u8]) -> Result<Option<i64>, String> {
        self.ensure_writable()?;
        let seq_index = self.max_seq.max(0) as usize;
        let Some(item) = self.prepare_entry_write(raw_line, seq_index)? else {
            return Ok(None);
        };
        if item.meta.is_header {
            self.set_header(raw_line)?;
            return Ok(None);
        }

        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin immediate: {e}"))?;
        let write_res: Result<i64, String> = (|| {
            let db_max_seq: i64 = self
                .conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .map_err(|e| format!("read max_seq: {e}"))?;
            self.max_seq = db_max_seq;
            let parent_seq = self.resolve_parent_seq(item.meta.parent_id.as_deref())?;
            let seq = db_max_seq + 1;
            Self::insert_prepared_entry(&self.conn, seq, parent_seq, raw_line.len(), &item, None)?;
            Ok(seq)
        })();

        match write_res {
            Ok(seq) => {
                self.conn
                    .execute_batch("COMMIT")
                    .map_err(|e| format!("commit: {e}"))?;
                self.max_seq = seq;
                if !item.meta.id.is_empty() {
                    self.id_to_seq.insert(item.meta.id, seq);
                }
                Ok(Some(seq))
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                self.max_seq = self
                    .conn
                    .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                    .unwrap_or(self.max_seq);
                self.id_to_seq.clear();
                Err(e)
            }
        }
    }

    pub fn append_raw_lines_batch(&mut self, raw_lines: &[&[u8]]) -> Result<Vec<i64>, String> {
        self.ensure_writable()?;
        if raw_lines.is_empty() {
            return Ok(Vec::new());
        }
        let mut prepared = Vec::with_capacity(raw_lines.len());
        let mut next_seq_index = self.max_seq.max(0) as usize;
        for &line in raw_lines {
            let Some(item) = self.prepare_entry_write(line, next_seq_index)? else {
                continue;
            };
            if !item.meta.is_header {
                next_seq_index = next_seq_index.saturating_add(1);
            }
            prepared.push((line, item));
        }

        let mut seqs = Vec::with_capacity(prepared.len());
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin batch: {e}"))?;
        let res: Result<(), String> = (|| {
            let db_max_seq: i64 = self
                .conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .map_err(|e| format!("batch read max_seq: {e}"))?;
            self.max_seq = db_max_seq;
            for (raw_line, item) in prepared {
                if item.meta.is_header {
                    self.conn
                        .execute(
                            "INSERT OR REPLACE INTO meta(k, v) VALUES ('session_header', ?1)",
                            params![raw_line],
                        )
                        .map_err(|e| format!("batch set_header: {e}"))?;
                    continue;
                }
                let parent_seq = self.resolve_parent_seq(item.meta.parent_id.as_deref())?;
                let seq = self.max_seq + 1;
                Self::insert_prepared_entry(
                    &self.conn,
                    seq,
                    parent_seq,
                    raw_line.len(),
                    &item,
                    None,
                )?;
                self.max_seq = seq;
                if !item.meta.id.is_empty() {
                    self.id_to_seq.insert(item.meta.id, seq);
                }
                seqs.push(seq);
            }
            Ok(())
        })();

        match res {
            Ok(()) => {
                self.conn
                    .execute_batch("COMMIT")
                    .map_err(|e| format!("commit batch: {e}"))?;
                Ok(seqs)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                self.max_seq = self
                    .conn
                    .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                    .unwrap_or(0);
                self.id_to_seq.clear();
                Err(e)
            }
        }
    }

    pub fn rewrite_all(&mut self, header_line: &[u8], raw_lines: &[&[u8]]) -> Result<Vec<i64>, String> {
        self.ensure_writable()?;
        let mut prepared = Vec::with_capacity(raw_lines.len());
        let mut next_seq_index = 0usize;
        for &line in raw_lines {
            let Some(item) = self.prepare_entry_write(line, next_seq_index)? else {
                continue;
            };
            if !item.meta.is_header {
                next_seq_index = next_seq_index.saturating_add(1);
            }
            prepared.push((line, item));
        }

        let prev_max_seq = self.max_seq;
        let mut new_id_to_seq: HashMap<String, i64> = HashMap::with_capacity(prepared.len());
        let mut new_max_seq = 0i64;
        let mut seqs = Vec::with_capacity(prepared.len());

        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("rewrite begin: {e}"))?;
        let res: Result<i64, String> = (|| {
            let next_gen = self.rewrite_generation().saturating_add(1);
            self.conn
                .execute_batch(
                    "DELETE FROM entries;
                     DELETE FROM hot_payloads;
                     DELETE FROM cold_blocks;
                     DELETE FROM attachments;
                     INSERT OR REPLACE INTO meta(k, v) VALUES ('sealed_through_seq', X'30');",
                )
                .map_err(|e| format!("rewrite reset: {e}"))?;
            self.conn
                .execute(
                    "INSERT OR REPLACE INTO meta(k, v) VALUES ('rewrite_gen', ?1)",
                    params![next_gen.to_string().as_bytes()],
                )
                .map_err(|e| format!("rewrite gen: {e}"))?;
            if !header_line.is_empty() {
                self.conn
                    .execute(
                        "INSERT OR REPLACE INTO meta(k, v) VALUES ('session_header', ?1)",
                        params![header_line],
                    )
                    .map_err(|e| format!("rewrite set_header: {e}"))?;
            }
            for (raw_line, item) in prepared {
                if item.meta.is_header {
                    self.conn
                        .execute(
                            "INSERT OR REPLACE INTO meta(k, v) VALUES ('session_header', ?1)",
                            params![raw_line],
                        )
                        .map_err(|e| format!("rewrite inline header: {e}"))?;
                    continue;
                }
                let parent_seq = item
                    .meta
                    .parent_id
                    .as_deref()
                    .and_then(|pid| new_id_to_seq.get(pid).copied())
                    .unwrap_or(0);
                let seq = new_max_seq + 1;
                Self::insert_prepared_entry(
                    &self.conn,
                    seq,
                    parent_seq,
                    raw_line.len(),
                    &item,
                    None,
                )?;
                new_max_seq = seq;
                if !item.meta.id.is_empty() {
                    new_id_to_seq.insert(item.meta.id, seq);
                }
                seqs.push(seq);
            }
            Ok(next_gen)
        })();

        match res {
            Ok(next_gen) => {
                self.conn
                    .execute_batch("COMMIT")
                    .map_err(|e| format!("rewrite commit: {e}"))?;
                self.max_seq = new_max_seq;
                self.cached_rewrite_gen = next_gen;
                self.id_to_seq = new_id_to_seq;
                self.cold_cache = ColdBlockCache::new(self.opts.cold_lru_bytes);
                let _ = self.incremental_vacuum(0);
                Ok(seqs)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                self.max_seq = prev_max_seq;
                Err(e)
            }
        }
    }

    pub fn import_from_jsonl(
        &mut self,
        jsonl_path: &Path,
        _batch_size: usize,
    ) -> Result<ImportStats, String> {
        self.ensure_writable()?;
        let file = File::open(jsonl_path)
            .map_err(|e| format!("open {}: {e}", jsonl_path.display()))?;
        let mut reader = BufReader::with_capacity(4 * 1024 * 1024, file);
        let mut line_buf = Vec::with_capacity(8192);
        let mut stats = ImportStats::default();
        let mut header_saved = false;
        let mut in_tx = false;

        let import_res: Result<(), String> = (|| {
            loop {
                line_buf.clear();
                let n = reader
                    .read_until(b'\n', &mut line_buf)
                    .map_err(|e| format!("read_until: {e}"))?;
                if n == 0 {
                    break;
                }
                while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
                    line_buf.pop();
                }
                if line_buf.is_empty() || line_buf.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }

                if !in_tx {
                    self.conn
                        .execute_batch("BEGIN IMMEDIATE")
                        .map_err(|e| format!("begin import: {e}"))?;
                    in_tx = true;
                    let db_max: i64 = self
                        .conn
                        .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                        .map_err(|e| format!("import db_max: {e}"))?;
                    if db_max != self.max_seq {
                        self.max_seq = db_max;
                        self.id_to_seq.clear();
                    }
                }

                let seq_index = self.max_seq.max(0) as usize;
                let Some(item) = self.prepare_entry_write(&line_buf, seq_index)? else {
                    stats.skipped_lines += 1;
                    continue;
                };

                if item.meta.is_header {
                    if !header_saved {
                        self.conn
                            .execute(
                                "INSERT OR REPLACE INTO meta(k, v) VALUES ('session_header', ?1)",
                                params![line_buf.as_slice()],
                            )
                            .map_err(|e| format!("import header: {e}"))?;
                        header_saved = true;
                    }
                    continue;
                }

                let parent_seq = self.resolve_parent_seq(item.meta.parent_id.as_deref())?;
                let seq = self.max_seq + 1;
                Self::insert_prepared_entry(
                    &self.conn,
                    seq,
                    parent_seq,
                    line_buf.len(),
                    &item,
                    Some(&mut stats),
                )?;

                self.max_seq = seq;
                if !item.meta.id.is_empty() {
                    self.id_to_seq.insert(item.meta.id, seq);
                }
                stats.count += 1;
            }

            if in_tx {
                self.conn
                    .execute_batch("COMMIT")
                    .map_err(|e| format!("commit import: {e}"))?;
                in_tx = false;
            }
            Ok(())
        })();
        if let Err(err) = import_res {
            if in_tx {
                let _ = self.conn.execute_batch("ROLLBACK");
            }
            self.id_to_seq.clear();
            self.max_seq = self
                .conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .unwrap_or(0);
            return Err(err);
        }
        self.checkpoint("TRUNCATE")?;
        Ok(stats)
    }

    pub fn dump_jsonl_to_writer<W: Write>(&mut self, writer: &mut W) -> Result<usize, String> {
        let mut lines_written = 0usize;
        if let Some(header) = self.get_header()? {
            writer
                .write_all(&header)
                .map_err(|e| format!("write header: {e}"))?;
            writer
                .write_all(b"\n")
                .map_err(|e| format!("write header nl: {e}"))?;
            lines_written += 1;
        }
        let max_seq: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
            .map_err(|e| format!("dump max_seq: {e}"))?;
        for seq in 1..=max_seq {
            if let Some(line) = self.read_entry_by_seq(seq, true)? {
                writer
                    .write_all(&line)
                    .map_err(|e| format!("write seq={seq}: {e}"))?;
                writer
                    .write_all(b"\n")
                    .map_err(|e| format!("write nl seq={seq}: {e}"))?;
                lines_written += 1;
            }
        }
        writer.flush().map_err(|e| format!("flush dump: {e}"))?;
        Ok(lines_written)
    }

    pub fn export_to_jsonl(&mut self, out_path: &Path) -> Result<usize, String> {
        if same_or_sqlite_sidecar(&self.db_path, out_path) {
            return Err(format!(
                "refusing to export JSONL over source SQLite database or sidecar: {}",
                out_path.display()
            ));
        }
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all: {e}"))?;
        }
        let (tmp_path, file) = create_private_temp_file(out_path, "jsonl")?;
        let write_res = {
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            self.dump_jsonl_to_writer(&mut writer)
        };
        let count = match write_res {
            Ok(n) => n,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
        };
        fs::rename(&tmp_path, out_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("rename export: {e}")
        })?;
        Ok(count)
    }

    pub fn migrate_jsonl_to_sqlite(
        jsonl_path: &Path,
        db_path: &Path,
        sync_mode: SyncMode,
        keep_backup: bool,
    ) -> Result<MigrateStats, String> {
        if is_sqlite_file(jsonl_path) {
            return Err(format!(
                "refusing to migrate SQLite file as JSONL source: {}",
                jsonl_path.display()
            ));
        }
        if same_existing_file(jsonl_path, db_path) {
            return Err(format!(
                "refusing to migrate source onto itself: {}",
                jsonl_path.display()
            ));
        }
        let source_bytes = fs::metadata(jsonl_path)
            .map_err(|e| format!("stat {}: {e}", jsonl_path.display()))?
            .len();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let nonce = EXPORT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base_name = db_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session.db");
        let tmp_db = db_path.with_file_name(format!(
            ".{base_name}.tmp-{}-{nanos}-{nonce}",
            std::process::id()
        ));
        let build_res: Result<(ImportStats, SealStats), String> = (|| {
            let opts = StoreOptions {
                sync_mode,
                ..Default::default()
            };
            let mut store = Self::open_or_create(&tmp_db, opts, true)?;
            let import = store.import_from_jsonl(jsonl_path, 2000)?;
            let mut total_seal = SealStats::default();
            loop {
                let step = store.seal_cold_blocks(64, false)?;
                total_seal.blocks_created += step.blocks_created;
                total_seal.entries_sealed += step.entries_sealed;
                total_seal.raw_bytes_sealed += step.raw_bytes_sealed;
                total_seal.compressed_bytes_sealed += step.compressed_bytes_sealed;
                total_seal.skipped_oversized += step.skipped_oversized;
                total_seal.sealed_through_seq = step.sealed_through_seq;
                if step.blocks_created == 0 {
                    break;
                }
            }
            store.incremental_vacuum(0)?;
            store.checkpoint("TRUNCATE")?;
            drop(store);
            Ok((import, total_seal))
        })();
        let (import, total_seal) = match build_res {
            Ok(pair) => pair,
            Err(e) => {
                let _ = fs::remove_file(&tmp_db);
                remove_sqlite_sidecars(&tmp_db);
                return Err(e);
            }
        };
        remove_sqlite_sidecars(&tmp_db);
        fs::rename(&tmp_db, db_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_db);
            remove_sqlite_sidecars(&tmp_db);
            format!("rename migrated db: {e}")
        })?;
        remove_sqlite_sidecars(db_path);
        let _ = restrict_db_permissions(db_path, false);
        let target_bytes = fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
        let backup_preserved = keep_backup || import.skipped_lines > 0;
        if !backup_preserved {
            let _ = fs::remove_file(jsonl_path);
        }
        Ok(MigrateStats {
            import,
            seal: total_seal,
            source_bytes,
            target_bytes,
            backup_preserved,
        })
    }

    pub fn seal_cold_blocks(
        &mut self,
        max_blocks: usize,
        ignore_compaction_bound: bool,
    ) -> Result<SealStats, String> {
        self.ensure_writable()?;
        let max_seq: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
            .map_err(|e| format!("seal max_seq: {e}"))?;
        let tail_bound = max_seq.saturating_sub(self.opts.hot_tail_keep);
        if tail_bound <= 0 {
            return Ok(SealStats::default());
        }
        let watermark = if ignore_compaction_bound {
            tail_bound
        } else {
            let last_comp: Option<i64> = self
                .conn
                .query_row(
                    &format!(
                        "SELECT seq FROM entries WHERE (flags & {FLAG_IS_COMPACTION}) != 0
                         ORDER BY seq DESC LIMIT 1"
                    ),
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("seal last_comp: {e}"))?;
            match last_comp {
                Some(c) => c.min(tail_bound),
                None => tail_bound,
            }
        };

        let sealed_through = self.read_meta_i64("sealed_through_seq")?.unwrap_or(0);

        if watermark <= sealed_through {
            return Ok(SealStats {
                sealed_through_seq: sealed_through,
                ..Default::default()
            });
        }

        let start_rewrite_gen = self.rewrite_generation();
        let fetch_limit = (max_blocks * self.opts.cold_max_rows * 2).max(256) as i64;
        let candidates: Vec<(i64, i64, usize, Vec<u8>)> = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT e.seq, p.codec, p.raw_len, p.body
                     FROM entries e JOIN hot_payloads p ON p.seq = e.seq
                     WHERE e.seq > ?1 AND e.seq <= ?2 AND e.storage_kind = 0
                     ORDER BY e.seq ASC
                     LIMIT ?3",
                )
                .map_err(|e| format!("prepare seal scan: {e}"))?;
            let rows = stmt
                .query_map(params![sealed_through, watermark, fetch_limit], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                })
                .map_err(|e| format!("query seal scan: {e}"))?;
            let mut v = Vec::new();
            for row in rows {
                let (seq, codec, raw_len_i64, body) =
                    row.map_err(|e| format!("seal row: {e}"))?;
                let raw_len = checked_decompress_len(raw_len_i64, "hot raw_len")?;
                v.push((seq, codec, raw_len, body));
            }
            v
        };

        if candidates.is_empty() {
            return Ok(SealStats {
                sealed_through_seq: watermark,
                ..Default::default()
            });
        }

        struct PreparedBlock {
            start_seq: i64,
            end_seq: i64,
            entries: Vec<(i64, i64, i64)>,
            raw_bytes: usize,
            compressed: Vec<u8>,
        }

        let mut prepared_blocks: Vec<PreparedBlock> = Vec::new();
        let mut cur_buf: Vec<u8> = Vec::with_capacity(self.opts.cold_max_raw_bytes + 4096);
        let mut cur_entries: Vec<(i64, i64, i64)> = Vec::new();
        let mut skipped_oversized = 0usize;
        let mut new_sealed_through = sealed_through;

        let flush_block = |buf: &mut Vec<u8>,
                           ents: &mut Vec<(i64, i64, i64)>,
                           out: &mut Vec<PreparedBlock>,
                           cold_level: i32|
         -> Result<(), String> {
            if ents.is_empty() {
                return Ok(());
            }
            let compressed = ZstdCodecs::compress_cold_block(buf, cold_level)
                .map_err(|e| format!("compress_cold_block: {e}"))?;
            let start_seq = ents.first().unwrap().0;
            let end_seq = ents.last().unwrap().0;
            out.push(PreparedBlock {
                start_seq,
                end_seq,
                entries: std::mem::take(ents),
                raw_bytes: buf.len(),
                compressed,
            });
            buf.clear();
            Ok(())
        };

        for (seq, codec, raw_len, body) in candidates {
            if prepared_blocks.len() >= max_blocks {
                break;
            }
            if raw_len >= self.opts.cold_skip_raw_bytes {
                skipped_oversized += 1;
                if cur_entries.is_empty() {
                    new_sealed_through = seq;
                }
                continue;
            }
            let raw = self
                .codecs
                .decompress(codec, &body, raw_len)
                .map_err(|e| format!("seal decompress seq={seq}: {e}"))?;

            let needed = 4 + raw.len();
            if !cur_entries.is_empty()
                && (cur_entries.len() >= self.opts.cold_max_rows
                    || cur_buf.len() + needed > self.opts.cold_max_raw_bytes)
            {
                flush_block(
                    &mut cur_buf,
                    &mut cur_entries,
                    &mut prepared_blocks,
                    self.opts.cold_level,
                )?;
                if prepared_blocks.len() >= max_blocks {
                    break;
                }
            }
            let frame_len = raw.len() as u32;
            cur_buf.extend_from_slice(&frame_len.to_le_bytes());
            let offset = cur_buf.len() as i64;
            cur_buf.extend_from_slice(&raw);
            cur_entries.push((seq, offset, raw.len() as i64));
            new_sealed_through = seq;
        }

        if prepared_blocks.len() < max_blocks && !cur_entries.is_empty() {
            flush_block(
                &mut cur_buf,
                &mut cur_entries,
                &mut prepared_blocks,
                self.opts.cold_level,
            )?;
        }

        let mut stats = SealStats {
            skipped_oversized,
            sealed_through_seq: new_sealed_through,
            ..Default::default()
        };

        if prepared_blocks.is_empty() && new_sealed_through <= sealed_through {
            return Ok(stats);
        }

        self.with_immediate_tx("seal", |this| {
            if this.rewrite_generation() != start_rewrite_gen {
                return Ok(());
            }
            if !prepared_blocks.is_empty() {
                let mut ins_block = this
                    .conn
                    .prepare_cached(
                        "INSERT INTO cold_blocks(start_seq, end_seq, entry_count, raw_bytes, codec, body)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .map_err(|e| format!("prepare ins cold_block: {e}"))?;
                let mut del_block = this
                    .conn
                    .prepare_cached("DELETE FROM cold_blocks WHERE block_id = ?1")
                    .map_err(|e| format!("prepare del cold_block: {e}"))?;
                let mut upd_entry = this
                    .conn
                    .prepare_cached(
                        "UPDATE entries SET storage_kind = 1, block_id = ?1, block_offset = ?2,
                                            block_len = ?3
                         WHERE seq = ?4 AND storage_kind = 0",
                    )
                    .map_err(|e| format!("prepare upd entry: {e}"))?;
                let mut del_hot = this
                    .conn
                    .prepare_cached("DELETE FROM hot_payloads WHERE seq = ?1")
                    .map_err(|e| format!("prepare del hot: {e}"))?;

                for blk in &prepared_blocks {
                    ins_block
                        .execute(params![
                            blk.start_seq,
                            blk.end_seq,
                            blk.entries.len() as i64,
                            blk.raw_bytes as i64,
                            CODEC_ZSTD,
                            blk.compressed.as_slice()
                        ])
                        .map_err(|e| format!("ins cold_block: {e}"))?;
                    let block_id = this.conn.last_insert_rowid();
                    let mut block_sealed = 0usize;
                    for &(seq, offset, len) in &blk.entries {
                        let changed = upd_entry
                            .execute(params![block_id, offset, len, seq])
                            .map_err(|e| format!("upd entry seq={seq}: {e}"))?;
                        if changed > 0 {
                            del_hot
                                .execute(params![seq])
                                .map_err(|e| format!("del hot seq={seq}: {e}"))?;
                            block_sealed += 1;
                        }
                    }
                    if block_sealed == 0 {
                        del_block
                            .execute(params![block_id])
                            .map_err(|e| format!("del orphan cold_block {block_id}: {e}"))?;
                    } else {
                        stats.entries_sealed += block_sealed;
                        stats.blocks_created += 1;
                        stats.raw_bytes_sealed += blk.raw_bytes;
                        stats.compressed_bytes_sealed += blk.compressed.len();
                    }
                }
            }

            let current_sealed = this.read_meta_i64("sealed_through_seq")?.unwrap_or(0);
            let target_sealed = current_sealed.max(new_sealed_through);
            this.conn
                .execute(
                    "INSERT OR REPLACE INTO meta(k, v) VALUES ('sealed_through_seq', ?1)",
                    params![target_sealed.to_string().as_bytes()],
                )
                .map_err(|e| format!("update sealed_through_seq: {e}"))?;
            Ok(())
        })?;

        if !prepared_blocks.is_empty() {
            let _ = self.incremental_vacuum(64);
        }
        Ok(stats)
    }

    fn read_meta_i64(&self, key: &str) -> Result<Option<i64>, String> {
        Self::read_meta_i64_on(&self.conn, key)
    }

    pub fn incremental_vacuum(&self, pages: u32) -> Result<(), String> {
        if self.opts.read_only {
            return Ok(());
        }
        let sql = if pages == 0 {
            "PRAGMA incremental_vacuum;".to_string()
        } else {
            format!("PRAGMA incremental_vacuum({pages});")
        };
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare incremental_vacuum: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("query incremental_vacuum: {e}"))?;
        while rows
            .next()
            .map_err(|e| format!("step incremental_vacuum: {e}"))?
            .is_some()
        {}
        Ok(())
    }

    pub fn wal_size_bytes(&self) -> u64 {
        let mut s = self.db_path.as_os_str().to_os_string();
        s.push("-wal");
        fs::metadata(Path::new(&s)).map(|m| m.len()).unwrap_or(0)
    }

    pub fn maybe_passive_checkpoint(
        &self,
        min_wal_bytes: u64,
    ) -> Result<Option<(i64, i64, i64)>, String> {
        if self.opts.read_only || self.journal_policy != JournalPolicy::Wal {
            return Ok(None);
        }
        if self.wal_size_bytes() < min_wal_bytes {
            return Ok(None);
        }
        self.checkpoint("PASSIVE").map(Some)
    }

    pub fn checkpoint(&self, mode: &str) -> Result<(i64, i64, i64), String> {
        if self.opts.read_only || self.journal_policy != JournalPolicy::Wal {
            return Ok((0, 0, 0));
        }
        let normalized = match mode.to_ascii_uppercase().as_str() {
            "PASSIVE" => "PASSIVE",
            "FULL" => "FULL",
            "RESTART" => "RESTART",
            "TRUNCATE" => "TRUNCATE",
            other => return Err(format!("invalid checkpoint mode: {other}")),
        };
        self.conn
            .query_row(&format!("PRAGMA wal_checkpoint({normalized})"), [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(|e| format!("wal_checkpoint({normalized}): {e}"))
    }

    pub fn read_attachment_raw(&mut self, sha256: &[u8; 32]) -> Result<Vec<u8>, String> {
        let (raw_bytes_i64, codec, body): (i64, i64, Vec<u8>) = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT raw_bytes, codec, body FROM attachments WHERE sha256 = ?1")
                .map_err(|e| format!("prepare read_attachment: {e}"))?;
            stmt.query_row(params![sha256.as_slice()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(|e| format!("read_attachment: {e}"))?
        };
        let raw_bytes = checked_decompress_len(raw_bytes_i64, "attachment raw_bytes")?;
        match codec {
            CODEC_ATTACH_RAW => Ok(body),
            CODEC_ATTACH_ZSTD => self
                .codecs
                .decompress(CODEC_ZSTD, &body, raw_bytes)
                .map_err(|e| format!("decompress attachment: {e}")),
            other => Err(format!("unknown attachment codec: {other}")),
        }
    }

    pub fn read_attachment_by_hex(&mut self, hex: &str) -> Result<Vec<u8>, String> {
        let digest = hex_decode_32(hex)?;
        self.read_attachment_raw(&digest)
    }

    fn load_cold_block(&mut self, block_id: i64) -> Result<Arc<Vec<u8>>, String> {
        self.sync_rewrite_gen();
        if let Some(hit) = self.cold_cache.get(block_id) {
            return Ok(hit);
        }
        let (raw_bytes_i64, body): (i64, Vec<u8>) = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT raw_bytes, body FROM cold_blocks WHERE block_id = ?1")
                .map_err(|e| format!("prepare load_cold_block: {e}"))?;
            stmt.query_row(params![block_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| format!("load_cold_block({block_id}): {e}"))?
        };
        let raw_bytes = checked_decompress_len(raw_bytes_i64, "cold_block raw_bytes")?;
        let decompressed = self
            .codecs
            .decompress_cold_block(&body, raw_bytes)
            .map_err(|e| format!("decompress_cold_block({block_id}): {e}"))?;
        let arc = Arc::new(decompressed);
        self.cold_cache.put(block_id, Arc::clone(&arc));
        Ok(arc)
    }

    fn row_to_entry_meta(r: &rusqlite::Row<'_>) -> rusqlite::Result<EntryRowMeta> {
        Ok(EntryRowMeta {
            seq: r.get(0)?,
            id: r.get(1)?,
            parent_seq: r.get(2)?,
            type_code: r.get(3)?,
            role_code: r.get(4)?,
            flags: r.get(5)?,
            ts_ms: r.get(6)?,
            raw_len: r.get(7)?,
            storage_kind: r.get(8)?,
        })
    }

    pub fn read_all_entry_rows(&self) -> Result<Vec<EntryRowMeta>, String> {
        self.read_entries_after(0)
    }

    pub fn read_all_entry_rows_with_extra(&self) -> Result<Vec<(EntryRowMeta, String)>, String> {
        if !self.has_meta_extra {
            return Ok(self
                .read_entries_after(0)?
                .into_iter()
                .map(|r| (r, String::new()))
                .collect());
        }
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT seq, id, parent_seq, type_code, role_code, flags, ts_ms, raw_len,
                        storage_kind, meta_extra
                 FROM entries ORDER BY seq ASC",
            )
            .map_err(|e| format!("prepare read_all_entry_rows_with_extra: {e}"))?;
        let rows = stmt
            .query_map([], |r| Ok((Self::row_to_entry_meta(r)?, r.get::<_, String>(9)?)))
            .map_err(|e| format!("query read_all_entry_rows_with_extra: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("entry row with extra: {e}"))?);
        }
        Ok(out)
    }

    pub fn read_entry_meta_extras(&mut self, seqs: &[i64]) -> Result<Vec<Option<String>>, String> {
        let mut out = Vec::with_capacity(seqs.len());
        for &seq in seqs {
            let extra = match self.read_entry_by_seq(seq, false)? {
                Some(raw) => extract_meta_extra(&raw),
                None => None,
            };
            out.push(extra);
        }
        Ok(out)
    }

    pub fn read_entries_after(&self, after_seq: i64) -> Result<Vec<EntryRowMeta>, String> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT seq, id, parent_seq, type_code, role_code, flags, ts_ms, raw_len, storage_kind
                 FROM entries WHERE seq > ?1 ORDER BY seq ASC",
            )
            .map_err(|e| format!("prepare read_entries_after: {e}"))?;
        let rows = stmt
            .query_map(params![after_seq], Self::row_to_entry_meta)
            .map_err(|e| format!("query read_entries_after: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("entry row: {e}"))?);
        }
        Ok(out)
    }

    pub fn read_usage_lines_after(&mut self, after_seq: i64) -> Result<UsageScanBatch, String> {
        self.with_read_savepoint("metis_read_usage", |this| {
            let header_line = this.get_header()?.and_then(|b| String::from_utf8(b).ok());
            let max_seq: i64 = this
                .conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .map_err(|e| format!("usage max_seq: {e}"))?;
            let seqs: Vec<i64> = {
                let mut stmt = this
                    .conn
                    .prepare_cached(&format!(
                        "SELECT seq FROM entries
                         WHERE seq > ?1 AND seq <= ?2 AND (
                           (type_code = {ETYPE_MESSAGE} AND role_code IN ({ROLE_ASSISTANT}, {ROLE_TOOL_RESULT}))
                           OR type_code IN ({ETYPE_USAGE}, {ETYPE_THINKING_LEVEL_CHANGE},
                                            {ETYPE_COMPACTION}, {ETYPE_CONTEXT_EDIT},
                                            {ETYPE_BRANCH_SUMMARY})
                         )
                         ORDER BY seq ASC"
                    ))
                    .map_err(|e| format!("prepare usage seqs: {e}"))?;
                let rows = stmt
                    .query_map(params![after_seq, max_seq], |r| r.get::<_, i64>(0))
                    .map_err(|e| format!("query usage seqs: {e}"))?;
                rows.map(|r| r.map_err(|e| format!("usage seq row: {e}")))
                    .collect::<Result<Vec<_>, _>>()?
            };
            let mut lines = Vec::with_capacity(seqs.len());
            for seq in seqs {
                if let Some(raw) = this.read_entry_by_seq_in_snapshot(seq, false)?
                    && let Ok(s) = String::from_utf8(raw)
                {
                    lines.push(s);
                }
            }
            Ok(UsageScanBatch {
                max_seq,
                rewrite_gen: this.rewrite_generation(),
                header_line,
                lines,
            })
        })
    }

    pub fn read_entry_meta_by_seq(&self, seq: i64) -> Result<Option<EntryRowMeta>, String> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT seq, id, parent_seq, type_code, role_code, flags, ts_ms, raw_len, storage_kind
                 FROM entries WHERE seq = ?1",
            )
            .map_err(|e| format!("prepare entry meta: {e}"))?;
        stmt.query_row(params![seq], |r| {
            Ok(EntryRowMeta {
                seq: r.get(0)?,
                id: r.get(1)?,
                parent_seq: r.get(2)?,
                type_code: r.get(3)?,
                role_code: r.get(4)?,
                flags: r.get(5)?,
                ts_ms: r.get(6)?,
                raw_len: r.get(7)?,
                storage_kind: r.get(8)?,
            })
        })
        .optional()
        .map_err(|e| format!("query entry meta: {e}"))
    }

    pub fn read_entry_by_seq(
        &mut self,
        seq: i64,
        restore_attachments: bool,
    ) -> Result<Option<Vec<u8>>, String> {
        self.with_read_savepoint("metis_read_entry", |this| {
            this.read_entry_by_seq_in_snapshot(seq, restore_attachments)
        })
    }

    fn read_entry_by_seq_in_snapshot(
        &mut self,
        seq: i64,
        restore_attachments: bool,
    ) -> Result<Option<Vec<u8>>, String> {
        let loc: Option<(i64, i64, i64, i64, i64)> = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT flags, storage_kind, block_id, block_offset, block_len
                     FROM entries WHERE seq = ?1",
                )
                .map_err(|e| format!("prepare entry loc: {e}"))?;
            stmt.query_row(params![seq], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()
            .map_err(|e| format!("query entry loc: {e}"))?
        };
        let Some((flags, storage_kind, block_id, block_offset, block_len)) = loc else {
            return Ok(None);
        };
        let stored_bytes = if storage_kind == STORAGE_HOT_SINGLE {
            let (codec, raw_len_i64, body): (i64, i64, Vec<u8>) = {
                let mut stmt = self
                    .conn
                    .prepare_cached("SELECT codec, raw_len, body FROM hot_payloads WHERE seq = ?1")
                    .map_err(|e| format!("prepare hot payload: {e}"))?;
                stmt.query_row(params![seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(|e| format!("query hot payload seq={seq}: {e}"))?
            };
            let raw_len = checked_decompress_len(raw_len_i64, "hot raw_len")?;
            self.codecs
                .decompress(codec, &body, raw_len)
                .map_err(|e| format!("decompress hot seq={seq}: {e}"))?
        } else {
            let block = self.load_cold_block(block_id)?;
            let off = usize::try_from(block_offset)
                .map_err(|_| format!("invalid cold block offset: seq={seq} offset={block_offset}"))?;
            let len = usize::try_from(block_len)
                .map_err(|_| format!("invalid cold block len: seq={seq} len={block_len}"))?;
            let end = off.checked_add(len).ok_or_else(|| {
                format!("cold block slice overflow: seq={seq} block={block_id} {off}+{len}")
            })?;
            if end > block.len() {
                return Err(format!(
                    "cold block slice out of bounds: seq={seq} block={block_id} {off}..{end} > {}",
                    block.len()
                ));
            }
            block[off..end].to_vec()
        };

        if restore_attachments && (flags & FLAG_HAS_ATTACHMENT) != 0 {
            let restored =
                restore_base64_attachments(&stored_bytes, |digest| self.read_attachment_raw(digest))?;
            Ok(Some(restored))
        } else {
            Ok(Some(stored_bytes))
        }
    }

    pub fn read_entries_by_seqs(
        &mut self,
        seqs: &[i64],
        restore_attachments: bool,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        self.with_read_savepoint("metis_read_entries", |this| {
            seqs.iter()
                .map(|&seq| this.read_entry_by_seq_in_snapshot(seq, restore_attachments))
                .collect()
        })
    }

    pub fn lookup_seq_by_id(&self, id: &str) -> Result<Option<i64>, String> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT seq FROM entries WHERE id = ?1")
            .map_err(|e| format!("prepare lookup_seq_by_id: {e}"))?;
        stmt.query_row(params![id], |r| r.get(0))
            .optional()
            .map_err(|e| format!("lookup_seq_by_id: {e}"))
    }

    pub fn read_entry_by_id(
        &mut self,
        id: &str,
        restore_attachments: bool,
    ) -> Result<Option<Vec<u8>>, String> {
        let Some(seq) = self.lookup_seq_by_id(id)? else {
            return Ok(None);
        };
        self.read_entry_by_seq(seq, restore_attachments)
    }

    pub fn read_tail_visible_with_seqs(
        &mut self,
        k: usize,
        before_seq: Option<i64>,
        restore_attachments: bool,
    ) -> Result<Vec<(i64, Vec<u8>)>, String> {
        let seqs: Vec<i64> = {
            let mut stmt = if before_seq.is_some() {
                self.conn
                    .prepare_cached(&format!(
                        "SELECT seq FROM entries
                         WHERE (flags & {FLAG_CHAT_VISIBLE}) != 0 AND seq < ?1
                         ORDER BY seq DESC LIMIT ?2"
                    ))
                    .map_err(|e| format!("prepare tail visible before: {e}"))?
            } else {
                self.conn
                    .prepare_cached(&format!(
                        "SELECT seq FROM entries
                         WHERE (flags & {FLAG_CHAT_VISIBLE}) != 0
                         ORDER BY seq DESC LIMIT ?1"
                    ))
                    .map_err(|e| format!("prepare tail visible: {e}"))?
            };
            let mut v = Vec::with_capacity(k);
            if let Some(before) = before_seq {
                let rows = stmt
                    .query_map(params![before, k as i64], |r| r.get::<_, i64>(0))
                    .map_err(|e| format!("query tail visible before: {e}"))?;
                for r in rows {
                    v.push(r.map_err(|e| format!("tail row: {e}"))?);
                }
            } else {
                let rows = stmt
                    .query_map(params![k as i64], |r| r.get::<_, i64>(0))
                    .map_err(|e| format!("query tail visible: {e}"))?;
                for r in rows {
                    v.push(r.map_err(|e| format!("tail row: {e}"))?);
                }
            }
            v
        };
        let mut out = Vec::with_capacity(seqs.len());
        for seq in seqs.into_iter().rev() {
            if let Some(bytes) = self.read_entry_by_seq(seq, restore_attachments)? {
                out.push((seq, bytes));
            }
        }
        Ok(out)
    }

    pub fn read_tail_visible(
        &mut self,
        k: usize,
        restore_attachments: bool,
    ) -> Result<Vec<Vec<u8>>, String> {
        let pairs = self.read_tail_visible_with_seqs(k, None, restore_attachments)?;
        Ok(pairs.into_iter().map(|(_, b)| b).collect())
    }

    pub fn read_compaction_aware_branch_meta(
        &mut self,
        leaf_id: Option<&str>,
    ) -> Result<Vec<EntryRowMeta>, String> {
        let leaf_seq: i64 = if let Some(lid) = leaf_id {
            match self.lookup_seq_by_id(lid)? {
                Some(s) => s,
                None => return Ok(Vec::new()),
            }
        } else {
            self.conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .map_err(|e| format!("branch leaf_seq: {e}"))?
        };
        if leaf_seq == 0 {
            return Ok(Vec::new());
        }
        let max_steps = self.max_seq.max(leaf_seq).max(1) as usize + 1;
        let mut after_comp = Vec::with_capacity(256);
        let mut cur = leaf_seq;
        let mut comp: Option<EntryRowMeta> = None;
        let mut steps = 0usize;
        while cur > 0 && steps < max_steps {
            let Some(meta) = self.read_entry_meta_by_seq(cur)? else {
                break;
            };
            if (meta.flags & FLAG_IS_COMPACTION) != 0 || meta.type_code == ETYPE_COMPACTION {
                comp = Some(meta);
                break;
            }
            let parent = meta.parent_seq;
            after_comp.push(meta);
            if parent == cur {
                break;
            }
            cur = parent;
            steps += 1;
        }
        after_comp.reverse();
        let Some(comp_meta) = comp else {
            return Ok(after_comp);
        };

        let first_kept_id = self
            .read_entry_by_seq(comp_meta.seq, false)?
            .and_then(|raw| parse_entry_meta(&raw, comp_meta.seq as usize))
            .and_then(|m| m.first_kept_entry_id);
        let mut kept = Vec::with_capacity(256);
        if let Some(fk_id) = first_kept_id
            && let Some(first_kept_seq) = self.lookup_seq_by_id(&fk_id)?
            && first_kept_seq != comp_meta.seq
        {
            let mut walk = comp_meta.parent_seq;
            let mut found = false;
            while walk > 0 && steps < max_steps {
                let Some(meta) = self.read_entry_meta_by_seq(walk)? else {
                    break;
                };
                let parent = meta.parent_seq;
                let is_system = meta.type_code == ETYPE_MESSAGE && meta.role_code == ROLE_SYSTEM;
                if !is_system {
                    kept.push(meta);
                }
                if walk == first_kept_seq {
                    found = true;
                    break;
                }
                if parent == walk {
                    break;
                }
                walk = parent;
                steps += 1;
            }
            if found {
                kept.reverse();
            } else {
                kept.clear();
            }
        }
        let mut out = Vec::with_capacity(1 + kept.len() + after_comp.len());
        out.push(comp_meta);
        out.extend(kept);
        out.extend(after_comp);
        Ok(out)
    }

    pub fn read_active_context(
        &mut self,
        leaf_id: Option<&str>,
        restore_attachments: bool,
    ) -> Result<Vec<Vec<u8>>, String> {
        let leaf_seq: i64 = if let Some(lid) = leaf_id {
            match self.lookup_seq_by_id(lid)? {
                Some(s) => s,
                None => return Ok(Vec::new()),
            }
        } else {
            self.conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM entries", [], |r| r.get(0))
                .map_err(|e| format!("active leaf_seq: {e}"))?
        };
        if leaf_seq == 0 {
            return Ok(Vec::new());
        }
        let max_steps = self.max_seq.max(leaf_seq).max(1) as usize + 1;
        let mut seqs = Vec::new();
        let mut cur = leaf_seq;
        let mut first_kept_id: Option<String> = None;
        let mut comp_parent = 0i64;
        let mut steps = 0usize;

        while cur > 0 && steps < max_steps {
            let row: Option<(i64, i64)> = {
                let mut stmt = self
                    .conn
                    .prepare_cached("SELECT parent_seq, flags FROM entries WHERE seq = ?1")
                    .map_err(|e| format!("prepare walk: {e}"))?;
                stmt.query_row(params![cur], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(|e| format!("walk seq={cur}: {e}"))?
            };
            let Some((parent_seq, flags)) = row else {
                break;
            };
            seqs.push(cur);
            if (flags & FLAG_IS_COMPACTION) != 0 {
                comp_parent = parent_seq;
                if let Some(raw) = self.read_entry_by_seq(cur, false)?
                    && let Some(m) = parse_entry_meta(&raw, cur as usize)
                {
                    first_kept_id = m.first_kept_entry_id;
                }
                break;
            }
            if parent_seq == cur {
                break;
            }
            cur = parent_seq;
            steps += 1;
        }

        if let Some(fk_id) = first_kept_id
            && let Some(kept_seq) = self.lookup_seq_by_id(&fk_id)?
        {
            let mut kept = Vec::new();
            let mut found_kept = false;
            let mut walk = comp_parent;
            while walk >= kept_seq && walk > 0 && steps < max_steps {
                let parent_seq: Option<i64> = {
                    let mut stmt = self
                        .conn
                        .prepare_cached("SELECT parent_seq FROM entries WHERE seq = ?1")
                        .map_err(|e| format!("prepare kept walk: {e}"))?;
                    stmt.query_row(params![walk], |r| r.get(0))
                        .optional()
                        .map_err(|e| format!("kept walk: {e}"))?
                };
                let Some(p) = parent_seq else {
                    break;
                };
                kept.push(walk);
                if walk == kept_seq {
                    found_kept = true;
                    break;
                }
                if p == walk {
                    break;
                }
                walk = p;
                steps += 1;
            }
            if found_kept {
                seqs.extend(kept);
            }
        }

        seqs.reverse();
        let mut out = Vec::with_capacity(seqs.len());
        for seq in seqs {
            if let Some(bytes) = self.read_entry_by_seq(seq, restore_attachments)? {
                out.push(bytes);
            }
        }
        Ok(out)
    }

    pub fn read_tree_window(&self, limit: usize) -> Result<Vec<EntryRowMeta>, String> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT seq, id, parent_seq, type_code, role_code, flags, ts_ms, raw_len, storage_kind
                 FROM entries ORDER BY seq DESC LIMIT ?1",
            )
            .map_err(|e| format!("prepare tree window: {e}"))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(EntryRowMeta {
                    seq: r.get(0)?,
                    id: r.get(1)?,
                    parent_seq: r.get(2)?,
                    type_code: r.get(3)?,
                    role_code: r.get(4)?,
                    flags: r.get(5)?,
                    ts_ms: r.get(6)?,
                    raw_len: r.get(7)?,
                    storage_kind: r.get(8)?,
                })
            })
            .map_err(|e| format!("query tree window: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("tree window row: {e}"))?);
        }
        out.reverse();
        Ok(out)
    }

    pub fn read_children_page(
        &self,
        parent_seq: i64,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<EntryRowMeta>, String> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT seq, id, parent_seq, type_code, role_code, flags, ts_ms, raw_len, storage_kind
                 FROM entries WHERE parent_seq = ?1 ORDER BY seq ASC LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| format!("prepare children page: {e}"))?;
        let rows = stmt
            .query_map(params![parent_seq, limit as i64, offset as i64], |r| {
                Ok(EntryRowMeta {
                    seq: r.get(0)?,
                    id: r.get(1)?,
                    parent_seq: r.get(2)?,
                    type_code: r.get(3)?,
                    role_code: r.get(4)?,
                    flags: r.get(5)?,
                    ts_ms: r.get(6)?,
                    raw_len: r.get(7)?,
                    storage_kind: r.get(8)?,
                })
            })
            .map_err(|e| format!("query children page: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("children row: {e}"))?);
        }
        Ok(out)
    }

    pub fn cold_cache_stats(&self) -> (u64, u64, usize) {
        (self.cold_cache.hits, self.cold_cache.misses, self.cold_cache.bytes)
    }

    pub fn inspect_dbstat(&self) -> Result<DbStatReport, String> {
        let page_size: i64 = self
            .conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .map_err(|e| format!("page_size: {e}"))?;
        let page_count: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(|e| format!("page_count: {e}"))?;
        let freelist_count: i64 = self
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .map_err(|e| format!("freelist_count: {e}"))?;

        let mut summary = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT name, pagetype, COUNT(*) AS pages, SUM(payload), SUM(unused)
                     FROM dbstat GROUP BY name, pagetype ORDER BY name, pagetype",
                )
                .map_err(|e| format!("dbstat summary: {e}"))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(DbStatRow {
                        name: r.get(0)?,
                        pagetype: r.get(1)?,
                        pages: r.get(2)?,
                        payload_bytes: r.get(3)?,
                        unused_bytes: r.get(4)?,
                    })
                })
                .map_err(|e| format!("dbstat map: {e}"))?;
            for r in rows {
                summary.push(r.map_err(|e| format!("dbstat row: {e}"))?);
            }
        }

        let mut depths = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT name, MAX(LENGTH(path) - LENGTH(REPLACE(path, '/', ''))) AS max_depth
                     FROM dbstat WHERE pagetype IN ('internal', 'leaf')
                     GROUP BY name ORDER BY name",
                )
                .map_err(|e| format!("dbstat depth: {e}"))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(DbDepthRow {
                        name: r.get(0)?,
                        max_depth: r.get(1)?,
                    })
                })
                .map_err(|e| format!("dbstat depth map: {e}"))?;
            for r in rows {
                depths.push(r.map_err(|e| format!("dbstat depth row: {e}"))?);
            }
        }

        let ov = |tbl: &str| -> i64 {
            summary
                .iter()
                .find(|r| r.name == tbl && r.pagetype == "overflow")
                .map(|r| r.pages)
                .unwrap_or(0)
        };
        let hot_payload_rows: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM hot_payloads", [], |r| r.get(0))
            .unwrap_or(0);
        let cold_block_rows: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM cold_blocks", [], |r| r.get(0))
            .unwrap_or(0);
        let attachment_rows: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM attachments", [], |r| r.get(0))
            .unwrap_or(0);

        Ok(DbStatReport {
            page_size,
            page_count,
            freelist_count,
            entries_overflow: ov("entries"),
            hot_payloads_overflow: ov("hot_payloads"),
            cold_blocks_overflow: ov("cold_blocks"),
            attachments_overflow: ov("attachments"),
            hot_payload_rows,
            cold_block_rows,
            attachment_rows,
            summary,
            depths,
        })
    }
}

static EXPORT_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn create_private_temp_file(out_path: &Path, ext_prefix: &str) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for _ in 0..16 {
        let seq = EXPORT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = out_path.as_os_str().to_os_string();
        tmp_name.push(format!(".{ext_prefix}.tmp-{pid}-{nanos:x}-{seq}"));
        let tmp_path = PathBuf::from(tmp_name);
        let mut open_opts = OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_opts.mode(0o600);
        }
        match open_opts.open(&tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create {}: {e}", tmp_path.display())),
        }
    }
    Err(format!(
        "failed to allocate unique temp file for {}",
        out_path.display()
    ))
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        if let Some(handle) = self.quick_check_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::train_cover_dict;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "metis-session-store-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_dict_cold_blocks_attachments_surrogates_branches_and_shrink() {
        let dir = tmp_dir("roundtrip");
        let db = dir.join("session.db");
        let mut samples = Vec::new();
        for i in 0..120 {
            let pid = if i == 0 {
                "null".to_string()
            } else {
                format!(r#""m{}""#, i - 1)
            };
            let line = format!(
                concat!(
                    r#"{{"type":"message","id":"m{i}","parentId":{pid},"timestamp":"2026-12-01T00:00:00.000Z","#,
                    r#""message":{{"role":"assistant","content":[{{"type":"text","#,
                    r#""text":"Step {i}: editing src/tui-host/cli.ts and checking compaction."}}]}}}}"#
                ),
                i = i,
                pid = pid,
            );
            samples.push(line.into_bytes());
        }
        let dict = train_cover_dict(&samples, 16384).expect("train dict");

        let opts = StoreOptions {
            dict_bytes: Some(dict),
            dict_id: "test-v1".into(),
            hot_tail_keep: 10,
            cold_max_rows: 32,
            ..Default::default()
        };

        let mut store = SessionStore::open_or_create(&db, opts, true).unwrap();
        let header = concat!(
            r#"{"type":"session","version":3,"id":"s-test","#,
            r#""timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp/ws"}"#
        )
        .as_bytes();
        store.set_header(header).unwrap();

        let mut raw_records: Vec<Vec<u8>> = Vec::new();
        for i in 0..110 {
            let pid = if i == 0 {
                "null".to_string()
            } else {
                format!(r#""e{}""#, i - 1)
            };
            let rec = format!(
                concat!(
                    r#"{{"type":"message","id":"e{i}","parentId":{pid},"timestamp":"2026-12-01T00:00:01.000Z","#,
                    r#""message":{{"role":"assistant","content":[{{"type":"text","#,
                    r#""text":"Turn {i} payload with repeated structure for cold block compression."}}]}}}}"#
                ),
                i = i,
                pid = pid,
            )
            .into_bytes();
            store.append_raw_line(&rec).unwrap();
            raw_records.push(rec);
        }

        let side_rec = concat!(
            r#"{"type":"message","id":"side1","parentId":"e50","timestamp":"2026-12-01T00:00:01.500Z","#,
            r#""message":{"role":"user","content":"side branch prompt"}}"#
        )
        .as_bytes()
        .to_vec();
        store.append_raw_line(&side_rec).unwrap();
        raw_records.push(side_rec);

        let comp_rec = concat!(
            r#"{"type":"compaction","id":"cmp1","parentId":"e109","timestamp":"2026-12-01T00:00:01.800Z","#,
            r#""summary":"compacted","firstKeptEntryId":"e108","tokensBefore":4096}"#
        )
        .as_bytes()
        .to_vec();
        store.append_raw_line(&comp_rec).unwrap();
        raw_records.push(comp_rec);

        let img_bytes: Vec<u8> = (0..16384).map(|i| ((i * 73 + 19) & 0xff) as u8).collect();
        let img_b64 = STANDARD.encode(&img_bytes);
        let img_rec = format!(
            concat!(
                r#"{{"type":"message","id":"e_img","parentId":"cmp1","timestamp":"2026-12-01T00:00:02.000Z","#,
                r#""durationMs":12.300000000000001,"message":{{"role":"user","content":[{{"type":"image","#,
                r#""data":"{img_b64}","mimeType":"image/png"}}]}}}}"#
            ),
            img_b64 = img_b64,
        )
        .into_bytes();
        store.append_raw_line(&img_rec).unwrap();
        raw_records.push(img_rec.clone());

        let noncanon_b64 = format!("{}==\\n", &img_b64[..6000]);
        let noncanon_rec = format!(
            concat!(
                r#"{{"type":"message","id":"e_nc","parentId":"e_img","timestamp":"2026-12-01T00:00:02.500Z","#,
                r#""message":{{"role":"user","content":[{{"type":"image","#,
                r#""data":"{noncanon_b64}","mimeType":"image/png"}}]}}}}"#
            ),
            noncanon_b64 = noncanon_b64,
        )
        .into_bytes();
        store.append_raw_line(&noncanon_rec).unwrap();
        raw_records.push(noncanon_rec);

        let sur_rec = concat!(
            r#"{"type":"message","id":"e_sur","parentId":"e_nc","timestamp":"2026-12-01T00:00:03.000Z","#,
            r#""message":{"role":"assistant","content":[{"type":"text","text":"truncated \uD83D end"}]}}"#
        )
        .as_bytes()
        .to_vec();
        store.append_raw_line(&sur_rec).unwrap();
        raw_records.push(sur_rec);

        for i in 0..12 {
            let pid = if i == 0 {
                "e_sur".to_string()
            } else {
                format!("tail{}", i - 1)
            };
            let rec = format!(
                concat!(
                    r#"{{"type":"message","id":"tail{i}","parentId":"{pid}","timestamp":"2026-12-01T00:00:04.000Z","#,
                    r#""message":{{"role":"user","content":[{{"type":"text","text":"tail {i}"}}]}}}}"#
                ),
                i = i,
                pid = pid,
            )
            .into_bytes();
            store.append_raw_line(&rec).unwrap();
            raw_records.push(rec);
        }

        let size_before = {
            store.checkpoint("TRUNCATE").unwrap();
            fs::metadata(&db).unwrap().len()
        };
        let seal = store.seal_cold_blocks(20, true).unwrap();
        assert!(seal.blocks_created >= 3);
        assert!(seal.entries_sealed >= 96);
        store.incremental_vacuum(0).unwrap();
        store.checkpoint("TRUNCATE").unwrap();
        let size_after = fs::metadata(&db).unwrap().len();
        assert!(size_after <= size_before);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&db).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let stat = store.inspect_dbstat().unwrap();
        assert_eq!(stat.entries_overflow, 0);
        assert_eq!(stat.freelist_count, 0);
        assert_eq!(stat.attachment_rows, 1);
        drop(store);

        let mut reader = SessionStore::open_read_only(&db).unwrap();
        assert_eq!(reader.get_header().unwrap().as_deref(), Some(header));

        for (i, expected) in raw_records.iter().enumerate() {
            let seq = (i + 1) as i64;
            let got = reader.read_entry_by_seq(seq, true).unwrap().unwrap();
            assert_eq!(&got, expected, "exact byte mismatch at seq={seq}");
        }

        let active = reader.read_active_context(None, false).unwrap();
        assert_eq!(active.len(), 18);

        let overlap: i64 = reader
            .conn
            .query_row(
                "SELECT COUNT(*) FROM entries e JOIN hot_payloads h ON h.seq = e.seq
                 WHERE e.storage_kind = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(overlap, 0);

        let qc = reader.wait_quick_check();
        assert!(matches!(qc, QuickCheckOutcome::Ok | QuickCheckOutcome::Skipped));
        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quick_check_detects_corruption_and_blocks_writes() {
        let dir = tmp_dir("corrupt");
        let db = dir.join("corrupt.db");
        {
            let mut store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
            for i in 0..20 {
                let rec = format!(
                    concat!(
                        r#"{{"type":"message","id":"c{i}","parentId":null,"#,
                        r#""timestamp":"2026-12-01T00:00:00.000Z","message":{{"role":"user","content":"hi {i}"}}}}"#
                    ),
                    i = i,
                );
                store.append_raw_line(rec.as_bytes()).unwrap();
            }
            store.checkpoint("TRUNCATE").unwrap();
        }
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let outcome = quick_check_budgeted(&conn, &db, Duration::from_nanos(0), true).unwrap();
        assert!(matches!(outcome, QuickCheckOutcome::Incomplete | QuickCheckOutcome::Ok));
        drop(conn);

        let mut bytes = fs::read(&db).unwrap();
        for b in bytes.iter_mut().skip(100).take(4096) {
            *b ^= 0xAA;
        }
        fs::write(&db, &bytes).unwrap();
        let opts_sync = StoreOptions {
            read_only: true,
            async_quick_check: false,
            ..Default::default()
        };
        let err = SessionStore::open_or_create(&db, opts_sync, false);
        assert!(err.is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nfs_policy_uses_delete_and_extra_sync() {
        let dir = tmp_dir("nfs");
        let db = dir.join("nfs.db");
        unsafe {
            std::env::set_var("METIS_SIMULATE_NFS", "1");
        }
        let store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
        unsafe {
            std::env::remove_var("METIS_SIMULATE_NFS");
        }
        assert_eq!(store.journal_policy, JournalPolicy::DeleteNfs);
        let jm: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let sync: i64 = store
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(jm.to_ascii_lowercase(), "delete");
        assert_eq!(sync, 3);
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_and_export_preserve_backup_and_exact_bytes() {
        let dir = tmp_dir("migrate");
        let src = dir.join("orig.jsonl");
        let db = dir.join("orig.db");
        let exported = dir.join("exported.jsonl");
        let mut lines = Vec::new();
        lines.push(
            r#"{"type":"session","version":3,"id":"mig-1","timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp/ws"}"#
                .to_string(),
        );
        for i in 0..80 {
            let pid = if i == 0 {
                "null".to_string()
            } else {
                format!(r#""m{}""#, i - 1)
            };
            lines.push(format!(
                concat!(
                    r#"{{"type":"message","id":"m{i}","parentId":{pid},"timestamp":"2026-12-01T00:00:01.000Z","#,
                    r#""message":{{"role":"assistant","content":[{{"type":"text","text":"line {i} repeated content"}}]}}}}"#
                ),
                i = i,
                pid = pid,
            ));
        }
        let orig_text = format!("{}\n", lines.join("\n"));
        fs::write(&src, &orig_text).unwrap();

        let stats =
            SessionStore::migrate_jsonl_to_sqlite(&src, &db, SyncMode::Normal, true).unwrap();
        assert!(src.exists());
        assert!(db.exists());
        assert!(stats.backup_preserved);
        assert_eq!(stats.import.count, 80);

        let mut reader = SessionStore::open_read_only(&db).unwrap();
        let n = reader.export_to_jsonl(&exported).unwrap();
        assert_eq!(n, 81);
        assert_eq!(fs::read_to_string(&exported).unwrap(), orig_text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&exported).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_wal_db_converts_to_delete_when_opened_on_nfs() {
        let dir = tmp_dir("wal-to-nfs");
        let db = dir.join("existing.db");
        {
            let mut store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
            store
                .append_raw_line(
                    concat!(
                        r#"{"type":"message","id":"m1","parentId":null,"#,
                        r#""timestamp":"2026-12-01T00:00:00.000Z","message":{"role":"user","content":"hi"}}"#
                    )
                    .as_bytes(),
                )
                .unwrap();
        }
        unsafe {
            std::env::set_var("METIS_SIMULATE_NFS", "1");
        }
        let reopened = SessionStore::open_or_create(&db, StoreOptions::default(), false).unwrap();
        unsafe {
            std::env::remove_var("METIS_SIMULATE_NFS");
        }
        assert_eq!(reopened.journal_policy, JournalPolicy::DeleteNfs);
        let jm: String = reopened
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let sync: i64 = reopened
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(jm.to_ascii_lowercase(), "delete");
        assert_eq!(sync, 3);
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_message_count_and_compaction_aware_branch_meta() {
        let dir = tmp_dir("summary-branch");
        let db = dir.join("branch.db");
        let mut store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
        let entries: &[&[u8]] = &[
            concat!(
                r#"{"type":"message","id":"u1","parentId":null,"timestamp":"2026-12-01T00:00:01.000Z","#,
                r#""message":{"role":"user","content":"root"}}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"message","id":"sys1","parentId":"u1","timestamp":"2026-12-01T00:00:02.000Z","#,
                r#""message":{"role":"system","content":"sys"}}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"message","id":"abandoned","parentId":"u1","timestamp":"2026-12-01T00:00:03.000Z","#,
                r#""message":{"role":"assistant","content":"dead branch"}}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"message","id":"a1","parentId":"sys1","timestamp":"2026-12-01T00:00:04.000Z","#,
                r#""message":{"role":"assistant","content":"kept"}}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"compaction","id":"c1","parentId":"a1","timestamp":"2026-12-01T00:00:05.000Z","#,
                r#""firstKeptEntryId":"a1","summary":"compacted"}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"branch_summary","id":"bs1","parentId":"c1","timestamp":"2026-12-01T00:00:06.000Z","#,
                r#""summary":"branch note"}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"custom_message","id":"cm1","parentId":"bs1","timestamp":"2026-12-01T00:00:07.000Z","#,
                r#""customType":"note","display":true,"content":"hi"}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"custom","id":"cust1","parentId":"cm1","timestamp":"2026-12-01T00:00:08.000Z","#,
                r#""customType":"condense","data":{}}"#
            )
            .as_bytes(),
            concat!(
                r#"{"type":"message","id":"u2","parentId":"cust1","timestamp":"2026-12-01T00:00:09.000Z","#,
                r#""message":{"role":"user","content":"leaf"}}"#
            )
            .as_bytes(),
        ];
        store.append_raw_lines_batch(entries).unwrap();
        let summary = store.read_summary().unwrap();
        assert_eq!(summary.message_count, 5);
        assert_eq!(summary.visible_count, 6);

        let branch = store.read_compaction_aware_branch_meta(Some("u2")).unwrap();
        let ids: Vec<&str> = branch.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["c1", "a1", "bs1", "cm1", "cust1", "u2"]);
        assert!(!ids.contains(&"abandoned"));
        assert!(!ids.contains(&"u1"));
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_quick_check_stays_blocked_across_reopens() {
        let dir = tmp_dir("corrupt-reopen");
        let db = dir.join("corrupt.db");
        {
            let mut store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
            for i in 0..20 {
                let line = format!(
                    concat!(
                        r#"{{"type":"message","id":"c{i}","parentId":null,"#,
                        r#""timestamp":"2026-12-01T00:00:01.000Z","message":{{"role":"user","content":"payload {i}"}}}}"#
                    ),
                    i = i,
                );
                store.append_raw_line(line.as_bytes()).unwrap();
            }
            store.checkpoint("TRUNCATE").unwrap();
        }
        let mut bytes = fs::read(&db).unwrap();
        for b in bytes.iter_mut().skip(100).take(4096) {
            *b ^= 0xAA;
        }
        fs::write(&db, &bytes).unwrap();
        let opts_sync = StoreOptions {
            read_only: false,
            async_quick_check: false,
            ..Default::default()
        };
        assert!(SessionStore::open_or_create(&db, opts_sync.clone(), false).is_err());
        assert!(SessionStore::open_or_create(&db, opts_sync, false).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_all_is_atomic_on_error_and_bumps_generation() {
        let dir = tmp_dir("rewrite-atomic");
        let db = dir.join("sess.db");
        let mut store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
        let hdr = br#"{"type":"session","version":3,"id":"rw-1","timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp"}"#;
        let m1 = br#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-01T00:00:01.000Z","message":{"role":"user","content":"keep"}}"#;
        store.set_header(hdr).unwrap();
        store.append_raw_line(m1).unwrap();
        assert_eq!(store.rewrite_generation(), 0);

        // Duplicate entry id causes UNIQUE constraint failure mid-transaction -> must roll back.
        let dup_res = store.rewrite_all(hdr, &[m1, m1]);
        assert!(dup_res.is_err());
        assert_eq!(store.read_summary().unwrap().entry_count, 1);
        assert_eq!(store.rewrite_generation(), 0);

        let m2 = concat!(
            r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-01T00:00:02.000Z","#,
            r#""message":{"role":"assistant","content":"ok"}}"#
        )
        .as_bytes();
        store.rewrite_all(hdr, &[m1, m2]).unwrap();
        assert_eq!(store.read_summary().unwrap().entry_count, 2);
        assert_eq!(store.rewrite_generation(), 1);
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_rejects_sqlite_source_and_preserves_backup_on_skipped_lines() {
        let dir = tmp_dir("migrate-safety");
        let jsonl = dir.join("bad.jsonl");
        let db = dir.join("bad.db");
        let content = concat!(
            r#"{"type":"session","version":3,"id":"m1","timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp"}"#,
            "\n",
            "NOT VALID JSON LINE\n",
            r#"{"type":"message","id":"e1","parentId":null,"timestamp":"2026-12-01T00:00:01.000Z","message":{"role":"user","content":"hi"}}"#,
            "\n"
        );
        fs::write(&jsonl, content).unwrap();
        // Plant a stale destination -wal to ensure migrate removes it before rename.
        let stale_wal = dir.join("bad.db-wal");
        fs::write(&stale_wal, b"stale wal junk").unwrap();

        let stats = SessionStore::migrate_jsonl_to_sqlite(&jsonl, &db, SyncMode::Normal, false).unwrap();
        assert_eq!(stats.import.count, 1);
        assert_eq!(stats.import.skipped_lines, 1);
        assert!(stats.backup_preserved, "must keep backup when lines were skipped");
        assert!(jsonl.exists());
        assert!(!stale_wal.exists());

        // Migrating a .db as JSONL source must fail.
        assert!(SessionStore::migrate_jsonl_to_sqlite(&db, &dir.join("out.db"), SyncMode::Normal, true).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_handles_interleave_appends_and_export_rejects_source_db() {
        let dir = tmp_dir("multi-writer");
        let db = dir.join("shared.db");
        let hdr = br#"{"type":"session","version":3,"id":"mw-1","timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp"}"#;
        let mut s1 = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
        s1.set_header(hdr).unwrap();
        s1.checkpoint("TRUNCATE").unwrap();

        let opts = StoreOptions {
            read_only: false,
            skip_quick_check: true,
            ..Default::default()
        };
        let mut s2 = SessionStore::open_or_create(&db, opts, false).unwrap();

        let m1 = concat!(
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-01T00:00:01.000Z","#,
            r#""message":{"role":"user","content":"from s1"}}"#
        )
        .as_bytes();
        let m2 = concat!(
            r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-01T00:00:02.000Z","#,
            r#""message":{"role":"user","content":"from s2"}}"#
        )
        .as_bytes();
        let m3 = concat!(
            r#"{"type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-01T00:00:03.000Z","#,
            r#""message":{"role":"user","content":"from s1 again"}}"#
        )
        .as_bytes();
        assert_eq!(s1.append_raw_line(m1).unwrap(), Some(1));
        assert_eq!(s2.append_raw_line(m2).unwrap(), Some(2));
        assert_eq!(s1.append_raw_line(m3).unwrap(), Some(3));

        // Direct store export must refuse overwriting the opened SQLite DB.
        assert!(s1.export_to_jsonl(&db).is_err());
        assert_eq!(s1.read_summary().unwrap().entry_count, 3);
        drop(s2);
        drop(s1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_extra_roundtrips_and_handles_legacy_v1_schema() {
        let dir = tmp_dir("meta-extra");
        let db = dir.join("v2.db");
        let mut store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
        let hdr = br#"{"type":"session","version":3,"id":"me-1","timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp"}"#;
        store.set_header(hdr).unwrap();
        let custom = concat!(
            r#"{"type":"custom","id":"c1","parentId":null,"timestamp":"2026-12-01T00:00:01.000Z","#,
            r#""customType":"context-prune-index","data":{"entries":[1,2,3]}}"#
        )
        .as_bytes();
        let asst = concat!(
            r#"{"type":"message","id":"a1","parentId":"c1","timestamp":"2026-12-01T00:00:02.000Z","#,
            r#""message":{"role":"assistant","provider":"anthropic","model":"claude-4","#,
            r#""stopReason":"stop","usage":{"input":50,"output":10},"content":[{"type":"toolCall","id":"t1"}]}}"#
        )
        .as_bytes();
        store.append_raw_lines_batch(&[custom, asst]).unwrap();
        let rows = store.read_all_entry_rows_with_extra().unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].0.flags & crate::FLAG_HAS_META_EXTRA, 0);
        assert_eq!(rows[0].1, r#"{"customType":"context-prune-index"}"#);
        assert_ne!(rows[1].0.flags & crate::FLAG_HAS_META_EXTRA, 0);
        assert!(rows[1].1.contains(r#""toolCallCount":1"#));
        drop(store);

        // Simulate a legacy v1 database whose entries table lacks the meta_extra column.
        let legacy_db = dir.join("legacy-v1.db");
        {
            let conn = Connection::open(&legacy_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (k TEXT PRIMARY KEY, v BLOB NOT NULL) STRICT;
                 CREATE TABLE entries (
                   seq INTEGER PRIMARY KEY, id TEXT NOT NULL, parent_seq INTEGER NOT NULL,
                   type_code INTEGER NOT NULL, role_code INTEGER NOT NULL, flags INTEGER NOT NULL,
                   ts_ms INTEGER NOT NULL, raw_len INTEGER NOT NULL, storage_kind INTEGER NOT NULL,
                   block_id INTEGER NOT NULL DEFAULT 0, block_offset INTEGER NOT NULL DEFAULT 0,
                   block_len INTEGER NOT NULL DEFAULT 0
                 ) STRICT;
                 CREATE TABLE hot_payloads (
                   seq INTEGER PRIMARY KEY, codec INTEGER NOT NULL, raw_len INTEGER NOT NULL, body BLOB NOT NULL
                 ) STRICT;
                 CREATE TABLE cold_blocks (
                   block_id INTEGER PRIMARY KEY, start_seq INTEGER NOT NULL, end_seq INTEGER NOT NULL,
                   entry_count INTEGER NOT NULL, raw_bytes INTEGER NOT NULL, codec INTEGER NOT NULL, body BLOB NOT NULL
                 ) STRICT;
                 CREATE TABLE attachments (
                   sha256 BLOB PRIMARY KEY, mime TEXT NOT NULL, raw_bytes INTEGER NOT NULL,
                   codec INTEGER NOT NULL, body BLOB NOT NULL
                 ) STRICT;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meta(k, v) VALUES ('format_version', ?1), ('session_header', ?2)",
                params![b"1".as_slice(), hdr.as_slice()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO entries(seq, id, parent_seq, type_code, role_code, flags, ts_ms,
                                     raw_len, storage_kind, block_id, block_offset, block_len)
                 VALUES (1, 'c1', 0, 7, 0, 0, 1764547201000, ?1, 0, 0, 0, 0)",
                params![custom.len() as i64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO hot_payloads(seq, codec, raw_len, body) VALUES (1, 0, ?1, ?2)",
                params![custom.len() as i64, custom],
            )
            .unwrap();
        }
        let ro_opts = StoreOptions {
            read_only: true,
            skip_quick_check: true,
            ..Default::default()
        };
        let mut ro_store = SessionStore::open_or_create(&legacy_db, ro_opts, false).unwrap();
        let ro_rows = ro_store.read_all_entry_rows_with_extra().unwrap();
        assert_eq!(ro_rows.len(), 1);
        assert_eq!(ro_rows[0].0.flags & crate::FLAG_HAS_META_EXTRA, 0);
        assert_eq!(ro_rows[0].1, "");
        let extras = ro_store.read_entry_meta_extras(&[1]).unwrap();
        assert_eq!(
            extras,
            vec![Some(r#"{"customType":"context-prune-index"}"#.to_string())]
        );
        drop(ro_store);

        // Opening read-write migrates the table by adding meta_extra for new rows.
        let rw_opts = StoreOptions {
            read_only: false,
            skip_quick_check: true,
            ..Default::default()
        };
        let mut rw_store = SessionStore::open_or_create(&legacy_db, rw_opts, false).unwrap();
        rw_store.append_raw_line(asst).unwrap();
        let rw_rows = rw_store.read_all_entry_rows_with_extra().unwrap();
        assert_eq!(rw_rows.len(), 2);
        assert_eq!(rw_rows[0].0.flags & crate::FLAG_HAS_META_EXTRA, 0);
        assert_ne!(rw_rows[1].0.flags & crate::FLAG_HAS_META_EXTRA, 0);
        assert!(rw_rows[1].1.contains(r#""provider":"anthropic""#));
        drop(rw_store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tree_window_preserves_active_leaf_and_concurrent_rewrite_resyncs_parent_seq() {
        let dir = tmp_dir("tree-leaf-rewrite");
        let db = dir.join("sess.db");
        let mut a = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
        let mut b = SessionStore::open_or_create(&db, StoreOptions::default(), false).unwrap();
        let hdr = br#"{"type":"session","version":3,"id":"s1","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp"}"#;
        let msg = |id: &str, pid: Option<&str>, ts: &str, text: &str| {
            let p = pid.map_or_else(|| "null".to_string(), |s| format!("\"{s}\""));
            format!(
                r#"{{"type":"message","id":"{id}","parentId":{p},"timestamp":"{ts}","message":{{"role":"user","content":"{text}"}}}}"#
            )
        };
        a.append_raw_line(hdr).unwrap();
        a.append_raw_line(msg("e1", None, "2026-01-01T00:00:01Z", "root").as_bytes())
            .unwrap();
        for i in 1..=10 {
            let ts = format!("2026-01-01T00:00:{:02}Z", i + 1);
            let line = msg(&format!("side{i}"), Some("e1"), &ts, "side");
            a.append_raw_line(line.as_bytes()).unwrap();
        }
        let mut prev = "e1".to_string();
        for i in 2..=15 {
            let id = format!("e{i}");
            let ts = format!("2026-01-01T00:01:{:02}Z", i);
            let line = msg(&id, Some(&prev), &ts, "main");
            a.append_raw_line(line.as_bytes()).unwrap();
            prev = id;
        }
        let (rows, _) = a.read_tree_window_for_leaf(Some("e15"), 10).unwrap();
        assert!(rows.iter().any(|r| r.id == "e15"));

        let e1 = msg("e1", None, "2026-01-01T00:00:01Z", "r");
        let e3 = msg("e3", Some("e1"), "2026-01-01T00:00:03Z", "m");
        b.rewrite_all(hdr, &[e1.as_bytes(), e3.as_bytes()]).unwrap();
        let e4 = msg("e4", Some("e3"), "2026-01-01T00:00:04Z", "n");
        let e4_seq = a.append_raw_line(e4.as_bytes()).unwrap().unwrap();
        let e4_meta = a.read_entry_meta_by_seq(e4_seq).unwrap().unwrap();
        assert_eq!(e4_meta.parent_seq, 2);

        let bad_jsonl = dir.join("dup.jsonl");
        let hdr_str = std::str::from_utf8(hdr).unwrap();
        fs::write(&bad_jsonl, format!("{hdr_str}\n{e1}\n{e1}\n")).unwrap();
        assert!(a.import_from_jsonl(&bad_jsonl, 100).is_err());
        let e5 = msg("e5", Some("e4"), "2026-01-01T00:00:05Z", "ok");
        assert!(a.append_raw_line(e5.as_bytes()).is_ok());
        drop(a);
        drop(b);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cutover_storage_contracts_reader_branch_import_rollback_concurrent_seal_and_missing_blob() {
        let dir = tmp_dir("cutover-storage");
        let db = dir.join("sess.db");
        let hdr = br#"{"type":"session","version":3,"id":"cs","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp"}"#;
        let msg = |id: &str, pid: Option<&str>, text: &str| {
            let p = pid.map_or_else(|| "null".to_string(), |s| format!("\"{s}\""));
            format!(
                r#"{{"type":"message","id":"{id}","parentId":{p},"timestamp":"2026-01-01T00:00:01Z","message":{{"role":"user","content":"{text}"}}}}"#
            )
        };
        let mut w = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
        w.append_raw_line(hdr).unwrap();
        w.append_raw_line(msg("e1", None, "first").as_bytes()).unwrap();
        let mut reader = SessionStore::open_read_only(&db).unwrap();
        let mut prev = "e1".to_string();
        for i in 2..=21 {
            let id = format!("e{i}");
            w.append_raw_line(msg(&id, Some(&prev), "body").as_bytes()).unwrap();
            prev = id;
        }
        assert_eq!(reader.read_compaction_aware_branch_meta(None).unwrap().len(), 21);
        assert_eq!(reader.read_active_context(None, false).unwrap().len(), 21);
        drop(reader);

        let bad_jsonl = dir.join("rollback.jsonl");
        let n1 = msg("new1", Some("e21"), "a");
        let n2 = msg("new2", Some("new1"), "b");
        fs::write(&bad_jsonl, format!("{n1}\n{n2}\n{n2}\n")).unwrap();
        assert!(w.import_from_jsonl(&bad_jsonl, 100).is_err());
        let after = msg("e22", Some("new1"), "after");
        let seq22 = w.append_raw_line(after.as_bytes()).unwrap().unwrap();
        let meta22 = w.read_entry_meta_by_seq(seq22).unwrap().unwrap();
        assert_ne!(meta22.parent_seq, seq22);

        let mut s2 = SessionStore::open_or_create(&db, StoreOptions::default(), false).unwrap();
        let img_b64 = base64::engine::general_purpose::STANDARD.encode(vec![0x5Au8; 6144]);
        let img_line = format!(
            concat!(
                r#"{{"type":"message","id":"img1","parentId":"e22","timestamp":"2026-01-01T00:00:02Z","#,
                r#""message":{{"role":"user","content":[{{"type":"image","mimeType":"image/png","data":"{}"}}]}}}}"#
            ),
            img_b64
        );
        let img_seq = w.append_raw_line(img_line.as_bytes()).unwrap().unwrap();
        w.conn.execute("DELETE FROM attachments", []).unwrap();
        assert!(w.read_entry_by_seq(img_seq, true).is_err());

        for i in 23..=120 {
            let id = format!("s{i}");
            w.append_raw_line(msg(&id, Some("e22"), "sealable payload").as_bytes()).unwrap();
        }
        w.opts.hot_tail_keep = 16;
        w.opts.cold_max_rows = 16;
        s2.opts.hot_tail_keep = 16;
        s2.opts.cold_max_rows = 16;
        let _ = w.seal_cold_blocks(10, false).unwrap();
        let sealed_before = w.read_meta_i64("sealed_through_seq").unwrap().unwrap_or(0);
        let _ = s2.seal_cold_blocks(1, false).unwrap();
        let sealed_after = w.read_meta_i64("sealed_through_seq").unwrap().unwrap_or(0);
        assert!(sealed_after >= sealed_before);
        let orphans: i64 = w
            .conn
            .query_row(
                "SELECT COUNT(*) FROM cold_blocks cb WHERE NOT EXISTS (SELECT 1 FROM entries e WHERE e.block_id = cb.block_id)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);

        let usage_db = dir.join("usage-race.db");
        let mut uw = SessionStore::create_new(&usage_db, SyncMode::Normal).unwrap();
        uw.append_raw_line(hdr).unwrap();
        let make_asst = |id: &str| {
            format!(
                concat!(
                    r#"{{"type":"message","id":"{}","parentId":null,"timestamp":"2026-01-01T00:00:01Z","#,
                    r#""message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}],"#,
                    r#""usage":{{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{{"total":0.001}}}}}}}}"#
                ),
                id
            )
        };
        for i in 1..=10 {
            uw.append_raw_line(make_asst(&format!("u{i}")).as_bytes()).unwrap();
        }
        let writer_handle = std::thread::spawn(move || {
            for i in 11..=160 {
                uw.append_raw_line(make_asst(&format!("u{i}")).as_bytes()).unwrap();
            }
        });
        let mut ur = SessionStore::open_read_only(&usage_db).unwrap();
        let mut seen = std::collections::HashSet::new();
        let mut record = |lines: &[String]| {
            for line in lines {
                let v: serde_json::Value = serde_json::from_str(line).unwrap();
                let id = v["id"].as_str().unwrap().to_string();
                assert!(seen.insert(id), "read_usage_lines_after must never double-count concurrent appends");
            }
        };
        let mut cursor = 0i64;
        for _ in 0..80 {
            let batch = ur.read_usage_lines_after(cursor).unwrap();
            record(&batch.lines);
            assert!(batch.max_seq >= cursor);
            cursor = batch.max_seq;
        }
        writer_handle.join().unwrap();
        record(&ur.read_usage_lines_after(cursor).unwrap().lines);
        assert_eq!(seen.len(), 160);
        drop(ur);

        let mut cache = ColdBlockCache::new(64 * 1024);
        for id in 1..=1024i64 {
            cache.put(id, Arc::new(vec![0u8; 64]));
        }
        assert_eq!(cache.lru.len(), 512);
        assert_eq!(cache.bytes, 512 * 64);

        drop(s2);
        drop(w);
        let _ = fs::remove_dir_all(&dir);
    }
}
