//! Native in-process CPU scorer for the bundled fleet-reranker 19M model.
use crate::{
    Result,
    index::{EnhancedCenter, EnhancedSelection},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    ffi::{CString, c_char, c_int},
    fs::{self, File},
    io::Read,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    thread,
};
use tokenizers::Tokenizer;

const LIMIT: usize = 512;
const BUDGET: usize = 2048;
const PINNED_ETTIN_TOKENIZER: [(&str, &str); 2] = [
    (
        "tokenizer.json",
        "28c5e078e4c52aa37cf0e6de1a212878f3dbd58dd1c70466298efe0b6b86db35",
    ),
    (
        "tokenizer_config.json",
        "2b85302525d8c528a9e1fbaea2733472bd00d4755eae881441c8c52b90e2d600",
    ),
];

#[repr(C)]
struct FleetModel {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn fleet_load_tier(path: *const c_char, num_threads: c_int, forced_tier: c_int) -> *mut FleetModel;
    fn fleet_free(m: *mut FleetModel);
    fn fleet_score_ragged(
        m: *mut FleetModel,
        token_ids: *const i32,
        offsets: *const i32,
        num_seqs: c_int,
        out_logits: *mut f32,
    ) -> c_int;
    fn fleet_info(m: *const FleetModel, out_threads: *mut c_int, out_tier: *mut c_int);
    fn fleet_detect_tier() -> c_int;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum IsaTier {
    Auto = 0,
    Scalar = 1,
    Avx2 = 2,
    ArrowLake = 3,
}

impl IsaTier {
    pub fn detected() -> Self {
        Self::from_code(unsafe { fleet_detect_tier() })
    }

    pub fn from_code(code: i32) -> Self {
        match code {
            3 => Self::ArrowLake,
            2 => Self::Avx2,
            _ => Self::Scalar,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Scalar => "scalar",
            Self::Avx2 => "avx2-fma-f16c",
            Self::ArrowLake => "arrowlake-vnni-i8-neconv",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Reranker {
    pub blink_dir: PathBuf,
    pub model_dir: PathBuf,
    #[serde(default)]
    pub threads: Option<u32>,
}

#[derive(Debug)]
pub struct InputLimit;
impl std::error::Error for InputLimit {}
impl std::fmt::Display for InputLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Recall reranker input exceeds 512 tokens")
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmokeCheck {
    pub model_dir: String,
    pub threads: i32,
    pub isa_tier: &'static str,
    pub smoke_scores: Vec<f32>,
    pub smoke_ok: bool,
}

pub struct NativeScorer {
    ptr: *mut FleetModel,
    tok: Tokenizer,
    cls_id: u32,
    sep_id: u32,
}

// SAFETY: FleetModel owns its mmap and condvar pthread pool with no thread-local affinity,
// so transferring unique ownership of NativeScorer across threads is sound.
unsafe impl Send for NativeScorer {}

impl Drop for NativeScorer {
    fn drop(&mut self) {
        unsafe { fleet_free(self.ptr) };
    }
}

impl NativeScorer {
    pub fn load(model_dir: &Path, threads: Option<u32>) -> Result<Self> {
        Self::load_with_tier(model_dir, threads, IsaTier::Auto)
    }

    pub fn load_with_tier(model_dir: &Path, threads: Option<u32>, tier: IsaTier) -> Result<Self> {
        if !model_dir.is_absolute() {
            return Err("Recall reranker model_dir must be absolute".into());
        }
        if threads == Some(0) {
            return Err("Invalid Recall reranker threads".into());
        }
        verify_model_dir(model_dir)?;

        let mut tok = Tokenizer::from_file(model_dir.join("tokenizer.json"))
            .map_err(|e| format!("Ettin tokenizer load failed: {e}"))?;
        tok.with_padding(None);
        tok.with_truncation(None)
            .map_err(|e| format!("Ettin tokenizer truncation reset failed: {e}"))?;
        let tok_cfg: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(model_dir.join("tokenizer_config.json"))?)?;
        let cls_tok = tok_cfg["cls_token"]
            .as_str()
            .ok_or("Missing cls_token in tokenizer_config.json")?;
        let sep_tok = tok_cfg["sep_token"]
            .as_str()
            .ok_or("Missing sep_token in tokenizer_config.json")?;
        let cls_id = tok
            .token_to_id(cls_tok)
            .ok_or("Missing CLS token id in tokenizer")?;
        let sep_id = tok
            .token_to_id(sep_tok)
            .ok_or("Missing SEP token id in tokenizer")?;

        let weights = model_dir.join("scorer.fleetbin");
        let cpath = CString::new(weights.as_os_str().as_bytes())
            .map_err(|_| "Invalid scorer.fleetbin path")?;
        let n_threads = threads.map(|t| t.min(64) as c_int).unwrap_or(0);
        let ptr = unsafe { fleet_load_tier(cpath.as_ptr(), n_threads, tier as c_int) };
        if ptr.is_null() {
            return Err(format!("Failed to load native reranker weights: {}", weights.display()).into());
        }
        Ok(Self {
            ptr,
            tok,
            cls_id,
            sep_id,
        })
    }

    pub fn info(&self) -> (i32, IsaTier) {
        let (mut nt, mut tier) = (0, 0);
        unsafe { fleet_info(self.ptr, &mut nt, &mut tier) };
        (nt, IsaTier::from_code(tier))
    }

    pub fn score_pairs(&self, query: &str, docs: &[&str], enforce_limit: bool) -> Result<Vec<f32>> {
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let q_enc = self
            .tok
            .encode(query, false)
            .map_err(|e| format!("Query tokenization failed: {e}"))?;
        let q_ids = q_enc.get_ids();

        let tok = &self.tok;
        let cls_id = self.cls_id;
        let sep_id = self.sep_id;
        let workers = docs.len().min(6);
        let rows: Vec<Vec<u32>> = if workers <= 1 || docs.len() < 4 {
            docs.iter()
                .map(|&doc| encode_doc_pair(tok, cls_id, sep_id, q_ids, doc, enforce_limit))
                .collect::<Result<Vec<_>>>()?
        } else {
            let chunk = docs.len().div_ceil(workers);
            let parts: Vec<Result<Vec<Vec<u32>>>> = thread::scope(|scope| {
                let handles: Vec<_> = docs
                    .chunks(chunk)
                    .map(|slice| {
                        scope.spawn(move || {
                            slice
                                .iter()
                                .map(|&doc| encode_doc_pair(tok, cls_id, sep_id, q_ids, doc, enforce_limit))
                                .collect::<Result<Vec<_>>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err("Tokenizer thread panicked".into())))
                    .collect()
            });
            let mut merged = Vec::with_capacity(docs.len());
            for part in parts {
                merged.extend(part?);
            }
            merged
        };

        let total_toks: usize = rows.iter().map(Vec::len).sum();
        let mut flat = Vec::with_capacity(total_toks);
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        offsets.push(0i32);
        for row in &rows {
            flat.extend(row.iter().map(|&id| id as i32));
            offsets.push(flat.len() as i32);
        }
        let mut logits = vec![0.0f32; rows.len()];
        let rc = unsafe {
            fleet_score_ragged(
                self.ptr,
                flat.as_ptr(),
                offsets.as_ptr(),
                rows.len() as c_int,
                logits.as_mut_ptr(),
            )
        };
        if rc != 0 || logits.iter().any(|v| !v.is_finite()) {
            return Err("Nonfinite or malformed native reranker logits".into());
        }
        Ok(logits)
    }

    fn count_tokens(&self, text: &str) -> Result<usize> {
        if text.is_empty() {
            return Ok(0);
        }
        let enc = self
            .tok
            .encode(text, false)
            .map_err(|e| format!("Token budget count failed: {e}"))?;
        Ok(enc.get_ids().len())
    }

    pub fn smoke_check(&self, model_dir: &Path) -> Result<SmokeCheck> {
        let scores = self.score_pairs(
            "Which database did we adopt?",
            &[
                "We migrated our session store to PostgreSQL for durability.",
                "The weather forecast predicts light rain tomorrow morning.",
            ],
            true,
        )?;
        let (threads, tier) = self.info();
        let smoke_ok = scores.len() == 2 && scores[0] > scores[1];
        Ok(SmokeCheck {
            model_dir: model_dir.display().to_string(),
            threads,
            isa_tier: tier.as_str(),
            smoke_scores: scores,
            smoke_ok,
        })
    }
}

impl Reranker {
    pub fn load_scorer(&self) -> Result<NativeScorer> {
        if !self.model_dir.is_absolute() || !self.blink_dir.is_absolute() {
            return Err("Recall local scorer requires absolute paths".into());
        }
        NativeScorer::load(&self.model_dir, self.threads)
    }

    pub fn rank_with(
        &self,
        scorer: &NativeScorer,
        query: &str,
        reference: &[&EnhancedCenter],
        wide: &[&EnhancedCenter],
    ) -> Result<EnhancedSelection> {
        if reference.is_empty() || reference.len() > 16 || wide.is_empty() || wide.len() > 64 {
            return Err("Unexpected Recall candidate budget".into());
        }

        // Deduplicate identical candidate texts across reference & wide (100% score-identical).
        let mut unique_texts: Vec<&str> = Vec::with_capacity(reference.len() + wide.len());
        let mut text_to_idx: HashMap<&str, usize> = HashMap::new();
        for center in reference.iter().chain(wide.iter()) {
            let txt = center.text();
            if !text_to_idx.contains_key(txt) {
                let idx = unique_texts.len();
                text_to_idx.insert(txt, idx);
                unique_texts.push(txt);
            }
        }
        let scores = scorer.score_pairs(query, &unique_texts, true)?;

        let old_ranked = rank_slice(reference, &scores, &text_to_idx);
        let wide_ranked = rank_slice(wide, &scores, &text_to_idx);
        allocate(&old_ranked, &wide_ranked, scorer)
    }
}

fn encode_doc_pair(
    tok: &Tokenizer,
    cls_id: u32,
    sep_id: u32,
    q_ids: &[u32],
    doc: &str,
    enforce_limit: bool,
) -> Result<Vec<u32>> {
    let d_enc = tok
        .encode(doc, false)
        .map_err(|e| format!("Candidate tokenization failed: {e}"))?;
    let d_ids = d_enc.get_ids();
    let full_len = 3 + q_ids.len() + d_ids.len();
    if full_len > LIMIT && enforce_limit {
        return Err(InputLimit.into());
    }
    let cap = full_len.min(LIMIT);
    let mut ids = Vec::with_capacity(cap);
    ids.push(cls_id);
    ids.extend(q_ids.iter().copied().take(cap - ids.len()));
    if ids.len() < cap {
        ids.push(sep_id);
    }
    ids.extend(d_ids.iter().copied().take(cap - ids.len()));
    if ids.len() < cap {
        ids.push(sep_id);
    }
    Ok(ids)
}

fn rank_slice<'a>(
    slice: &[&'a EnhancedCenter],
    scores: &[f32],
    text_to_idx: &HashMap<&str, usize>,
) -> Vec<&'a EnhancedCenter> {
    let mut order: Vec<usize> = (0..slice.len()).collect();
    order.sort_by(|&a, &b| {
        let sa = scores[text_to_idx[slice[a].text()]];
        let sb = scores[text_to_idx[slice[b].text()]];
        sb.total_cmp(&sa).then_with(|| a.cmp(&b))
    });
    order.into_iter().map(|i| slice[i]).collect()
}

fn render<'a>(
    ordered: &[&'a EnhancedCenter],
    scorer: &NativeScorer,
    cap: usize,
) -> Result<(Vec<&'a EnhancedCenter>, usize)> {
    let mut output = String::new();
    let mut selected = Vec::new();
    let mut sources: HashMap<&str, HashSet<&str>> = HashMap::new();
    for &item in ordered {
        if item.passage().is_empty() {
            continue;
        }
        let seen = sources.entry(item.source()).or_default();
        if seen.contains(item.entry()) || seen.len() == 3 {
            continue;
        }
        let prev_len = output.len();
        output.push_str(item.passage());
        if scorer.count_tokens(&output)? > cap {
            output.truncate(prev_len);
            continue;
        }
        seen.insert(item.entry());
        selected.push(item);
        if selected.len() == 10 {
            break;
        }
    }
    let tokens = scorer.count_tokens(&output)?;
    Ok((selected, tokens))
}

fn allocate(
    reference: &[&EnhancedCenter],
    wide: &[&EnhancedCenter],
    scorer: &NativeScorer,
) -> Result<EnhancedSelection> {
    let (old, cap) = render(reference, scorer, BUDGET)?;
    let mut featured: HashSet<&str> = HashSet::new();
    let mut prefix: Vec<&EnhancedCenter> = Vec::new();
    for &item in &old {
        if featured.insert(item.source()) {
            prefix.push(item);
            if prefix.len() == 5 {
                break;
            }
        }
    }
    let mut combined = Vec::with_capacity(prefix.len() + wide.len());
    combined.extend_from_slice(&prefix);
    combined.extend_from_slice(wide);
    let (mut chosen, mut tokens) = render(&combined, scorer, cap)?;
    let prefix_ok = chosen.len() >= prefix.len()
        && chosen
            .iter()
            .zip(prefix.iter())
            .all(|(a, b)| a.id() == b.id());
    if !prefix_ok {
        chosen = old;
        tokens = cap;
    }
    Ok(EnhancedSelection::new(
        chosen.into_iter().map(EnhancedCenter::id).collect(),
        tokens,
        cap,
    ))
}

pub fn verify_model_dir(model_dir: &Path) -> Result<()> {
    let manifest_path = model_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return Err(format!("Missing model manifest: {}", manifest_path.display()).into());
    }
    let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(&manifest_path)?)?;
    if manifest["model_id"].as_str() != Some("fleet-reranker-19m") {
        return Err("Unexpected fleet-reranker model_id in manifest.json".into());
    }
    let assets = manifest["artifact_sha256"]
        .as_object()
        .ok_or("Malformed artifact_sha256 in manifest.json")?;
    if !assets.contains_key("scorer.fleetbin") {
        return Err("Missing scorer.fleetbin entry in manifest.json".into());
    }
    for (name, expected) in PINNED_ETTIN_TOKENIZER {
        if assets.get(name).and_then(|v| v.as_str()) != Some(expected) {
            return Err(format!("Unpinned Ettin tokenizer digest for {name}").into());
        }
    }
    for (rel, val) in assets {
        let expected = val
            .as_str()
            .ok_or_else(|| format!("Invalid SHA-256 entry for {rel}"))?;
        let rel_path = Path::new(rel);
        if rel_path.components().count() != 1
            || !matches!(rel_path.components().next(), Some(Component::Normal(_)))
        {
            return Err(format!("Invalid artifact path in manifest.json: {rel}").into());
        }
        let file_path = model_dir.join(rel_path);
        if !file_path.is_file() {
            return Err(format!("Missing model artifact: {}", file_path.display()).into());
        }
        let actual = sha256_file(&file_path)?;
        if actual != expected {
            return Err(format!("SHA-256 mismatch for {}", file_path.display()).into());
        }
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
