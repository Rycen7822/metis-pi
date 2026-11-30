use super::{bekko, blink};
use crate::{
    Result,
    cache::{Cache, PreparedModel},
};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(PartialEq, Eq)]
struct AssetIdentity {
    directory: PathBuf,
    files: Vec<(u64, u64, u64, i64, i64)>,
}

impl AssetIdentity {
    fn capture(cache: &Cache, model: PreparedModel) -> Result<Self> {
        let directory = cache.model_directory(model)?.to_path_buf();
        let mut files = Vec::new();
        for name in model.files() {
            let metadata = std::fs::metadata(directory.join(name))?;
            files.push((
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ));
        }
        Ok(Self { directory, files })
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

impl<T> ModelSlot<T> {
    fn get(
        &self,
        assets: &Cache,
        model: PreparedModel,
        open: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<Arc<T>> {
        let identity = AssetIdentity::capture(assets, model)?;
        let mut loaded = self
            .loaded
            .lock()
            .map_err(|_| "shared semantic model owner poisoned")?;
        if let Some((previous, encoder)) = loaded.as_ref() {
            if *previous == identity {
                return Ok(encoder.clone());
            }
            if Arc::strong_count(encoder) > 1 {
                return Err("ARTIFACT_MISMATCH: model assets changed with active readers; drain the service".into());
            }
        }
        *loaded = None;
        let encoder = Arc::new(open(&identity.directory)?);
        *loaded = Some((identity, encoder.clone()));
        self.loads.fetch_add(1, Ordering::Relaxed);
        Ok(encoder)
    }
}

#[derive(Default)]
pub(crate) struct Models {
    text: ModelSlot<bekko::Encoder>,
    code: ModelSlot<blink::Encoder>,
}

impl Models {
    pub fn stats(&self) -> serde_json::Value {
        serde_json::json!({
            "bekko_loads": self.text.loads.load(Ordering::Relaxed),
            "blink_loads": self.code.loads.load(Ordering::Relaxed),
        })
    }

    pub(super) fn text(&self, assets: &Cache) -> Result<Arc<bekko::Encoder>> {
        self.text
            .get(assets, PreparedModel::Bekko, bekko::Encoder::open)
    }

    pub(super) fn blink(&self, assets: &Cache) -> Result<Arc<blink::Encoder>> {
        self.code
            .get(assets, PreparedModel::Blink, blink::Encoder::open)
    }
}
