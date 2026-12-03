use std::collections::HashMap;
use std::fs::{Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::git_exec::{GitOutput, GitRunner};

const MAX_UNTRACKED_FILES: usize = 200;
const MAX_UNTRACKED_BYTES: usize = 256 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

#[derive(Deserialize)]
pub struct GitChangesRequest {
    cwd: PathBuf,
    root: PathBuf,
    env: HashMap<String, String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GitChangesResult {
    Sample {
        rev: Option<String>,
        stat: GitChangeStat,
    },
    Error,
}

#[derive(Default, Serialize)]
pub struct GitChangeStat {
    additions: u64,
    deletions: u64,
    files: usize,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64), // dev, inode, ctime, ctime ns
}

impl FileStamp {
    fn from(info: &Metadata) -> Option<Self> {
        if !info.is_file() || info.len() > MAX_UNTRACKED_BYTES as u64 {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            size: info.len(),
            modified: info.modified().ok()?,
            #[cfg(unix)]
            identity: (info.dev(), info.ino(), info.ctime(), info.ctime_nsec()),
        })
    }
}

struct CountedFile {
    stamp: FileStamp,
    lines: u64,
}

// Owned by a single footer connection. Only the most recent sample's files can be reused.
#[derive(Default)]
pub struct GitChangesCache {
    root: PathBuf,
    files: HashMap<PathBuf, CountedFile>,
}

fn git_text(output: &GitOutput) -> Option<&str> {
    std::str::from_utf8(&output.stdout).ok().map(str::trim)
}

fn resolve_head(git: &GitRunner, cwd: &Path) -> Option<(String, Option<String>)> {
    let head = git.run(cwd, ["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let rev = git_text(&head)?;
    if head.status.success() {
        // rev-parse also accepts a ref containing a tree ID. Only a commit is a valid HEAD baseline.
        return (!rev.is_empty()).then(|| (format!("{rev}^{{commit}}"), Some(rev.to_owned())));
    }
    if head.status.code() != Some(1) || !rev.is_empty() {
        return None;
    }
    let symbolic = git.run(cwd, ["symbolic-ref", "--quiet", "HEAD"])?;
    if !symbolic.status.success() || symbolic.stdout.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let format = git.run(cwd, ["rev-parse", "--show-object-format"])?;
    if !format.status.success() {
        return None;
    }
    let empty_tree = match git_text(&format)? {
        "sha1" => EMPTY_TREE_SHA1,
        "sha256" => EMPTY_TREE_SHA256,
        _ => return None,
    };
    Some((empty_tree.to_owned(), None))
}

fn count_of(field: &[u8]) -> Option<u64> {
    if field == b"-" {
        return Some(0); // binary numstat row: count the path, not lines
    }
    std::str::from_utf8(field).ok()?.parse().ok()
}

fn sum_numstat(stdout: &[u8]) -> Option<GitChangeStat> {
    if !stdout.is_empty() && stdout.last() != Some(&0) {
        return None;
    }
    let mut paths = HashMap::new();
    let mut fields = stdout.split(|&byte| byte == 0);
    while let Some(row) = fields.next() {
        if row.is_empty() {
            break;
        }
        let mut parts = row.splitn(3, |&byte| byte == b'\t');
        let additions = count_of(parts.next()?)?;
        let deletions = count_of(parts.next()?)?;
        let mut path = parts.next()?;
        if path.is_empty() {
            // Renames emit two additional NUL fields: source then destination.
            fields.next()?;
            path = fields.next()?;
        }
        if path.is_empty() {
            return None;
        }
        // Multiple rows for a path (e.g. a conflict) use the last row, as in the fallback.
        paths.insert(path, (additions, deletions));
    }
    let mut stat = GitChangeStat {
        files: paths.len(),
        ..Default::default()
    };
    for (additions, deletions) in paths.into_values() {
        stat.additions = stat.additions.checked_add(additions)?;
        stat.deletions = stat.deletions.checked_add(deletions)?;
    }
    Some(stat)
}

fn git_path(bytes: &[u8]) -> Option<&Path> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(bytes))
    };
    #[cfg(not(unix))]
    let path = Path::new(std::str::from_utf8(bytes).ok()?);
    path.components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(path)
}

fn count_file(path: &Path, cached: Option<CountedFile>, buffer: &mut [u8]) -> Option<CountedFile> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path can change type between ls-files and open. Never block opening a FIFO.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    let stamp = FileStamp::from(&file.metadata().ok()?)?;
    if let Some(cached) = cached.filter(|cached| cached.stamp == stamp) {
        return Some(cached);
    }
    let mut remaining = stamp.size as usize;
    let mut lines = 0;
    let mut last = b'\n';
    while remaining > 0 {
        let chunk_len = remaining.min(buffer.len());
        let bytes = match file.read(&mut buffer[..chunk_len]) {
            Ok(0) => return None, // the file was truncated during the read
            Ok(n) => &buffer[..n],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let probe_left = BINARY_PROBE_BYTES.saturating_sub(stamp.size as usize - remaining);
        if bytes[..bytes.len().min(probe_left)].contains(&0) {
            return None;
        }
        lines += bytes.iter().filter(|&&byte| byte == b'\n').count() as u64;
        last = bytes[bytes.len() - 1];
        remaining -= bytes.len();
    }
    if FileStamp::from(&file.metadata().ok()?)? != stamp {
        return None;
    }
    Some(CountedFile {
        stamp,
        lines: lines + u64::from(last != b'\n'),
    })
}

impl GitChangesCache {
    pub fn sample(
        &mut self,
        request: GitChangesRequest,
        cancelled: &AtomicBool,
    ) -> GitChangesResult {
        self.read(request, cancelled)
            .unwrap_or(GitChangesResult::Error)
    }

    fn read(
        &mut self,
        request: GitChangesRequest,
        cancelled: &AtomicBool,
    ) -> Option<GitChangesResult> {
        let GitChangesRequest { cwd, root, env } = request;
        if self.root != root {
            self.root.clone_from(&root);
            self.files.clear();
        }
        let git = GitRunner {
            env: Some(&env),
            replace_env: true,
            timeout: Duration::from_secs(5),
            max_buffer: 8 * 1024 * 1024,
            active: None,
            cancelled: Some(cancelled),
        };
        let (base, rev) = resolve_head(&git, &cwd)?;
        let tracked = git.run(
            &root,
            [
                "diff",
                "--numstat",
                "-z",
                "--no-ext-diff",
                "--no-textconv",
                &base,
                "--",
            ],
        )?;
        if !tracked.status.success() {
            return None;
        }
        let mut stat = sum_numstat(&tracked.stdout)?;
        let untracked = git.run(&root, ["ls-files", "--others", "--exclude-standard", "-z"])?;
        if !untracked.status.success()
            || (!untracked.stdout.is_empty() && untracked.stdout.last() != Some(&0))
        {
            return None;
        }
        let mut next = HashMap::new();
        let mut buffer = [0; 64 * 1024];
        for bytes in untracked
            .stdout
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .take(MAX_UNTRACKED_FILES)
        {
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let path = root.join(git_path(bytes)?);
            if let Some(counted) = count_file(&path, self.files.remove(&path), &mut buffer) {
                stat.additions = stat.additions.checked_add(counted.lines)?;
                stat.files += 1;
                next.insert(path, counted);
            }
        }
        self.files = next;
        Some(GitChangesResult::Sample { rev, stat })
    }
}
