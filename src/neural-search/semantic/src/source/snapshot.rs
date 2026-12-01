//! Raw-byte source identity and request-owned, complete filesystem snapshots.
//! Persistence stores this proof; source reconstruction does not depend on cache records.
use crate::{Result, digest::Sha256, request};
use ignore::{ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

// One bounded 64KiB read buffer per lane; never retain file contents here.
const DIGEST_IO_BUFFER_BYTES: usize = 64 * 1024;
// Small scopes stay serial to avoid scoped-thread startup overhead.
const PARALLEL_FILE_THRESHOLD: usize = 128;

/// Monotonically non-increasing lane reservation shared between a background
/// source snapshot and the main thread so total active lanes never exceed `limit`.
pub(crate) struct LaneBudget {
    limit: usize,
    reserved: AtomicUsize,
}

impl LaneBudget {
    pub(crate) fn new(limit: usize, reserved: usize) -> Self {
        let limit = limit.max(1);
        Self {
            limit,
            reserved: AtomicUsize::new(reserved.min(limit.saturating_sub(1))),
        }
    }

    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    pub(crate) fn available(&self) -> usize {
        self.limit
            .saturating_sub(self.reserved.load(Ordering::Acquire))
            .max(1)
    }

    pub(crate) fn release(&self) {
        self.reserved.store(0, Ordering::Release);
    }
}

#[derive(Debug)]
struct Aborted;
impl std::fmt::Display for Aborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source snapshot aborted")
    }
}
impl std::error::Error for Aborted {}

fn check_active(abort: Option<&AtomicBool>) -> Result<()> {
    if abort.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(Box::new(Aborted));
    }
    request::check()
}

pub(crate) fn file_sha256(path: &Path) -> Result<[u8; 32]> {
    file_sha256_with_buffer(path, &mut [0u8; DIGEST_IO_BUFFER_BYTES], None)
}

fn file_sha256_with_buffer(
    path: &Path,
    block: &mut [u8; DIGEST_IO_BUFFER_BYTES],
    abort: Option<&AtomicBool>,
) -> Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    loop {
        check_active(abort)?;
        let read = file.read(block)?;
        if read == 0 {
            break;
        }
        digest.update(&block[..read]);
    }
    Ok(digest.finalize().into())
}

#[derive(Debug)]
pub struct SourceChanged;
impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SOURCE_CHANGED: source changed during search")
    }
}
impl std::error::Error for SourceChanged {}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceFileDigest {
    // Filesystem identity stays raw; SHA-256 has a fixed 32-byte output.
    pub path: Vec<u8>,
    pub digest: [u8; 32],
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceSnapshot {
    pub scope: Vec<u8>,
    pub files: Vec<SourceFileDigest>,
}

fn capture_partition(
    root: &Path,
    files: &[PathBuf],
    abort: Option<&AtomicBool>,
) -> Result<Vec<SourceFileDigest>> {
    let mut stamps = Vec::with_capacity(files.len());
    // Reuse I/O scratch only; each file still has its own fresh digest.
    let mut block = [0u8; DIGEST_IO_BUFFER_BYTES];
    for path in files {
        check_active(abort)?;
        let relative = path.strip_prefix(".").unwrap_or(path);
        let digest = file_sha256_with_buffer(&root.join(relative), &mut block, abort)?;
        stamps.push(SourceFileDigest {
            path: path.as_os_str().as_bytes().to_vec(),
            digest,
        });
    }
    Ok(stamps)
}

fn capture_parallel(
    root: &Path,
    files: &[PathBuf],
    max_workers: usize,
    abort: Option<&AtomicBool>,
) -> Result<Vec<SourceFileDigest>> {
    let workers = max_workers.min(files.len()).max(1);
    if workers == 1 {
        return capture_partition(root, files, abort);
    }
    let parts: Vec<_> = files.chunks(files.len().div_ceil(workers)).collect();
    let context = request::current();
    std::thread::scope(|scope| {
        let jobs: Vec<_> = parts[1..]
            .iter()
            .map(|part| {
                let context = context.clone();
                std::thread::Builder::new()
                    .name("semantic-source".into())
                    .spawn_scoped(scope, move || match context {
                        Some(context) => {
                            request::enter(context, || capture_partition(root, part, abort))
                        }
                        None => capture_partition(root, part, abort),
                    })
            })
            .collect();
        let mut result = capture_partition(root, parts[0], abort);
        for job in jobs {
            // Join every started worker even if the caller or another worker failed.
            let part = match job {
                Ok(job) => job
                    .join()
                    .unwrap_or_else(|_| Err("source digest worker panicked".into())),
                Err(error) => Err(error.into()),
            };
            result = match (result, part) {
                (Ok(mut stamps), Ok(mut more)) => {
                    stamps.append(&mut more);
                    Ok(stamps)
                }
                (Err(error), _) => Err(error),
                (_, Err(error)) => Err(error),
            };
        }
        result
    })
}

impl SourceSnapshot {
    pub(crate) fn capture_budgeted(
        scope: &Path,
        exclude: &(impl Fn(&Path) -> bool + Sync),
        max_workers: usize,
        abort: Option<&AtomicBool>,
    ) -> Result<Self> {
        Self::capture_budgeted_inner(scope, exclude, max_workers, abort, None)
    }

    pub(crate) fn capture_budgeted_with_dirs(
        scope: &Path,
        exclude: &(impl Fn(&Path) -> bool + Sync),
        max_workers: usize,
        abort: Option<&AtomicBool>,
    ) -> Result<(Self, Vec<PathBuf>)> {
        let mut dirs = Vec::new();
        let snapshot =
            Self::capture_budgeted_inner(scope, exclude, max_workers, abort, Some(&mut dirs))?;
        Ok((snapshot, dirs))
    }

    fn capture_budgeted_inner(
        scope: &Path,
        exclude: &(impl Fn(&Path) -> bool + Sync),
        max_workers: usize,
        abort: Option<&AtomicBool>,
        dirs: Option<&mut Vec<PathBuf>>,
    ) -> Result<Self> {
        let workers = max_workers.max(1);
        let (root, files) = discover_files_budgeted_inner(scope, exclude, workers, abort, dirs)?;
        // Amortize scoped thread startup without adding a persistent I/O pool.
        let stamps = if files.len() < PARALLEL_FILE_THRESHOLD || workers == 1 {
            capture_partition(root, &files, abort)?
        } else {
            capture_parallel(root, &files, workers, abort)?
        };
        Ok(Self {
            scope: scope.as_os_str().as_bytes().to_vec(),
            files: stamps,
        })
    }

    pub fn verify(&self, scope: &Path, exclude: &(impl Fn(&Path) -> bool + Sync)) -> Result<()> {
        request::check()?;
        let captured = Self::capture_budgeted(scope, exclude, request::computing_threads(), None);
        self.verify_captured(captured)
    }

    pub(crate) fn verify_captured(&self, captured: Result<Self>) -> Result<()> {
        request::check()?;
        match captured {
            Ok(now) if now == *self => Ok(()),
            Ok(_) => Err(SourceChanged.into()),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Err(SourceChanged.into())
            }
            Err(error) => Err(error),
        }
    }
}

fn walk_error(err: ignore::Error) -> Box<dyn std::error::Error + Send + Sync> {
    if let Some(io_err) = err.io_error()
        && io_err.kind() == io::ErrorKind::NotFound
    {
        return io::Error::new(io::ErrorKind::NotFound, err.to_string()).into();
    }
    err.into()
}

fn walk_builder(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .current_dir(root)
        .add_custom_ignore_filename(".rgignore")
        .follow_links(false);
    builder
}

fn entry_relative(root: &Path, entry: &ignore::DirEntry) -> Option<PathBuf> {
    if entry.depth() == 0 || !entry.file_type().is_some_and(|ft| ft.is_file()) {
        return None;
    }
    let rel = entry.path().strip_prefix(root).ok()?;
    let mut path = PathBuf::from(".");
    path.push(rel);
    Some(path)
}

struct WalkCollector<'a, F> {
    root: &'a Path,
    exclude: &'a F,
    control: Option<Arc<request::Control>>,
    abort: Option<&'a AtomicBool>,
    files: &'a Mutex<Vec<PathBuf>>,
    dirs: Option<&'a Mutex<Vec<PathBuf>>>,
    error: &'a Mutex<Option<Box<dyn std::error::Error + Send + Sync>>>,
}

struct WalkLane<'a, F> {
    root: &'a Path,
    exclude: &'a F,
    control: Option<Arc<request::Control>>,
    abort: Option<&'a AtomicBool>,
    files: &'a Mutex<Vec<PathBuf>>,
    dirs: Option<&'a Mutex<Vec<PathBuf>>>,
    error: &'a Mutex<Option<Box<dyn std::error::Error + Send + Sync>>>,
    local: Vec<PathBuf>,
    local_dirs: Vec<PathBuf>,
}

impl<'s, F: Fn(&Path) -> bool + Sync> ParallelVisitorBuilder<'s> for WalkCollector<'s, F> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(WalkLane {
            root: self.root,
            exclude: self.exclude,
            control: self.control.clone(),
            abort: self.abort,
            files: self.files,
            dirs: self.dirs,
            error: self.error,
            local: Vec::new(),
            local_dirs: Vec::new(),
        })
    }
}

impl<F: Fn(&Path) -> bool + Sync> WalkLane<'_, F> {
    fn fail(&self, err: Box<dyn std::error::Error + Send + Sync>) -> WalkState {
        let mut slot = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(err);
        }
        WalkState::Quit
    }
}

impl<F: Fn(&Path) -> bool + Sync> ParallelVisitor for WalkLane<'_, F> {
    fn visit(&mut self, entry: std::result::Result<ignore::DirEntry, ignore::Error>) -> WalkState {
        if self.abort.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return self.fail(Box::new(Aborted));
        }
        if let Some(control) = &self.control
            && let Err(err) = control.check()
        {
            return self.fail(err);
        }
        match entry {
            Ok(entry) => {
                if self.dirs.is_some()
                    && entry.file_type().is_some_and(|ft| ft.is_dir())
                    && !(self.exclude)(entry.path())
                {
                    self.local_dirs.push(entry.path().to_path_buf());
                } else if let Some(rel) = entry_relative(self.root, &entry)
                    && !(self.exclude)(entry.path())
                {
                    self.local.push(rel);
                }
                WalkState::Continue
            }
            Err(err) if err.is_partial() => WalkState::Continue,
            Err(err) => self.fail(walk_error(err)),
        }
    }
}

impl<F> Drop for WalkLane<'_, F> {
    fn drop(&mut self) {
        if !self.local.is_empty() {
            let mut out = self.files.lock().unwrap_or_else(|e| e.into_inner());
            out.append(&mut self.local);
        }
        if !self.local_dirs.is_empty()
            && let Some(dirs) = self.dirs
        {
            let mut out = dirs.lock().unwrap_or_else(|e| e.into_inner());
            out.append(&mut self.local_dirs);
        }
    }
}

#[cfg(test)]
fn discover_files_budgeted<'a>(
    path: &'a Path,
    exclude: &(impl Fn(&Path) -> bool + Sync),
    workers: usize,
    abort: Option<&AtomicBool>,
) -> Result<(&'a Path, Vec<PathBuf>)> {
    discover_files_budgeted_inner(path, exclude, workers, abort, None)
}

fn discover_files_budgeted_inner<'a>(
    path: &'a Path,
    exclude: &(impl Fn(&Path) -> bool + Sync),
    workers: usize,
    abort: Option<&AtomicBool>,
    mut dirs: Option<&mut Vec<PathBuf>>,
) -> Result<(&'a Path, Vec<PathBuf>)> {
    check_active(abort)?;
    if !path.is_dir() {
        let meta = std::fs::metadata(path)?;
        let root = path.parent().ok_or("missing parent directory")?;
        let mut files = Vec::new();
        if meta.is_file() {
            let name = PathBuf::from(path.file_name().ok_or("missing file name")?);
            if !exclude(&root.join(&name)) {
                files.push(name);
            }
        }
        return Ok((root, files));
    }
    let root = path;
    let mut files = if workers <= 1 {
        let mut collected = Vec::new();
        for entry in walk_builder(root).build() {
            check_active(abort)?;
            match entry {
                Ok(entry) => {
                    if let Some(dir_out) = dirs.as_deref_mut()
                        && entry.file_type().is_some_and(|ft| ft.is_dir())
                        && !exclude(entry.path())
                    {
                        dir_out.push(entry.path().to_path_buf());
                    } else if let Some(rel) = entry_relative(root, &entry)
                        && !exclude(entry.path())
                    {
                        collected.push(rel);
                    }
                }
                Err(err) if err.is_partial() => continue,
                Err(err) => return Err(walk_error(err)),
            }
        }
        collected
    } else {
        let collected = Mutex::new(Vec::new());
        let collected_dirs = dirs.as_ref().map(|_| Mutex::new(Vec::new()));
        let error = Mutex::new(None);
        let control = request::current().map(|ctx| ctx.control.clone());
        let mut collector = WalkCollector {
            root,
            exclude,
            control,
            abort,
            files: &collected,
            dirs: collected_dirs.as_ref(),
            error: &error,
        };
        let mut builder = walk_builder(root);
        builder.threads(workers);
        builder.build_parallel().visit(&mut collector);
        if let Some(err) = error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }
        if let (Some(dir_out), Some(found)) = (dirs, collected_dirs) {
            dir_out.append(&mut found.into_inner().unwrap_or_else(|e| e.into_inner()));
        }
        collected.into_inner().unwrap_or_else(|e| e.into_inner())
    };
    files.sort_unstable_by(|a, b| {
        a.as_os_str()
            .as_encoded_bytes()
            .cmp(b.as_os_str().as_encoded_bytes())
    });
    Ok((root, files))
}

pub(crate) fn discover_dirs(
    path: &Path,
    exclude: &(impl Fn(&Path) -> bool + Sync),
    max_dirs: usize,
    abort: Option<&AtomicBool>,
) -> Result<Option<Vec<PathBuf>>> {
    check_active(abort)?;
    if !path.is_dir() {
        return Ok(Some(Vec::new()));
    }
    let mut dirs = Vec::new();
    for entry in walk_builder(path).build() {
        check_active(abort)?;
        match entry {
            Ok(entry) => {
                if entry.file_type().is_some_and(|ft| ft.is_dir()) && !exclude(entry.path()) {
                    if dirs.len() >= max_dirs {
                        return Ok(None);
                    }
                    dirs.push(entry.path().to_path_buf());
                }
            }
            Err(err) if err.is_partial() => continue,
            Err(err) => return Err(walk_error(err)),
        }
    }
    Ok(Some(dirs))
}

pub(crate) fn discover_files<'a>(
    path: &'a Path,
    exclude: &(impl Fn(&Path) -> bool + Sync),
) -> Result<(&'a Path, Vec<PathBuf>)> {
    discover_files_budgeted_inner(path, exclude, 1, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::path_from_bytes;
    use std::{fs, process::Command, time::Duration};

    fn rg_discover(path: &Path) -> Vec<PathBuf> {
        let root = if path.is_dir() {
            path
        } else {
            path.parent().unwrap()
        };
        let target = if path.is_dir() {
            Path::new(".")
        } else {
            Path::new(path.file_name().unwrap())
        };
        let out = Command::new("rg")
            .args(["--no-config", "--threads", "1", "--files", "-0", "--"])
            .arg(target)
            .current_dir(root)
            .output()
            .expect("rg available");
        assert!(matches!(out.status.code(), Some(0 | 1)), "{:?}", out.stderr);
        let mut files: Vec<_> = out
            .stdout
            .split(|b| *b == 0)
            .filter(|b| !b.is_empty())
            .map(path_from_bytes)
            .collect();
        files.sort_unstable_by(|a, b| {
            a.as_os_str()
                .as_encoded_bytes()
                .cmp(b.as_os_str().as_encoded_bytes())
        });
        files
    }

    #[test]
    fn ignore_matches_rg_on_gitignore_hidden_symlinks_and_single_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join(".git/info"))?;
        fs::create_dir_all(root.join(".hidden_dir"))?;
        fs::create_dir_all(root.join("sub/nested"))?;
        fs::create_dir_all(root.join("ignored_dir"))?;

        fs::write(root.join(".gitignore"), "*.log\nignored_dir/\n!keep.log\n")?;
        fs::write(root.join(".ignore"), "*.tmp\n")?;
        fs::write(root.join(".rgignore"), "*.rgskip\n")?;
        fs::write(root.join(".git/info/exclude"), "excluded.txt\n")?;
        fs::write(root.join("sub/.gitignore"), "local.skip\n")?;

        fs::write(root.join("visible.rs"), "fn a() {}")?;
        fs::write(root.join("drop.log"), "ignored")?;
        fs::write(root.join("keep.log"), "negated")?;
        fs::write(root.join("drop.tmp"), "dot ignore")?;
        fs::write(root.join("drop.rgskip"), "rgignore")?;
        fs::write(root.join("excluded.txt"), "git exclude")?;
        fs::write(root.join(".secret"), "hidden file")?;
        fs::write(root.join(".hidden_dir/inside.rs"), "hidden dir")?;
        fs::write(root.join("ignored_dir/file.rs"), "ignored dir")?;
        fs::write(root.join("sub/ok.py"), "x = 1")?;
        fs::write(root.join("sub/local.skip"), "nested gitignore")?;
        fs::write(root.join("sub/nested/deep.txt"), "deep")?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(root.join("visible.rs"), root.join("link_to_file.rs"))?;
            symlink(root.join("sub"), root.join("link_to_dir"))?;
            symlink(root.join("does_not_exist"), root.join("broken_link"))?;
        }

        let no_exclude = |_: &Path| false;
        let expected = rg_discover(&root);
        let (_, serial) = discover_files_budgeted(&root, &no_exclude, 1, None)?;
        let (_, parallel) = discover_files_budgeted(&root, &no_exclude, 3, None)?;
        assert_eq!(serial, expected);
        assert_eq!(parallel, expected);

        // Single-file targets (including hidden and ignored files).
        for single in [root.join("visible.rs"), root.join(".secret"), root.join("drop.log")] {
            let expected_single = rg_discover(&single);
            let (_, got_single) = discover_files_budgeted(&single, &no_exclude, 1, None)?;
            assert_eq!(got_single, expected_single);
        }

        // Non-git directory: require_git(true) matches rg default behavior.
        let nongit = tempfile::tempdir()?;
        let ng_root = nongit.path().canonicalize()?;
        fs::write(ng_root.join(".gitignore"), "*.ignored\n")?;
        fs::write(ng_root.join(".ignore"), "*.dotignored\n")?;
        fs::write(ng_root.join("a.ignored"), "kept outside git")?;
        fs::write(ng_root.join("b.dotignored"), "ignored by .ignore")?;
        fs::write(ng_root.join("c.rs"), "kept")?;
        let ng_expected = rg_discover(&ng_root);
        let (_, ng_serial) = discover_files_budgeted(&ng_root, &no_exclude, 1, None)?;
        let (_, ng_parallel) = discover_files_budgeted(&ng_root, &no_exclude, 3, None)?;
        assert_eq!(ng_serial, ng_expected);
        assert_eq!(ng_parallel, ng_expected);
        Ok(())
    }

    #[test]
    fn lane_budget_and_verify_captured_preserve_contracts() -> Result<()> {
        let budget = LaneBudget::new(4, 3);
        assert_eq!(budget.limit(), 4);
        assert_eq!(budget.available(), 1);
        budget.release();
        assert_eq!(budget.available(), 4);

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(root.join("a.rs"), "fn a() {}\n")?;
        let no_exclude = |_: &Path| false;
        let snap = SourceSnapshot::capture_budgeted(&root, &no_exclude, 2, None)?;

        // Exact match passes.
        let fresh = SourceSnapshot::capture_budgeted(&root, &no_exclude, 2, None);
        snap.verify_captured(fresh)?;

        // NotFound IO error maps to SourceChanged.
        let not_found: Result<SourceSnapshot> =
            Err(io::Error::new(io::ErrorKind::NotFound, "gone").into());
        let err = snap.verify_captured(not_found).unwrap_err();
        assert!(err.is::<SourceChanged>(), "expected SourceChanged: {err}");

        // Modified file maps to SourceChanged.
        fs::write(root.join("a.rs"), "fn b() {}\n")?;
        let changed = SourceSnapshot::capture_budgeted(&root, &no_exclude, 2, None);
        let err = snap.verify_captured(changed).unwrap_err();
        assert!(err.is::<SourceChanged>(), "expected SourceChanged: {err}");

        // Cancellation is NOT disguised as SourceChanged.
        let control = Arc::new(request::Control::new(Duration::from_secs(30)));
        control.cancel();
        let ctx = Arc::new(request::Context {
            vars: Default::default(),
            control,
        });
        let err = request::enter(ctx, || snap.verify_captured(Ok(snap.clone()))).unwrap_err();
        assert!(!err.is::<SourceChanged>(), "cancel must not become SourceChanged");
        Ok(())
    }

    #[test]
    fn snapshot_detects_change_and_respects_cancellation_and_abort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(root.join("a.rs"), "fn main() {}\n")?;
        let no_exclude = |_: &Path| false;
        let snap = SourceSnapshot::capture_budgeted(&root, &no_exclude, 2, None)?;
        snap.verify(&root, &no_exclude)?;

        // Modify file -> SourceChanged.
        fs::write(root.join("a.rs"), "fn main() { println!(\"changed\"); }\n")?;
        let err = snap.verify(&root, &no_exclude).unwrap_err();
        assert!(err.is::<SourceChanged>(), "unexpected error: {err}");

        // Abort flag stops capture cleanly.
        let abort = AtomicBool::new(true);
        let aborted = SourceSnapshot::capture_budgeted(&root, &no_exclude, 2, Some(&abort));
        assert!(aborted.is_err());

        // Request cancellation stops capture cleanly.
        let control = Arc::new(request::Control::new(Duration::from_secs(30)));
        control.cancel();
        let ctx = Arc::new(request::Context {
            vars: Default::default(),
            control,
        });
        let cancelled = request::enter(ctx, || {
            SourceSnapshot::capture_budgeted(&root, &no_exclude, 2, None)
        });
        assert!(cancelled.is_err());
        Ok(())
    }
}
