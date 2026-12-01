//! Bounded resident verified-handle LRU for daemon mode.
//! Reuses immutable inode leases and CRC-verified mmaps across warm hits while
//! dropping leases immediately on policy changes, downgrades, replacement or teardown.
use super::{
    IndexFormat, LegacyIndex, MAGIC, Metadata, OpenTimings, ScopeIndex, artifact, format09,
    lexical, pages,
    storage::{IndexCache, IndexLease},
};
use crate::{
    Result,
    models::{Assets, ModelChoice, ModelKind},
    source::watch::{ExcludeKey, FileStamp, PathStamp},
};
use memmap2::Mmap;
use std::{
    collections::BTreeMap,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

const MAX_CACHED_HANDLES: usize = 4;
pub(super) const MAX_CACHED_MAPPED_BYTES: usize = pages::KEEP_MAPPED_LIMIT;
const CONTROL_RESERVE: u64 = 64 << 10;

// Guarantees mmap always drops before its IndexLease even when shared across handles.
#[derive(Clone)]
pub(super) struct MappedLease(Arc<MappedLeaseInner>);

struct MappedLeaseInner {
    map: Mmap,
    _lease: IndexLease,
}

impl MappedLease {
    pub(super) fn new(map: Mmap, lease: IndexLease) -> Self {
        Self(Arc::new(MappedLeaseInner { map, _lease: lease }))
    }
}

impl std::ops::Deref for MappedLease {
    type Target = Mmap;
    fn deref(&self) -> &Mmap {
        &self.0.map
    }
}

fn choice_tag(choice: ModelChoice) -> u8 {
    match choice {
        ModelChoice::Auto => 0,
        ModelChoice::Code => 1,
        ModelChoice::Text => 2,
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

#[derive(Clone, Debug)]
pub(crate) struct PolicyContext {
    pub(crate) ledger: PathBuf,
    pub(crate) budget_stamp: PathStamp,
    pub(crate) roots_stamp: PathStamp,
    pub(crate) policy_request: Option<String>,
    pub(crate) max_bytes: u64,
    pub(crate) cache_dir: PathBuf,
}

impl PolicyContext {
    pub(crate) fn capture(cache: &IndexCache) -> Result<Option<Self>> {
        let ledger = cache.ledger().to_path_buf();
        let budget_stamp = PathStamp::capture(&ledger.join("budget.json"))?;
        let roots_stamp = PathStamp::capture(&ledger.join("roots.json"))?;
        let policy_request = crate::request::var("SGREP_CACHE_POLICY_REQUEST").ok();
        Ok(Some(Self {
            ledger,
            budget_stamp,
            roots_stamp,
            policy_request,
            max_bytes: cache.max_bytes,
            cache_dir: cache.directory.clone(),
        }))
    }

    pub(crate) fn exclude_key(&self) -> ExcludeKey {
        ExcludeKey {
            cache_dir: normalize_path(&self.cache_dir),
            ledger: normalize_path(&self.ledger),
            roots_stamp: self.roots_stamp,
        }
    }
}

#[derive(Clone, Copy)]
enum VerifiedKind {
    V09,
    Format08 {
        record_table: usize,
        term_table: usize,
    },
}

#[derive(Clone)]
pub(super) struct VerifiedHandle {
    map: MappedLease,
    metadata: Arc<Metadata>,
    snapshot_gen: u64,
    model: ModelKind,
    choice: ModelChoice,
    count: usize,
    total_length: usize,
    kind: VerifiedKind,
}

impl VerifiedHandle {
    fn from_index(index: &ScopeIndex, choice: ModelChoice) -> Option<Self> {
        if index.map.len() > MAX_CACHED_MAPPED_BYTES {
            return None;
        }
        let kind = match &index.format {
            IndexFormat::V09(_) => VerifiedKind::V09,
            IndexFormat::Legacy(legacy)
                if legacy.terms == 0 && index.map.get(..8) == Some(MAGIC) =>
            {
                VerifiedKind::Format08 {
                    record_table: legacy.record_table,
                    term_table: legacy.term_table,
                }
            }
            IndexFormat::Legacy(_) => return None,
        };
        Some(Self {
            map: index.map.clone(),
            metadata: index.metadata.clone(),
            snapshot_gen: index.snapshot_gen,
            model: index.model,
            choice,
            count: index.count,
            total_length: index.total_length,
            kind,
        })
    }

    fn mapped_bytes(&self) -> usize {
        self.map.len()
    }

    fn reopen(
        &self,
        scope: &Path,
        assets: &Assets,
        choice: ModelChoice,
        query_words: &[String],
        file_stamp: FileStamp,
    ) -> Result<(Option<ScopeIndex>, bool)> {
        let started = std::time::Instant::now();
        if self.choice != choice
            || self.metadata.source_snapshot.scope != scope.as_os_str().as_bytes()
        {
            return Ok((None, true));
        }
        let selected = choice.resolve(self.metadata.prose_only);
        let expected_artifact = artifact(assets, self.model)?;
        if self.model != selected || self.metadata.artifact != expected_artifact {
            return Ok((None, true));
        }
        let format = match self.kind {
            VerifiedKind::V09 => {
                let parsed = format09::Format09::parse_header(&self.map, query_words)?;
                IndexFormat::V09(parsed.format)
            }
            VerifiedKind::Format08 {
                record_table,
                term_table,
            } => {
                let query_df: BTreeMap<_, usize> =
                    query_words.iter().cloned().map(|word| (word, 0)).collect();
                let Some(scratch) =
                    lexical::Scratch::admit(self.count, self.total_length, &query_df)
                else {
                    return Ok((None, false));
                };
                IndexFormat::Legacy(LegacyIndex {
                    record_table,
                    term_table,
                    terms: 0,
                    query_idf: BTreeMap::new(),
                    fused_terms: Some((query_df.into_keys().collect(), scratch)),
                })
            }
        };
        Ok((
            Some(ScopeIndex {
                timings: OpenTimings {
                    read_crc_us: started.elapsed().as_micros(),
                    metadata_passes: 1,
                    ..OpenTimings::default()
                },
                map: self.map.clone(),
                metadata: self.metadata.clone(),
                snapshot_gen: self.snapshot_gen,
                file_stamp,
                model: self.model,
                count: self.count,
                total_length: self.total_length,
                format,
            }),
            false,
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HandleKey {
    target: PathBuf,
    scope: PathBuf,
    choice: u8,
    cache_dir: PathBuf,
}

impl HandleKey {
    fn new(target: &Path, scope: &Path, choice: ModelChoice, cache_dir: &Path) -> Self {
        Self {
            target: target.to_path_buf(),
            scope: scope.to_path_buf(),
            choice: choice_tag(choice),
            cache_dir: cache_dir.to_path_buf(),
        }
    }
}

struct CachedHandle {
    key: HandleKey,
    handle: VerifiedHandle,
    file_stamp: FileStamp,
    ledger: PathBuf,
    budget_stamp: PathStamp,
    roots_stamp: PathStamp,
    policy_request: Option<String>,
    max_bytes: u64,
    last_used: u64,
}

impl CachedHandle {
    fn is_policy_stale(&self, ctx: &PolicyContext) -> bool {
        self.ledger == ctx.ledger
            && (self.policy_request != ctx.policy_request
                || self.budget_stamp != ctx.budget_stamp
                || self.max_bytes > ctx.max_bytes)
    }
}

fn drain_matching(
    entries: &mut Vec<CachedHandle>,
    mut predicate: impl FnMut(&CachedHandle) -> bool,
) -> Vec<CachedHandle> {
    let mut removed = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        if predicate(&entries[i]) {
            removed.push(entries.swap_remove(i));
        } else {
            i += 1;
        }
    }
    removed
}

#[derive(Default)]
pub(crate) struct VerifiedHandleCache {
    entries: Mutex<Vec<CachedHandle>>,
    tick: AtomicU64,
}

impl VerifiedHandleCache {
    pub(crate) fn check_policy(&self, policy_ctx: &PolicyContext) {
        if policy_ctx.max_bytes < CONTROL_RESERVE {
            self.clear();
            return;
        }
        let evicted = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if entries.iter().any(|e| e.is_policy_stale(policy_ctx)) {
                std::mem::take(&mut *entries)
            } else {
                Vec::new()
            }
        };
        drop(evicted);
    }

    pub(crate) fn evict_on_request_policy(
        &self,
        policy_request: Option<&str>,
        max_bytes: Option<u64>,
    ) {
        if max_bytes.is_some_and(|m| m < CONTROL_RESERVE) {
            self.clear();
            return;
        }
        let evicted = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let stale = entries.iter().any(|e| {
                e.policy_request.as_deref() != policy_request
                    || max_bytes.is_some_and(|m| m < e.max_bytes)
            });
            if stale {
                std::mem::take(&mut *entries)
            } else {
                Vec::new()
            }
        };
        drop(evicted);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_open(
        &self,
        target: &Path,
        scope: &Path,
        assets: &Assets,
        choice: ModelChoice,
        query_words: &[String],
        policy_ctx: &PolicyContext,
    ) -> Result<Option<ScopeIndex>> {
        if policy_ctx.max_bytes < CONTROL_RESERVE {
            self.clear();
            return Ok(None);
        }
        let key = HandleKey::new(target, scope, choice, &policy_ctx.cache_dir);
        let (candidate, evicted) = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if entries.iter().any(|e| e.is_policy_stale(policy_ctx)) {
                (None, std::mem::take(&mut *entries))
            } else if let Some(idx) = entries.iter().position(|e| e.key == key) {
                let valid_roots = entries[idx].roots_stamp == policy_ctx.roots_stamp;
                let expected_stamp = entries[idx].file_stamp;
                let uid = unsafe { libc::geteuid() };
                let valid_file = valid_roots
                    && std::fs::symlink_metadata(target).is_ok_and(|meta| {
                        meta.is_file()
                            && meta.uid() == uid
                            && FileStamp::from_metadata(&meta) == expected_stamp
                    });
                if valid_file {
                    entries[idx].last_used = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
                    (
                        Some((entries[idx].handle.clone(), expected_stamp)),
                        Vec::new(),
                    )
                } else {
                    (None, vec![entries.swap_remove(idx)])
                }
            } else {
                (None, Vec::new())
            }
        };
        drop(evicted);
        let Some((handle, file_stamp)) = candidate else {
            return Ok(None);
        };
        let (reopened, should_evict) =
            handle.reopen(scope, assets, choice, query_words, file_stamp)?;
        if should_evict {
            self.evict_target(target);
        }
        Ok(reopened)
    }

    pub(crate) fn insert(
        &self,
        target: &Path,
        scope: &Path,
        choice: ModelChoice,
        index: &ScopeIndex,
        policy_ctx: &PolicyContext,
    ) {
        let Some(handle) = VerifiedHandle::from_index(index, choice) else {
            return;
        };
        let new_bytes = handle.mapped_bytes();
        let key = HandleKey::new(target, scope, choice, &policy_ctx.cache_dir);
        let item = CachedHandle {
            key: key.clone(),
            handle,
            file_stamp: index.file_stamp,
            ledger: policy_ctx.ledger.clone(),
            budget_stamp: policy_ctx.budget_stamp,
            roots_stamp: policy_ctx.roots_stamp,
            policy_request: policy_ctx.policy_request.clone(),
            max_bytes: policy_ctx.max_bytes,
            last_used: self.tick.fetch_add(1, Ordering::Relaxed) + 1,
        };
        let evicted = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = drain_matching(&mut entries, |e| e.key == key);
            let mut total_bytes: usize = entries.iter().map(|e| e.handle.mapped_bytes()).sum();
            while entries.len() >= MAX_CACHED_HANDLES
                || total_bytes.saturating_add(new_bytes) > MAX_CACHED_MAPPED_BYTES
            {
                let Some((lru_idx, _)) =
                    entries.iter().enumerate().min_by_key(|(_, e)| e.last_used)
                else {
                    break;
                };
                let old = entries.swap_remove(lru_idx);
                total_bytes = total_bytes.saturating_sub(old.handle.mapped_bytes());
                removed.push(old);
            }
            entries.push(item);
            removed
        };
        drop(evicted);
    }

    pub(crate) fn evict_target(&self, target: &Path) {
        let evicted = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            drain_matching(&mut entries, |e| e.key.target == target)
        };
        drop(evicted);
    }

    pub(crate) fn clear(&self) {
        let evicted = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *entries)
        };
        drop(evicted);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunk::Chunk,
        digest::sha256,
        index::ScopeIndexWriter,
        models::{CODE_EMBEDDING_DIMENSION, DocumentVector},
        request,
        source::snapshot::{LaneBudget, SourceSnapshot},
    };
    use half::f16;
    use std::{fs, time::Duration};

    fn setup_runtime(runtime_dir: &Path) -> Result<()> {
        let model_dir = runtime_dir.join("models/blink-code");
        fs::create_dir_all(&model_dir)?;
        let revision = "1".repeat(40);
        fs::write(
            model_dir.join("manifest.json"),
            serde_json::json!({"revision": revision}).to_string(),
        )?;
        fs::write(model_dir.join("config.json"), "{}")?;
        fs::write(model_dir.join("tokenizer.json"), "{}")?;
        fs::write(model_dir.join("model.safetensors"), b"stub")?;
        let mut files = serde_json::Map::new();
        for name in [
            "manifest.json",
            "tokenizer.json",
            "model.safetensors",
            "config.json",
        ] {
            let bytes = fs::read(model_dir.join(name))?;
            let hex: String = sha256(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            files.insert(
                name.into(),
                serde_json::json!({"bytes": bytes.len(), "sha256": hex}),
            );
        }
        let catalog = serde_json::json!({
            "format_version": 2,
            "models": {
                "blink-code": {"revision": revision, "files": files},
                "bekko128": {
                    "revision": "2".repeat(40),
                    "files": {
                        "manifest.json": {"bytes": 1, "sha256": "0".repeat(64)},
                        "tokenizer.json": {"bytes": 1, "sha256": "0".repeat(64)},
                        "bekko128.pack": {"bytes": 1, "sha256": "0".repeat(64)}
                    }
                }
            }
        });
        fs::write(runtime_dir.join("assets.json"), catalog.to_string())?;
        Ok(())
    }

    fn write_sample_index(
        cache: &IndexCache,
        scope: &Path,
        assets: &Assets,
        text: &str,
    ) -> Result<PathBuf> {
        let target = cache.target(scope, ModelChoice::Code);
        let no_exclude = |_: &Path| false;
        let snapshot = SourceSnapshot::capture_budgeted(scope, &no_exclude, 1, None)?;
        let mut writer = ScopeIndexWriter::begin(
            cache,
            &target,
            snapshot,
            assets,
            ModelKind::Code,
            false,
        )?;
        let chunk = Chunk::new("a.rs".into(), 1, 1, text.into());
        let vec = [f16::from_f32(0.1); CODE_EMBEDDING_DIMENSION];
        let _ = writer.append(&chunk, DocumentVector::Code(&vec))?;
        writer.finish(1)?;
        Ok(target)
    }

    fn count_leases(ledger: &Path) -> usize {
        fs::read_dir(ledger)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("lease-"))
            .count()
    }

    fn policy_json(budget_file: &Path, mib: u16) -> Result<String> {
        fs::write(
            budget_file,
            format!("[neuralSearch.semantic]\ncacheBudgetMiB = {mib}\n"),
        )?;
        let m = fs::metadata(budget_file)?;
        Ok(serde_json::json!({
            "budget_mib": mib,
            "source": budget_file,
            "stamp": {
                "device": m.dev().to_string(),
                "inode": m.ino().to_string(),
                "length": m.len().to_string(),
                "modified_ns": (i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())).to_string(),
                "changed_ns": (i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec())).to_string(),
            }
        })
        .to_string())
    }

    #[test]
    fn verified_handle_cache_reuses_lease_evicts_on_replace_and_settles_downgrade() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let home = root.join("home");
        let runtime = root.join("runtime");
        let cache_dir = root.join("cache");
        let scope = root.join("scope");
        let budget_toml = root.join("budget.toml");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&cache_dir)?;
        fs::create_dir_all(&scope)?;
        fs::write(scope.join("a.rs"), "fn alpha() { beta }\n")?;
        setup_runtime(&runtime)?;

        let p512 = policy_json(&budget_toml, 512)?;
        let mut vars = BTreeMap::new();
        vars.insert("HOME".into(), Some(home.to_string_lossy().into_owned()));
        vars.insert("SGREP_CACHE_POLICY_REQUEST".into(), Some(p512.clone()));
        let ctx512 = Arc::new(request::Context {
            vars,
            control: Arc::new(request::Control::new(Duration::from_secs(30))),
        });

        let handles = VerifiedHandleCache::default();
        let ledger = home.join(".cache/sgrep-cpu-quota");
        let target = request::enter(ctx512, || -> Result<PathBuf> {
            let cache = IndexCache::new(Some(&cache_dir))?.expect("cache");
            let assets = Assets::for_runtime_test(&runtime);
            let target = write_sample_index(&cache, &scope, &assets, "fn alpha() { beta }\n")?;
            let budget = LaneBudget::new(2, 0);
            let index = ScopeIndex::open(
                &cache,
                &target,
                &scope,
                &assets,
                ModelChoice::Code,
                &["alpha".into()],
                &budget,
            )?;
            let post_ctx = PolicyContext::capture(&cache)?.expect("policy ctx");
            handles.insert(&target, &scope, ModelChoice::Code, &index, &post_ctx);
            drop(index);
            assert_eq!(handles.len(), 1);
            assert_eq!(count_leases(&ledger), 1);

            // Second open hits cached handle with new query words, without extra leases.
            let reopened = handles
                .try_open(
                    &target,
                    &scope,
                    &assets,
                    ModelChoice::Code,
                    &["beta".into()],
                    &post_ctx,
                )?
                .expect("resident handle hit");
            assert_eq!(count_leases(&ledger), 1);
            let mut scan = reopened.scan("beta")?;
            let _ = scan.next_vector(|_| Ok(1.0))?;
            let scanned = scan.finish(&budget)?;
            assert!(scanned.lexical[0] > 0.0, "new query words must score");
            Ok(target)
        })?;

        // Policy downgrade from 512 -> 256 MiB immediately drops resident leases and settles.
        let p256 = policy_json(&budget_toml, 256)?;
        let mut vars256 = BTreeMap::new();
        vars256.insert("HOME".into(), Some(home.to_string_lossy().into_owned()));
        vars256.insert("SGREP_CACHE_POLICY_REQUEST".into(), Some(p256.clone()));
        let ctx256 = Arc::new(request::Context {
            vars: vars256,
            control: Arc::new(request::Control::new(Duration::from_secs(30))),
        });
        handles.evict_on_request_policy(Some(&p256), None);
        assert_eq!(handles.len(), 0);
        assert_eq!(count_leases(&ledger), 0);

        request::enter(ctx256, || -> Result<()> {
            let cache = IndexCache::new(Some(&cache_dir))?.expect("cache");
            let assets = Assets::for_runtime_test(&runtime);
            let budget = LaneBudget::new(2, 0);
            let index = ScopeIndex::open(
                &cache,
                &target,
                &scope,
                &assets,
                ModelChoice::Code,
                &["alpha".into()],
                &budget,
            )?;
            let post_ctx = PolicyContext::capture(&cache)?.expect("policy ctx");
            handles.insert(&target, &scope, ModelChoice::Code, &index, &post_ctx);
            drop(index);
            assert_eq!(handles.len(), 1);

            let tmp_copy = target.with_extension("new");
            fs::copy(&target, &tmp_copy)?;
            fs::rename(&tmp_copy, &target)?;
            let miss = handles.try_open(
                &target,
                &scope,
                &assets,
                ModelChoice::Code,
                &["alpha".into()],
                &post_ctx,
            )?;
            assert!(miss.is_none());
            assert_eq!(handles.len(), 0);
            assert_eq!(count_leases(&ledger), 0);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn verified_handle_cache_enforces_lru_scope_limit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let home = root.join("home");
        let runtime = root.join("runtime");
        let cache_dir = root.join("cache");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&cache_dir)?;
        setup_runtime(&runtime)?;

        let mut vars = BTreeMap::new();
        vars.insert("HOME".into(), Some(home.to_string_lossy().into_owned()));
        let ctx = Arc::new(request::Context {
            vars,
            control: Arc::new(request::Control::new(Duration::from_secs(30))),
        });
        let handles = VerifiedHandleCache::default();
        let ledger = home.join(".cache/sgrep-cpu-quota");
        request::enter(ctx, || -> Result<()> {
            let cache = IndexCache::new(Some(&cache_dir))?.expect("cache");
            let assets = Assets::for_runtime_test(&runtime);
            let budget = LaneBudget::new(2, 0);
            for i in 0..=MAX_CACHED_HANDLES {
                let s = root.join(format!("scope_{i}"));
                fs::create_dir(&s)?;
                fs::write(s.join("a.rs"), format!("fn item_{i}() {{}}\n"))?;
                let t = write_sample_index(&cache, &s, &assets, &format!("fn item_{i}() {{}}\n"))?;
                let index = ScopeIndex::open(
                    &cache,
                    &t,
                    &s,
                    &assets,
                    ModelChoice::Code,
                    &["item".into()],
                    &budget,
                )?;
                let post_ctx = PolicyContext::capture(&cache)?.expect("policy ctx");
                handles.insert(&t, &s, ModelChoice::Code, &index, &post_ctx);
            }
            assert_eq!(handles.len(), MAX_CACHED_HANDLES);
            assert_eq!(count_leases(&ledger), MAX_CACHED_HANDLES);
            handles.clear();
            assert_eq!(handles.len(), 0);
            assert_eq!(count_leases(&ledger), 0);
            Ok(())
        })
    }
}
