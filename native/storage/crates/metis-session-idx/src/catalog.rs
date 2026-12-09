use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use memchr::memchr;
#[cfg(feature = "sqlite")]
use metis_session_store::{SessionStore, StoreOptions, is_sqlite_session_path};
use serde_json::Value;

use crate::format::{BOUNDARY_SAMPLE_BYTES, canonical_key_for_platform, parse_iso8601_ms};
use crate::io_ext::{read_at, read_exact_at};
use crate::scanner::{find_next_newline, scan_json_string_raw, skip_json_value, skip_ws};

const CATALOG_MAGIC: [u8; 4] = *b"MTSC";
const CATALOG_VERSION: u16 = 1;
const CATALOG_HEADER_SIZE: usize = 16;
const FLAG_HAS_FIRST_MESSAGE: u8 = 1 << 0;
const FLAG_HAS_LAST_ACTIVITY: u8 = 1 << 1;
const LARGE_SCAN_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
const STREAM_BUF_BYTES: usize = 1024 * 1024;
const MAX_FIRST_MESSAGE_CHARS: usize = 512;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogEntry {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub parent_session_path: Option<String>,
    pub created_ms: i64,
    pub last_activity_ms: Option<i64>,
    pub modified_ms: i64,
    pub message_count: u32,
    pub first_message: String,
    pub has_first_message: bool,
    pub file_size: u64,
    pub mtime_ns: u64,
    pub indexed_bytes: u64,
    pub head_crc32: u32,
    pub tail_crc32: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CatalogScanStats {
    pub total_files: usize,
    pub cache_hits: usize,
    pub delta_hits: usize,
    pub cold_scans: usize,
    pub scanned_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct CatalogListResult {
    pub entries: Vec<SessionCatalogEntry>,
    pub stats: CatalogScanStats,
}

#[derive(Debug, Clone)]
struct DiscoveredFile {
    path: PathBuf,
    file_size: u64,
    mtime_ns: u64,
}

#[derive(Debug, Default)]
pub struct SessionCatalog {
    entries: HashMap<String, SessionCatalogEntry>,
}

pub fn catalog_cache_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("cache").join("session-catalog-v1.bin")
}

pub fn default_session_dir_for_cwd(agent_dir: &Path, cwd: &Path) -> PathBuf {
    let cwd_str = cwd.to_string_lossy();
    let safe: String = cwd_str
        .trim_start_matches(['/', '\\'])
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c })
        .collect();
    agent_dir.join("sessions").join(format!("--{safe}--"))
}

fn path_key(path: &Path) -> String {
    canonical_key_for_platform(&path.to_string_lossy(), cfg!(windows))
}

pub fn paths_equal(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

pub fn session_cwd_matches(session_cwd: &str, resolved_cwd: &Path) -> bool {
    !session_cwd.is_empty() && paths_equal(Path::new(session_cwd), resolved_cwd)
}

fn parallel_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    min_parallel: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let workers = threads.clamp(1, 8).min(items.len());
    if workers <= 1 || items.len() < min_parallel {
        return items.iter().map(f).collect();
    }
    let next_idx = AtomicUsize::new(0);
    let buckets: Vec<Vec<R>> = std::thread::scope(|s| {
        (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= items.len() {
                            break;
                        }
                        local.push(f(&items[idx]));
                    }
                    local
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    let mut out = Vec::with_capacity(items.len());
    for bucket in buckets {
        out.extend(bucket);
    }
    out
}

impl SessionCatalog {
    pub fn load(cache_path: &Path) -> Self {
        fs::read(cache_path)
            .ok()
            .and_then(|b| Self::decode(&b))
            .unwrap_or_default()
    }

    pub fn save(&self, cache_path: &Path) -> io::Result<()> {
        if let Some(parent) = cache_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = self.encode();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = cache_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("session-catalog-v1.bin");
        let tmp_path = cache_path.with_file_name(format!("{name}.tmp-{}-{seq}", std::process::id()));
        let write_res = (|| -> io::Result<()> {
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;
            let mut w = BufWriter::with_capacity(64 * 1024, file);
            w.write_all(&encoded)?;
            w.flush()
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, cache_path) {
            #[cfg(windows)]
            {
                let _ = fs::remove_file(cache_path);
                if fs::rename(&tmp_path, cache_path).is_ok() {
                    return Ok(());
                }
            }
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }

    pub fn remove_path(&mut self, path: &Path) -> bool {
        self.entries.remove(&path_key(path)).is_some()
    }

    fn estimate_uncached_bytes(&self, files: &[DiscoveredFile]) -> u64 {
        files.iter().fold(0u64, |acc, file| {
            let delta = match self.entries.get(&path_key(&file.path)) {
                Some(c) if c.file_size == file.file_size && c.mtime_ns == file.mtime_ns => 0,
                Some(c) if c.indexed_bytes > 0 && file.file_size > c.indexed_bytes => {
                    file.file_size - c.indexed_bytes
                }
                _ => file.file_size,
            };
            acc.saturating_add(delta)
        })
    }

    fn scan_discovered(
        &mut self,
        files: Vec<DiscoveredFile>,
        threads: usize,
        prune_dirs: &[PathBuf],
    ) -> (CatalogListResult, bool) {
        let threads = threads.clamp(1, 8);
        let mut stats = CatalogScanStats {
            total_files: files.len(),
            ..CatalogScanStats::default()
        };
        let mut dirty = false;
        let mut seen_keys = HashSet::with_capacity(files.len());
        let mut hits = Vec::with_capacity(files.len());
        let mut small_items = Vec::new();
        let mut large_items = Vec::new();

        for file in files {
            let key = path_key(&file.path);
            seen_keys.insert(key.clone());
            let prev = self.entries.get(&key);
            if let Some(cached) = prev
                && cached.file_size == file.file_size
                && cached.mtime_ns == file.mtime_ns
            {
                stats.cache_hits += 1;
                hits.push(cached.clone());
                continue;
            }
            let est = prev
                .filter(|p| p.indexed_bytes > 0 && file.file_size > p.indexed_bytes)
                .map_or(file.file_size, |p| file.file_size - p.indexed_bytes);
            let item = ScanWorkItem {
                key,
                path: file.path,
                file_size: file.file_size,
                mtime_ns: file.mtime_ns,
                prev: prev.cloned(),
            };
            if est >= LARGE_SCAN_THRESHOLD_BYTES {
                large_items.push(item);
            } else {
                small_items.push(item);
            }
        }

        if !prune_dirs.is_empty() {
            let dir_keys: HashSet<String> = prune_dirs.iter().map(|d| path_key(d)).collect();
            let before = self.entries.len();
            self.entries.retain(|k, v| {
                seen_keys.contains(k)
                    || !v.path.parent().is_some_and(|p| dir_keys.contains(&path_key(p)))
            });
            dirty |= self.entries.len() != before;
        }

        let mut outcomes = parallel_map(&small_items, threads, 3, |item| scan_work_item(item, 1));
        for item in &large_items {
            outcomes.push(scan_work_item(item, threads));
        }

        for outcome in outcomes {
            stats.scanned_bytes = stats.scanned_bytes.saturating_add(outcome.scanned_bytes);
            if outcome.was_delta {
                stats.delta_hits += 1;
            } else {
                stats.cold_scans += 1;
            }
            match outcome.status {
                ScanEntryStatus::Found(entry) => {
                    dirty = true;
                    self.entries.insert(outcome.key, entry.clone());
                    hits.push(entry);
                }
                ScanEntryStatus::Invalid => {
                    dirty = true;
                    self.entries.remove(&outcome.key);
                }
                ScanEntryStatus::Transient => {
                    if let Some(prev) = self.entries.get(&outcome.key) {
                        hits.push(prev.clone());
                    }
                }
            }
        }

        sort_entries(&mut hits);
        (CatalogListResult { entries: hits, stats }, dirty)
    }

    fn encode(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(self.entries.len() * 256 + 4);
        p.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in self.entries.values() {
            write_str(&mut p, &e.path.to_string_lossy());
            write_str(&mut p, &e.id);
            write_str(&mut p, &e.cwd);
            write_opt_str(&mut p, e.name.as_deref());
            write_opt_str(&mut p, e.parent_session_path.as_deref());
            write_str(&mut p, &e.first_message);
            let flags = (u8::from(e.has_first_message) * FLAG_HAS_FIRST_MESSAGE)
                | (u8::from(e.last_activity_ms.is_some()) * FLAG_HAS_LAST_ACTIVITY);
            p.push(flags);
            p.extend_from_slice(&e.created_ms.to_le_bytes());
            p.extend_from_slice(&e.last_activity_ms.unwrap_or(0).to_le_bytes());
            p.extend_from_slice(&e.modified_ms.to_le_bytes());
            p.extend_from_slice(&e.message_count.to_le_bytes());
            p.extend_from_slice(&e.file_size.to_le_bytes());
            p.extend_from_slice(&e.mtime_ns.to_le_bytes());
            p.extend_from_slice(&e.indexed_bytes.to_le_bytes());
            p.extend_from_slice(&e.head_crc32.to_le_bytes());
            p.extend_from_slice(&e.tail_crc32.to_le_bytes());
        }
        let mut out = Vec::with_capacity(CATALOG_HEADER_SIZE + p.len());
        out.extend_from_slice(&CATALOG_MAGIC);
        out.extend_from_slice(&CATALOG_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc32fast::hash(&p).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&p);
        out
    }

    fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < CATALOG_HEADER_SIZE + 4
            || buf[0..4] != CATALOG_MAGIC
            || u16::from_le_bytes([buf[4], buf[5]]) != CATALOG_VERSION
        {
            return None;
        }
        let expected_crc = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let p = &buf[CATALOG_HEADER_SIZE..];
        if crc32fast::hash(p) != expected_crc {
            return None;
        }
        let mut cur = 0usize;
        let count = u32::from_le_bytes(read_arr(p, &mut cur)?) as usize;
        let mut entries = HashMap::with_capacity(count.min(16384));
        for _ in 0..count {
            let path = PathBuf::from(read_str(p, &mut cur)?);
            let id = read_str(p, &mut cur)?;
            let cwd = read_str(p, &mut cur)?;
            let name = read_opt_str(p, &mut cur)?;
            let parent_session_path = read_opt_str(p, &mut cur)?;
            let first_message = read_str(p, &mut cur)?;
            let flags = read_arr::<1>(p, &mut cur)?[0];
            let created_ms = i64::from_le_bytes(read_arr(p, &mut cur)?);
            let raw_last_act = i64::from_le_bytes(read_arr(p, &mut cur)?);
            let modified_ms = i64::from_le_bytes(read_arr(p, &mut cur)?);
            let message_count = u32::from_le_bytes(read_arr(p, &mut cur)?);
            let file_size = u64::from_le_bytes(read_arr(p, &mut cur)?);
            let mtime_ns = u64::from_le_bytes(read_arr(p, &mut cur)?);
            let indexed_bytes = u64::from_le_bytes(read_arr(p, &mut cur)?);
            let head_crc32 = u32::from_le_bytes(read_arr(p, &mut cur)?);
            let tail_crc32 = u32::from_le_bytes(read_arr(p, &mut cur)?);
            entries.insert(
                path_key(&path),
                SessionCatalogEntry {
                    path,
                    id,
                    cwd,
                    name,
                    parent_session_path,
                    created_ms,
                    last_activity_ms: (flags & FLAG_HAS_LAST_ACTIVITY != 0).then_some(raw_last_act),
                    modified_ms,
                    message_count,
                    first_message,
                    has_first_message: (flags & FLAG_HAS_FIRST_MESSAGE) != 0,
                    file_size,
                    mtime_ns,
                    indexed_bytes,
                    head_crc32,
                    tail_crc32,
                },
            );
        }
        (cur == p.len()).then_some(Self { entries })
    }
}

fn discover_jsonl_with_meta(dir: &Path) -> Vec<DiscoveredFile> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut discovered: Vec<DiscoveredFile> = rd
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str());
            let is_db = cfg!(feature = "sqlite") && ext == Some("db");
            if ext != Some("jsonl") && !is_db {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let mut file_size = meta.len();
            let mut mtime_ns = metadata_mtime_ns(&meta);
            if is_db {
                let mut wal = path.as_os_str().to_os_string();
                wal.push("-wal");
                if let Ok(wal_meta) = fs::metadata(Path::new(&wal))
                    && wal_meta.is_file()
                {
                    file_size = file_size.saturating_add(wal_meta.len());
                    mtime_ns = mtime_ns.max(metadata_mtime_ns(&wal_meta));
                }
            }
            Some(DiscoveredFile {
                path,
                file_size,
                mtime_ns,
            })
        })
        .collect();
    if cfg!(feature = "sqlite") {
        let db_stems: HashSet<PathBuf> = discovered
            .iter()
            .filter(|f| f.path.extension().and_then(|e| e.to_str()) == Some("db"))
            .map(|f| f.path.with_extension(""))
            .collect();
        if !db_stems.is_empty() {
            discovered.retain(|f| {
                f.path.extension().and_then(|e| e.to_str()) != Some("jsonl")
                    || !db_stems.contains(&f.path.with_extension(""))
            });
        }
    }
    discovered
}

fn discover_all_with_meta(
    agent_dir: &Path,
    custom_session_dir: Option<&Path>,
    threads: usize,
) -> (Vec<DiscoveredFile>, Vec<PathBuf>) {
    if let Some(custom) = custom_session_dir {
        return (discover_jsonl_with_meta(custom), vec![custom.to_path_buf()]);
    }
    let Ok(rd) = fs::read_dir(agent_dir.join("sessions")) else {
        return (Vec::new(), Vec::new());
    };
    let dirs: Vec<PathBuf> = rd
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let ft = entry.file_type().ok()?;
            (ft.is_dir() || (ft.is_symlink() && path.is_dir())).then_some(path)
        })
        .collect();
    let files = parallel_map(&dirs, threads, 16, |d| discover_jsonl_with_meta(d))
        .into_iter()
        .flatten()
        .collect();
    (files, dirs)
}

pub fn list_local_sessions(
    agent_dir: &Path,
    cwd: &Path,
    custom_session_dir: Option<&Path>,
    threads: usize,
) -> CatalogListResult {
    let default_dir = default_session_dir_for_cwd(agent_dir, cwd);
    let target_dir = custom_session_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_dir.clone());
    let filter_cwd = custom_session_dir.is_some() && !paths_equal(&target_dir, &default_dir);

    let files = discover_jsonl_with_meta(&target_dir);
    let cache_path = catalog_cache_path(agent_dir);
    let mut catalog = SessionCatalog::load(&cache_path);
    let (mut result, dirty) = catalog.scan_discovered(files, threads, &[target_dir]);
    if dirty {
        let _ = catalog.save(&cache_path);
    }
    if filter_cwd {
        result
            .entries
            .retain(|entry| session_cwd_matches(&entry.cwd, cwd));
    }
    result
}

pub fn list_all_sessions(
    agent_dir: &Path,
    custom_session_dir: Option<&Path>,
    threads: usize,
) -> CatalogListResult {
    let (files, dirs) = discover_all_with_meta(agent_dir, custom_session_dir, threads);
    let cache_path = catalog_cache_path(agent_dir);
    let mut catalog = SessionCatalog::load(&cache_path);
    let (result, dirty) = catalog.scan_discovered(files, threads, &dirs);
    if dirty {
        let _ = catalog.save(&cache_path);
    }
    result
}

pub fn local_uncached_bytes(
    agent_dir: &Path,
    cwd: &Path,
    custom_session_dir: Option<&Path>,
) -> u64 {
    let target_dir = custom_session_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_session_dir_for_cwd(agent_dir, cwd));
    let files = discover_jsonl_with_meta(&target_dir);
    if files.is_empty() {
        return 0;
    }
    SessionCatalog::load(&catalog_cache_path(agent_dir)).estimate_uncached_bytes(&files)
}

struct ScanWorkItem {
    key: String,
    path: PathBuf,
    file_size: u64,
    mtime_ns: u64,
    prev: Option<SessionCatalogEntry>,
}

enum ScanEntryStatus {
    Found(SessionCatalogEntry),
    Invalid,
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    Transient,
}

struct ScannedWorkOutcome {
    key: String,
    status: ScanEntryStatus,
    was_delta: bool,
    scanned_bytes: u64,
}

#[derive(Default)]
struct ChunkSummary {
    message_count: u32,
    saw_session_info: bool,
    latest_name: Option<String>,
    first_message: Option<String>,
    max_activity_ms: Option<i64>,
}

impl ChunkSummary {
    fn merge_from(&mut self, next: ChunkSummary) {
        self.message_count = self.message_count.saturating_add(next.message_count);
        if next.saw_session_info {
            self.saw_session_info = true;
            self.latest_name = next.latest_name;
        }
        if self.first_message.is_none() {
            self.first_message = next.first_message;
        }
        if let Some(ts) = next.max_activity_ms {
            self.max_activity_ms = Some(self.max_activity_ms.map_or(ts, |prev| prev.max(ts)));
        }
    }
}

fn indexed_crc_state(file: &File, file_size: u64, ends_with_nl: bool) -> (u64, u32, u32) {
    if !ends_with_nl {
        return (0, 0, 0);
    }
    match compute_head_tail_crc(file, file_size) {
        Ok((h, t)) => (file_size, h, t),
        Err(_) => (0, 0, 0),
    }
}

fn scan_work_item(item: &ScanWorkItem, threads: usize) -> ScannedWorkOutcome {
    let invalid = || ScannedWorkOutcome {
        key: item.key.clone(),
        status: ScanEntryStatus::Invalid,
        was_delta: false,
        scanned_bytes: 0,
    };
    if item.file_size == 0 {
        return invalid();
    }
    #[cfg(feature = "sqlite")]
    if is_sqlite_session_path(&item.path) {
        let status = scan_sqlite_file(&item.path, item.file_size, item.mtime_ns);
        return ScannedWorkOutcome {
            key: item.key.clone(),
            status,
            was_delta: false,
            scanned_bytes: 0,
        };
    }
    let Ok(file) = File::open(&item.path) else {
        return invalid();
    };

    if let Some(prev) = item.prev.as_ref()
        && prev.indexed_bytes > 0
        && item.file_size > prev.indexed_bytes
        && compute_head_tail_crc(&file, prev.indexed_bytes)
            .is_ok_and(|(h, t)| h == prev.head_crc32 && t == prev.tail_crc32)
        && let Ok((delta, ends_with_nl)) =
            scan_file_range(&file, prev.indexed_bytes, item.file_size, !prev.has_first_message, threads)
    {
        let mut next = prev.clone();
        next.message_count = next.message_count.saturating_add(delta.message_count);
        if delta.saw_session_info {
            next.name = delta.latest_name;
        }
        if !next.has_first_message
            && let Some(first) = delta.first_message
        {
            next.first_message = first;
            next.has_first_message = true;
        }
        if let Some(ts) = delta.max_activity_ms {
            next.last_activity_ms = Some(next.last_activity_ms.map_or(ts, |p| p.max(ts)));
        }
        let mtime_ms = (item.mtime_ns / 1_000_000) as i64;
        next.modified_ms = resolve_modified_ms(next.last_activity_ms, next.created_ms, mtime_ms);
        next.file_size = item.file_size;
        next.mtime_ns = item.mtime_ns;
        (next.indexed_bytes, next.head_crc32, next.tail_crc32) =
            indexed_crc_state(&file, item.file_size, ends_with_nl);
        return ScannedWorkOutcome {
            key: item.key.clone(),
            status: ScanEntryStatus::Found(next),
            was_delta: true,
            scanned_bytes: item.file_size - prev.indexed_bytes,
        };
    }

    let status = match scan_full_file(&file, &item.path, item.file_size, item.mtime_ns, threads) {
        Some(e) => ScanEntryStatus::Found(e),
        None => ScanEntryStatus::Invalid,
    };
    ScannedWorkOutcome {
        key: item.key.clone(),
        status,
        was_delta: false,
        scanned_bytes: item.file_size,
    }
}

#[cfg(feature = "sqlite")]
fn scan_sqlite_file(path: &Path, file_size: u64, mtime_ns: u64) -> ScanEntryStatus {
    let opts = StoreOptions {
        read_only: true,
        skip_quick_check: true,
        ..Default::default()
    };
    let mut store = match SessionStore::open_or_create(path, opts, false) {
        Ok(s) => s,
        Err(msg) => {
            if msg.contains("not a database") || msg.contains("malformed") {
                return ScanEntryStatus::Invalid;
            }
            return ScanEntryStatus::Transient;
        }
    };
    let summary = match store.read_summary() {
        Ok(s) => s,
        Err(msg) => {
            if msg.contains("no such table")
                || msg.contains("not a database")
                || msg.contains("malformed")
            {
                return ScanEntryStatus::Invalid;
            }
            return ScanEntryStatus::Transient;
        }
    };
    let Some(header_raw) = summary.header_line else {
        return ScanEntryStatus::Invalid;
    };
    let Ok(val) = serde_json::from_str::<Value>(&header_raw) else {
        return ScanEntryStatus::Invalid;
    };
    if val.get("type").and_then(Value::as_str) != Some("session") {
        return ScanEntryStatus::Invalid;
    }
    let Some(id) = val.get("id").and_then(Value::as_str).map(String::from) else {
        return ScanEntryStatus::Invalid;
    };
    let cwd = val.get("cwd").and_then(Value::as_str).unwrap_or("").to_string();
    let parent_session_path = val
        .get("parentSession")
        .and_then(Value::as_str)
        .map(String::from);
    let created_ms = val
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| parse_iso8601_ms(s.as_bytes()))
        .unwrap_or(0);
    let name = summary.last_session_info_seq.and_then(|seq| {
        let raw = store.read_entry_by_seq(seq, false).ok().flatten()?;
        let v: Value = serde_json::from_slice(&raw).ok()?;
        v.get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    });
    let first_msg = summary.first_user_seq.and_then(|seq| {
        let raw = store.read_entry_by_seq(seq, false).ok().flatten()?;
        let v: Value = serde_json::from_slice(&raw).ok()?;
        let content = v.get("message")?.get("content")?;
        let text = if let Some(s) = content.as_str() {
            s.trim().to_string()
        } else if let Some(arr) = content.as_array() {
            let mut parts = Vec::new();
            for block in arr {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = block.get("text").and_then(Value::as_str)
                {
                    parts.push(t);
                }
            }
            parts.join(" ").trim().to_string()
        } else {
            String::new()
        };
        if text.is_empty() {
            None
        } else {
            Some(text.chars().take(MAX_FIRST_MESSAGE_CHARS).collect())
        }
    });
    let last_activity_ms = (summary.last_ts_ms > 0).then_some(summary.last_ts_ms);
    let mtime_ms = (mtime_ns / 1_000_000) as i64;
    let modified_ms = resolve_modified_ms(last_activity_ms, created_ms, mtime_ms);
    let has_first_message = first_msg.is_some();
    let first_message = first_msg.unwrap_or_else(|| "(no messages)".to_string());
    ScanEntryStatus::Found(SessionCatalogEntry {
        path: path.to_path_buf(),
        id,
        cwd,
        name,
        parent_session_path,
        created_ms,
        last_activity_ms,
        modified_ms,
        message_count: summary.message_count.clamp(0, u32::MAX as i64) as u32,
        first_message,
        has_first_message,
        file_size,
        mtime_ns,
        indexed_bytes: 0,
        head_crc32: 0,
        tail_crc32: 0,
    })
}

fn scan_full_file(
    file: &File,
    path: &Path,
    file_size: u64,
    mtime_ns: u64,
    threads: usize,
) -> Option<SessionCatalogEntry> {
    let (header, body_start) = read_and_parse_header(file, file_size)?;
    let (summary, ends_with_nl) = if body_start < file_size {
        scan_file_range(file, body_start, file_size, true, threads).ok()?
    } else {
        (ChunkSummary::default(), true)
    };
    let mtime_ms = (mtime_ns / 1_000_000) as i64;
    let modified_ms = resolve_modified_ms(summary.max_activity_ms, header.created_ms, mtime_ms);
    let has_first_message = summary.first_message.is_some();
    let first_message = summary
        .first_message
        .unwrap_or_else(|| "(no messages)".to_string());
    let (indexed_bytes, head_crc32, tail_crc32) = indexed_crc_state(file, file_size, ends_with_nl);
    Some(SessionCatalogEntry {
        path: path.to_path_buf(),
        id: header.id,
        cwd: header.cwd,
        name: summary.latest_name,
        parent_session_path: header.parent_session_path,
        created_ms: header.created_ms,
        last_activity_ms: summary.max_activity_ms,
        modified_ms,
        message_count: summary.message_count,
        first_message,
        has_first_message,
        file_size,
        mtime_ns,
        indexed_bytes,
        head_crc32,
        tail_crc32,
    })
}

struct ParsedHeader {
    id: String,
    cwd: String,
    parent_session_path: Option<String>,
    created_ms: i64,
}

fn read_and_parse_header(file: &File, file_size: u64) -> Option<(ParsedHeader, u64)> {
    let mut pos = 0u64;
    let mut line_buf = Vec::with_capacity(4096);
    let mut chunk = vec![0u8; 64 * 1024];

    while pos < file_size {
        let to_read = ((file_size - pos) as usize).min(chunk.len());
        let n = read_at(file, &mut chunk[..to_read], pos).ok()?;
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        let mut cur = 0usize;
        while cur < slice.len() {
            if let Some(nl_rel) = memchr(b'\n', &slice[cur..]) {
                let nl = cur + nl_rel;
                let line_end_off = pos + nl as u64 + 1;
                let candidate = if line_buf.is_empty() {
                    slice[cur..nl].trim_ascii()
                } else {
                    line_buf.extend_from_slice(&slice[cur..nl]);
                    line_buf.trim_ascii()
                };
                if !candidate.is_empty() {
                    return Some((parse_header_json(candidate)?, line_end_off));
                }
                line_buf.clear();
                cur = nl + 1;
            } else {
                if line_buf.len() + (slice.len() - cur) > 2 * 1024 * 1024 {
                    return None;
                }
                line_buf.extend_from_slice(&slice[cur..]);
                break;
            }
        }
        pos += n as u64;
    }

    let candidate = line_buf.trim_ascii();
    (!candidate.is_empty())
        .then(|| parse_header_json(candidate).map(|h| (h, file_size)))
        .flatten()
}

fn parse_header_json(raw: &[u8]) -> Option<ParsedHeader> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    let obj = v.as_object()?;
    if obj.get("type")?.as_str()? != "session" {
        return None;
    }
    Some(ParsedHeader {
        id: obj.get("id")?.as_str()?.to_string(),
        cwd: obj.get("cwd").and_then(Value::as_str).unwrap_or("").to_string(),
        parent_session_path: obj
            .get("parentSession")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        created_ms: obj
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| parse_iso8601_ms(s.as_bytes()))
            .unwrap_or(0),
    })
}

fn scan_file_range(
    file: &File,
    start_off: u64,
    end_off: u64,
    need_first_message: bool,
    threads: usize,
) -> io::Result<(ChunkSummary, bool)> {
    if start_off >= end_off {
        return Ok((ChunkSummary::default(), true));
    }
    let mut last_byte = [0u8; 1];
    let ends_with_nl = read_exact_at(file, &mut last_byte, end_off - 1).is_ok() && last_byte[0] == b'\n';
    let span = end_off - start_off;
    let workers = if span < LARGE_SCAN_THRESHOLD_BYTES || threads <= 1 {
        1
    } else {
        threads.min((span / (4 * 1024 * 1024)) as usize).max(1)
    };
    if workers == 1 {
        return Ok((scan_single_range(file, start_off, end_off, need_first_message)?, ends_with_nl));
    }

    let mut bounds = Vec::with_capacity(workers + 1);
    bounds.push(start_off);
    let step = span / workers as u64;
    for i in 1..workers {
        let approx = start_off + step * i as u64;
        let prev = *bounds.last().unwrap_or(&start_off);
        if approx > prev && approx < end_off {
            let aligned = find_next_newline(file, approx, end_off)?;
            if aligned > prev && aligned < end_off {
                bounds.push(aligned);
            }
        }
    }
    bounds.push(end_off);

    let parts: io::Result<Vec<ChunkSummary>> = std::thread::scope(|s| {
        let handles: Vec<_> = bounds
            .windows(2)
            .map(|w| {
                let (lo, hi) = (w[0], w[1]);
                s.spawn(move || scan_single_range(file, lo, hi, need_first_message))
            })
            .collect();
        let mut out = Vec::with_capacity(handles.len());
        for h in handles {
            out.push(h.join().map_err(|_| io::Error::other("catalog scanner worker panicked"))??);
        }
        Ok(out)
    });
    let mut merged = ChunkSummary::default();
    for part in parts? {
        merged.merge_from(part);
    }
    Ok((merged, ends_with_nl))
}

fn scan_single_range(
    file: &File,
    start_off: u64,
    end_off: u64,
    need_first_message: bool,
) -> io::Result<ChunkSummary> {
    let mut summary = ChunkSummary::default();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    let mut carry = Vec::new();
    let mut pos = start_off;

    while pos < end_off {
        let to_read = ((end_off - pos) as usize).min(buf.len());
        let n = read_at(file, &mut buf[..to_read], pos)?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        let mut cur = 0usize;
        while cur < slice.len() {
            if let Some(nl_rel) = memchr(b'\n', &slice[cur..]) {
                let nl = cur + nl_rel;
                if carry.is_empty() {
                    process_line(&slice[cur..nl], need_first_message, &mut summary);
                } else {
                    carry.extend_from_slice(&slice[cur..nl]);
                    process_line(&carry, need_first_message, &mut summary);
                    carry.clear();
                }
                cur = nl + 1;
            } else {
                carry.extend_from_slice(&slice[cur..]);
                break;
            }
        }
        pos += n as u64;
    }
    if !carry.is_empty() {
        process_line(&carry, need_first_message, &mut summary);
    }
    Ok(summary)
}

#[inline]
fn process_line(raw: &[u8], need_first_message: bool, out: &mut ChunkSummary) {
    let line = raw.trim_ascii();
    if line.len() < 12 || line[0] != b'{' || line[line.len() - 1] != b'}' {
        return;
    }
    if let Some(rest) = line.strip_prefix(b"{\"type\":\"") {
        if rest.starts_with(b"message\"") {
            process_fast_message_line(line, need_first_message, out);
            return;
        }
        if rest.starts_with(b"session_info\"") {
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                apply_session_info_value(&v, out);
            }
            return;
        }
        if let Some(q) = memchr(b'"', rest)
            && q > 0
            && q < 48
            && rest.get(q + 1).is_some_and(|&b| b == b',' || b == b'}')
        {
            return;
        }
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    match v.get("type").and_then(Value::as_str) {
        Some("session_info") => apply_session_info_value(&v, out),
        Some("message") => {
            out.message_count = out.message_count.saturating_add(1);
            apply_parsed_message_value(&v, need_first_message, out);
        }
        _ => {}
    }
}

#[inline]
fn process_fast_message_line(line: &[u8], need_first_message: bool, out: &mut ChunkSummary) {
    out.message_count = out.message_count.saturating_add(1);
    let mut i = 18usize;
    let mut entry_ts_ms: Option<i64> = None;
    let mut role_kind: u8 = 0;
    let mut has_content = false;
    let mut msg_ts_ms: Option<i64> = None;
    let mut saw_message = false;

    while i < line.len() {
        i = skip_ws(line, i);
        match line.get(i).copied() {
            None | Some(b'}') => break,
            Some(b',') => {
                i += 1;
                continue;
            }
            Some(b'"') => {}
            Some(_) => {
                match serde_json::from_slice::<Value>(line) {
                    Ok(v) => apply_parsed_message_value(&v, need_first_message, out),
                    Err(_) => out.message_count = out.message_count.saturating_sub(1),
                }
                return;
            }
        }
        let Some((key, _, after_key)) = scan_json_string_raw(line, i) else {
            return;
        };
        i = skip_ws(line, after_key);
        if line.get(i) != Some(&b':') {
            return;
        }
        i = skip_ws(line, i + 1);
        if i >= line.len() {
            return;
        }
        if key == b"timestamp" && line[i] == b'"' {
            let Some((raw_ts, has_esc, end)) = scan_json_string_raw(line, i) else {
                return;
            };
            if !has_esc {
                entry_ts_ms = parse_iso8601_ms(raw_ts);
            }
            i = end;
        } else if key == b"message" && line[i] == b'{' {
            saw_message = true;
            let (rk, hc, mts, after_msg) = scan_message_object(line, i);
            (role_kind, has_content, msg_ts_ms) = (rk, hc, mts);
            if rk == 3 {
                return;
            }
            match after_msg {
                Some(end) if entry_ts_ms.is_none() && msg_ts_ms.is_none() => i = end,
                _ => break,
            }
        } else {
            let Some(next) = skip_json_value(line, i) else {
                return;
            };
            i = next;
        }
    }

    if !saw_message || !has_content || (role_kind != 1 && role_kind != 2) {
        return;
    }
    if let Some(ts) = msg_ts_ms.or(entry_ts_ms) {
        out.max_activity_ms = Some(out.max_activity_ms.map_or(ts, |prev| prev.max(ts)));
    }
    if role_kind == 1
        && need_first_message
        && out.first_message.is_none()
        && let Ok(v) = serde_json::from_slice::<Value>(line)
        && let Some(msg) = v.get("message")
        && let Some(text) = extract_text_content_from_value(msg)
        && !text.is_empty()
    {
        out.first_message = Some(truncate_chars(&text, MAX_FIRST_MESSAGE_CHARS));
    }
}

fn scan_message_object(buf: &[u8], open_brace: usize) -> (u8, bool, Option<i64>, Option<usize>) {
    let mut i = open_brace + 1;
    let mut role_kind: u8 = 0;
    let mut has_content = false;
    let mut msg_ts_ms: Option<i64> = None;

    while i < buf.len() {
        i = skip_ws(buf, i);
        match buf.get(i).copied() {
            Some(b',') => {
                i += 1;
                continue;
            }
            Some(b'}') => return (role_kind, has_content, msg_ts_ms, Some(i + 1)),
            Some(b'"') => {}
            _ => return (role_kind, has_content, msg_ts_ms, None),
        }
        let Some((key, _, after_key)) = scan_json_string_raw(buf, i) else {
            return (role_kind, has_content, msg_ts_ms, None);
        };
        i = skip_ws(buf, after_key);
        if buf.get(i) != Some(&b':') {
            return (role_kind, has_content, msg_ts_ms, None);
        }
        i = skip_ws(buf, i + 1);
        if i >= buf.len() {
            return (role_kind, has_content, msg_ts_ms, None);
        }
        if key == b"role" && buf[i] == b'"' {
            let Some((val, _, end)) = scan_json_string_raw(buf, i) else {
                return (role_kind, has_content, msg_ts_ms, None);
            };
            role_kind = match val {
                b"user" => 1,
                b"assistant" => 2,
                _ => return (3, false, None, None),
            };
            i = end;
        } else if key == b"content" {
            has_content = true;
            let Some(next) = skip_json_value(buf, i) else {
                return (role_kind, has_content, msg_ts_ms, None);
            };
            i = next;
        } else if key == b"timestamp" {
            if let Some((ts, end)) = parse_i64_number(buf, i) {
                msg_ts_ms = Some(ts);
                i = end;
            } else {
                let Some(next) = skip_json_value(buf, i) else {
                    return (role_kind, has_content, msg_ts_ms, None);
                };
                i = next;
            }
            if role_kind != 0 && has_content {
                return (role_kind, has_content, msg_ts_ms, None);
            }
        } else {
            let Some(next) = skip_json_value(buf, i) else {
                return (role_kind, has_content, msg_ts_ms, None);
            };
            i = next;
        }
    }
    (role_kind, has_content, msg_ts_ms, None)
}

fn apply_session_info_value(v: &Value, out: &mut ChunkSummary) {
    if v.get("type").and_then(Value::as_str) != Some("session_info") {
        return;
    }
    out.saw_session_info = true;
    out.latest_name = v
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
}

fn apply_parsed_message_value(v: &Value, need_first_message: bool, out: &mut ChunkSummary) {
    let Some(msg) = v.get("message").and_then(Value::as_object) else {
        return;
    };
    let Some(role) = msg.get("role").and_then(Value::as_str) else {
        return;
    };
    if !msg.contains_key("content") || (role != "user" && role != "assistant") {
        return;
    }
    let msg_ts = msg
        .get("timestamp")
        .and_then(|t| t.as_i64().or_else(|| t.as_f64().map(|f| f as i64)));
    let entry_ts = v
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| parse_iso8601_ms(s.as_bytes()));
    if let Some(ts) = msg_ts.or(entry_ts) {
        out.max_activity_ms = Some(out.max_activity_ms.map_or(ts, |prev| prev.max(ts)));
    }
    if role == "user"
        && need_first_message
        && out.first_message.is_none()
        && let Some(msg_val) = v.get("message")
        && let Some(text) = extract_text_content_from_value(msg_val)
        && !text.is_empty()
    {
        out.first_message = Some(truncate_chars(&text, MAX_FIRST_MESSAGE_CHARS));
    }
}

fn extract_text_content_from_value(msg: &Value) -> Option<String> {
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let parts: Vec<&str> = content
        .as_array()?
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    Some(parts.join(" "))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn resolve_modified_ms(last_activity_ms: Option<i64>, created_ms: i64, mtime_ms: i64) -> i64 {
    last_activity_ms
        .filter(|&ts| ts > 0)
        .or((created_ms > 0).then_some(created_ms))
        .unwrap_or(mtime_ms)
}

fn sort_entries(entries: &mut [SessionCatalogEntry]) {
    entries.sort_by(|a, b| {
        b.modified_ms.cmp(&a.modified_ms).then_with(|| {
            let a_name = a.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let b_name = b.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            b_name.cmp(a_name)
        })
    });
}

fn compute_head_tail_crc(file: &File, indexed_bytes: u64) -> io::Result<(u32, u32)> {
    if indexed_bytes == 0 {
        return Ok((0, 0));
    }
    let sample_len = (BOUNDARY_SAMPLE_BYTES as u64).min(indexed_bytes) as usize;
    let mut buf = vec![0u8; sample_len];
    read_exact_at(file, &mut buf, 0)?;
    let head = crc32fast::hash(&buf);
    read_exact_at(file, &mut buf, indexed_bytes - sample_len as u64)?;
    Ok((head, crc32fast::hash(&buf)))
}

fn metadata_mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos().min(u64::MAX as u128) as u64)
}

#[inline]
fn parse_i64_number(buf: &[u8], pos: usize) -> Option<(i64, usize)> {
    let mut i = pos;
    let neg = buf.get(i) == Some(&b'-');
    if neg {
        i += 1;
    }
    let mut val = 0u64;
    let mut any = false;
    while let Some(&b) = buf.get(i) {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            break;
        }
        val = val.saturating_mul(10).saturating_add(u64::from(d));
        any = true;
        i += 1;
    }
    if !any {
        return None;
    }
    if buf.get(i).is_some_and(|b| matches!(b, b'.' | b'e' | b'E')) {
        let end = skip_json_value(buf, pos)?;
        let f = std::str::from_utf8(&buf[pos..end]).ok()?.parse::<f64>().ok()?;
        return f.is_finite().then_some((f as i64, end));
    }
    let clamped = val.min(i64::MAX as u64) as i64;
    Some((if neg { -clamped } else { clamped }, i))
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn write_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(v) => {
            out.push(1);
            write_str(out, v);
        }
        None => out.push(0),
    }
}

fn read_arr<const N: usize>(buf: &[u8], cur: &mut usize) -> Option<[u8; N]> {
    let slice = buf.get(*cur..*cur + N)?;
    *cur += N;
    slice.try_into().ok()
}

fn read_str(buf: &[u8], cur: &mut usize) -> Option<String> {
    let len = u32::from_le_bytes(read_arr(buf, cur)?) as usize;
    let slice = buf.get(*cur..*cur + len)?;
    *cur += len;
    String::from_utf8(slice.to_vec()).ok()
}

fn read_opt_str(buf: &[u8], cur: &mut usize) -> Option<Option<String>> {
    match read_arr::<1>(buf, cur)?[0] {
        0 => Some(None),
        1 => Some(Some(read_str(buf, cur)?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "metis-catalog-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scans_caches_and_incrementally_updates_session_catalog() {
        let root = temp_dir("inc");
        let cwd = root.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let sess_dir = default_session_dir_for_cwd(&root, &cwd);
        fs::create_dir_all(&sess_dir).unwrap();
        let jsonl = sess_dir.join("2026-12-01T00-00-00-000Z_sess-1.jsonl");
        let mut f = File::create(&jsonl).unwrap();
        writeln!(
            f,
            r#"{{"type":"session","version":3,"id":"sess-1","timestamp":"2026-12-01T00:00:00.000Z","cwd":{}}}"#,
            serde_json::to_string(&cwd.to_string_lossy()).unwrap()
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"u1","parentId":null,"timestamp":"2026-12-01T00:00:05.000Z","#,
                r#""message":{{"role":"user","content":[{{"type":"text","text":"Hello world"}}],"timestamp":1764547205000}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"tr1","parentId":"u1","timestamp":"2026-12-01T00:00:06.000Z","#,
                r#""message":{{"role":"toolResult","content":"huge payload","timestamp":1764547299000}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"session_info","id":"si1","parentId":"tr1","timestamp":"2026-12-01T00:00:07.000Z","name":"First Name"}}"#
        )
        .unwrap();
        drop(f);

        let cold = list_local_sessions(&root, &cwd, None, 2);
        assert_eq!(cold.stats.cold_scans, 1);
        assert_eq!(cold.stats.cache_hits, 0);
        assert_eq!(cold.entries.len(), 1);
        let e = &cold.entries[0];
        assert_eq!(e.id, "sess-1");
        assert_eq!(e.name.as_deref(), Some("First Name"));
        assert_eq!(e.message_count, 2);
        assert_eq!(e.first_message, "Hello world");
        assert_eq!(e.modified_ms, 1764547205000);

        let warm = list_local_sessions(&root, &cwd, None, 2);
        assert_eq!(warm.stats.cache_hits, 1);
        assert_eq!(warm.stats.cold_scans, 0);
        assert_eq!(warm.stats.scanned_bytes, 0);

        let mut af = OpenOptions::new().append(true).open(&jsonl).unwrap();
        writeln!(
            af,
            concat!(
                r#"{{"type":"message","id":"a1","parentId":"si1","timestamp":"2026-12-01T00:01:00.000Z","#,
                r#""message":{{"role":"assistant","content":[{{"type":"text","text":"Reply"}}],"timestamp":1764547260000}}}}"#
            )
        )
        .unwrap();
        writeln!(
            af,
            r#"{{"type":"session_info","id":"si2","parentId":"a1","timestamp":"2026-12-01T00:01:01.000Z","name":"Renamed"}}"#
        )
        .unwrap();
        drop(af);

        let delta = list_local_sessions(&root, &cwd, None, 2);
        assert_eq!(delta.stats.delta_hits, 1);
        assert_eq!(delta.stats.cold_scans, 0);
        let e2 = &delta.entries[0];
        assert_eq!(e2.message_count, 3);
        assert_eq!(e2.name.as_deref(), Some("Renamed"));
        assert_eq!(e2.modified_ms, 1764547260000);
        assert_eq!(e2.first_message, "Hello world");

        let mut af2 = OpenOptions::new().append(true).open(&jsonl).unwrap();
        writeln!(
            af2,
            r#"{{"type":"session_info","id":"si3","parentId":"si2","timestamp":"2026-12-01T00:01:02.000Z","name":""}}"#
        )
        .unwrap();
        drop(af2);

        let cleared = list_local_sessions(&root, &cwd, None, 2);
        assert_eq!(cleared.stats.delta_hits, 1);
        assert_eq!(cleared.entries[0].name, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn handles_reordered_keys_and_multi_chunk_merge() {
        let root = temp_dir("reordered");
        let cwd = root.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let sess_dir = default_session_dir_for_cwd(&root, &cwd);
        fs::create_dir_all(&sess_dir).unwrap();
        let jsonl = sess_dir.join("2026-12-01T00-00-00-000Z_sess-2.jsonl");
        let mut f = File::create(&jsonl).unwrap();
        writeln!(
            f,
            r#"{{"id":"sess-2","type":"session","timestamp":"2026-12-01T00:00:00.000Z","cwd":{}}}"#,
            serde_json::to_string(&cwd.to_string_lossy()).unwrap()
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"id":"m1","message":{{"content":"First prompt","role":"user"}},"type":"message","timestamp":"2026-12-01T00:00:10.000Z"}}"#
        )
        .unwrap();
        writeln!(f, "not valid json").unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"m2","timestamp":"2026-12-01T00:00:20.000Z","message":{{"role":"assistant","#,
                r#""content":[{{"type":"text","text":"fake \"timestamp\":9999999999999"}}],"timestamp":1796083220000}}}}"#
            )
        )
        .unwrap();
        drop(f);

        let res = list_local_sessions(&root, &cwd, None, 2);
        assert_eq!(res.entries.len(), 1);
        let e = &res.entries[0];
        assert_eq!(e.message_count, 2);
        assert_eq!(e.first_message, "First prompt");
        assert_eq!(e.modified_ms, 1796083220000);
        let _ = fs::remove_dir_all(&root);
    }
}
