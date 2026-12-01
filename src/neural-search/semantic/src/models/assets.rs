//! Prepared assets only: acquisition/verification is separate from corpus quota.
//! The installed catalog is trusted like the runtime binary, never fetched from
//! the model server. A runtime/catalog identifies one immutable artifact set.
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::ModelKind;
use crate::{Result, digest::Sha256, request::offline_assets};
mod temporary;
use temporary::Temporary;

impl ModelKind {
    pub(crate) fn asset_name(self) -> &'static str {
        match self {
            Self::Text => "bekko128",
            Self::Code => "blink-code",
        }
    }

    pub(super) fn asset_files(self) -> &'static [&'static str] {
        match self {
            Self::Text => &["manifest.json", "tokenizer.json", "bekko128.pack"],
            Self::Code => &[
                "manifest.json",
                "tokenizer.json",
                "model.safetensors",
                "config.json",
            ],
        }
    }
}

pub struct Assets {
    models: PathBuf,
    runtime: PathBuf,
    catalog: OnceCell<Result<Catalog>>,
    resolved: [OnceCell<Result<PreparedLocation>>; 2],
    _temporary: Option<Temporary>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    format_version: u32,
    repository: Option<String>,
    revision: Option<String>,
    models: BTreeMap<String, ModelAssets>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelAssets {
    revision: String,
    directory: Option<PathBuf>,
    files: BTreeMap<String, Asset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    bytes: u64,
    sha256: String,
}

struct PreparedLocation {
    directory: PathBuf,
    manifest: serde_json::Value,
}

impl PreparedLocation {
    fn open(directory: &Path, revision: &str) -> Result<Self> {
        let manifest: serde_json::Value =
            serde_json::from_reader(BufReader::new(File::open(directory.join("manifest.json"))?))?;
        if manifest.get("revision").and_then(serde_json::Value::as_str) != Some(revision) {
            return Err(
                "ARTIFACT_MISMATCH: prepared model revision differs from the asset catalog".into(),
            );
        }
        Ok(Self {
            directory: directory.canonicalize()?,
            manifest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_revision_must_match_the_verified_model_manifest() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let revision = "a".repeat(40);
        let manifest = serde_json::json!({ "revision": revision });
        fs::write(
            fixture.path().join("manifest.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        assert_eq!(
            PreparedLocation::open(fixture.path(), &revision)?.manifest,
            manifest
        );
        assert!(PreparedLocation::open(fixture.path(), &"b".repeat(40)).is_err());
        Ok(())
    }
}

// Only the read-only fallback is process-owned; normal installations use the
// existing disk receipt. Two model proofs, bounded, with no new fingerprint key.
static READ_ONLY_PROOFS: Mutex<Vec<Receipt>> = Mutex::new(Vec::new());

#[derive(Serialize, Deserialize, PartialEq)]
struct Receipt {
    format_version: u32,
    files: BTreeMap<String, VerifiedFile>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct VerifiedFile {
    bytes: u64,
    sha256: String,
    device: u64,
    inode: u64,
    modified_seconds: i64,
    modified_nanos: i64,
    changed_seconds: i64,
    changed_nanos: i64,
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl Catalog {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| format!(
            "ASSET_CATALOG_MISSING: approved prepared-asset catalog {}: {e}; prepare/install the CPU runtime bundle first", path.display()))?;
        if file.metadata()?.len() > 64 << 10 {
            return Err("ARTIFACT_MISMATCH: oversized asset catalog".into());
        }
        let catalog: Self = serde_json::from_reader(BufReader::new(file))?;
        // V1 names immutable Hub assets; V2 is a complete local bundle, never a fictitious remote repository.
        let valid_source = match (
            catalog.format_version,
            &catalog.repository,
            &catalog.revision,
        ) {
            (2, None, None) => true,
            (1, Some(repository), Some(revision)) => {
                let parts: Vec<_> = repository.split('/').collect();
                hex(revision, 40)
                    && parts.len() == 2
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && *p != "." && *p != "..")
                    && repository
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
            }
            _ => false,
        };
        if !valid_source || catalog.models.len() != 2 {
            return Err("ARTIFACT_MISMATCH: invalid prepared-asset catalog".into());
        }
        for model in [ModelKind::Text, ModelKind::Code] {
            let files = model.asset_files();
            let entry = catalog
                .models
                .get(model.asset_name())
                .ok_or("ARTIFACT_MISMATCH: missing model catalog entry")?;
            if !hex(&entry.revision, 40)
                || entry.directory.as_ref().is_some_and(|directory| {
                    catalog.format_version != 2 || !directory.is_absolute()
                })
                || entry.files.len() != files.len()
                || files.iter().any(|file| !entry.files.contains_key(*file))
                || entry
                    .files
                    .values()
                    .any(|a| a.bytes == 0 || a.bytes > 256 << 20 || !hex(&a.sha256, 64))
            {
                return Err("ARTIFACT_MISMATCH: unapproved model or file set".into());
            }
        }
        Ok(catalog)
    }
}

impl Assets {
    pub fn new(directory: Option<&Path>, refresh: bool) -> Result<Self> {
        if refresh && offline_assets() {
            return Err("--fresh-assets requires downloads; unset HF_HUB_OFFLINE first".into());
        }
        let runtime = if let Some(root) = std::env::var_os("SGREP_RUNTIME_DIR") {
            PathBuf::from(root)
        } else {
            std::env::current_exe()?
                .parent()
                .and_then(Path::parent)
                .ok_or("could not locate runtime directory")?
                .to_path_buf()
        };
        // Fresh acquisition has its own model AND parser namespace and never
        // repairs or mutates the caller's normal installed/cache assets.
        let temporary = refresh
            .then(|| Temporary::new(&std::env::temp_dir(), "sgrep-refresh"))
            .transpose()?;
        let directory = temporary.as_ref().map(|t| t.path()).or(directory);
        if let Some(directory) = directory {
            tree_sitter_language_pack::configure(&tree_sitter_language_pack::PackConfig {
                cache_dir: Some(directory.to_path_buf()),
                ..Default::default()
            })?;
        }
        let models = directory
            .map(|d| d.join("models"))
            .unwrap_or_else(|| runtime.join("models"));
        Ok(Self {
            models,
            runtime,
            catalog: OnceCell::new(),
            resolved: std::array::from_fn(|_| OnceCell::new()),
            _temporary: temporary,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_runtime_test(runtime: &Path) -> Self {
        Self {
            models: runtime.join("models"),
            runtime: runtime.to_path_buf(),
            catalog: OnceCell::new(),
            resolved: std::array::from_fn(|_| OnceCell::new()),
            _temporary: None,
        }
    }

    fn catalog(&self) -> Result<&Catalog> {
        self.catalog
            .get_or_init(|| Catalog::open(&self.runtime.join("assets.json")))
            .as_ref()
            .map_err(|e| e.to_string().into())
    }

    pub(super) fn model_directory(&self, model: ModelKind) -> Result<&Path> {
        Ok(&self.prepared(model)?.directory)
    }

    pub fn model_manifest(&self, model: ModelKind) -> Result<&serde_json::Value> {
        Ok(&self.prepared(model)?.manifest)
    }

    fn prepared(&self, model: ModelKind) -> Result<&PreparedLocation> {
        let slot = match model {
            ModelKind::Text => 0,
            ModelKind::Code => 1,
        };
        self.resolved[slot]
            .get_or_init(|| self.resolve(model.asset_name()))
            .as_ref()
            .map_err(|e| e.to_string().into())
    }

    fn resolve(&self, model: &str) -> Result<PreparedLocation> {
        let catalog = self.catalog()?;
        if catalog.format_version == 2 && self._temporary.is_some() {
            return Err("--fresh-assets is unavailable for a local bundle; reinstall its prepared runtime instead".into());
        }
        let assets = &catalog.models[model];
        // V2 may share immutable installed weights across engine generations.
        let directory = if catalog.format_version == 2 {
            assets
                .directory
                .clone()
                .unwrap_or_else(|| self.runtime.join("models").join(model))
        } else {
            self.models.join(model)
        };
        let model_root = directory.parent().ok_or("invalid model directory")?;
        Temporary::reap(model_root, &format!("sgrep-assets-{model}"))?;
        if verified(&directory, assets)? {
            return PreparedLocation::open(&directory, &assets.revision);
        }
        let (repository, revision) = match (&catalog.repository, &catalog.revision) {
            (Some(repository), Some(revision)) => (repository, revision),
            _ => return Err(format!(
                "ASSET_MISSING_OR_CORRUPT: bundled {model} is incomplete or damaged; reinstall the prepared runtime. \
                 Local bundles do not download assets or support --fresh-assets"
            ).into()),
        };
        if offline_assets() {
            return Err(format!(
                "ASSET_MISSING_OR_CORRUPT: prepared {model} at {} is not cached or failed integrity verification; \
                 offline acquisition is disabled", directory.display()
            ).into());
        }
        fs::create_dir_all(&self.models)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.models.join(format!(".{model}.assets.lock")))?;
        lock.lock()?;
        if verified(&directory, assets)? {
            return PreparedLocation::open(&directory, &assets.revision);
        }
        fs::create_dir_all(&directory)?;
        // A private Hub cache guarantees real fresh acquisition, avoids trusting
        // a damaged shared blob and is removed on every ordinary error path.
        let transaction = Temporary::new(&self.models, &format!("sgrep-assets-{model}"))?;
        let api = hf_hub::api::sync::ApiBuilder::from_env()
            .with_cache_dir(transaction.path().join("hub"))
            .with_progress(false)
            .build()?;
        let repository = api.repo(hf_hub::Repo::with_revision(
            repository.clone(),
            hf_hub::RepoType::Model,
            revision.clone(),
        ));
        // Each name always has the same pinned content in this runtime catalog.
        // Repair by atomic FILE replacement, never truncate a live mapped inode.
        // The manifest and verification receipt are published last.
        for name in assets
            .files
            .keys()
            .map(String::as_str)
            .filter(|n| *n != "manifest.json")
            .chain(std::iter::once("manifest.json"))
        {
            let asset = &assets.files[name];
            if file_matches(&directory.join(name), asset)? {
                continue;
            }
            let downloaded = repository.download(&format!("{model}/{name}"))?;
            publish(&downloaded, &directory.join(name), asset)?;
        }
        if !verified(&directory, assets)? {
            return Err(
                "ARTIFACT_MISMATCH: prepared assets failed integrity verification after download"
                    .into(),
            );
        }
        File::open(&directory)?.sync_all()?;
        PreparedLocation::open(&directory, &assets.revision)
    }
}

fn identity(path: &Path, asset: &Asset) -> Result<Option<VerifiedFile>> {
    let metadata = match fs::metadata(path) {
        Ok(value) => value,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !metadata.is_file() || metadata.len() != asset.bytes {
        return Ok(None);
    }
    Ok(Some(VerifiedFile {
        bytes: asset.bytes,
        sha256: asset.sha256.clone(),
        device: metadata.dev(),
        inode: metadata.ino(),
        modified_seconds: metadata.mtime(),
        modified_nanos: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanos: metadata.ctime_nsec(),
    }))
}

fn snapshot(directory: &Path, assets: &ModelAssets) -> Result<Option<Receipt>> {
    let mut files = BTreeMap::new();
    for (name, asset) in &assets.files {
        let Some(value) = identity(&directory.join(name), asset)? else {
            return Ok(None);
        };
        files.insert(name.clone(), value);
    }
    Ok(Some(Receipt {
        format_version: 1,
        files,
    }))
}

#[derive(PartialEq, Eq)]
enum Payload {
    Verified,
    Mismatch,
    Oversized,
}

fn verify_payload(mut input: impl Read, mut output: impl Write, asset: &Asset) -> Result<Payload> {
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 << 10];
    let mut bytes = 0;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        if bytes > asset.bytes {
            return Ok(Payload::Oversized);
        }
        digest.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    let checksum: String = digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(if bytes == asset.bytes && checksum == asset.sha256 {
        Payload::Verified
    } else {
        Payload::Mismatch
    })
}

fn file_matches(path: &Path, asset: &Asset) -> Result<bool> {
    Ok(identity(path, asset)?.is_some()
        && verify_payload(File::open(path)?, std::io::sink(), asset)? == Payload::Verified)
}

fn verified(directory: &Path, assets: &ModelAssets) -> Result<bool> {
    let Some(before) = snapshot(directory, assets)? else {
        return Ok(false);
    };
    let receipt = File::open(directory.join(".verified.json"))
        .ok()
        .and_then(|file| {
            serde_json::from_reader::<_, Receipt>(BufReader::new(file.take(64 << 10))).ok()
        });
    if receipt.as_ref() == Some(&before)
        || READ_ONLY_PROOFS
            .lock()
            .map_err(|_| "asset proof lock poisoned")?
            .contains(&before)
    {
        return Ok(true);
    }
    for (name, asset) in &assets.files {
        if !file_matches(&directory.join(name), asset)? {
            return Ok(false);
        }
    }
    if snapshot(directory, assets)?.as_ref() != Some(&before) {
        return Err("ASSET_CHANGED: prepared assets changed during integrity verification".into());
    }
    if write_receipt(directory, &before).is_err() {
        let mut proofs = READ_ONLY_PROOFS
            .lock()
            .map_err(|_| "asset proof lock poisoned")?;
        if !proofs.contains(&before) {
            if proofs.len() == 2 {
                proofs.remove(0);
            }
            proofs.push(before);
        }
    }
    Ok(true)
}

fn write_receipt(directory: &Path, receipt: &Receipt) -> Result<()> {
    let mut temporary = tempfile::Builder::new()
        .prefix(".verify-")
        .tempfile_in(directory)?;
    serde_json::to_writer(&mut temporary, receipt)?;
    temporary.as_file().sync_all()?;
    temporary.persist(directory.join(".verified.json"))?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn publish(source: &Path, target: &Path, asset: &Asset) -> Result<()> {
    let input = File::open(source)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".download-")
        .tempfile_in(target.parent().ok_or("asset target has no parent")?)?;
    match verify_payload(input, &mut temporary, asset)? {
        Payload::Verified => {}
        Payload::Mismatch => {
            return Err("ARTIFACT_MISMATCH: downloaded asset failed integrity verification".into());
        }
        Payload::Oversized => return Err("ARTIFACT_MISMATCH: oversized downloaded asset".into()),
    }
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o444))?;
    temporary.as_file().sync_all()?;
    temporary.persist(target)?;
    Ok(())
}
