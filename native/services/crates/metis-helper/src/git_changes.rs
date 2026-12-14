use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

const MAX_UNTRACKED_FILES: usize = 200;
const MAX_UNTRACKED_BYTES: usize = 256 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const GIT_MAX_BUFFER: usize = 8 * 1024 * 1024;
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

struct GitOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
}

struct GitRunner<'a> {
    env: &'a HashMap<String, String>,
    cancelled: &'a AtomicBool,
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: u32,
            info: *const c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub struct JobHandle(usize);

    impl JobHandle {
        pub fn attach(child: &Child) -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok_set = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok_set == 0 {
                    CloseHandle(job);
                    return None;
                }
                let ok_assign =
                    AssignProcessToJobObject(job, child.as_raw_handle().cast::<c_void>());
                if ok_assign == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self(job as usize))
            }
        }

        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0 as *mut c_void, 1);
            }
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    CloseHandle(self.0 as *mut c_void);
                }
            }
        }
    }
}

#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    let pgid = -(pid as i32);
    // SAFETY: `kill` with SIGKILL on a process group we spawned in its own PGID is safe.
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_and_reap(child: &mut Child, job: Option<&win_job::JobHandle>) {
    if let Some(j) = job {
        j.terminate();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(windows))]
fn kill_and_reap(child: &mut Child, pid: u32) {
    #[cfg(unix)]
    kill_process_tree(pid);
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill();
    let _ = child.wait();
}

fn resolve_git_from_env(env_map: &HashMap<String, String>, cwd: &Path) -> PathBuf {
    let path_val = env_map
        .iter()
        .find(|(k, _)| {
            #[cfg(windows)]
            {
                k.eq_ignore_ascii_case("PATH")
            }
            #[cfg(not(windows))]
            {
                k.as_str() == "PATH"
            }
        })
        .map(|(_, v)| v.as_str());
    let Some(path_str) = path_val else {
        return PathBuf::from("git");
    };
    #[cfg(windows)]
    let candidates = ["git.exe", "git.cmd", "git.bat", "git"];
    #[cfg(not(windows))]
    let candidates = ["git"];
    let cwd = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_owned());
    for dir in std::env::split_paths(path_str) {
        // A caller's relative PATH entries are relative to Git's cwd, not a daemon's cwd.
        let dir = if dir.is_absolute() { dir } else { cwd.join(dir) };
        for name in candidates {
            let full = dir.join(name);
            if full.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = std::fs::metadata(&full)
                        && meta.permissions().mode() & 0o111 != 0
                    {
                        return full;
                    }
                }
                #[cfg(not(unix))]
                {
                    return full;
                }
            }
        }
    }
    PathBuf::from("git")
}

impl GitRunner<'_> {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn run(
        &self,
        cwd: &Path,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Option<GitOutput> {
        if self.is_cancelled() {
            return None;
        }
        let program = resolve_git_from_env(self.env, cwd);
        let mut cmd = Command::new(&program);
        cmd.arg("--no-optional-locks")
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            .envs(self.env);

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().ok()?;
        #[cfg(not(windows))]
        let pid = child.id();
        #[cfg(windows)]
        let job = win_job::JobHandle::attach(&child);
        let reap = |child: &mut Child| {
            #[cfg(windows)]
            kill_and_reap(child, job.as_ref());
            #[cfg(not(windows))]
            kill_and_reap(child, pid);
        };

        let Some(stdout) = child.stdout.take() else {
            reap(&mut child);
            return None;
        };

        let (send, receive) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            // One extra byte distinguishes overflow from an exact-limit result.
            let limit = (GIT_MAX_BUFFER as u64).saturating_add(1);
            if stdout.take(limit).read_to_end(&mut bytes).is_ok() && bytes.len() <= GIT_MAX_BUFFER {
                let _ = send.send(bytes);
            }
        });

        let output = self.wait_for_output(&mut child, receive, Instant::now() + GIT_TIMEOUT);
        if output.is_none() {
            // Reap before joining: a descendant can still hold the reader's pipe open.
            reap(&mut child);
        }
        let _ = reader.join();
        output
    }

    fn wait_for_output(
        &self,
        child: &mut Child,
        receive: mpsc::Receiver<Vec<u8>>,
        deadline: Instant,
    ) -> Option<GitOutput> {
        let stdout = loop {
            if self.is_cancelled() {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Footer disconnects must be observed before the full Git deadline.
            let wait = remaining.min(Duration::from_millis(10));
            match receive.recv_timeout(wait) {
                Ok(bytes) => break bytes,
                Err(mpsc::RecvTimeoutError::Timeout) if wait < remaining => continue,
                Err(_) => return None,
            }
        };

        // EOF may precede child exit; both waits share one deadline.
        while !self.is_cancelled() {
            if let Some(status) = child.try_wait().ok()? {
                return Some(GitOutput { status, stdout });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }
        None
    }
}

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
            env: &env,
            cancelled,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn caller_env() -> HashMap<String, String> {
        std::env::vars().collect()
    }

    fn run_host_git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn samples_unborn_and_committed_tracked_plus_untracked_changes() {
        let dir = std::env::temp_dir().join(format!("metis-git-changes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        run_host_git(&dir, &["init", "-q"]);
        run_host_git(&dir, &["config", "user.email", "test@example.com"]);
        run_host_git(&dir, &["config", "user.name", "Test"]);
        fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();

        let cancelled = AtomicBool::new(false);
        let mut cache = GitChangesCache::default();
        let unborn = cache.sample(
            GitChangesRequest {
                cwd: dir.clone(),
                root: dir.clone(),
                env: caller_env(),
            },
            &cancelled,
        );
        match unborn {
            GitChangesResult::Sample { rev, stat } => {
                assert_eq!(rev, None);
                assert_eq!(stat.additions, 2);
                assert_eq!(stat.deletions, 0);
                assert_eq!(stat.files, 1);
            }
            GitChangesResult::Error => panic!("expected unborn sample"),
        }

        run_host_git(&dir, &["add", "a.txt"]);
        run_host_git(&dir, &["commit", "-q", "-m", "init"]);
        fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(dir.join("b.txt"), "u1\nu2\n").unwrap();
        fs::write(dir.join("bin.dat"), b"\0\x01\x02").unwrap();

        let committed = cache.sample(
            GitChangesRequest {
                cwd: dir.clone(),
                root: dir.clone(),
                env: caller_env(),
            },
            &cancelled,
        );
        match committed {
            GitChangesResult::Sample { rev, stat } => {
                assert!(rev.is_some());
                assert_eq!(stat.additions, 3);
                assert_eq!(stat.deletions, 0);
                assert_eq!(stat.files, 2);
            }
            GitChangesResult::Error => panic!("expected committed sample"),
        }

        cancelled.store(true, Ordering::Relaxed);
        assert!(matches!(
            cache.sample(
                GitChangesRequest {
                    cwd: dir.clone(),
                    root: dir.clone(),
                    env: caller_env(),
                },
                &cancelled,
            ),
            GitChangesResult::Error
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn runner_uses_caller_path_and_clears_inherited_env() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("metis-git-changes-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("git");
        fs::write(
            &wrapper,
            "#!/bin/sh\nprintf 'wrapper:%s:%s' \"$CALLER_TAG\" \"$DAEMON_ONLY\"\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        unsafe { std::env::set_var("DAEMON_ONLY", "leaked") };
        let mut env = HashMap::new();
        env.insert("PATH".into(), dir.to_string_lossy().into_owned());
        env.insert("CALLER_TAG".into(), "isolated".into());
        let cancelled = AtomicBool::new(false);
        let runner = GitRunner {
            env: &env,
            cancelled: &cancelled,
        };
        let out = runner.run(&dir, ["status"]).expect("wrapper output");
        unsafe { std::env::remove_var("DAEMON_ONLY") };
        let _ = fs::remove_dir_all(&dir);

        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "wrapper:isolated:");
    }
}
