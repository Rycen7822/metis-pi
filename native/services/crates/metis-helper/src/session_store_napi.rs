use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use metis_session_store::{SessionStore, StoreOptions, SyncMode};
use serde::Deserialize;

static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);
static STORES: OnceLock<Mutex<HashMap<i64, SessionStore>>> = OnceLock::new();

fn stores() -> &'static Mutex<HashMap<i64, SessionStore>> {
    STORES.get_or_init(|| Mutex::new(HashMap::new()))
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
    stores()
        .lock()
        .map_err(|_| "store registry poisoned".to_string())?
        .insert(id, store);
    Ok(id)
}

pub fn handle_close(handle: i64, truncate: bool) -> Result<(), String> {
    let removed = stores()
        .lock()
        .map_err(|_| "store registry poisoned".to_string())?
        .remove(&handle);
    if let Some(store) = removed
        && truncate
        && !store.opts.read_only
    {
        let _ = store.checkpoint("TRUNCATE");
    }
    Ok(())
}

fn with_store<T>(handle: i64, f: impl FnOnce(&mut SessionStore) -> Result<T, String>) -> Result<T, String> {
    let mut guard = stores()
        .lock()
        .map_err(|_| "store registry poisoned".to_string())?;
    let store = guard
        .get_mut(&handle)
        .ok_or_else(|| format!("invalid session store handle: {handle}"))?;
    f(store)
}

pub fn handle_set_header(handle: i64, header: &str) -> Result<(), String> {
    with_store(handle, |s| s.set_header(header.as_bytes()))
}

pub fn handle_get_header(handle: i64) -> Result<Option<String>, String> {
    with_store(handle, |s| {
        Ok(s.get_header()?
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    })
}

pub fn handle_append(handle: i64, raw_line: &str) -> Result<i64, String> {
    with_store(handle, |s| Ok(s.append_raw_line(raw_line.as_bytes())?.unwrap_or(0)))
}

pub fn handle_append_batch(handle: i64, lines_json: &str) -> Result<String, String> {
    let lines: Vec<String> =
        serde_json::from_str(lines_json).map_err(|e| format!("lines json: {e}"))?;
    let slices: Vec<&[u8]> = lines.iter().map(|l| l.as_bytes()).collect();
    let seqs = with_store(handle, |s| s.append_raw_lines_batch(&slices))?;
    serde_json::to_string(&seqs).map_err(|e| e.to_string())
}

pub fn handle_rewrite(handle: i64, header: &str, lines_json: &str) -> Result<String, String> {
    let lines: Vec<String> =
        serde_json::from_str(lines_json).map_err(|e| format!("lines json: {e}"))?;
    let slices: Vec<&[u8]> = lines.iter().map(|l| l.as_bytes()).collect();
    let seqs = with_store(handle, |s| s.rewrite_all(header.as_bytes(), &slices))?;
    serde_json::to_string(&seqs).map_err(|e| e.to_string())
}

pub fn handle_read_meta_all(handle: i64) -> Result<String, String> {
    let rows = with_store(handle, |s| s.read_all_entry_rows())?;
    serde_json::to_string(&rows).map_err(|e| e.to_string())
}

pub fn handle_read_entry_by_seq(
    handle: i64,
    seq: i64,
    restore_attachments: bool,
) -> Result<Option<String>, String> {
    with_store(handle, |s| {
        Ok(s.read_entry_by_seq(seq, restore_attachments)?
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    })
}

pub fn handle_read_entry_by_id(
    handle: i64,
    id: &str,
    restore_attachments: bool,
) -> Result<Option<String>, String> {
    with_store(handle, |s| {
        Ok(s.read_entry_by_id(id, restore_attachments)?
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    })
}

pub fn handle_read_entries_by_seqs(
    handle: i64,
    seqs_json: &str,
    restore_attachments: bool,
) -> Result<String, String> {
    let seqs: Vec<i64> = serde_json::from_str(seqs_json).map_err(|e| format!("seqs json: {e}"))?;
    let rows = with_store(handle, |s| s.read_entries_by_seqs(&seqs, restore_attachments))?;
    let strs: Vec<Option<String>> = rows
        .into_iter()
        .map(|opt| opt.map(|b| String::from_utf8_lossy(&b).into_owned()))
        .collect();
    serde_json::to_string(&strs).map_err(|e| e.to_string())
}

pub fn handle_read_tail_visible(
    handle: i64,
    limit: i64,
    restore_attachments: bool,
) -> Result<String, String> {
    let k = limit.max(0) as usize;
    let rows = with_store(handle, |s| s.read_tail_visible(k, restore_attachments))?;
    let strs: Vec<String> = rows
        .into_iter()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .collect();
    serde_json::to_string(&strs).map_err(|e| e.to_string())
}

pub fn handle_read_active_context(
    handle: i64,
    leaf_id: &str,
    restore_attachments: bool,
) -> Result<String, String> {
    let leaf = if leaf_id.is_empty() {
        None
    } else {
        Some(leaf_id)
    };
    let rows = with_store(handle, |s| s.read_active_context(leaf, restore_attachments))?;
    let strs: Vec<String> = rows
        .into_iter()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .collect();
    serde_json::to_string(&strs).map_err(|e| e.to_string())
}

pub fn handle_seal_cold(
    handle: i64,
    max_blocks: i64,
    ignore_compaction: bool,
) -> Result<String, String> {
    let stats = with_store(handle, |s| {
        s.seal_cold_blocks(max_blocks.max(1) as usize, ignore_compaction)
    })?;
    serde_json::to_string(&stats).map_err(|e| e.to_string())
}

pub fn handle_checkpoint(handle: i64, mode: &str) -> Result<String, String> {
    let (busy, log, ckpt) = with_store(handle, |s| s.checkpoint(mode))?;
    serde_json::to_string(&serde_json::json!({
        "busy": busy,
        "logFrames": log,
        "checkpointedFrames": ckpt,
    }))
    .map_err(|e| e.to_string())
}

pub fn handle_wal_bytes(handle: i64) -> Result<i64, String> {
    with_store(handle, |s| Ok(s.wal_size_bytes() as i64))
}

pub fn handle_export_jsonl(handle: i64, out_path: &str) -> Result<i64, String> {
    let count = with_store(handle, |s| s.export_to_jsonl(Path::new(out_path)))?;
    Ok(count as i64)
}

pub fn handle_quick_check_status(handle: i64) -> Result<String, String> {
    with_store(handle, |s| Ok(s.quick_check_status().as_str().to_string()))
}

pub fn handle_summary(db_path: &str) -> Result<Option<String>, String> {
    let opts = StoreOptions {
        read_only: true,
        skip_quick_check: true,
        ..Default::default()
    };
    let store = match SessionStore::open_or_create(Path::new(db_path), opts, false) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let summary = store.read_summary()?;
    serde_json::to_string(&summary)
        .map(Some)
        .map_err(|e| e.to_string())
}

pub fn handle_read_usage_lines(db_path: &str, after_seq: i64) -> Result<String, String> {
    let opts = StoreOptions {
        read_only: true,
        skip_quick_check: true,
        ..Default::default()
    };
    let mut store = SessionStore::open_or_create(Path::new(db_path), opts, false)?;
    let batch = store.read_usage_lines_after(after_seq)?;
    serde_json::to_string(&batch).map_err(|e| e.to_string())
}

pub fn handle_migrate_jsonl(
    jsonl_path: &str,
    db_path: &str,
    sync_mode: &str,
    keep_backup: bool,
) -> Result<String, String> {
    let stats = SessionStore::migrate_jsonl_to_sqlite(
        Path::new(jsonl_path),
        Path::new(db_path),
        parse_sync_mode(Some(sync_mode)),
        keep_backup,
    )?;
    serde_json::to_string(&stats).map_err(|e| e.to_string())
}
