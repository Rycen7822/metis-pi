//! One user-profile ledger for every registered corpus-cache root.
//! The exclusive maintenance lock spans a writer, never an encoder worker.
//! Readers lease the immutable inode; replacement retains a hardlink until the
//! last lease is gone. Actual blocks, not logical lengths, govern admission.
use crate::{Result, digest::Sha256, models::ModelChoice};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

mod policy;
mod writer_reservation;
pub use policy::MAX_BYTES;
use writer_reservation::WriterReservation;
const QUANTUM: u64 = 64 << 10;
// Reuse durable credit and batch preallocation when spare quota is already available.
const WRITER_GRANT: u64 = 1 << 20;
const MAX_WRITER_GRANT: u64 = 4 << 20;
const CONTROL_RESERVE: u64 = 64 << 10;
const MAX_ROOTS_JSON: u64 = 1 << 20;
// Reader/writer control JSON stays small even when corpus payloads grow.
const MAX_CHARGE_RECORD: u64 = 4096;
const MAX_ENTRIES: usize = 128;
const MAX_AGE: Duration = Duration::from_secs(30 * 86400);

pub(crate) fn policy_check() -> Result<()> {
    if let Some(selection) = policy::Selection::from_env()? {
        selection.validate()?;
    }
    Ok(())
}

fn unavailable(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, message)
}
fn regular(path: &Path) -> io::Result<std::fs::Metadata> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cache entry is not an owned regular file",
        ));
    }
    Ok(metadata)
}
fn open(path: &Path, create: bool, write: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(write)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}
fn owned(name: &str) -> bool {
    let stem = name.strip_prefix("index-").unwrap_or(name);
    let index = stem
        .strip_suffix(".bin")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    index
        || (name.starts_with("semantic-index-") && name.ends_with(".tmp"))
        || (name.starts_with("retired-") && name.ends_with(".bin"))
        || name == ".semantic-index.lock"
}
fn supported(file: &File) -> io::Result<()> {
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = unsafe { info.assume_init() }.f_type;
    if kind != 0xef53 && kind != 0x01021994 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cache allocation reservation is qualified only on ext4/tmpfs",
        ));
    }
    Ok(())
}
fn preallocate(file: &File, start: u64, bytes: u64) -> io::Result<()> {
    supported(file)?;
    let code = unsafe { libc::posix_fallocate(file.as_raw_fd(), start as i64, bytes as i64) };
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}
fn allocated(metadata: &std::fs::Metadata) -> u64 {
    metadata.blocks().saturating_mul(512)
}
fn rounded(bytes: u64) -> io::Result<u64> {
    bytes
        .checked_add(QUANTUM - 1)
        .map(|n| n / QUANTUM * QUANTUM)
        .ok_or_else(|| unavailable("cache offset overflow"))
}

/// Exclude only reserved corpus-cache names, never unrelated user files that
/// happen to share a configured root. The private ledger is entirely reserved.
#[derive(Default)]
pub struct SourceFilter {
    roots: Vec<PathBuf>,
    ledger: Option<PathBuf>,
}
impl SourceFilter {
    pub fn excludes(&self, path: &Path) -> bool {
        if self.ledger.as_ref().is_some_and(|p| path.starts_with(p)) {
            return true;
        }
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(owned)
            && path
                .parent()
                .is_some_and(|parent| self.roots.iter().any(|root| parent == root))
    }
}

pub struct IndexCache {
    pub directory: PathBuf,
    ledger: PathBuf,
    pub max_bytes: u64,
    selection: Option<policy::Selection>,
}
impl IndexCache {
    /// The ledger is fixed under HOME, not --cache-dir, METIS_SEMANTIC_CACHE_DIR or XDG.
    /// Tests use a disposable HOME; changing corpus roots never creates credits.
    pub fn new(directory: Option<&Path>) -> Result<Option<Self>> {
        let max_bytes = crate::request::var("METIS_SEMANTIC_CACHE_MAX_BYTES")
            .ok()
            .map(|v| v.parse::<u64>())
            .transpose()
            .map_err(|_| "METIS_SEMANTIC_CACHE_MAX_BYTES must be a non-negative integer")?
            .unwrap_or(MAX_BYTES);
        if max_bytes > MAX_BYTES {
            return Err(
                "METIS_SEMANTIC_CACHE_MAX_BYTES must not exceed 1073741824 (1024MiB)".into(),
            );
        }
        let selection = policy::Selection::from_env()?;
        let Some(home) = crate::request::var_os("HOME").map(PathBuf::from) else {
            return Ok(None);
        };
        let directory = directory
            .map(|p| p.join("index"))
            .or_else(|| crate::request::var_os("METIS_SEMANTIC_CACHE_DIR").map(PathBuf::from))
            .or_else(|| {
                crate::request::var_os("XDG_CACHE_HOME")
                    .map(|p| PathBuf::from(p).join("metis-semantic"))
            })
            .unwrap_or_else(|| home.join(".cache/metis-semantic"));
        Ok(Some(Self {
            directory,
            ledger: home.join(".cache/metis-semantic-quota"),
            max_bytes,
            selection,
        }))
    }
    pub(crate) fn ledger(&self) -> &Path {
        &self.ledger
    }
    fn select_policy(&self) -> Result<()> {
        let _maintenance = lock_quota(&self.ledger)?;
        let mut policy = policy::Locked::open(&self.ledger)?;
        policy.select(self.selection.as_ref())?;
        policy.upgrade_writers()
    }
    pub fn source_filter(&self) -> SourceFilter {
        let mut roots = read_roots(&self.ledger).unwrap_or_default();
        roots.push(self.directory.clone());
        let normalize = |p: &Path| {
            p.canonicalize()
                .or_else(|_| std::path::absolute(p))
                .unwrap_or_else(|_| p.to_path_buf())
        };
        roots = roots.iter().map(|p| normalize(p)).collect();
        roots.sort();
        roots.dedup();
        SourceFilter {
            roots,
            ledger: Some(normalize(&self.ledger)),
        }
    }
    pub fn target(&self, scope: &Path, choice: ModelChoice) -> PathBuf {
        let mut digest = Sha256::new();
        digest.update(scope.as_os_str().as_bytes());
        digest.update(&[match choice {
            ModelChoice::Auto => 0,
            ModelChoice::Text => 1,
            ModelChoice::Code => 2,
        }]);
        let id = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        self.directory.join(format!("index-{id}.bin"))
    }
    pub fn read(&self, target: &Path) -> Result<IndexLease> {
        if self.max_bytes < CONTROL_RESERVE {
            return Err(unavailable("budget too small for reader/policy metadata").into());
        }
        self.select_policy()?;
        // Brief exclusive admission registers a durable reader lease. There is
        // no need to inspect unrelated same-UID services or their private FDs.
        let _quota = lock_quota(&self.ledger)?;
        cleanup_charge_stages(&self.ledger)?;
        let roots = read_roots(&self.ledger)?;
        let mut policy = policy::Locked::open(&self.ledger)?;
        policy.settle(&roots)?;
        let cap = policy.state.limit(self.max_bytes)?;
        let directory = self.directory.canonicalize()?;
        if !roots.contains(&directory) {
            return Err("unregistered cache root".into());
        }
        regular(target)?;
        let file = open(target, false, false)?;
        supported(&file)?;
        file.try_lock_shared()?;
        // LRU means last leased, not merely last written. Payload bytes and
        // the immutable inode stay unchanged while its access age is refreshed.
        file.set_modified(SystemTime::now())?;
        let metadata = file.metadata()?;
        if measure(&roots, &self.ledger)? > cap.saturating_sub(CONTROL_RESERVE) {
            return Err(unavailable("reader lease metadata does not fit the shared budget").into());
        }
        let process = std::process::id();
        let start_time = process_state(process)?.1;
        // An interrupted serialization must never appear as a published lease:
        // its missing owner/debt would otherwise poison every registered root.
        let mut lease = tempfile::Builder::new()
            .prefix(&format!(".reader-v1-{process}-{start_time}-"))
            .suffix(".tmp")
            .rand_bytes(16)
            .tempfile_in(&self.ledger)?;
        lease.as_file().try_lock()?;
        // Fixed integer fields bound this buffer; avoid one syscall per JSON
        // fragment without changing the locked staging/sync/publish boundary.
        let charge = serde_json::to_vec(&InodeCharge {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: allocated(&metadata),
            process,
            start_time,
        })?;
        lease.write_all(&charge)?;
        lease.as_file().sync_all()?;
        let stem = lease
            .path()
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix('.'))
            .ok_or("invalid reader staging filename")?;
        let path = self.ledger.join(format!("lease-{stem}.json"));
        // persist retains the locked descriptor across the atomic rename.
        let control = lease.persist_noclobber(&path)?;
        Ok(IndexLease {
            file: Some(file),
            control: Some(control),
            path,
        })
    }
    pub fn begin(&self, target: &Path) -> Result<BudgetFile> {
        if self.max_bytes < CONTROL_RESERVE {
            return Err(unavailable("budget too small for transaction metadata").into());
        }
        self.select_policy()?;
        std::fs::create_dir_all(&self.directory)?;
        let maintenance = lock_quota(&self.ledger)?;
        let mut policy = policy::Locked::open(&self.ledger)?;
        let roots_path = self.ledger.join("roots.json");
        let mut roots = if roots_path.exists() {
            read_roots(&self.ledger)?
        } else {
            Vec::new()
        };
        let root = self.directory.canonicalize()?;
        let target = root.join(target.file_name().ok_or("missing cache filename")?);
        cleanup_charge_stages(&self.ledger)?;
        writer_reservation::recover(&roots, &self.ledger)?;
        cleanup(&roots, &self.ledger, &target)?;
        policy.settle(&roots)?;
        let limit = policy.state.limit(self.max_bytes)?;
        let added = !roots.contains(&root);
        if added {
            roots.push(root.clone());
        }
        supported(&File::open(&root)?)?;
        let raw = serde_json::to_vec(
            &roots
                .iter()
                .map(|path| path.as_os_str().as_bytes())
                .collect::<Vec<_>>(),
        )?;
        if raw.len() as u64 > MAX_ROOTS_JSON {
            return Err(unavailable("cache-root registry too large").into());
        }
        let amount = rounded(raw.len() as u64)?;
        let registry_reserve = if added {
            amount * 2 + CONTROL_RESERVE
        } else {
            CONTROL_RESERVE
        };
        prune(
            &roots,
            &self.ledger,
            &target,
            limit.saturating_sub(registry_reserve),
        )?;
        let before = measure_usage_except(&roots, &self.ledger, None)?;
        if before.charged > limit.saturating_sub(registry_reserve) {
            return Err(
                unavailable("unreclaimable readers leave no safe transaction reserve").into(),
            );
        }
        let mut allocated_peak = before.allocated;
        if added {
            let mut registry = tempfile::Builder::new()
                .prefix("roots-")
                .suffix(".tmp")
                .tempfile_in(&self.ledger)?;
            preallocate(registry.as_file(), 0, amount)?;
            allocated_peak =
                allocated_peak.max(measure_usage_except(&roots, &self.ledger, None)?.allocated);
            registry.write_all(&raw)?;
            registry.as_file().set_len(raw.len() as u64)?;
            registry.as_file().sync_all()?;
            registry.persist(&roots_path)?;
            File::open(&self.ledger)?.sync_all()?;
        }
        let file = tempfile::Builder::new()
            .prefix("semantic-index-")
            .suffix(".tmp")
            .tempfile_in(&root)?;
        supported(file.as_file())?;
        let usage = measure_usage_except(&roots, &self.ledger, None)?;
        let (file, temp) = file.keep().map_err(|error| error.error)?;
        let mut value = BudgetFile {
            file: Some(file),
            temp,
            target,
            roots,
            ledger: self.ledger.clone(),
            reservation: None,
            cap: limit,
            local_limit: self.max_bytes,
            base_allocated: usage.allocated,
            reserved_end: 0,
            logical_end: 0,
            published: false,
            peak: usage.allocated.max(allocated_peak),
            reservation_peak: usage.charged.max(before.charged + registry_reserve),
            reason: None,
            #[cfg(test)]
            ensure_ops: 0,
            #[cfg(test)]
            reservation_updates: 0,
            #[cfg(test)]
            preallocate_ops: 0,
        };
        let init = (|| -> Result<()> {
            value.file().try_lock()?;
            value.reservation = Some(WriterReservation::new(
                &value.ledger,
                &value.temp,
                &value.target,
                &value.file().metadata()?,
            )?);
            value
                .ensure_locked(&mut policy, Some(CONTROL_RESERVE), CONTROL_RESERVE)
                .map_err(Into::into)
        })();
        drop(policy);
        drop(maintenance);
        init?;
        Ok(value)
    }
}

fn lock_quota(ledger: &Path) -> Result<File> {
    std::fs::create_dir_all(ledger)?;
    let file = open(&ledger.join("quota.lock"), true, true)?;
    supported(&file)?;
    crate::request::lock_exclusive(&file)?;
    Ok(file)
}

fn reclaim(path: &Path) -> bool {
    let Ok(file) = open(path, false, true) else {
        return false;
    };
    if file.try_lock().is_err() {
        return false;
    }
    std::fs::remove_file(path).is_ok()
}
fn entries(roots: &[PathBuf]) -> Result<Vec<(SystemTime, PathBuf, u64)>> {
    let mut result = Vec::new();
    for root in roots {
        let directory = match std::fs::read_dir(root) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        supported(&File::open(root)?)?;
        for entry in directory {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if !owned(&name) || !file_type.is_file() {
                continue;
            }
            let metadata = match regular(&entry.path()) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            result.push((metadata.modified()?, entry.path(), allocated(&metadata)));
        }
    }
    result.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(result)
}
fn cleanup(roots: &[PathBuf], ledger: &Path, replacing: &Path) -> Result<()> {
    let protected = writer_reservation::protected_targets(roots, ledger)?;
    for (modified, path, _) in entries(roots)? {
        if path == replacing || protected.contains(&path) {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with("retired-")
            || name.ends_with(".tmp")
            || SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default()
                > MAX_AGE
        {
            reclaim(&path);
        }
    }
    Ok(())
}
fn prune(roots: &[PathBuf], ledger: &Path, replacing: &Path, limit: u64) -> Result<()> {
    let protected = writer_reservation::protected_targets(roots, ledger)?;
    let files = entries(roots)?;
    let mut count = files
        .iter()
        .filter(|(_, p, _)| p.extension().is_some_and(|x| x == "bin"))
        .count();
    for (_, path, _) in files {
        if measure(roots, ledger)? <= limit && count < MAX_ENTRIES {
            break;
        }
        if path != replacing
            && !protected.contains(&path)
            && path.extension().is_some_and(|x| x == "bin")
            && reclaim(&path)
        {
            count = count.saturating_sub(1);
        }
    }
    Ok(())
}
fn measure(roots: &[PathBuf], ledger: &Path) -> Result<u64> {
    Ok(measure_usage_except(roots, ledger, None)?.charged)
}
#[derive(Default)]
struct Usage {
    allocated: u64,
    charged: u64,
}
fn measure_usage_except(
    roots: &[PathBuf],
    ledger: &Path,
    excluded: Option<(u64, u64)>,
) -> Result<Usage> {
    let mut inodes = HashMap::<(u64, u64), Usage>::new();
    let mut usage = Usage::default();
    let mut charge = |device: u64, inode: u64, allocated: u64, reserved: u64| -> Result<()> {
        if excluded == Some((device, inode)) {
            return Ok(());
        }
        let previous = inodes.entry((device, inode)).or_default();
        usage.allocated = usage
            .allocated
            .checked_add(allocated.saturating_sub(previous.allocated))
            .ok_or("cache allocation overflow")?;
        usage.charged = usage
            .charged
            .checked_add(reserved.saturating_sub(previous.charged))
            .ok_or("cache reservation overflow")?;
        previous.allocated = previous.allocated.max(allocated);
        previous.charged = previous.charged.max(reserved);
        Ok(())
    };
    let mut charge_file = |metadata: std::fs::Metadata| {
        let bytes = allocated(&metadata);
        charge(metadata.dev(), metadata.ino(), bytes, bytes)
    };
    charge_file(std::fs::metadata(ledger)?)?;
    for root in roots {
        match std::fs::metadata(root) {
            Ok(metadata) => charge_file(metadata)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    for (_, path, _) in entries(roots)? {
        match regular(&path) {
            Ok(metadata) => charge_file(metadata)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    for entry in std::fs::read_dir(ledger)? {
        let entry = entry?;
        let is_file = match entry.file_type() {
            Ok(ft) => ft.is_file(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if is_file {
            match regular(&entry.path()) {
                Ok(metadata) => charge_file(metadata)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    // Immutable reader inodes may no longer have a live path; their actual bytes remain charged.
    for entry in std::fs::read_dir(ledger)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b"lease-") {
            let control = match open(&entry.path(), false, true) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let unlocked = control.try_lock().is_ok();
            let lease_meta = match regular(&entry.path()) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if lease_meta.len() > MAX_CHARGE_RECORD {
                return Err("invalid reader lease record".into());
            }
            let record: InodeCharge = serde_json::from_reader(&control)?;
            if unlocked && record.owner_gone() {
                drop(control);
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            } else {
                charge(record.device, record.inode, record.bytes, record.bytes)?;
            }
        } else if name.as_encoded_bytes().starts_with(b"writer-")
            && name.as_encoded_bytes().ends_with(b".json")
        {
            let record = match writer_reservation::read_record(&entry.path()) {
                Ok(rec) => rec,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            charge(
                record.charge.device,
                record.charge.inode,
                0,
                record.charge.bytes,
            )?;
        }
    }
    Ok(usage)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InodeCharge {
    device: u64,
    inode: u64,
    bytes: u64,
    process: u32,
    start_time: u64,
}
impl InodeCharge {
    fn owner_gone(&self) -> bool {
        process_gone(self.process, self.start_time)
    }
}
fn process_gone(process: u32, start_time: u64) -> bool {
    match process_state(process) {
        Ok((state, start)) => start != start_time || matches!(state, b'Z' | b'X'),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}
fn process_state(pid: u32) -> io::Result<(u8, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // comm can contain spaces and ')'; fields after its last ')' are stable.
    let (_, tail) = stat
        .rsplit_once(')')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid process identity"))?;
    let mut fields = tail.split_whitespace();
    let state = fields
        .next()
        .and_then(|s| s.bytes().next())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process state"))?;
    let start = fields
        .nth(18)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process start time"))?;
    Ok((state, start))
}

// Called only under quota.lock. A live creator holds that same lock until its
// complete lease is published. All staging bytes, including unknown records,
// remain in measure(); recovery never invents credit for deleted data inodes.
fn cleanup_charge_stages(ledger: &Path) -> Result<()> {
    let owner = std::fs::metadata(ledger)?.uid();
    for entry in std::fs::read_dir(ledger)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue; // In particular, never follow a staging-name symlink.
        }
        let name = entry.file_name();
        let Some(identity) = name
            .to_str()
            .and_then(|s| {
                s.strip_prefix(".reader-v1-")
                    .or_else(|| s.strip_prefix(".writer-v2-"))
            })
            .and_then(|s| s.strip_suffix(".tmp"))
        else {
            continue;
        };
        let fields: Vec<_> = identity.split('-').collect();
        if fields.len() != 3
            || fields[2].len() != 16
            || !fields[2].bytes().all(|b| b.is_ascii_alphanumeric())
        {
            continue;
        }
        let (Ok(process), Ok(start)) = (fields[0].parse::<u32>(), fields[1].parse::<u64>()) else {
            continue;
        };
        if process == 0 || start == 0 || !process_gone(process, start) {
            continue;
        }
        let metadata = regular(&entry.path())?;
        if metadata.uid() != owner || metadata.nlink() != 1 || metadata.len() > MAX_CHARGE_RECORD {
            continue;
        }
        let control = open(&entry.path(), false, true)?;
        match control.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(error) => return Err(error.into()),
        }
        let mut bytes = Vec::new();
        (&control)
            .take(MAX_CHARGE_RECORD + 1)
            .read_to_end(&mut bytes)?;
        let owned = match serde_json::from_slice::<InodeCharge>(&bytes) {
            Ok(record) => record.process == process && record.start_time == start,
            Err(error) if error.is_eof() => {
                b"{\"device\":".starts_with(&bytes) || bytes.starts_with(b"{\"device\":")
            }
            Err(_) => false,
        };
        if owned {
            drop(control);
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn read_roots(ledger: &Path) -> Result<Vec<PathBuf>> {
    let path = ledger.join("roots.json");
    regular(&path)?;
    let mut bytes = Vec::new();
    open(&path, false, false)?
        .take(MAX_ROOTS_JSON + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ROOTS_JSON {
        return Err("cache root registry exceeds its bound".into());
    }
    Ok(serde_json::from_slice::<Vec<Vec<u8>>>(&bytes)?
        .iter()
        .map(|p| crate::paths::path_from_bytes(p))
        .collect())
}

/// The mmap owner drops its mapping before this lease. Data closes before the
/// small control record is removed, so deleted data remains charged until safe.
pub struct IndexLease {
    file: Option<File>,
    control: Option<File>,
    path: PathBuf,
}
impl std::ops::Deref for IndexLease {
    type Target = File;
    fn deref(&self) -> &File {
        self.file.as_ref().unwrap()
    }
}
impl Drop for IndexLease {
    fn drop(&mut self) {
        drop(self.file.take());
        drop(self.control.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct BudgetFile {
    file: Option<File>,
    temp: PathBuf,
    target: PathBuf,
    reservation: Option<WriterReservation>,
    roots: Vec<PathBuf>,
    ledger: PathBuf,
    cap: u64,
    local_limit: u64,
    base_allocated: u64,
    reserved_end: u64,
    logical_end: u64,
    published: bool,
    peak: u64,
    reservation_peak: u64,
    reason: Option<String>,
    #[cfg(test)]
    ensure_ops: usize,
    #[cfg(test)]
    reservation_updates: usize,
    #[cfg(test)]
    preallocate_ops: usize,
}
impl BudgetFile {
    /// Pre-reserves space for a known final output size when spare quota allows.
    /// Tight budgets fall back to smaller allocations rather than failing early.
    pub fn reserve_exact(&mut self, total_bytes: u64) -> io::Result<()> {
        self.ensure_internal(None, total_bytes)
    }

    fn ensure(&mut self, end: u64) -> io::Result<()> {
        self.ensure_internal(Some(end), end)
    }

    fn ensure_internal(&mut self, required_end: Option<u64>, desired_end: u64) -> io::Result<()> {
        let target_end = required_end.map_or(desired_end, |end| end.max(desired_end));
        if target_end <= self.reserved_end {
            return Ok(());
        }
        let _maintenance = lock_quota(&self.ledger).map_err(policy::into_io)?;
        let mut policy = policy::Locked::open(&self.ledger).map_err(policy::into_io)?;
        self.roots = read_roots(&self.ledger).map_err(policy::into_io)?;
        writer_reservation::recover(&self.roots, &self.ledger).map_err(policy::into_io)?;
        self.ensure_locked(&mut policy, required_end, desired_end)
    }

    fn ensure_locked(
        &mut self,
        policy: &mut policy::Locked,
        required_end: Option<u64>,
        desired_end: u64,
    ) -> io::Result<()> {
        let target_end = required_end.map_or(desired_end, |end| end.max(desired_end));
        if target_end <= self.reserved_end {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.ensure_ops += 1;
        }
        let metadata = self.file().metadata()?;
        let current = allocated(&metadata);
        if policy.state.pending() {
            // Unused credit must not prevent a requested downgrade from settling.
            let bound = current
                .checked_add(CONTROL_RESERVE)
                .ok_or_else(|| unavailable("cache reservation overflow"))?;
            if bound < self.reservation.as_ref().unwrap().record.charge.bytes {
                self.reservation
                    .as_mut()
                    .unwrap()
                    .update(bound)
                    .map_err(policy::into_io)?;
                #[cfg(test)]
                {
                    self.reservation_updates += 1;
                }
            }
        }
        policy.settle(&self.roots).map_err(policy::into_io)?;
        self.cap = policy
            .state
            .limit(self.local_limit)
            .map_err(policy::into_io)?;
        let identity = Some((metadata.dev(), metadata.ino()));
        let required_growth = match required_end {
            Some(end) => rounded(end)?.saturating_sub(self.reserved_end),
            None => 0,
        };
        let desired_next = rounded(target_end)?;
        let desired_growth = desired_next - self.reserved_end;
        // Retain the qualified 2×growth + control bound for transient filesystem allocation.
        let bound_for = |growth: u64| {
            growth
                .checked_mul(2)
                .and_then(|n| n.checked_add(current))
                .and_then(|n| n.checked_add(CONTROL_RESERVE))
                .ok_or_else(|| unavailable("cache reservation overflow"))
        };
        let previous = self.reservation.as_ref().unwrap().record.charge.bytes;
        let mut usage =
            measure_usage_except(&self.roots, &self.ledger, identity).map_err(policy::into_io)?;
        if required_end.is_some() {
            let required = bound_for(required_growth)?;
            let ceiling = self
                .cap
                .checked_sub(required)
                .and_then(|n| n.checked_sub(CONTROL_RESERVE))
                .ok_or_else(|| {
                    unavailable("complete index/update peak exceeds shared cache budget")
                })?;
            if usage.charged > ceiling {
                // prune measures the whole ledger; this inode is excluded only from our base.
                prune(
                    &self.roots,
                    &self.ledger,
                    &self.target,
                    ceiling.saturating_add(current.max(previous)),
                )
                .map_err(policy::into_io)?;
                usage = measure_usage_except(&self.roots, &self.ledger, identity)
                    .map_err(policy::into_io)?;
            }
            let available = self
                .cap
                .saturating_sub(CONTROL_RESERVE)
                .saturating_sub(usage.charged);
            if required > available {
                return Err(unavailable(
                    "complete index/update peak exceeds shared cache budget",
                ));
            }
        } else {
            // Pre-reservation prunes only when the final file cannot coexist with existing caches.
            let must_evict = usage
                .charged
                .saturating_add(current.max(desired_next))
                .saturating_add(CONTROL_RESERVE.saturating_mul(2))
                > self.cap;
            if must_evict {
                let desired_bound = bound_for(desired_growth)?;
                let ceiling = self
                    .cap
                    .saturating_sub(desired_bound)
                    .saturating_sub(CONTROL_RESERVE);
                prune(
                    &self.roots,
                    &self.ledger,
                    &self.target,
                    ceiling.saturating_add(current.max(previous)),
                )
                .map_err(policy::into_io)?;
                usage = measure_usage_except(&self.roots, &self.ledger, identity)
                    .map_err(policy::into_io)?;
            }
        }
        let available = self
            .cap
            .saturating_sub(CONTROL_RESERVE)
            .saturating_sub(usage.charged);
        let grant_growth = if required_end.is_some() {
            if self.reserved_end >= QUANTUM {
                let adaptive = rounded(self.reserved_end)?.clamp(WRITER_GRANT, MAX_WRITER_GRANT);
                desired_growth.max(adaptive)
            } else {
                desired_growth
            }
        } else {
            desired_growth
        };
        let max_growth = available
            .saturating_sub(current)
            .saturating_sub(CONTROL_RESERVE)
            / 2;
        let max_growth = (max_growth / QUANTUM) * QUANTUM;
        let alloc_growth = if required_end.is_some() {
            grant_growth.min(max_growth).max(required_growth)
        } else {
            grant_growth.min(max_growth)
        };
        if alloc_growth == 0 {
            return Ok(());
        }
        let desired_bound = bound_for(alloc_growth)?;
        let bound = if previous >= desired_bound && previous <= available {
            previous
        } else {
            desired_bound
        };
        // Every growth still checks current roots/policy. Persist only a changed reservation.
        if bound != previous || !self.reservation.as_ref().unwrap().durable {
            self.reservation
                .as_mut()
                .unwrap()
                .update(bound)
                .map_err(policy::into_io)?;
            #[cfg(test)]
            {
                self.reservation_updates += 1;
            }
        }
        let next_reserved = self
            .reserved_end
            .checked_add(alloc_growth)
            .ok_or_else(|| unavailable("cache offset overflow"))?;
        self.base_allocated = usage.allocated;
        self.reservation_peak = self
            .reservation_peak
            .max(usage.charged + bound + CONTROL_RESERVE);
        preallocate(self.file(), self.reserved_end, alloc_growth)?;
        #[cfg(test)]
        {
            self.preallocate_ops += 1;
        }
        self.verify()?;
        self.reserved_end = next_reserved;
        Ok(())
    }
    fn verify(&mut self) -> io::Result<()> {
        let actual = allocated(&self.file().metadata()?);
        self.peak = self.peak.max(self.base_allocated.saturating_add(actual));
        if actual > self.reservation.as_ref().unwrap().record.charge.bytes {
            return Err(unavailable(
                "filesystem allocation exceeded its durable reservation",
            ));
        }
        Ok(())
    }
    fn file(&self) -> &File {
        self.file.as_ref().unwrap()
    }
    pub fn truncate(&mut self, bytes: u64) -> Result<()> {
        if bytes > self.logical_end {
            return Err("cache writer cannot create sparse ranges".into());
        }
        self.file().set_len(bytes)?;
        self.logical_end = bytes;
        self.reserved_end = self.reserved_end.min(bytes);
        Ok(())
    }
    pub fn publish(mut self) -> Result<()> {
        let _maintenance = lock_quota(&self.ledger)?;
        let mut policy = policy::Locked::open(&self.ledger)?;
        self.roots = read_roots(&self.ledger)?;
        // No more writes follow: release unused reservation before settling a pending downgrade.
        self.truncate(self.logical_end)?;
        self.file().sync_all()?;
        let actual = allocated(&self.file().metadata()?);
        self.reservation.as_mut().unwrap().update(actual)?;
        policy.settle(&self.roots)?;
        self.cap = policy.state.limit(self.local_limit)?;
        if measure(&self.roots, &self.ledger)? > self.cap.saturating_sub(CONTROL_RESERVE) {
            return Err(unavailable(
                "complete index/update peak exceeds the current shared budget",
            )
            .into());
        }
        let directory = self.target.parent().unwrap();
        let retired = directory.join(format!(
            "retired-{}.bin",
            self.temp.file_name().unwrap().to_string_lossy()
        ));
        if self.target.exists() {
            regular(&self.target)?;
            std::fs::hard_link(&self.target, &retired)?;
            File::open(directory)?.sync_all()?;
        }
        std::fs::rename(&self.temp, &self.target)?;
        self.published = true;
        File::open(directory)?.sync_all()?;
        drop(self.file.take()); // Readers cannot enter until quota releases, after this exclusive lock closes.
        if retired.exists() {
            reclaim(&retired);
        }
        self.reservation.as_ref().unwrap().release()?;
        self.reservation = None;
        self.peak = self
            .peak
            .max(measure_usage_except(&self.roots, &self.ledger, None)?.allocated);
        Ok(())
    }
    pub fn failure(&mut self, error: &dyn std::fmt::Display) {
        self.reason = Some(error.to_string());
    }
}
impl Write for BudgetFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let start = self.file.as_mut().unwrap().stream_position()?;
        self.ensure(
            start
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| unavailable("cache offset overflow"))?,
        )?;
        let count = self.file.as_mut().unwrap().write(bytes)?;
        self.logical_end = self.logical_end.max(start + count as u64);
        self.verify()?;
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().unwrap().flush()
    }
}
impl Seek for BudgetFile {
    fn seek(&mut self, at: SeekFrom) -> io::Result<u64> {
        // Reservation extends physical EOF. Only written bytes belong to the append/backpatch contract.
        let position = match at {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.logical_end.checked_add_signed(n),
            SeekFrom::Current(n) => self
                .file
                .as_mut()
                .unwrap()
                .stream_position()?
                .checked_add_signed(n),
        }
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid cache writer offset")
        })?;
        if position > self.logical_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cache writer cannot create sparse ranges",
            ));
        }
        self.file.as_mut().unwrap().seek(SeekFrom::Start(position))
    }
}
impl Read for BudgetFile {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.file.as_mut().unwrap().read(bytes)
    }
}
impl Drop for BudgetFile {
    fn drop(&mut self) {
        drop(self.file.take()); // close before unlink: no uncharged deleted FD
        let released = match self
            .reservation
            .as_ref()
            .map(WriterReservation::release)
            .transpose()
        {
            Ok(_) => true,
            Err(error) => {
                crate::request::diagnostic(format_args!(
                    "semantic: writer reservation cleanup failed: {error}"
                ));
                false
            }
        };
        // Keep an unlocked temp as a recovery anchor if its charge could not be removed.
        if released && !self.published {
            if let Err(error) = std::fs::remove_file(&self.temp) {
                if error.kind() != io::ErrorKind::NotFound {
                    crate::request::diagnostic(format_args!(
                        "semantic: cache writer cleanup failed: {error}"
                    ));
                }
            }
        }
        if let Some(path) = crate::request::var_os("METIS_SEMANTIC_CACHE_DIAGNOSTICS_PATH") {
            let state = policy::Locked::open(&self.ledger)
                .ok()
                .map(|p| p.state.clone());
            let data = serde_json::json!({"kind":"actual_cache_writer_blocks_and_reservation","published":self.published,
                "allocated_peak_bytes":self.peak,"reservation_peak_bytes":self.reservation_peak,
                "cap_bytes":self.cap,"roots":self.roots.len(),"reason":self.reason,
                "cache_budget_mib":state.as_ref().map(|p|p.active_mib),
                "cache_target_budget_mib":state.as_ref().map(|p|p.target_mib),
                "cache_budget_pending":state.as_ref().map(|p|p.pending()),
                "cache_budget_generation":state.as_ref().map(|p|p.generation)});
            if let Err(error) = std::fs::write(path, format!("{data}\n")) {
                crate::request::diagnostic(format_args!(
                    "semantic: requested cache diagnostics failed: {error}"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cache(dir: &Path, max_bytes: u64) -> IndexCache {
        IndexCache {
            directory: dir.join("cache"),
            ledger: dir.join("ledger"),
            max_bytes,
            selection: None,
        }
    }

    fn write_chunks(writer: &mut BudgetFile, total: usize, seed: u8) -> io::Result<()> {
        let mut remaining = total;
        let mut block = vec![seed; 32 * 1024];
        let mut idx = 0u8;
        while remaining > 0 {
            let n = remaining.min(block.len());
            block[0] = seed.wrapping_add(idx);
            writer.write_all(&block[..n])?;
            remaining -= n;
            idx = idx.wrapping_add(1);
        }
        Ok(())
    }

    #[test]
    fn multi_mib_writes_batch_prealloc_and_reserve_exact_minimizes_ensure_and_fsync() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cap = 64 << 20;
        let cache = test_cache(tmp.path(), cap);

        // 1. Streaming 10 MiB in 32 KiB chunks uses adaptive batch grants, not 64 KiB steps.
        let target_a = cache.target(Path::new("/scope/stream"), ModelChoice::Code);
        let mut writer = cache.begin(&target_a)?;
        let stream_bytes = 10 << 20;
        write_chunks(&mut writer, stream_bytes, 0x3a)?;
        assert!(writer.ensure_ops <= 8, "ensure_ops={}", writer.ensure_ops);
        assert!(
            writer.preallocate_ops <= 8,
            "preallocate_ops={}",
            writer.preallocate_ops
        );
        assert!(
            writer.reservation_updates <= 8,
            "reservation_updates={}",
            writer.reservation_updates
        );
        assert!(writer.peak <= cap);
        assert!(writer.reservation_peak <= cap);
        writer.publish()?;
        assert_eq!(std::fs::metadata(&target_a)?.len(), stream_bytes as u64);

        // 2. reserve_exact() covers an entire 10+ MiB body + header backpatch + 4B CRC in 1 ensure.
        let target_b = cache.target(Path::new("/scope/exact"), ModelChoice::Code);
        let mut writer = cache.begin(&target_b)?;
        let prefix_bytes = 2 << 20;
        let body_bytes = (10 << 20) + 119;
        let total_bytes = (prefix_bytes + body_bytes + 4) as u64;
        write_chunks(&mut writer, prefix_bytes, 0x5c)?;
        let ops_before = (
            writer.ensure_ops,
            writer.preallocate_ops,
            writer.reservation_updates,
        );
        writer.reserve_exact(total_bytes)?;
        assert_eq!(writer.ensure_ops, ops_before.0 + 1);
        assert_eq!(writer.preallocate_ops, ops_before.1 + 1);
        assert!(writer.reservation_updates <= ops_before.2 + 1);
        let ops_after = (
            writer.ensure_ops,
            writer.preallocate_ops,
            writer.reservation_updates,
        );
        write_chunks(&mut writer, body_bytes, 0x7e)?;
        writer.seek(SeekFrom::Start(0))?;
        writer.write_all(&[0xaa; 128])?;
        writer.seek(SeekFrom::Start((prefix_bytes + body_bytes) as u64))?;
        writer.write_all(&0x1234_5678u32.to_le_bytes())?;
        writer.truncate(total_bytes)?;
        assert_eq!(
            (
                writer.ensure_ops,
                writer.preallocate_ops,
                writer.reservation_updates
            ),
            ops_after,
            "reserve_exact must avoid extra ensure/fallocate/fsync during body writes"
        );
        assert!(writer.peak <= cap);
        assert!(writer.reservation_peak <= cap);
        writer.publish()?;
        assert_eq!(std::fs::metadata(&target_b)?.len(), total_bytes);
        Ok(())
    }

    #[test]
    fn tight_quota_fallback_preserves_coexisting_cache_and_enforces_hard_cap() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cap = 5 << 20;
        let cache = test_cache(tmp.path(), cap);

        // Publish a 2 MiB index that can coexist with a second 2 MiB index under a 5 MiB cap.
        let target_a = cache.target(Path::new("/scope/coexist-a"), ModelChoice::Code);
        let mut writer_a = cache.begin(&target_a)?;
        write_chunks(&mut writer_a, 2 << 20, 0x11)?;
        writer_a.publish()?;
        assert!(target_a.exists());

        // reserve_exact(2 MiB) needs 4+ MiB under the 2x bound (> 3 MiB free), so it must
        // fall back to smaller fitting grants instead of failing or evicting target_a.
        let target_b = cache.target(Path::new("/scope/coexist-b"), ModelChoice::Code);
        let mut writer_b = cache.begin(&target_b)?;
        writer_b.reserve_exact(2 << 20)?;
        write_chunks(&mut writer_b, 2 << 20, 0x22)?;
        assert!(writer_b.peak <= cap);
        assert!(writer_b.reservation_peak <= cap);
        writer_b.publish()?;
        assert!(target_a.exists(), "coexisting cache should not be evicted");
        assert!(target_b.exists());
        assert_eq!(std::fs::metadata(&target_b)?.len(), 2 << 20);

        // Writing beyond a hard 1 MiB cap must still fail with StorageFull and clean up.
        let tight = test_cache(&tmp.path().join("hard-cap"), 1 << 20);
        let target_c = tight.target(Path::new("/scope/over"), ModelChoice::Code);
        let mut writer_c = tight.begin(&target_c)?;
        writer_c.reserve_exact(1536 << 10)?;
        let err = write_chunks(&mut writer_c, 1536 << 10, 0x33).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        let temp_path = writer_c.temp.clone();
        drop(writer_c);
        assert!(!temp_path.exists());
        assert!(!target_c.exists());
        Ok(())
    }

    #[test]
    fn pending_downgrade_settles_or_blocks_during_reserve_exact() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = test_cache(tmp.path(), MAX_BYTES);
        let target = cache.target(Path::new("/scope/downgrade"), ModelChoice::Code);
        let mut writer = cache.begin(&target)?;
        write_chunks(&mut writer, 256 << 10, 0x44)?;
        assert!(writer.reserved_end >= WRITER_GRANT);

        // Request a 512 -> 256 MiB downgrade while the writer holds >2 MiB of reservation.
        {
            let _q = lock_quota(&cache.ledger)?;
            let mut pol = policy::Locked::open(&cache.ledger)?;
            pol.state.active_mib = 512;
            pol.state.target_mib = 256;
            pol.state.generation += 1;
            let raw = serde_json::to_vec(&pol.state)?;
            std::fs::write(cache.ledger.join("budget.json"), raw)?;
        }

        writer.reserve_exact(2 << 20)?;
        assert_eq!(writer.cap, 256 << 20);
        {
            let _q = lock_quota(&cache.ledger)?;
            let pol = policy::Locked::open(&cache.ledger)?;
            assert!(!pol.state.pending());
            assert_eq!(pol.state.active_mib, 256);
        }

        // Now pin a live 256 MiB reader lease and request a 512 -> 256 downgrade that cannot settle.
        let pid = std::process::id();
        let start_time = process_state(pid)?.1;
        let lease_path = cache.ledger.join("lease-test-block.json");
        let mut lease = open(&lease_path, true, true)?;
        lease.try_lock()?;
        let charge = serde_json::to_vec(&InodeCharge {
            device: 999_999,
            inode: 999_999,
            bytes: 256 << 20,
            process: pid,
            start_time,
        })?;
        lease.write_all(&charge)?;
        {
            let _q = lock_quota(&cache.ledger)?;
            let mut pol = policy::Locked::open(&cache.ledger)?;
            pol.state.active_mib = 512;
            pol.state.target_mib = 256;
            pol.state.generation += 1;
            let raw = serde_json::to_vec(&pol.state)?;
            std::fs::write(cache.ledger.join("budget.json"), raw)?;
        }

        let err = writer.reserve_exact(4 << 20).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert!(err.to_string().contains("downgrade pending"), "got {err}");
        drop(lease);
        let _ = std::fs::remove_file(&lease_path);
        Ok(())
    }
}
