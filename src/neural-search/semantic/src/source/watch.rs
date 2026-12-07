//! Zero-miss Linux inotify incremental source verification for daemon mode.
//! Any ambiguity, topology change, overflow, or incomplete watch falls back to full SHA-256.
use crate::{
    Result, request,
    source::snapshot::{self, SourceSnapshot},
};
use std::{
    collections::{HashMap, HashSet},
    ffi::{CString, OsStr},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

pub(crate) const MAX_WATCHES_PER_SCOPE: usize = 16_384;
const MAX_WATCHED_SCOPES: usize = 4;
const MAX_DIRTY_FILES: usize = 64;
const WATCH_MASK: u32 = libc::IN_MODIFY
    | libc::IN_CLOSE_WRITE
    | libc::IN_ATTRIB
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;
const LEDGER_WATCH_MASK: u32 = libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;
const FATAL_MASK: u32 = libc::IN_Q_OVERFLOW
    | libc::IN_UNMOUNT
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_IGNORED;

#[repr(align(8))]
struct EventBuf([u8; 16 * 1024]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub ctime: i64,
    pub ctime_nsec: i64,
    pub is_dir: bool,
    pub is_file: bool,
}

impl FileStamp {
    pub(crate) fn from_metadata(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
            is_dir: m.is_dir(),
            is_file: m.is_file(),
        }
    }

    pub(crate) fn same_inode(self, other: Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.is_dir == other.is_dir
            && self.is_file == other.is_file
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathStamp {
    Missing,
    Present(FileStamp),
}

impl PathStamp {
    pub(crate) fn capture(path: &Path) -> io::Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(Self::Present(FileStamp::from_metadata(&meta))),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(Self::Missing)
            }
            Err(e) => Err(e),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExcludeKey {
    pub cache_dir: PathBuf,
    pub ledger: PathBuf,
    pub roots_stamp: PathStamp,
}

#[derive(Clone, Debug)]
struct IgnoreStamps {
    entries: Vec<(PathBuf, PathStamp)>,
}

impl IgnoreStamps {
    fn capture(scope: &Path) -> io::Result<Self> {
        let mut paths = Vec::new();
        let mut cursor = Some(scope);
        while let Some(dir) = cursor {
            let git_entry = dir.join(".git");
            paths.push(git_entry.clone());
            paths.push(git_entry.join("info/exclude"));
            // Worktrees store a `.git` file pointing at the gitdir.
            if let Ok(meta) = std::fs::symlink_metadata(&git_entry)
                && meta.is_file()
                && meta.len() <= 4096
                && let Ok(text) = std::fs::read_to_string(&git_entry)
                && let Some(raw) = text.trim().strip_prefix("gitdir:")
            {
                let gitdir = Path::new(raw.trim());
                let resolved = if gitdir.is_absolute() {
                    gitdir.to_path_buf()
                } else {
                    dir.join(gitdir)
                };
                paths.push(resolved.join("info/exclude"));
                let commondir_file = resolved.join("commondir");
                if let Ok(common_raw) = std::fs::read_to_string(&commondir_file) {
                    let common = Path::new(common_raw.trim());
                    let common_dir = if common.is_absolute() {
                        common.to_path_buf()
                    } else {
                        resolved.join(common)
                    };
                    paths.push(common_dir.join("info/exclude"));
                }
            }
            if dir != scope {
                paths.push(dir.join(".gitignore"));
                paths.push(dir.join(".ignore"));
                paths.push(dir.join(".rgignore"));
            }
            cursor = dir.parent();
        }
        if let Some(home) = request::var_os("HOME").map(PathBuf::from) {
            paths.push(home.join(".gitconfig"));
            paths.push(home.join(".config/git/config"));
            paths.push(home.join(".config/git/ignore"));
        }
        if let Some(xdg) = request::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
            paths.push(xdg.join("git/config"));
            paths.push(xdg.join("git/ignore"));
        }
        paths.push(PathBuf::from("/etc/gitconfig"));
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            entries.push((path.clone(), PathStamp::capture(&path)?));
        }
        Ok(Self { entries })
    }

    fn matches(&self) -> bool {
        self.entries
            .iter()
            .all(|(path, expected)| PathStamp::capture(path).is_ok_and(|now| now == *expected))
    }
}

fn init_inotify() -> io::Result<OwnedFd> {
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn add_watch(fd: &OwnedFd, path: &Path, mask: u32) -> io::Result<libc::c_int> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in watch path"))?;
    let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), cpath.as_ptr(), mask) };
    if wd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(wd)
}

enum DrainStep {
    Continue,
    StopFallback,
}

fn drain_raw(fd: &OwnedFd, mut visit: impl FnMut(libc::c_int, u32, &[u8]) -> DrainStep) -> bool {
    let mut buf = EventBuf([0u8; 16 * 1024]);
    let header_size = std::mem::size_of::<libc::inotify_event>();
    loop {
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.0.as_mut_ptr().cast(),
                buf.0.len(),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return true,
                _ => return false,
            }
        }
        if n == 0 {
            return true;
        }
        let n = n as usize;
        let mut offset = 0usize;
        while offset < n {
            if n - offset < header_size {
                return false;
            }
            let ev: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buf.0.as_ptr().add(offset).cast()) };
            let name_len = ev.len as usize;
            let Some(step) = header_size.checked_add(name_len) else {
                return false;
            };
            if offset + step > n {
                return false;
            }
            let raw_name = &buf.0[offset + header_size..offset + step];
            let end = raw_name
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(raw_name.len());
            let name = &raw_name[..end];
            offset += step;
            if matches!(visit(ev.wd, ev.mask, name), DrainStep::StopFallback) {
                return false;
            }
        }
    }
}

enum WatchMode {
    Directory {
        wd_to_dir: HashMap<libc::c_int, Vec<u8>>,
        ignore_stamps: IgnoreStamps,
    },
    SingleFile {
        parent: PathBuf,
        file_name: Vec<u8>,
    },
}

pub(crate) struct PendingWatch {
    scope: PathBuf,
    root_stamp: FileStamp,
    fd: OwnedFd,
    mode: WatchMode,
    watched_dirs: HashSet<PathBuf>,
}

impl PendingWatch {
    pub(crate) fn begin(
        scope: &Path,
        exclude: &(impl Fn(&Path) -> bool + Sync),
        abort: Option<&AtomicBool>,
    ) -> Option<Self> {
        Self::begin_with_cap(scope, exclude, MAX_WATCHES_PER_SCOPE, abort)
    }

    pub(crate) fn begin_with_cap(
        scope: &Path,
        exclude: &(impl Fn(&Path) -> bool + Sync),
        max_watches: usize,
        abort: Option<&AtomicBool>,
    ) -> Option<Self> {
        let PathStamp::Present(root_stamp) = PathStamp::capture(scope).ok()? else {
            return None;
        };
        if !root_stamp.is_dir && !root_stamp.is_file {
            return None;
        }
        let fd = init_inotify().ok()?;
        if root_stamp.is_file {
            let parent = scope.parent()?.to_path_buf();
            let file_name = scope.file_name()?.as_bytes().to_vec();
            add_watch(&fd, &parent, WATCH_MASK).ok()?;
            return Some(Self {
                scope: scope.to_path_buf(),
                root_stamp,
                fd,
                mode: WatchMode::SingleFile { parent, file_name },
                watched_dirs: HashSet::new(),
            });
        }
        let ignore_stamps = IgnoreStamps::capture(scope).ok()?;
        let dirs = snapshot::discover_dirs(scope, exclude, max_watches, abort)
            .ok()??;
        if dirs.is_empty() {
            return None;
        }
        let mut wd_to_dir = HashMap::with_capacity(dirs.len());
        let mut watched_dirs = HashSet::with_capacity(dirs.len());
        for dir in dirs {
            let rel = dir.strip_prefix(scope).ok()?;
            let rel_bytes = rel.as_os_str().as_bytes().to_vec();
            let wd = add_watch(&fd, &dir, WATCH_MASK).ok()?;
            if let Some(prev) = wd_to_dir.insert(wd, rel_bytes.clone())
                && prev != rel_bytes
            {
                return None;
            }
            watched_dirs.insert(dir);
        }
        if !watched_dirs.contains(scope) {
            return None;
        }
        Some(Self {
            scope: scope.to_path_buf(),
            root_stamp,
            fd,
            mode: WatchMode::Directory {
                wd_to_dir,
                ignore_stamps,
            },
            watched_dirs,
        })
    }

    pub(crate) fn finish(
        self,
        captured_dirs: &[PathBuf],
        exclude_key: ExcludeKey,
        snapshot: Arc<SourceSnapshot>,
        snapshot_gen: u64,
    ) -> Option<ScopeWatcher> {
        let PathStamp::Present(now_root) = PathStamp::capture(&self.scope).ok()? else {
            return None;
        };
        if !self.root_stamp.same_inode(now_root) {
            return None;
        }
        match &self.mode {
            WatchMode::Directory { ignore_stamps, .. } => {
                if !ignore_stamps.matches() {
                    return None;
                }
                for dir in captured_dirs {
                    if !self.watched_dirs.contains(dir) {
                        return None;
                    }
                }
                let mut saw_event = false;
                if !drain_raw(&self.fd, |_, _, _| {
                    saw_event = true;
                    DrainStep::StopFallback
                }) || saw_event
                {
                    return None;
                }
            }
            WatchMode::SingleFile { file_name, .. } => {
                if self.root_stamp != now_root {
                    return None;
                }
                let mut saw_relevant = false;
                let ok = drain_raw(&self.fd, |_, mask, name| {
                    if (mask & FATAL_MASK) != 0 || name == file_name.as_slice() {
                        saw_relevant = true;
                        DrainStep::StopFallback
                    } else {
                        DrainStep::Continue
                    }
                });
                if !ok || saw_relevant {
                    return None;
                }
            }
        }
        Some(ScopeWatcher {
            scope: self.scope,
            root_stamp: self.root_stamp,
            exclude_key,
            snapshot,
            snapshot_gen,
            fd: self.fd,
            mode: self.mode,
            valid: true,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchOutcome {
    Verified,
    Changed,
    Fallback,
}

pub(crate) struct ScopeWatcher {
    scope: PathBuf,
    root_stamp: FileStamp,
    exclude_key: ExcludeKey,
    snapshot: Arc<SourceSnapshot>,
    snapshot_gen: u64,
    fd: OwnedFd,
    mode: WatchMode,
    valid: bool,
}

impl ScopeWatcher {
    fn snapshot_matches(&self, expected: &SourceSnapshot, expected_gen: u64) -> bool {
        if expected_gen != 0 && self.snapshot_gen == expected_gen {
            return true;
        }
        *self.snapshot == *expected
    }

    fn verify_root_and_ignores(&self, strict_file_stamp: bool) -> bool {
        let Ok(PathStamp::Present(now)) = PathStamp::capture(&self.scope) else {
            return false;
        };
        if !self.root_stamp.same_inode(now) {
            return false;
        }
        match &self.mode {
            WatchMode::Directory { ignore_stamps, .. } => ignore_stamps.matches(),
            WatchMode::SingleFile { .. } => !strict_file_stamp || self.root_stamp == now,
        }
    }

    fn drain_dirty(&self) -> Option<Vec<usize>> {
        let mut dirty = Vec::new();
        let mut overflow_or_ambiguous = false;
        let allowed_mask = libc::IN_MODIFY | libc::IN_CLOSE_WRITE;
        let ok = drain_raw(&self.fd, |wd, mask, name| {
            if (mask & FATAL_MASK) != 0 {
                overflow_or_ambiguous = true;
                return DrainStep::StopFallback;
            }
            match &self.mode {
                WatchMode::SingleFile { file_name, .. } => {
                    if name != file_name.as_slice() {
                        return DrainStep::Continue;
                    }
                    if (mask & !allowed_mask) != 0 || self.snapshot.files.len() != 1 {
                        overflow_or_ambiguous = true;
                        return DrainStep::StopFallback;
                    }
                    if dirty.is_empty() {
                        dirty.push(0);
                    }
                    DrainStep::Continue
                }
                WatchMode::Directory { wd_to_dir, .. } => {
                    if (mask & !allowed_mask) != 0 || name.is_empty() || name[0] == b'.' {
                        overflow_or_ambiguous = true;
                        return DrainStep::StopFallback;
                    }
                    let Some(rel_dir) = wd_to_dir.get(&wd) else {
                        overflow_or_ambiguous = true;
                        return DrainStep::StopFallback;
                    };
                    let mut rel_path = Vec::with_capacity(2 + rel_dir.len() + 1 + name.len());
                    rel_path.extend_from_slice(b"./");
                    if !rel_dir.is_empty() {
                        rel_path.extend_from_slice(rel_dir);
                        rel_path.push(b'/');
                    }
                    rel_path.extend_from_slice(name);
                    let Ok(idx) = self
                        .snapshot
                        .files
                        .binary_search_by(|f| f.path.as_slice().cmp(&rel_path))
                    else {
                        overflow_or_ambiguous = true;
                        return DrainStep::StopFallback;
                    };
                    if !dirty.contains(&idx) {
                        if dirty.len() >= MAX_DIRTY_FILES {
                            overflow_or_ambiguous = true;
                            return DrainStep::StopFallback;
                        }
                        dirty.push(idx);
                    }
                    DrainStep::Continue
                }
            }
        });
        if !ok || overflow_or_ambiguous {
            return None;
        }
        Some(dirty)
    }

    fn fail(&mut self, outcome: WatchOutcome) -> Result<WatchOutcome> {
        self.valid = false;
        Ok(outcome)
    }

    pub(crate) fn verify(
        &mut self,
        expected_snapshot: &SourceSnapshot,
        expected_gen: u64,
    ) -> Result<WatchOutcome> {
        if !self.valid || !self.snapshot_matches(expected_snapshot, expected_gen) {
            return self.fail(WatchOutcome::Fallback);
        }
        let Some(dirty) = self.drain_dirty() else {
            return self.fail(WatchOutcome::Fallback);
        };
        if dirty.is_empty() {
            return if self.verify_root_and_ignores(true) {
                Ok(WatchOutcome::Verified)
            } else {
                self.fail(WatchOutcome::Fallback)
            };
        }
        if !self.verify_root_and_ignores(false) {
            return self.fail(WatchOutcome::Fallback);
        }
        let base_root: &Path = match &self.mode {
            WatchMode::Directory { .. } => &self.scope,
            WatchMode::SingleFile { parent, .. } => parent,
        };
        for idx in dirty {
            if let Err(err) = request::check() {
                self.invalidate();
                return Err(err);
            }
            let raw = &self.snapshot.files[idx].path;
            let rel = Path::new(OsStr::from_bytes(raw));
            let rel = rel.strip_prefix(".").unwrap_or(rel);
            let full = base_root.join(rel);
            let meta = match std::fs::symlink_metadata(&full) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return self.fail(WatchOutcome::Changed);
                }
                Err(_) => return self.fail(WatchOutcome::Fallback),
            };
            if !meta.is_file() {
                return self.fail(WatchOutcome::Fallback);
            }
            let digest = match snapshot::file_sha256(&full) {
                Ok(d) => d,
                Err(err) => {
                    if let Err(cancel_err) = request::check() {
                        self.invalidate();
                        return Err(cancel_err);
                    }
                    let outcome = if err
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                    {
                        WatchOutcome::Changed
                    } else {
                        WatchOutcome::Fallback
                    };
                    return self.fail(outcome);
                }
            };
            if digest != self.snapshot.files[idx].digest {
                return self.fail(WatchOutcome::Changed);
            }
        }
        // Re-drain after hashing so concurrent edits during re-hash cannot be missed.
        let Some(post_dirty) = self.drain_dirty() else {
            return self.fail(WatchOutcome::Fallback);
        };
        if !post_dirty.is_empty() || !self.verify_root_and_ignores(false) {
            return self.fail(WatchOutcome::Fallback);
        }
        if let WatchMode::SingleFile { .. } = &self.mode
            && let Ok(PathStamp::Present(now)) = PathStamp::capture(&self.scope)
        {
            self.root_stamp = now;
        }
        Ok(WatchOutcome::Verified)
    }

    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }
}

struct WatchEntry {
    scope: PathBuf,
    exclude_key: ExcludeKey,
    watcher: Arc<Mutex<ScopeWatcher>>,
    last_used: u64,
}

#[derive(Default)]
pub(crate) struct ScopeWatchCache {
    entries: Mutex<Vec<WatchEntry>>,
    tick: AtomicU64,
}

impl ScopeWatchCache {
    pub(crate) fn verify(
        &self,
        scope: &Path,
        exclude_key: &ExcludeKey,
        expected_snapshot: &SourceSnapshot,
        expected_gen: u64,
    ) -> Result<WatchOutcome> {
        let watcher = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let pos = entries
                .iter()
                .position(|e| e.scope == scope && e.exclude_key == *exclude_key);
            if let Some(idx) = pos {
                entries[idx].last_used = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
                entries[idx].watcher.clone()
            } else {
                return Ok(WatchOutcome::Fallback);
            }
        };
        let outcome = {
            let mut guard = watcher.lock().unwrap_or_else(|e| e.into_inner());
            guard.verify(expected_snapshot, expected_gen)
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                self.remove_watcher(&watcher);
                return Err(err);
            }
        };
        if outcome != WatchOutcome::Verified {
            self.remove_watcher(&watcher);
        }
        Ok(outcome)
    }

    pub(crate) fn insert(&self, watcher: ScopeWatcher) {
        let scope = watcher.scope.clone();
        let exclude_key = watcher.exclude_key.clone();
        let tick = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
        let entry = WatchEntry {
            scope: scope.clone(),
            exclude_key: exclude_key.clone(),
            watcher: Arc::new(Mutex::new(watcher)),
            last_used: tick,
        };
        let evicted = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = Vec::new();
            let mut i = 0;
            while i < entries.len() {
                if entries[i].scope == scope && entries[i].exclude_key == exclude_key {
                    removed.push(entries.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            while entries.len() >= MAX_WATCHED_SCOPES {
                if let Some((lru_idx, _)) = entries.iter().enumerate().min_by_key(|(_, e)| e.last_used)
                {
                    removed.push(entries.swap_remove(lru_idx));
                } else {
                    break;
                }
            }
            entries.push(entry);
            removed
        };
        invalidate_entries(evicted);
    }

    fn remove_watcher(&self, target: &Arc<Mutex<ScopeWatcher>>) {
        let removed = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let pos = entries.iter().position(|e| Arc::ptr_eq(&e.watcher, target));
            pos.map(|idx| entries.swap_remove(idx))
        };
        drop(removed);
    }

    pub(crate) fn invalidate_scope(&self, scope: &Path) {
        let removed = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            let mut i = 0;
            while i < entries.len() {
                if entries[i].scope == scope {
                    out.push(entries.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            out
        };
        invalidate_entries(removed);
    }

    pub(crate) fn clear(&self) {
        let removed = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *entries)
        };
        invalidate_entries(removed);
    }
}

fn invalidate_entries(entries: Vec<WatchEntry>) {
    for old in entries {
        if let Ok(mut guard) = old.watcher.lock() {
            guard.invalidate();
        }
    }
}

/// Optional single-fd watcher on the quota ledger directory so external budget
/// changes wake the idle daemon immediately and drop resident leases.
pub(crate) struct LedgerWatcher {
    fd: OwnedFd,
}

impl LedgerWatcher {
    pub(crate) fn try_open(ledger: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(ledger).ok()?;
        if !meta.is_dir() {
            return None;
        }
        let fd = init_inotify().ok()?;
        add_watch(&fd, ledger, LEDGER_WATCH_MASK).ok()?;
        Some(Self { fd })
    }

    pub(crate) fn raw_fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    /// Returns `(budget_changed, watcher_still_valid)`.
    pub(crate) fn poll_budget_changed(&self) -> (bool, bool) {
        let mut changed = false;
        let mut still_valid = true;
        let ok = drain_raw(&self.fd, |_, mask, name| {
            if (mask & FATAL_MASK) != 0 {
                changed = true;
                still_valid = false;
                return DrainStep::StopFallback;
            }
            if name == b"budget.json" || name == b"roots.json" {
                changed = true;
            }
            DrainStep::Continue
        });
        if !ok {
            return (true, false);
        }
        (changed, still_valid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_exclude_key(root: &Path) -> ExcludeKey {
        ExcludeKey {
            cache_dir: root.join(".cache"),
            ledger: root.join(".ledger"),
            roots_stamp: PathStamp::Missing,
        }
    }

    fn arm_dir(
        root: &Path,
        max_watches: usize,
    ) -> Result<(Option<ScopeWatcher>, Arc<SourceSnapshot>)> {
        let no_exclude = |_: &Path| false;
        let pending = PendingWatch::begin_with_cap(root, &no_exclude, max_watches, None);
        let (snap, dirs) = SourceSnapshot::capture_budgeted_with_dirs(root, &no_exclude, 2, None)?;
        let snap = Arc::new(snap);
        let watcher = pending.and_then(|p| p.finish(&dirs, test_exclude_key(root), snap.clone(), 1));
        Ok((watcher, snap))
    }

    #[test]
    fn inotify_detects_edit_create_delete_nested_rename_and_revert() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join("a"))?;
        fs::create_dir_all(root.join("b"))?;
        fs::write(root.join("a/one.rs"), "fn one() { 1 }\n")?;
        fs::write(root.join("b/two.rs"), "fn two() { 2 }\n")?;

        // 1) Unchanged hit.
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let mut watcher = watcher.expect("watcher armed");
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Verified);

        // 2) In-place file edit -> Changed directly without full scan.
        fs::write(root.join("a/one.rs"), "fn one() { 999 }\n")?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Changed);

        // 3) Revert to exact original content -> still Verified!
        fs::write(root.join("a/one.rs"), "fn one() { 1 }\n")?;
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let mut watcher = watcher.expect("re-armed");
        fs::write(root.join("a/one.rs"), "fn one() { 42 }\n")?;
        fs::write(root.join("a/one.rs"), "fn one() { 1 }\n")?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Verified);
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Verified);

        // 4) File create -> Fallback, full capture sees SourceChanged.
        fs::write(root.join("a/new.rs"), "fn new() {}\n")?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Fallback);
        let no_exclude = |_: &Path| false;
        assert!(snap.verify(&root, &no_exclude).is_err());

        // 5) File delete -> Fallback, full capture sees SourceChanged.
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let mut watcher = watcher.expect("re-armed after create");
        fs::remove_file(root.join("a/new.rs"))?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Fallback);
        assert!(snap.verify(&root, &no_exclude).is_err());

        // 6) Nested new dir + file -> Fallback, full capture sees SourceChanged.
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let mut watcher = watcher.expect("re-armed after delete");
        fs::create_dir_all(root.join("a/nested/deep"))?;
        fs::write(root.join("a/nested/deep/leaf.rs"), "fn leaf() {}\n")?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Fallback);
        assert!(snap.verify(&root, &no_exclude).is_err());

        // 7) Rename across dirs -> Fallback, full capture sees SourceChanged.
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let mut watcher = watcher.expect("re-armed after nested");
        fs::rename(root.join("a/one.rs"), root.join("b/one.rs"))?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Fallback);
        assert!(snap.verify(&root, &no_exclude).is_err());
        Ok(())
    }

    #[test]
    fn inotify_falls_back_on_cap_exceeded_gitignore_and_concurrent_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join(".git/info"))?;
        fs::create_dir_all(root.join("sub1"))?;
        fs::create_dir_all(root.join("sub2"))?;
        fs::write(root.join("sub1/a.rs"), "fn a() {}\n")?;
        fs::write(root.join("sub2/b.rs"), "fn b() {}\n")?;

        // Watch cap exceeded (root + sub1 + sub2 = 3 dirs > cap 2) -> None.
        let (watcher, _) = arm_dir(&root, 2)?;
        assert!(watcher.is_none());

        // .gitignore creation -> Fallback.
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let mut watcher = watcher.expect("armed with git");
        fs::write(root.join(".gitignore"), "sub2/\n")?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Fallback);

        // .git/info/exclude edit -> Fallback.
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let mut watcher = watcher.expect("re-armed");
        fs::write(root.join(".git/info/exclude"), "sub1/\n")?;
        assert_eq!(watcher.verify(&snap, 1)?, WatchOutcome::Fallback);

        // Concurrent cache verify after edit: neither caller gets a false Verified.
        fs::remove_file(root.join(".git/info/exclude"))?;
        let (watcher, snap) = arm_dir(&root, MAX_WATCHES_PER_SCOPE)?;
        let cache = ScopeWatchCache::default();
        let key = test_exclude_key(&root);
        cache.insert(watcher.expect("armed for concurrency"));
        fs::write(root.join("sub1/a.rs"), "fn a_modified() {}\n")?;
        let first = cache.verify(&root, &key, &snap, 1)?;
        let second = cache.verify(&root, &key, &snap, 1)?;
        assert_eq!(first, WatchOutcome::Changed);
        assert_eq!(second, WatchOutcome::Fallback);
        Ok(())
    }

    #[test]
    fn single_file_watch_lru_eviction_and_ledger_watcher() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let target = root.join("solo.rs");
        let sibling = root.join("other.rs");
        fs::write(&target, "fn solo() { 1 }\n")?;
        fs::write(&sibling, "fn other() {}\n")?;

        let no_exclude = |_: &Path| false;
        let pending = PendingWatch::begin(&target, &no_exclude, None);
        let (snap, dirs) = SourceSnapshot::capture_budgeted_with_dirs(&target, &no_exclude, 1, None)?;
        let snap = Arc::new(snap);
        let mut watcher = pending
            .and_then(|p| p.finish(&dirs, test_exclude_key(&root), snap.clone(), 7))
            .expect("single-file watcher armed");
        assert_eq!(watcher.verify(&snap, 7)?, WatchOutcome::Verified);

        // Unrelated sibling edit does not disturb single-file watch.
        fs::write(&sibling, "fn other() { 2 }\n")?;
        assert_eq!(watcher.verify(&snap, 7)?, WatchOutcome::Verified);

        // In-place revert still hits; real edit returns Changed.
        fs::write(&target, "fn solo() { 99 }\n")?;
        fs::write(&target, "fn solo() { 1 }\n")?;
        assert_eq!(watcher.verify(&snap, 7)?, WatchOutcome::Verified);
        fs::write(&target, "fn solo() { 2 }\n")?;
        assert_eq!(watcher.verify(&snap, 7)?, WatchOutcome::Changed);

        // LRU cap evicts oldest scope when inserting > MAX_WATCHED_SCOPES.
        let cache = ScopeWatchCache::default();
        let mut scopes = Vec::new();
        for i in 0..=MAX_WATCHED_SCOPES {
            let s = root.join(format!("s{i}"));
            fs::create_dir(&s)?;
            fs::write(s.join("f.rs"), format!("fn f{i}() {{}}\n"))?;
            let (w, snap) = arm_dir(&s, MAX_WATCHES_PER_SCOPE)?;
            cache.insert(w.expect("armed"));
            scopes.push((s, snap));
        }
        // Scope 0 was evicted; scope MAX_WATCHED_SCOPES is still verified.
        let k0 = test_exclude_key(&scopes[0].0);
        let k_last = test_exclude_key(&scopes[MAX_WATCHED_SCOPES].0);
        assert_eq!(
            cache.verify(&scopes[0].0, &k0, &scopes[0].1, 1)?,
            WatchOutcome::Fallback
        );
        assert_eq!(
            cache.verify(
                &scopes[MAX_WATCHED_SCOPES].0,
                &k_last,
                &scopes[MAX_WATCHED_SCOPES].1,
                1
            )?,
            WatchOutcome::Verified
        );

        // LedgerWatcher ignores lease files and fires on budget.json replacement.
        let ledger = root.join("ledger");
        fs::create_dir(&ledger)?;
        let lw = LedgerWatcher::try_open(&ledger).expect("ledger watch");
        fs::write(ledger.join("lease-123.json"), "{}")?;
        assert_eq!(lw.poll_budget_changed(), (false, true));
        fs::write(ledger.join("budget.tmp"), "{}")?;
        fs::rename(ledger.join("budget.tmp"), ledger.join("budget.json"))?;
        assert_eq!(lw.poll_budget_changed(), (true, true));
        Ok(())
    }
}
