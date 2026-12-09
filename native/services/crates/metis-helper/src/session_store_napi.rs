use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use metis_session_store::{FLAG_HAS_META_EXTRA, SessionStore, StoreOptions, SyncMode};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);
static STORES: OnceLock<Mutex<HashMap<i64, SessionStore>>> = OnceLock::new();

fn lock_stores() -> Result<MutexGuard<'static, HashMap<i64, SessionStore>>, String> {
    STORES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| "store registry poisoned".to_string())
}

fn with_store<T>(
    handle: i64,
    f: impl FnOnce(&mut SessionStore) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = lock_stores()?;
    let store = guard
        .get_mut(&handle)
        .ok_or_else(|| format!("invalid session store handle: {handle}"))?;
    f(store)
}

fn to_json<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

fn lossy_utf8(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

fn read_only_opts() -> StoreOptions {
    StoreOptions {
        read_only: true,
        skip_quick_check: true,
        ..Default::default()
    }
}

fn parse_lines_json(lines_json: &str) -> Result<Vec<String>, String> {
    serde_json::from_str(lines_json).map_err(|e| format!("lines json: {e}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenRequest {
    path: String,
    #[serde(default)]
    create: bool,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    sync_mode: Option<String>,
    #[serde(default)]
    skip_quick_check: bool,
}

fn parse_sync_mode(raw: Option<&str>) -> SyncMode {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("full") => SyncMode::Full,
        _ => SyncMode::Normal,
    }
}

pub fn handle_open(req_json: &str) -> Result<i64, String> {
    let req: OpenRequest = serde_json::from_str(req_json).map_err(|e| format!("open req: {e}"))?;
    let opts = StoreOptions {
        sync_mode: parse_sync_mode(req.sync_mode.as_deref()),
        read_only: req.read_only,
        skip_quick_check: req.skip_quick_check,
        ..Default::default()
    };
    let store = SessionStore::open_or_create(Path::new(&req.path), opts, req.create)?;
    let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    lock_stores()?.insert(id, store);
    Ok(id)
}

pub fn handle_close(handle: i64, truncate: bool) -> Result<(), String> {
    if let Some(store) = lock_stores()?.remove(&handle)
        && truncate
        && !store.opts.read_only
    {
        let _ = store.checkpoint("TRUNCATE");
    }
    Ok(())
}

pub fn handle_set_header(handle: i64, header: &str) -> Result<(), String> {
    with_store(handle, |s| s.set_header(header.as_bytes()))
}

pub fn handle_get_header(handle: i64) -> Result<Option<String>, String> {
    with_store(handle, |s| Ok(s.get_header()?.map(lossy_utf8)))
}

pub fn handle_append(handle: i64, raw_line: &str) -> Result<i64, String> {
    with_store(handle, |s| Ok(s.append_raw_line(raw_line.as_bytes())?.unwrap_or(0)))
}

pub fn handle_append_batch(handle: i64, lines_json: &str) -> Result<String, String> {
    let lines = parse_lines_json(lines_json)?;
    let slices: Vec<&[u8]> = lines.iter().map(String::as_bytes).collect();
    to_json(&with_store(handle, |s| s.append_raw_lines_batch(&slices))?)
}

pub fn handle_rewrite(handle: i64, header: &str, lines_json: &str) -> Result<String, String> {
    let lines = parse_lines_json(lines_json)?;
    let slices: Vec<&[u8]> = lines.iter().map(String::as_bytes).collect();
    to_json(&with_store(handle, |s| s.rewrite_all(header.as_bytes(), &slices))?)
}

fn is_valid_json_object(raw: &str) -> bool {
    raw.starts_with('{') && raw.ends_with('}') && serde_json::from_str::<IgnoredAny>(raw).is_ok()
}

pub fn handle_read_meta_all(handle: i64) -> Result<String, String> {
    let rows = with_store(handle, |s| s.read_all_entry_rows_with_extra())?;
    let mut out = String::with_capacity(rows.len().saturating_mul(140) + 2);
    out.push('[');
    for (idx, (row, extra)) in rows.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let mut flags = row.flags;
        let valid_extra = if extra.is_empty() {
            None
        } else if is_valid_json_object(extra) {
            Some(extra.as_str())
        } else {
            flags &= !FLAG_HAS_META_EXTRA;
            None
        };
        let id_json = serde_json::to_string(&row.id).map_err(|e| e.to_string())?;
        let _ = write!(
            out,
            r#"{{"seq":{},"id":{},"parentSeq":{},"typeCode":{},"roleCode":{},"flags":{},"tsMs":{},"rawLen":{},"storageKind":{}"#,
            row.seq, id_json, row.parent_seq, row.type_code, row.role_code, flags, row.ts_ms,
            row.raw_len, row.storage_kind
        );
        if let Some(raw_obj) = valid_extra {
            out.push_str(r#","metaExtra":"#);
            out.push_str(raw_obj);
        }
        out.push('}');
    }
    out.push(']');
    Ok(out)
}

pub fn handle_read_meta_extras(handle: i64, seqs_json: &str) -> Result<String, String> {
    let seqs: Vec<i64> = serde_json::from_str(seqs_json).map_err(|e| format!("seqs json: {e}"))?;
    let extras = with_store(handle, |s| s.read_entry_meta_extras(&seqs))?;
    let mut out = String::with_capacity(extras.len().saturating_mul(64) + 2);
    out.push('[');
    for (idx, item) in extras.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match item {
            Some(s) if s.is_empty() => out.push_str("{}"),
            Some(s) if is_valid_json_object(s) => out.push_str(s),
            _ => out.push_str("null"),
        }
    }
    out.push(']');
    Ok(out)
}

pub fn handle_read_entry_by_seq(handle: i64, seq: i64, restore: bool) -> Result<Option<String>, String> {
    with_store(handle, |s| Ok(s.read_entry_by_seq(seq, restore)?.map(lossy_utf8)))
}

pub fn handle_read_entry_by_id(handle: i64, id: &str, restore: bool) -> Result<Option<String>, String> {
    with_store(handle, |s| Ok(s.read_entry_by_id(id, restore)?.map(lossy_utf8)))
}

pub fn handle_read_entries_by_seqs(handle: i64, seqs_json: &str, restore: bool) -> Result<String, String> {
    let seqs: Vec<i64> = serde_json::from_str(seqs_json).map_err(|e| format!("seqs json: {e}"))?;
    let rows = with_store(handle, |s| s.read_entries_by_seqs(&seqs, restore))?;
    let strs: Vec<Option<String>> = rows.into_iter().map(|opt| opt.map(lossy_utf8)).collect();
    to_json(&strs)
}

pub fn handle_read_tail_visible(handle: i64, limit: i64, restore: bool) -> Result<String, String> {
    let rows = with_store(handle, |s| s.read_tail_visible(limit.max(0) as usize, restore))?;
    to_json(&rows.into_iter().map(lossy_utf8).collect::<Vec<_>>())
}

pub fn handle_read_active_context(handle: i64, leaf_id: &str, restore: bool) -> Result<String, String> {
    let leaf = (!leaf_id.is_empty()).then_some(leaf_id);
    let rows = with_store(handle, |s| s.read_active_context(leaf, restore))?;
    to_json(&rows.into_iter().map(lossy_utf8).collect::<Vec<_>>())
}

pub fn handle_seal_cold(handle: i64, max_blocks: i64, ignore_compaction: bool) -> Result<String, String> {
    to_json(&with_store(handle, |s| {
        s.seal_cold_blocks(max_blocks.max(1) as usize, ignore_compaction)
    })?)
}

pub fn handle_checkpoint(handle: i64, mode: &str) -> Result<String, String> {
    let (busy, log, ckpt) = with_store(handle, |s| s.checkpoint(mode))?;
    to_json(&serde_json::json!({
        "busy": busy,
        "logFrames": log,
        "checkpointedFrames": ckpt,
    }))
}

pub fn handle_wal_bytes(handle: i64) -> Result<i64, String> {
    with_store(handle, |s| Ok(s.wal_size_bytes() as i64))
}

pub fn handle_export_jsonl(handle: i64, out_path: &str) -> Result<i64, String> {
    with_store(handle, |s| Ok(s.export_to_jsonl(Path::new(out_path))? as i64))
}

pub fn handle_quick_check_status(handle: i64) -> Result<String, String> {
    with_store(handle, |s| Ok(s.quick_check_status().as_str().to_string()))
}

pub fn handle_summary(db_path: &str) -> Result<Option<String>, String> {
    let Ok(store) = SessionStore::open_or_create(Path::new(db_path), read_only_opts(), false) else {
        return Ok(None);
    };
    to_json(&store.read_summary()?).map(Some)
}

pub fn handle_read_usage_lines(db_path: &str, after_seq: i64) -> Result<String, String> {
    let mut store = SessionStore::open_or_create(Path::new(db_path), read_only_opts(), false)?;
    to_json(&store.read_usage_lines_after(after_seq)?)
}

pub fn handle_migrate_jsonl(
    jsonl_path: &str,
    db_path: &str,
    sync_mode: &str,
    keep_backup: bool,
) -> Result<String, String> {
    to_json(&SessionStore::migrate_jsonl_to_sqlite(
        Path::new(jsonl_path),
        Path::new(db_path),
        parse_sync_mode(Some(sync_mode)),
        keep_backup,
    )?)
}
