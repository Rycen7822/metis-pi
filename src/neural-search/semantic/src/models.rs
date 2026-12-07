mod assets;

pub(crate) use assets::Assets;
pub(crate) use metis_bekko::EMBEDDING_DIMENSION as TEXT_EMBEDDING_DIMENSION;
pub(crate) use metis_blink as blink;
pub(crate) use metis_blink::DIMENSIONS as CODE_EMBEDDING_DIMENSION;

use crate::Result;
use clap::ValueEnum;
use half::f16;
use metis_bekko as bekko;
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub(crate) enum ModelChoice {
    Auto,
    Code,
    Text,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ModelKind {
    Text,
    Code,
}
impl ModelChoice {
    pub(crate) fn resolve(self, prose_only: bool) -> ModelKind {
        match self {
            Self::Text => ModelKind::Text,
            Self::Auto if prose_only => ModelKind::Text,
            Self::Code | Self::Auto => ModelKind::Code,
        }
    }
}

pub enum DocumentVector<'a> {
    Text {
        values: &'a [f16; TEXT_EMBEDDING_DIMENSION],
        inverse_norm: f32,
    },
    Code(&'a [f16; CODE_EMBEDDING_DIMENSION]),
}

#[derive(PartialEq, Eq)]
struct AssetIdentity {
    directory: PathBuf,
    files: Vec<(u64, u64, u64, i64, i64)>,
}

impl AssetIdentity {
    fn capture(directory: &Path, model: ModelKind) -> Result<Self> {
        let mut files = Vec::new();
        for name in model.asset_files() {
            let metadata = std::fs::metadata(directory.join(name))?;
            files.push((
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ));
        }
        Ok(Self {
            directory: directory.to_path_buf(),
            files,
        })
    }
}

struct ModelSlot<T> {
    loaded: Mutex<Option<(AssetIdentity, Arc<T>)>>,
    loads: AtomicUsize,
}

impl<T> Default for ModelSlot<T> {
    fn default() -> Self {
        Self {
            loaded: Mutex::new(None),
            loads: AtomicUsize::new(0),
        }
    }
}

fn load<T>(
    assets: &Assets,
    kind: ModelKind,
    slot: Option<&ModelSlot<T>>,
    open: impl FnOnce(&Path) -> Result<T>,
) -> Result<Arc<T>> {
    let directory = assets.model_directory(kind)?;
    let Some(slot) = slot else {
        return Ok(Arc::new(open(directory)?));
    };
    let identity = AssetIdentity::capture(directory, kind)?;
    let mut loaded = slot
        .loaded
        .lock()
        .map_err(|_| "shared semantic model owner poisoned")?;
    if let Some((previous, encoder)) = loaded.as_ref() {
        if *previous == identity {
            return Ok(encoder.clone());
        }
        if Arc::strong_count(encoder) > 1 {
            return Err(
                "ARTIFACT_MISMATCH: model assets changed with active readers; drain the service"
                    .into(),
            );
        }
    }
    *loaded = None;
    let encoder = Arc::new(open(directory)?);
    *loaded = Some((identity, encoder.clone()));
    slot.loads.fetch_add(1, Ordering::Relaxed);
    Ok(encoder)
}

#[derive(Default)]
pub(crate) struct ResidentModels {
    text: ModelSlot<bekko::Encoder>,
    code: ModelSlot<blink::Encoder>,
}

impl ResidentModels {
    pub fn stats(&self) -> serde_json::Value {
        serde_json::json!({
            "bekko_loads": self.text.loads.load(Ordering::Relaxed),
            "blink_loads": self.code.loads.load(Ordering::Relaxed),
        })
    }
}

pub(crate) fn text(
    assets: &Assets,
    resident: Option<&ResidentModels>,
) -> Result<Arc<bekko::Encoder>> {
    load(
        assets,
        ModelKind::Text,
        resident.map(|models| &models.text),
        bekko::Encoder::open,
    )
}

pub(crate) fn code(
    assets: &Assets,
    resident: Option<&ResidentModels>,
) -> Result<Arc<blink::Encoder>> {
    load(
        assets,
        ModelKind::Code,
        resident.map(|models| &models.code),
        blink::Encoder::open,
    )
}
