use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use metis_session_idx::{
    NO_IDX, OVERSIZED_LINE_BYTES, Record64, SessionCatalog, SessionCatalogEntry, SessionIndex,
    TreeWindowItem, build_index, cache_path_for_session, catalog_cache_path,
    default_session_dir_for_cwd as idx_default_session_dir,
    format::{ETYPE_COMPACTION, ETYPE_CUSTOM},
    is_chat_visible_record, list_all_sessions, list_local_sessions, local_uncached_bytes,
    session_cwd_matches, trim_incomplete_utf8_tail,
};
use metis_session_store::{
    ETYPE_COMPACTION as SS_ETYPE_COMPACTION, ETYPE_CUSTOM as SS_ETYPE_CUSTOM,
    ETYPE_MODEL_CHANGE as SS_ETYPE_MODEL_CHANGE, ETYPE_SESSION_INFO as SS_ETYPE_SESSION_INFO,
    ETYPE_THINKING_LEVEL_CHANGE as SS_ETYPE_THINKING_LEVEL_CHANGE, EntryRowMeta,
    FLAG_CHAT_VISIBLE, FLAG_IS_COMPACTION as SS_FLAG_IS_COMPACTION, SessionStore, StoreOptions,
    entry_type_str as ss_entry_type_str, is_sqlite_session_path, role_str as ss_role_str,
};
use metis_tui_protocol::{
    BodyPartRequestPayload, BodyPartResultPayload, BodyRef, DEFAULT_MAX_PAGE_BYTES,
    DEFAULT_MAX_PAGE_ITEMS, HistoryItem, HistoryPagePayload, HistoryPageRequestPayload,
    HistoryViewKind, SnapshotKey, TreeChildItem, TreeChildrenRequestPayload,
    TreeChildrenResultPayload,
};
use metis_tui_tty::writer::EnvLookup;
use metis_tui_widgets::{ResumeScope, ResumeSessionItem};
use serde_json::{Value, json};

pub const ENV_METIS_ZERO_NODE: &str = "METIS_ZERO_NODE";
pub const ENV_METIS_HIBERNATE_IDLE_MS: &str = "METIS_HIBERNATE_IDLE_MS";
pub const ENV_METIS_DIRECT_TREE: &str = "METIS_DIRECT_TREE";
pub const ENV_METIS_DIRECT_SESSION_LIST: &str = "METIS_DIRECT_SESSION_LIST";
pub const LOCAL_ZERO_NODE_CONNECTION_ID: &str = "local-zero-node";
pub const IDX_BUILD_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
pub const SYNC_RESUME_UNCACHED_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;

const INITIAL_TAIL_CHUNK_BYTES: u64 = 64 * 1024;
const INITIAL_ZERO_NODE_MAX_ITEMS: usize = 12;
const INITIAL_ZERO_NODE_MAX_BYTES: usize = 24 * 1024;
const MAX_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INLINE_ENTRY_BYTES: usize = 64 * 1024;
const MAX_PREVIEW_CHARS: usize = 2048;
const MAX_HEADER_PROBE_BYTES: usize = 16 * 1024;
const MAX_STARTUP_BOOKKEEPING_STEPS: usize = 16;

fn reorder_leading_compaction_chronological<T>(
    items: &mut [T],
    is_compaction: impl Fn(&T) -> bool,
    key: impl Fn(&T) -> u64,
) {
    let Some(first) = items.first() else {
        return;
    };
    if !is_compaction(first) {
        return;
    }
    let comp_key = key(first);
    let kept_count = items[1..].iter().take_while(|item| key(item) < comp_key).count();
    if kept_count > 0 {
        items[..=kept_count].rotate_left(1);
    }
}

fn select_idx_chat_sequence(idx: &SessionIndex, leaf_idx: u32) -> io::Result<Vec<(u32, Record64)>> {
    let mut seq = idx.select_compaction_aware_fast(leaf_idx)?;
    reorder_leading_compaction_chronological(
        &mut seq,
        |(_, rec)| rec.entry_type == ETYPE_COMPACTION,
        |(idx, _)| u64::from(*idx),
    );
    Ok(seq)
}

fn is_startup_bookkeeping_extension(path: &Path, wanted_leaf: &str, host_leaf: &str) -> bool {
    if wanted_leaf == host_leaf {
        return true;
    }
    let is_bookkeeping = |et: &str| {
        matches!(
            et,
            "thinking_level_change" | "model_change" | "session_info" | "custom"
        )
    };
    let mut bookkeeping_parents: HashMap<String, String> = HashMap::new();
    let mut record_entry = |val: &Value| {
        if let (Some(id), Some(parent_id)) = (
            val.get("id").and_then(Value::as_str),
            val.get("parentId").and_then(Value::as_str),
        ) {
            bookkeeping_parents.insert(id.to_string(), parent_id.to_string());
        }
    };
    if is_sqlite_session_path(path) {
        let Ok(mut store) = open_ro_store(path) else {
            return false;
        };
        let Ok(rows) = store.read_tree_window(MAX_STARTUP_BOOKKEEPING_STEPS * 4) else {
            return false;
        };
        for row in rows {
            if !is_bookkeeping(ss_entry_type_str(row.type_code)) {
                continue;
            }
            if let Ok(Some(raw)) = store.read_entry_by_seq(row.seq, false)
                && let Ok(val) = serde_json::from_slice::<Value>(&raw)
            {
                record_entry(&val);
            }
        }
    } else {
        let Ok(mut file) = File::open(path) else {
            return false;
        };
        let Ok(file_len) = file.metadata().map(|m| m.len()) else {
            return false;
        };
        if file_len == 0 {
            return false;
        }
        let start = file_len.saturating_sub(INITIAL_TAIL_CHUNK_BYTES);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        let mut buf = Vec::with_capacity((file_len - start) as usize);
        if file.read_to_end(&mut buf).is_err() {
            return false;
        }
        let slice = if start > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                Some(pos) => &buf[pos + 1..],
                None => return false,
            }
        } else {
            &buf[..]
        };
        for raw_line in slice.split(|&b| b == b'\n') {
            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_slice::<Value>(trimmed) else {
                continue;
            };
            if val
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(is_bookkeeping)
            {
                record_entry(&val);
            }
        }
    }
    let mut cur = host_leaf;
    let mut visited: HashSet<&str> = HashSet::new();
    for _ in 0..MAX_STARTUP_BOOKKEEPING_STEPS {
        if !visited.insert(cur) {
            return false;
        }
        let Some(parent) = bookkeeping_parents.get(cur) else {
            return false;
        };
        if parent == wanted_leaf {
            return true;
        }
        cur = parent;
    }
    false
}

pub fn resolve_wake_leaf_restore(
    restore_requested: bool,
    session_path: Option<&Path>,
    wanted_leaf: Option<&str>,
    host_leaf: Option<&str>,
) -> Option<String> {
    if !restore_requested {
        return None;
    }
    let wanted = wanted_leaf?;
    let host = host_leaf?;
    if wanted == host {
        return None;
    }
    if session_path.is_some_and(|p| is_startup_bookkeeping_extension(p, wanted, host)) {
        return None;
    }
    Some(wanted.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZeroNodeMode {
    Off,
    Default,
    Force,
}

pub fn zero_node_mode(env: &impl EnvLookup) -> ZeroNodeMode {
    match env.get(ENV_METIS_ZERO_NODE) {
        None => ZeroNodeMode::Default,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "" => ZeroNodeMode::Default,
            "0" | "false" | "off" | "no" => ZeroNodeMode::Off,
            "1" | "true" | "on" | "yes" => ZeroNodeMode::Force,
            _ => ZeroNodeMode::Default,
        },
    }
}

pub fn should_start_dormant(mode: ZeroNodeMode, plan: &LocalSessionPlan) -> bool {
    match mode {
        ZeroNodeMode::Off => false,
        ZeroNodeMode::Default | ZeroNodeMode::Force => matches!(
            plan,
            LocalSessionPlan::ExistingFile(_)
                | LocalSessionPlan::Empty { persisted: true }
                | LocalSessionPlan::ResumePicker { .. }
        ),
    }
}

pub fn should_auto_wake_backend(mode: ZeroNodeMode) -> bool {
    mode == ZeroNodeMode::Default
}

pub fn direct_tree_enabled(env: &impl EnvLookup) -> bool {
    !env.get(ENV_METIS_DIRECT_TREE)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

pub fn direct_session_list_enabled(env: &impl EnvLookup) -> bool {
    !env.get(ENV_METIS_DIRECT_SESSION_LIST)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

pub fn hibernate_idle_duration(env: &impl EnvLookup) -> Option<Duration> {
    let raw = env.get(ENV_METIS_HIBERNATE_IDLE_MS)?;
    let ms = raw.trim().parse::<u64>().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

pub fn default_index_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalSessionPlan {
    EagerHost,
    Empty { persisted: bool },
    ExistingFile(PathBuf),
    ResumePicker { custom_session_dir: Option<PathBuf> },
}

pub fn resolve_session_plan(
    passthrough_args: &[OsString],
    cwd: &Path,
    env: &impl EnvLookup,
) -> LocalSessionPlan {
    let mut session_arg: Option<String> = None;
    let mut session_dir_arg: Option<PathBuf> = None;
    let mut continue_recent = false;
    let mut resume_requested = false;
    let mut i = 0usize;

    while i < passthrough_args.len() {
        let Some(tok) = passthrough_args[i].to_str() else {
            return LocalSessionPlan::EagerHost;
        };
        if tok == "--" {
            if i + 1 < passthrough_args.len() {
                return LocalSessionPlan::EagerHost;
            }
            break;
        }
        match tok {
            "--no-session" | "--fork" | "--session-id" | "-n" | "--name" | "--cwd" => {
                return LocalSessionPlan::EagerHost;
            }
            "-r" | "--resume" => {
                resume_requested = true;
                i += 1;
            }
            "-c" | "--continue" => {
                continue_recent = true;
                i += 1;
            }
            "--session" => {
                let Some(val) = passthrough_args.get(i + 1).and_then(|s| s.to_str()) else {
                    return LocalSessionPlan::EagerHost;
                };
                session_arg = Some(val.to_string());
                i += 2;
            }
            "--session-dir" => {
                let Some(val) = passthrough_args.get(i + 1).and_then(|s| s.to_str()) else {
                    return LocalSessionPlan::EagerHost;
                };
                session_dir_arg = Some(expand_tilde_path(val, env));
                i += 2;
            }
            t if t.starts_with("--session=") => {
                session_arg = Some(t["--session=".len()..].to_string());
                i += 1;
            }
            t if t.starts_with("--session-dir=") => {
                session_dir_arg = Some(expand_tilde_path(&t["--session-dir=".len()..], env));
                i += 1;
            }
            t if t.starts_with("--resume=")
                || t.starts_with("--fork=")
                || t.starts_with("--session-id=")
                || t.starts_with("--name=")
                || t.starts_with("--cwd=") =>
            {
                return LocalSessionPlan::EagerHost;
            }
            t if flag_takes_value(t) => {
                i += 2;
            }
            t if t.starts_with('-') => {
                i += 1;
            }
            _ => return LocalSessionPlan::EagerHost,
        }
    }

    if resume_requested {
        if session_arg.is_some() || continue_recent {
            return LocalSessionPlan::EagerHost;
        }
        if resolve_agent_dir_with_args(passthrough_args, env).is_none() {
            return LocalSessionPlan::EagerHost;
        }
        let custom_session_dir = session_dir_arg
            .or_else(|| resolve_effective_custom_session_dir(passthrough_args, env));
        return LocalSessionPlan::ResumePicker { custom_session_dir };
    }

    if let Some(raw) = session_arg {
        let candidate = PathBuf::from(&raw);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            cwd.join(candidate)
        };
        if resolved.is_file() {
            return LocalSessionPlan::ExistingFile(resolved);
        }
        return LocalSessionPlan::EagerHost;
    }
    if continue_recent {
        let dir = session_dir_arg
            .or_else(|| resolve_effective_custom_session_dir(passthrough_args, env))
            .or_else(|| default_session_dir_for_cwd(cwd, passthrough_args, env));
        if let Some(dir) = dir
            && let Some(latest) = find_latest_jsonl(&dir)
        {
            return LocalSessionPlan::ExistingFile(latest);
        }
        return LocalSessionPlan::Empty { persisted: true };
    }
    LocalSessionPlan::Empty { persisted: true }
}

pub fn has_no_session_flag(passthrough_args: &[OsString]) -> bool {
    for arg in passthrough_args {
        let Some(tok) = arg.to_str() else {
            continue;
        };
        if tok == "--" {
            break;
        }
        if tok == "--no-session" {
            return true;
        }
    }
    false
}

fn flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-e" | "--extension"
            | "-n"
            | "--name"
            | "-t"
            | "-xt"
            | "--skill"
            | "--theme"
            | "--use-theme"
            | "--model"
            | "--models"
            | "--provider"
            | "--thinking"
            | "--api-key"
            | "--agent-dir"
            | "--session-dir"
            | "--cwd"
            | "--tools"
            | "--exclude-tools"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--prompt-template"
            | "--mode"
            | "--tui-mode"
    )
}

fn find_last_flag_value(passthrough_args: &[OsString], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    let mut found: Option<String> = None;
    let mut i = 0usize;
    while i < passthrough_args.len() {
        let Some(tok) = passthrough_args[i].to_str() else {
            i += 1;
            continue;
        };
        if tok == "--" {
            break;
        }
        if tok == flag {
            if let Some(val) = passthrough_args.get(i + 1).and_then(|s| s.to_str()) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    found = Some(trimmed.to_string());
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = tok.strip_prefix(&prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                found = Some(trimmed.to_string());
            }
        }
        i += 1;
    }
    found
}

pub fn resolve_agent_dir_with_args(
    passthrough_args: &[OsString],
    env: &impl EnvLookup,
) -> Option<PathBuf> {
    find_last_flag_value(passthrough_args, "--agent-dir")
        .map(|val| expand_tilde_path(&val, env))
        .or_else(|| resolve_agent_dir(env))
}

fn resolve_agent_dir(env: &impl EnvLookup) -> Option<PathBuf> {
    metis_sys::resolve_agent_dir_with(|k| env.get(k))
}

pub fn idx_cache_path_for(
    jsonl_path: &Path,
    passthrough_args: &[OsString],
    env: &impl EnvLookup,
) -> Option<PathBuf> {
    if is_sqlite_session_path(jsonl_path) {
        return None;
    }
    let agent_dir = resolve_agent_dir_with_args(passthrough_args, env)?;
    Some(cache_path_for_session(&agent_dir, jsonl_path))
}

fn resolve_session_dir_from_args(passthrough_args: &[OsString]) -> Option<PathBuf> {
    find_last_flag_value(passthrough_args, "--session-dir").map(PathBuf::from)
}

fn default_session_dir_for_cwd(
    cwd: &Path,
    passthrough_args: &[OsString],
    env: &impl EnvLookup,
) -> Option<PathBuf> {
    let agent_dir = resolve_agent_dir_with_args(passthrough_args, env)?;
    Some(idx_default_session_dir(&agent_dir, cwd))
}

pub fn read_session_id_from_path(path: &Path) -> Option<String> {
    if is_sqlite_session_path(path) {
        let store = open_ro_store(path).ok()?;
        let hdr_bytes = store.get_header().ok()??;
        let (hdr_id, _) = parse_session_header_bytes(&hdr_bytes);
        return hdr_id;
    }
    let mut f = File::open(path).ok()?;
    let (hdr_id, _) = read_session_header(&mut f);
    hdr_id
}

pub fn resolve_session_file_by_id(
    session_id: &str,
    passthrough_args: &[OsString],
    cwd: &Path,
    env: &impl EnvLookup,
) -> Option<PathBuf> {
    if session_id.is_empty() {
        return None;
    }
    let dir = resolve_effective_custom_session_dir(passthrough_args, env)
        .or_else(|| default_session_dir_for_cwd(cwd, passthrough_args, env))?;
    let suffix = format!("_{session_id}");
    let entries = fs::read_dir(&dir).ok()?;
    let mut candidates: Vec<(bool, std::time::SystemTime, OsString, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let (is_db, stem_str) = if let Some(s) = name.strip_suffix(".db") {
            (true, s)
        } else if let Some(s) = name.strip_suffix(".jsonl") {
            (false, s)
        } else {
            continue;
        };
        if stem_str != session_id && !stem_str.ends_with(&suffix) {
            continue;
        }
        let mtime = session_file_effective_mtime(&path, is_db);
        candidates.push((is_db, mtime, OsString::from(stem_str), path));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.3.cmp(&b.3)));
    let mut shadowed_stems: HashSet<OsString> = HashSet::new();
    for (is_db, _, stem, path) in candidates {
        if !is_db && shadowed_stems.contains(&stem) {
            continue;
        }
        let hdr_id = read_session_id_from_path(&path);
        if hdr_id.as_deref() == Some(session_id) {
            return Some(path);
        }
        if is_db && hdr_id.is_some() {
            shadowed_stems.insert(stem);
        }
    }
    None
}

fn session_file_effective_mtime(path: &Path, is_db: bool) -> std::time::SystemTime {
    let mut mtime = fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    if is_db {
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        if let Ok(wm) = fs::metadata(Path::new(&wal))
            && wm.is_file()
            && let Ok(wt) = wm.modified()
        {
            mtime = mtime.max(wt);
        }
    }
    mtime
}

fn find_latest_jsonl(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut candidates: Vec<(std::time::SystemTime, bool, OsString, PathBuf)> = Vec::new();
    let mut db_by_stem: HashMap<OsString, PathBuf> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str());
        if ext != Some("jsonl") && ext != Some("db") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let is_db = ext == Some("db");
        let mtime = session_file_effective_mtime(&path, is_db);
        let stem = path.file_stem().unwrap_or_default().to_os_string();
        if is_db {
            db_by_stem.insert(stem.clone(), path.clone());
        }
        candidates.push((mtime, is_db, stem, path));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut invalid_db_stems: HashSet<OsString> = HashSet::new();
    for (_, is_db, stem, path) in candidates {
        if is_db {
            if read_session_id_from_path(&path).is_some() {
                return Some(path);
            }
            invalid_db_stems.insert(stem);
            continue;
        }
        if let Some(db_path) = db_by_stem.get(&stem)
            && !invalid_db_stems.contains(&stem)
        {
            if read_session_id_from_path(db_path).is_some() {
                continue;
            }
            invalid_db_stems.insert(stem);
        }
        return Some(path);
    }
    None
}

pub fn build_wake_passthrough_args(
    original: &[OsString],
    session_path: Option<&Path>,
) -> Vec<OsString> {
    let Some(path) = session_path else {
        return original.to_vec();
    };
    let mut out = Vec::with_capacity(original.len() + 2);
    let mut i = 0usize;
    while i < original.len() {
        let tok = original[i].to_str();
        match tok {
            Some("--") => break,
            Some("--session" | "--fork" | "--session-id") => {
                i += if original.get(i + 1).is_some() { 2 } else { 1 };
            }
            Some(t)
                if t.starts_with("--session=")
                    || t.starts_with("--fork=")
                    || t.starts_with("--session-id=") =>
            {
                i += 1;
            }
            Some("-c" | "--continue" | "-r" | "--resume") => {
                i += 1;
            }
            Some(t) if flag_takes_value(t) => {
                out.push(original[i].clone());
                if let Some(val) = original.get(i + 1) {
                    out.push(val.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            Some(t) if t.starts_with('-') => {
                out.push(original[i].clone());
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    out.push(OsString::from("--session"));
    out.push(path.as_os_str().to_os_string());
    out
}

pub fn build_prewarm_resume_args(original: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(original.len() + 1);
    let mut i = 0usize;
    let mut rest_idx = None;
    while i < original.len() {
        match original[i].to_str() {
            Some("--") => {
                rest_idx = Some(i);
                break;
            }
            Some("-r" | "--resume" | "-c" | "--continue") => {
                i += 1;
            }
            Some(t) if flag_takes_value(t) => {
                out.push(original[i].clone());
                if let Some(val) = original.get(i + 1) {
                    out.push(val.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => {
                out.push(original[i].clone());
                i += 1;
            }
        }
    }
    out.push(OsString::from("--prewarm-resume"));
    if let Some(start) = rest_idx {
        out.extend_from_slice(&original[start..]);
    }
    out
}

fn expand_tilde_path(raw: &str, env: &impl EnvLookup) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = env.get("HOME").or_else(|| env.get("USERPROFILE"))
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = env.get("HOME").or_else(|| env.get("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

pub fn resolve_effective_custom_session_dir(
    passthrough_args: &[OsString],
    env: &impl EnvLookup,
) -> Option<PathBuf> {
    if let Some(cli) = resolve_session_dir_from_args(passthrough_args) {
        return Some(expand_tilde_path(&cli.to_string_lossy(), env));
    }
    if let Some(env_dir) = env
        .get("PI_CODING_AGENT_SESSION_DIR")
        .filter(|s| !s.trim().is_empty())
    {
        return Some(expand_tilde_path(&env_dir, env));
    }
    let agent_dir = resolve_agent_dir_with_args(passthrough_args, env)?;
    let raw = fs::read_to_string(agent_dir.join("settings.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let configured = val
        .get("sessionDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(expand_tilde_path(configured, env))
}

fn first_line_preview(text: &str, max_chars: usize) -> String {
    let line = text
        .trim()
        .split(['\n', '\r'])
        .next()
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max_chars {
        return line.to_string();
    }
    let prefix: String = line.chars().take(max_chars.saturating_sub(1).max(1)).collect();
    format!("{prefix}…")
}

pub fn catalog_entry_to_resume_item(
    entry: &SessionCatalogEntry,
    resolved_cwd: &Path,
    preview_max_chars: usize,
    use_path_as_id: bool,
) -> ResumeSessionItem {
    let preview_line = first_line_preview(&entry.first_message, preview_max_chars);
    let preview = if preview_line.is_empty() {
        entry.id.clone()
    } else {
        preview_line
    };
    let path_str = entry.path.to_string_lossy().to_string();
    let is_local = entry.cwd.is_empty() || session_cwd_matches(&entry.cwd, resolved_cwd);
    ResumeSessionItem {
        session_id: if use_path_as_id {
            path_str.clone()
        } else {
            entry.id.clone()
        },
        name: entry.name.clone(),
        cwd: entry.cwd.clone(),
        path: path_str,
        updated_at_ms: entry.modified_ms.max(0) as u64,
        message_count: entry.message_count,
        preview,
        is_local,
        parent_session_path: entry.parent_session_path.clone(),
    }
}

pub fn local_resume_uncached_bytes(
    agent_dir: &Path,
    cwd: &Path,
    custom_session_dir: Option<&Path>,
) -> u64 {
    local_uncached_bytes(agent_dir, cwd, custom_session_dir)
}

pub fn list_resume_items(
    agent_dir: &Path,
    cwd: &Path,
    custom_session_dir: Option<&Path>,
    scope: ResumeScope,
    threads: usize,
    use_path_as_id: bool,
) -> Vec<ResumeSessionItem> {
    let preview_len = if use_path_as_id { 72 } else { 120 };
    let res = match scope {
        ResumeScope::Local => list_local_sessions(agent_dir, cwd, custom_session_dir, threads),
        ResumeScope::Global => list_all_sessions(agent_dir, custom_session_dir, threads),
    };
    res.entries
        .iter()
        .map(|e| catalog_entry_to_resume_item(e, cwd, preview_len, use_path_as_id))
        .collect()
}

fn is_safe_goal_notes_segment(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw != "."
        && raw != ".."
        && !raw.contains("..")
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn fallback_session_id_from_filename(session_path: &Path) -> Option<String> {
    let stem = session_path.file_stem()?.to_str()?;
    let candidate = stem.rsplit_once('_').map(|(_, tail)| tail).unwrap_or(stem);
    (!candidate.is_empty()).then(|| candidate.to_string())
}

fn cleanup_session_goal_notes_dir(agent_dir: &Path, session_id: &str) {
    if !is_safe_goal_notes_segment(session_id) {
        return;
    }
    let root = agent_dir.join("metis").join("goal-notes");
    let target = root.join(session_id);
    if target.parent() != Some(root.as_path()) {
        return;
    }
    if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_dir()
    {
        let _ = fs::remove_dir_all(&target);
    }
}

pub fn delete_session_file_local(session_path: &Path, agent_dir: Option<&Path>) -> io::Result<()> {
    let session_id = read_session_id_from_path(session_path).or_else(|| fallback_session_id_from_filename(session_path));
    let path_str = session_path.to_string_lossy();
    let mut cmd = std::process::Command::new("trash");
    if path_str.starts_with('-') {
        cmd.arg("--");
    }
    cmd.arg(session_path);
    let trashed = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !trashed && session_path.exists() {
        fs::remove_file(session_path)?;
    }
    if is_sqlite_session_path(session_path) {
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut s = session_path.as_os_str().to_os_string();
            s.push(suffix);
            let _ = fs::remove_file(Path::new(&s));
        }
    }
    if let Some(ad) = agent_dir {
        if let Some(sid) = session_id.as_deref() {
            cleanup_session_goal_notes_dir(ad, sid);
        }
        let cache_path = catalog_cache_path(ad);
        let mut catalog = SessionCatalog::load(&cache_path);
        if catalog.remove_path(session_path) {
            let _ = catalog.save(&cache_path);
        }
    }
    Ok(())
}

pub fn build_session_list_response_json(
    scope: &str,
    items: &[ResumeSessionItem],
    current_session_path: Option<&Path>,
) -> Value {
    let sessions: Vec<Value> = items
        .iter()
        .map(|s| {
            let mut obj = serde_json::Map::new();
            obj.insert("sessionId".into(), json!(s.session_id));
            obj.insert("id".into(), json!(s.session_id));
            obj.insert("path".into(), json!(s.path));
            obj.insert("cwd".into(), json!(s.cwd));
            if let Some(name) = &s.name {
                obj.insert("name".into(), json!(name));
            }
            if let Some(parent) = &s.parent_session_path {
                obj.insert("parentSessionPath".into(), json!(parent));
            }
            obj.insert("updatedAtMs".into(), json!(s.updated_at_ms));
            obj.insert("messageCount".into(), json!(s.message_count));
            obj.insert("preview".into(), json!(s.preview));
            obj.insert("isLocal".into(), json!(s.is_local));
            Value::Object(obj)
        })
        .collect();
    let mut out = serde_json::Map::new();
    out.insert("scope".into(), json!(scope));
    out.insert("sessions".into(), Value::Array(sessions));
    out.insert("total".into(), json!(items.len()));
    out.insert("hasMore".into(), json!(false));
    if let Some(cur) = current_session_path {
        out.insert("currentSessionPath".into(), json!(cur.to_string_lossy()));
    }
    out.insert("capabilities".into(), json!({ "rename": true, "delete": true }));
    Value::Object(out)
}

fn apply_cli_chrome_overrides(args: &[OsString], out: &mut LocalChromeDefaults) {
    let mut i = 0usize;
    while i < args.len() {
        let Some(tok) = args[i].to_str() else {
            i += 1;
            continue;
        };
        if tok == "--" {
            break;
        }
        if tok == "--provider" {
            if let Some(val) = args.get(i + 1).and_then(|s| s.to_str()).filter(|s| !s.trim().is_empty()) {
                out.provider = Some(val.trim().to_string());
            }
            i += 2;
            continue;
        }
        if let Some(val) = tok.strip_prefix("--provider=").filter(|s| !s.trim().is_empty()) {
            out.provider = Some(val.trim().to_string());
        } else if tok == "--model" {
            if let Some(val) = args.get(i + 1).and_then(|s| s.to_str()).filter(|s| !s.trim().is_empty()) {
                apply_model_override(val.trim(), out);
            }
            i += 2;
            continue;
        } else if let Some(val) = tok.strip_prefix("--model=").filter(|s| !s.trim().is_empty()) {
            apply_model_override(val.trim(), out);
        } else if tok == "--thinking" {
            if let Some(val) = args.get(i + 1).and_then(|s| s.to_str()).filter(|s| !s.trim().is_empty()) {
                out.thinking_level = Some(val.trim().to_string());
            }
            i += 2;
            continue;
        } else if let Some(val) = tok.strip_prefix("--thinking=").filter(|s| !s.trim().is_empty()) {
            out.thinking_level = Some(val.trim().to_string());
        }
        i += 1;
    }
}

fn apply_model_override(raw: &str, out: &mut LocalChromeDefaults) {
    if let Some((prov, mid)) = raw.split_once('/')
        && !prov.is_empty()
        && !mid.is_empty()
    {
        out.provider = Some(prov.to_string());
        out.model_id = Some(mid.to_string());
    } else {
        out.model_id = Some(raw.to_string());
    }
}

#[derive(Debug, Default, Clone)]
pub struct LocalChromeDefaults {
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub context_window: Option<u64>,
}

pub fn read_local_chrome_defaults(
    passthrough_args: &[OsString],
    env: &impl EnvLookup,
) -> LocalChromeDefaults {
    let mut out = LocalChromeDefaults::default();
    let Some(agent_dir) = resolve_agent_dir_with_args(passthrough_args, env) else {
        return out;
    };
    if let Ok(raw) = fs::read_to_string(agent_dir.join("settings.json"))
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        out.provider = val.get("defaultProvider").and_then(Value::as_str).map(String::from);
        out.model_id = val.get("defaultModel").and_then(Value::as_str).map(String::from);
        out.thinking_level = val
            .get("defaultThinkingLevel")
            .and_then(Value::as_str)
            .map(String::from);
    }
    apply_cli_chrome_overrides(passthrough_args, &mut out);
    if let (Some(prov), Some(mid)) = (&out.provider, &out.model_id)
        && let Ok(raw) = fs::read_to_string(agent_dir.join("models.json"))
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(models) = val
            .get("providers")
            .and_then(|p| p.get(prov))
            .and_then(|p| p.get("models"))
            .and_then(Value::as_array)
    {
        for m in models {
            if m.get("id").and_then(Value::as_str) == Some(mid.as_str()) {
                out.context_window = m.get("contextWindow").and_then(Value::as_u64);
                break;
            }
        }
    }
    out
}

#[derive(Debug)]
pub struct LocalSessionBootstrap {
    pub session_path: PathBuf,
    pub idx_path: Option<PathBuf>,
    pub needs_background_idx_build: bool,
    pub defer_auto_wake_for_idx: bool,
    pub session_id: String,
    pub leaf_id: Option<String>,
    pub cwd: Option<String>,
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub session_name: Option<String>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub initial_page: HistoryPagePayload,
    pub reader: LocalSessionReader,
}

#[derive(Debug)]
pub struct LocalSessionReader {
    path: PathBuf,
    idx_path: Option<PathBuf>,
    index: Option<SessionIndex>,
    cached_sequence: Option<Vec<(u32, Record64)>>,
    cached_sqlite_sequence: Option<Vec<EntryRowMeta>>,
    session_id: String,
    leaf_id: Option<String>,
    oversized_ranges: HashMap<String, (u64, u64)>,
}

struct ScannedLine {
    offset: u64,
    len: usize,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct ChromeOverlay {
    provider: Option<String>,
    model_id: Option<String>,
    thinking_level: Option<String>,
    session_name: Option<String>,
    context_tokens: Option<u64>,
}

impl LocalSessionReader {
    pub fn open(
        path: PathBuf,
        passthrough_args: &[OsString],
        env: &impl EnvLookup,
    ) -> io::Result<LocalSessionBootstrap> {
        let idx_path = idx_cache_path_for(&path, passthrough_args, env);
        let defaults = read_local_chrome_defaults(passthrough_args, env);

        if is_sqlite_session_path(&path) {
            return Self::bootstrap_from_sqlite(path, &defaults);
        }

        let mut has_usable_idx = false;
        if let Some(ref ip) = idx_path
            && let Ok(idx) = SessionIndex::open(&path, ip)
        {
            if idx.tail_unindexed_bytes == 0
                && let Ok(boot) = Self::bootstrap_from_index(path.clone(), idx_path.clone(), idx, &defaults)
            {
                return Ok(boot);
            }
            has_usable_idx = true;
        }

        let mut file = File::open(&path)?;
        let file_len = file.metadata()?.len();
        let (header_session_id, header_cwd) = read_session_header(&mut file);

        let mut reader = Self {
            path: path.clone(),
            idx_path: idx_path.clone(),
            index: None,
            cached_sequence: None,
            cached_sqlite_sequence: None,
            session_id: header_session_id.unwrap_or_else(|| "local-session".to_string()),
            leaf_id: None,
            oversized_ranges: HashMap::new(),
        };

        let mut chrome = ChromeOverlay::default();
        let page = reader.scan_backward_page(
            &mut file,
            file_len,
            None,
            INITIAL_ZERO_NODE_MAX_ITEMS,
            INITIAL_ZERO_NODE_MAX_BYTES,
            1,
            Some(&mut chrome),
        )?;

        let needs_background_idx_build =
            file_len >= IDX_BUILD_THRESHOLD_BYTES && idx_path.is_some();
        let defer_auto_wake_for_idx = needs_background_idx_build && !has_usable_idx;

        Ok(LocalSessionBootstrap {
            session_path: path,
            idx_path,
            needs_background_idx_build,
            defer_auto_wake_for_idx,
            session_id: reader.session_id.clone(),
            leaf_id: reader.leaf_id.clone(),
            cwd: header_cwd,
            provider: chrome.provider.or(defaults.provider),
            model_id: chrome.model_id.or(defaults.model_id),
            thinking_level: chrome.thinking_level.or(defaults.thinking_level),
            session_name: chrome.session_name,
            context_tokens: chrome.context_tokens,
            context_window: defaults.context_window,
            initial_page: page,
            reader,
        })
    }

    fn bootstrap_from_sqlite(
        path: PathBuf,
        defaults: &LocalChromeDefaults,
    ) -> io::Result<LocalSessionBootstrap> {
        let mut store = SessionStore::open_read_only_fast(&path).map_err(io::Error::other)?;
        let summary = store.read_summary().map_err(io::Error::other)?;
        let (header_session_id, header_cwd) = summary
            .header_line
            .as_deref()
            .map(|s| parse_session_header_bytes(s.as_bytes()))
            .unwrap_or((None, None));
        let leaf_id = if summary.max_seq > 0 {
            store
                .read_entry_meta_by_seq(summary.max_seq)
                .ok()
                .flatten()
                .map(|m| m.id)
        } else {
            None
        };
        let mut base_chrome = ChromeOverlay::default();
        for type_code in [SS_ETYPE_MODEL_CHANGE, SS_ETYPE_THINKING_LEVEL_CHANGE] {
            if let Ok(Some(raw)) = store.read_latest_branch_entry_by_type(leaf_id.as_deref(), type_code)
                && let Some(entry) = parse_entry_line(&raw, 0, raw.len())
            {
                update_chrome_from_entry(&mut base_chrome, &entry);
            }
        }
        if let Ok(Some(raw)) = store
            .read_latest_branch_entry_by_type(leaf_id.as_deref(), SS_ETYPE_SESSION_INFO)
            .and_then(|opt| match opt {
                Some(b) => Ok(Some(b)),
                None => store.read_latest_entry_by_type(SS_ETYPE_SESSION_INFO),
            })
            && let Some(entry) = parse_entry_line(&raw, 0, raw.len())
        {
            update_chrome_from_entry(&mut base_chrome, &entry);
        }
        drop(store);

        let mut reader = Self {
            path: path.clone(),
            idx_path: None,
            index: None,
            cached_sequence: None,
            cached_sqlite_sequence: None,
            session_id: header_session_id.unwrap_or_else(|| "local-session".to_string()),
            leaf_id: leaf_id.clone(),
            oversized_ranges: HashMap::new(),
        };

        let mut chrome = ChromeOverlay::default();
        let initial_page = reader.read_sqlite_page(
            None,
            INITIAL_ZERO_NODE_MAX_ITEMS,
            INITIAL_ZERO_NODE_MAX_BYTES,
            1,
            Some(&mut chrome),
        )?;

        Ok(LocalSessionBootstrap {
            session_path: path,
            idx_path: None,
            needs_background_idx_build: false,
            defer_auto_wake_for_idx: false,
            session_id: reader.session_id.clone(),
            leaf_id,
            cwd: header_cwd,
            provider: chrome
                .provider
                .or(base_chrome.provider)
                .or_else(|| defaults.provider.clone()),
            model_id: chrome
                .model_id
                .or(base_chrome.model_id)
                .or_else(|| defaults.model_id.clone()),
            thinking_level: chrome
                .thinking_level
                .or(base_chrome.thinking_level)
                .or_else(|| defaults.thinking_level.clone()),
            session_name: chrome.session_name.or(base_chrome.session_name),
            context_tokens: chrome.context_tokens,
            context_window: defaults.context_window,
            initial_page,
            reader,
        })
    }

    fn read_sqlite_page(
        &mut self,
        start_pos_override: Option<usize>,
        max_items: usize,
        max_bytes: usize,
        viewport_generation: u64,
        mut chrome: Option<&mut ChromeOverlay>,
    ) -> io::Result<HistoryPagePayload> {
        let mut store = open_ro_store(&self.path)?;
        if self.cached_sqlite_sequence.is_none() {
            let mut branch = store
                .read_compaction_aware_branch_meta(self.leaf_id.as_deref())
                .map_err(io::Error::other)?;
            if branch.is_empty() && self.leaf_id.is_some() {
                branch = store
                    .read_compaction_aware_branch_meta(None)
                    .map_err(io::Error::other)?;
            }
            if !branch.is_empty() || store.max_seq == 0 {
                reorder_leading_compaction_chronological(
                    &mut branch,
                    |r| r.type_code == SS_ETYPE_COMPACTION || (r.flags & SS_FLAG_IS_COMPACTION) != 0,
                    |r| r.seq as u64,
                );
                self.cached_sqlite_sequence = Some(branch);
            }
        }
        let seq_rows = self.cached_sqlite_sequence.as_deref().unwrap_or(&[]);
        if seq_rows.is_empty() {
            return Ok(self.empty_page(viewport_generation));
        }

        let start_pos = start_pos_override
            .map(|p| p.min(seq_rows.len() - 1))
            .unwrap_or(seq_rows.len() - 1);
        let db_path_str = self.path.to_string_lossy().to_string();
        let mut cursor = start_pos as isize;
        let mut items_rev: Vec<HistoryItem> = Vec::with_capacity(max_items);
        let mut used_bytes = 0usize;
        let mut skipped_hidden = 0u32;
        let mut budget_exhausted = false;

        while cursor >= 0 && items_rev.len() < max_items {
            let pos = cursor as usize;
            let row = &seq_rows[pos];
            let maybe_visible_custom =
                row.type_code == SS_ETYPE_CUSTOM && row.raw_len <= 4096;
            let is_branch_compaction = row.type_code == SS_ETYPE_COMPACTION
                || (row.flags & SS_FLAG_IS_COMPACTION) != 0;
            let is_chrome_meta = chrome.is_some()
                && matches!(
                    row.type_code,
                    SS_ETYPE_MODEL_CHANGE | SS_ETYPE_THINKING_LEVEL_CHANGE | SS_ETYPE_SESSION_INFO
                );
            if (row.flags & FLAG_CHAT_VISIBLE) == 0
                && !maybe_visible_custom
                && !is_branch_compaction
                && !is_chrome_meta
            {
                skipped_hidden = skipped_hidden.saturating_add(1);
                cursor -= 1;
                continue;
            }
            let Some(raw) = store
                .read_entry_by_seq(row.seq, false)
                .map_err(io::Error::other)?
            else {
                cursor -= 1;
                continue;
            };
            let Some(mut entry) = parse_entry_line(&raw, row.seq as u64, raw.len()) else {
                cursor -= 1;
                continue;
            };
            if let Some(ch) = chrome.as_deref_mut() {
                update_chrome_from_entry(ch, &entry);
            }
            if !entry.is_chat_visible {
                skipped_hidden = skipped_hidden.saturating_add(1);
                cursor -= 1;
                continue;
            }
            if let Some(ref mut body) = entry.body {
                tag_metis_bin_markers(body, &db_path_str);
            }
            let est_bytes = entry.estimated_wire_bytes;
            if !items_rev.is_empty() && used_bytes + est_bytes > max_bytes {
                budget_exhausted = true;
                break;
            }
            if let Some(item) = entry.into_history_item(&mut self.oversized_ranges) {
                used_bytes += est_bytes;
                items_rev.push(item);
            }
            cursor -= 1;
        }

        items_rev.reverse();
        let has_more_older = cursor >= 0;
        let older_cursor = has_more_older.then(|| format!("sqlite:{}", cursor as usize));

        Ok(HistoryPagePayload {
            snapshot: self.snapshot_key(),
            items: items_rev,
            older_cursor,
            newer_cursor: None,
            has_more_older,
            has_more_newer: false,
            high_water_seq: 0,
            active_run_ids: Vec::new(),
            skipped_hidden,
            budget_exhausted,
            stale: false,
            viewport_generation,
        })
    }

    fn bootstrap_from_index(
        path: PathBuf,
        idx_path: Option<PathBuf>,
        idx: SessionIndex,
        defaults: &LocalChromeDefaults,
    ) -> io::Result<LocalSessionBootstrap> {
        let (header_session_id, header_cwd) = idx
            .read_session_header_raw()?
            .map(|raw| parse_session_header_bytes(&raw))
            .unwrap_or((None, None));
        let (idx_prov, idx_model) = idx.read_active_provider_model()?;
        let idx_thinking = idx.active_thinking_level().map(String::from);
        let idx_name = idx.read_session_name()?;
        let leaf_idx = idx.header().leaf_idx;
        let leaf_id = if leaf_idx != NO_IDX {
            Some(idx.read_record_id_at(leaf_idx)?)
        } else {
            None
        };
        let sequence = select_idx_chat_sequence(&idx, leaf_idx)?;

        let mut reader = Self {
            path: path.clone(),
            idx_path: idx_path.clone(),
            index: Some(idx),
            cached_sequence: Some(sequence),
            cached_sqlite_sequence: None,
            session_id: header_session_id.unwrap_or_else(|| "local-session".to_string()),
            leaf_id: leaf_id.clone(),
            oversized_ranges: HashMap::new(),
        };

        let mut chrome = ChromeOverlay::default();
        let initial_page = reader.read_index_page(
            None,
            INITIAL_ZERO_NODE_MAX_ITEMS,
            INITIAL_ZERO_NODE_MAX_BYTES,
            1,
            Some(&mut chrome),
        )?;

        Ok(LocalSessionBootstrap {
            session_path: path,
            idx_path,
            needs_background_idx_build: false,
            defer_auto_wake_for_idx: false,
            session_id: reader.session_id.clone(),
            leaf_id,
            cwd: header_cwd,
            provider: idx_prov.or(chrome.provider).or_else(|| defaults.provider.clone()),
            model_id: idx_model.or(chrome.model_id).or_else(|| defaults.model_id.clone()),
            thinking_level: idx_thinking
                .or(chrome.thinking_level)
                .or_else(|| defaults.thinking_level.clone()),
            session_name: idx_name.or(chrome.session_name),
            context_tokens: chrome.context_tokens,
            context_window: defaults.context_window,
            initial_page,
            reader,
        })
    }

    pub fn open_for_pagination(
        path: PathBuf,
        idx_path: Option<PathBuf>,
        session_id: String,
        leaf_id: Option<String>,
    ) -> Self {
        let index = idx_path.as_ref().and_then(|ip| {
            SessionIndex::open(&path, ip)
                .ok()
                .filter(|idx| idx.tail_unindexed_bytes == 0)
        });
        Self {
            path,
            idx_path,
            index,
            cached_sequence: None,
            cached_sqlite_sequence: None,
            session_id,
            leaf_id,
            oversized_ranges: HashMap::new(),
        }
    }

    pub fn attach_built_index(&mut self, idx_path: PathBuf) {
        if let Ok(idx) = SessionIndex::open(&self.path, &idx_path)
            && idx.tail_unindexed_bytes == 0
        {
            self.idx_path = Some(idx_path);
            self.index = Some(idx);
            self.cached_sequence = None;
        }
    }

    pub fn read_before(&mut self, req: &HistoryPageRequestPayload) -> io::Result<HistoryPagePayload> {
        let max_items = (req.max_items as usize).clamp(1, DEFAULT_MAX_PAGE_ITEMS as usize);
        let max_bytes = (req.max_bytes as usize).clamp(4096, DEFAULT_MAX_PAGE_BYTES as usize);
        if is_sqlite_session_path(&self.path) {
            let Some(seq_pos) = decode_sqlite_cursor(&req.cursor) else {
                let mut page = self.empty_page(req.viewport_generation);
                page.stale = true;
                return Ok(page);
            };
            return self.read_sqlite_page(
                Some(seq_pos),
                max_items,
                max_bytes,
                req.viewport_generation,
                None,
            );
        }
        if let Some(seq_pos) = decode_idx_cursor(&req.cursor)
            && self.index.is_some()
        {
            return self.read_index_page(Some(seq_pos), max_items, max_bytes, req.viewport_generation, None);
        }
        let Some((end_offset, expected_id)) = decode_local_cursor(&req.cursor) else {
            return Ok(self.empty_page(req.viewport_generation));
        };
        let mut file = File::open(&self.path)?;
        self.scan_backward_page(
            &mut file,
            end_offset,
            expected_id,
            max_items,
            max_bytes,
            req.viewport_generation,
            None,
        )
    }

    pub fn read_body_part(&self, req: &BodyPartRequestPayload) -> Option<BodyPartResultPayload> {
        let build_slice_result = |slice: &[u8], start: u64, total_bytes: u64| {
            let raw_eof = start + (slice.len() as u64) >= total_bytes;
            let trimmed = trim_incomplete_utf8_tail(slice, raw_eof);
            let eof = start + (trimmed.len() as u64) >= total_bytes;
            BodyPartResultPayload {
                entry_id: req.entry_id.clone(),
                block_id: req.block_id.clone(),
                byte_offset: start,
                total_bytes,
                text: Some(String::from_utf8_lossy(trimmed).into_owned()),
                blob_id: None,
                eof,
                truncated: !eof,
            }
        };
        if is_sqlite_session_path(&self.path) {
            let mut store = open_ro_store(&self.path).ok()?;
            let raw = store.read_entry_by_id(&req.entry_id, true).ok().flatten()?;
            let total_bytes = raw.len() as u64;
            let start = req.byte_offset.min(total_bytes) as usize;
            let to_read = (raw.len().saturating_sub(start)).min(req.max_bytes.max(1024) as usize);
            return Some(build_slice_result(&raw[start..start + to_read], start as u64, total_bytes));
        }
        if let Some(ref idx) = self.index
            && let Ok(Some(res)) = idx.read_raw_line_slice(
                &req.entry_id,
                req.byte_offset as usize,
                req.max_bytes.max(1024) as usize,
            )
        {
            return Some(BodyPartResultPayload {
                entry_id: req.entry_id.clone(),
                block_id: req.block_id.clone(),
                byte_offset: res.byte_offset as u64,
                total_bytes: u64::from(res.total_bytes),
                text: Some(res.text),
                blob_id: None,
                eof: res.eof,
                truncated: !res.eof,
            });
        }
        let &(offset, total_bytes) = self.oversized_ranges.get(&req.entry_id)?;
        let mut file = File::open(&self.path).ok()?;
        let start = req.byte_offset.min(total_bytes);
        let to_read = total_bytes.saturating_sub(start).min(u64::from(req.max_bytes.max(1024))) as usize;
        let mut buf = vec![0u8; to_read];
        file.seek(SeekFrom::Start(offset + start)).ok()?;
        let n = file.read(&mut buf).ok()?;
        buf.truncate(n);
        Some(build_slice_result(&buf, start, total_bytes))
    }

    pub fn ensure_index_ready(&mut self) -> io::Result<&SessionIndex> {
        if self.index.is_none() {
            if let Some(ref ip) = self.idx_path
                && let Ok(idx) = SessionIndex::open(&self.path, ip)
                && idx.tail_unindexed_bytes == 0
            {
                self.index = Some(idx);
            }
            if self.index.is_none() {
                let file_len = fs::metadata(&self.path)?.len();
                if file_len >= IDX_BUILD_THRESHOLD_BYTES
                    && let Some(ref ip) = self.idx_path
                    && build_index(&self.path, ip, default_index_threads()).is_ok()
                    && let Ok(idx) = SessionIndex::open(&self.path, ip)
                {
                    self.index = Some(idx);
                }
            }
            if self.index.is_none() {
                self.index = Some(SessionIndex::from_jsonl_in_memory(&self.path)?);
            }
        }
        self.index
            .as_ref()
            .ok_or_else(|| io::Error::other("session index unavailable"))
    }

    pub fn read_tree_children(
        &mut self,
        req: &TreeChildrenRequestPayload,
    ) -> io::Result<TreeChildrenResultPayload> {
        let fallback_leaf = self.leaf_id.clone();
        if is_sqlite_session_path(&self.path) {
            return read_sqlite_tree_children(&self.path, req, fallback_leaf.as_deref());
        }
        let idx = self.ensure_index_ready()?;
        tree_children_from_index(idx, req, fallback_leaf.as_deref())
    }

    pub fn read_session_stats_json(&self) -> Option<Value> {
        let idx = self.index.as_ref()?;
        if idx.tail_unindexed_bytes != 0 {
            return None;
        }
        let h = idx.header();
        let total_tokens = h
            .rollup_input_tokens
            .saturating_add(h.rollup_output_tokens)
            .saturating_add(h.rollup_cache_read_tokens)
            .saturating_add(h.rollup_cache_write_tokens);
        Some(json!({
            "sessionId": self.session_id,
            "userMessages": h.user_msg_count,
            "assistantMessages": h.assistant_msg_count,
            "toolResults": h.tool_result_count,
            "totalMessages": h.total_msg_count,
            "toolCalls": h.total_tool_calls,
            "tokens": {
                "input": h.rollup_input_tokens,
                "output": h.rollup_output_tokens,
                "cacheRead": h.rollup_cache_read_tokens,
                "cacheWrite": h.rollup_cache_write_tokens,
                "total": total_tokens,
            },
            "cost": h.rollup_cost_total,
        }))
    }

    fn read_index_page(
        &mut self,
        start_pos_override: Option<usize>,
        max_items: usize,
        max_bytes: usize,
        viewport_generation: u64,
        mut chrome: Option<&mut ChromeOverlay>,
    ) -> io::Result<HistoryPagePayload> {
        let Some(ref idx) = self.index else {
            return Ok(self.empty_page(viewport_generation));
        };
        if self.cached_sequence.is_none() {
            let target_leaf = match self.leaf_id.as_deref() {
                Some(id) => idx.lookup_id(id)?.unwrap_or(idx.header().leaf_idx),
                None => idx.header().leaf_idx,
            };
            self.cached_sequence = Some(select_idx_chat_sequence(idx, target_leaf)?);
        }
        let seq = self.cached_sequence.as_deref().unwrap_or(&[]);
        if seq.is_empty() {
            return Ok(self.empty_page(viewport_generation));
        }

        let start_pos = start_pos_override
            .map(|p| p.min(seq.len() - 1))
            .unwrap_or(seq.len() - 1);
        let mut cursor = start_pos as isize;
        let mut items_rev: Vec<HistoryItem> = Vec::with_capacity(max_items);
        let mut used_bytes = 0usize;
        let mut skipped_hidden = 0u32;
        let mut budget_exhausted = false;

        while cursor >= 0 && items_rev.len() < max_items {
            let pos = cursor as usize;
            let (_, rec) = seq[pos];
            let maybe_visible_custom = rec.entry_type == ETYPE_CUSTOM && rec.line_len <= 4096;
            if !is_chat_visible_record(&rec, pos) && rec.entry_type != ETYPE_COMPACTION && !maybe_visible_custom {
                skipped_hidden = skipped_hidden.saturating_add(1);
                cursor -= 1;
                continue;
            }
            let parsed = if rec.line_len > OVERSIZED_LINE_BYTES {
                let prefix = idx.read_raw_line_prefix(&rec, 8192)?;
                parse_oversized_entry_fast(&prefix, rec.file_offset, rec.line_len as usize)
            } else {
                let raw = idx.read_raw_line(&rec)?;
                parse_entry_line(&raw, rec.file_offset, raw.len())
            };
            let Some(entry) = parsed else {
                cursor -= 1;
                continue;
            };
            if !entry.is_chat_visible {
                skipped_hidden = skipped_hidden.saturating_add(1);
                cursor -= 1;
                continue;
            }
            if let Some(ch) = chrome.as_deref_mut() {
                update_chrome_from_entry(ch, &entry);
            }
            let est_bytes = entry.estimated_wire_bytes;
            if !items_rev.is_empty() && used_bytes + est_bytes > max_bytes {
                budget_exhausted = true;
                break;
            }
            if let Some(item) = entry.into_history_item(&mut self.oversized_ranges) {
                used_bytes += est_bytes;
                items_rev.push(item);
            }
            cursor -= 1;
        }

        items_rev.reverse();
        let has_more_older = cursor >= 0;
        let older_cursor = has_more_older.then(|| format!("idx:{}", cursor as usize));

        Ok(HistoryPagePayload {
            snapshot: self.snapshot_key(),
            items: items_rev,
            older_cursor,
            newer_cursor: None,
            has_more_older,
            has_more_newer: false,
            high_water_seq: 0,
            active_run_ids: Vec::new(),
            skipped_hidden,
            budget_exhausted,
            stale: false,
            viewport_generation,
        })
    }

    pub(crate) fn snapshot_key(&self) -> SnapshotKey {
        SnapshotKey {
            connection_id: LOCAL_ZERO_NODE_CONNECTION_ID.to_string(),
            session_id: self.session_id.clone(),
            store_generation: 1,
            branch_view_epoch: 1,
            snapshot_leaf_id: self.leaf_id.clone(),
            view_kind: HistoryViewKind::Chat,
            projection_rev: 1,
        }
    }

    fn empty_page(&self, viewport_generation: u64) -> HistoryPagePayload {
        HistoryPagePayload {
            snapshot: self.snapshot_key(),
            items: Vec::new(),
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 0,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_backward_page(
        &mut self,
        file: &mut File,
        mut cursor_end: u64,
        mut expected_id: Option<String>,
        max_items: usize,
        max_bytes: usize,
        viewport_generation: u64,
        mut chrome: Option<&mut ChromeOverlay>,
    ) -> io::Result<HistoryPagePayload> {
        let mut items_rev: Vec<HistoryItem> = Vec::new();
        let mut used_bytes = 0usize;
        let mut skipped_hidden = 0u32;
        let mut budget_exhausted = false;
        let mut chunk_size = INITIAL_TAIL_CHUNK_BYTES;
        let mut reached_start = cursor_end == 0;
        let mut hit_compaction = false;
        let mut stop_after_id: Option<String> = None;
        let mut next_cursor_offset = cursor_end;

        while cursor_end > 0 && items_rev.len() < max_items && !budget_exhausted && !hit_compaction {
            let (lines, new_cursor_end) = read_chunk_lines_ending_at(file, cursor_end, chunk_size)?;
            if lines.is_empty() {
                if new_cursor_end == 0 {
                    reached_start = true;
                    break;
                }
                if chunk_size >= MAX_CHUNK_BYTES {
                    reached_start = true;
                    break;
                }
                chunk_size = (chunk_size * 2).min(MAX_CHUNK_BYTES);
                continue;
            }
            chunk_size = INITIAL_TAIL_CHUNK_BYTES;
            let mut hit_item_limit = false;

            for line in lines.into_iter().rev() {
                if line.bytes.is_empty() {
                    continue;
                }
                let parsed = parse_entry_line(&line.bytes, line.offset, line.len);
                let Some(entry) = parsed else {
                    continue;
                };
                if entry.entry_type == "session" {
                    reached_start = true;
                    next_cursor_offset = line.offset;
                    break;
                }
                if self.leaf_id.is_none() {
                    self.leaf_id = Some(entry.entry_id.clone());
                }
                if let Some(exp) = &expected_id
                    && entry.entry_id != *exp
                {
                    continue;
                }
                let matched_stop = stop_after_id.as_deref() == Some(entry.entry_id.as_str());
                expected_id = entry.parent_id.clone();
                next_cursor_offset = line.offset;

                if let Some(ch) = chrome.as_deref_mut() {
                    update_chrome_from_entry(ch, &entry);
                }

                if entry.entry_type == "compaction" {
                    let fk = entry.first_kept_entry_id.clone().filter(|s| !s.is_empty());
                    if let Some(item) = entry.into_history_item(&mut self.oversized_ranges) {
                        items_rev.push(item);
                    }
                    if fk.is_some() && expected_id.is_some() {
                        stop_after_id = fk;
                        if items_rev.len() >= max_items {
                            hit_item_limit = true;
                            break;
                        }
                        continue;
                    }
                    hit_compaction = true;
                    break;
                }

                if !entry.is_chat_visible {
                    skipped_hidden = skipped_hidden.saturating_add(1);
                    if matched_stop {
                        hit_compaction = true;
                        break;
                    }
                    if expected_id.is_none() {
                        reached_start = true;
                        break;
                    }
                    continue;
                }

                let est_bytes = entry.estimated_wire_bytes;
                if !items_rev.is_empty() && used_bytes + est_bytes > max_bytes {
                    budget_exhausted = true;
                    expected_id = Some(entry.entry_id);
                    next_cursor_offset = line.offset + (line.len as u64) + 1;
                    break;
                }

                if let Some(item) = entry.into_history_item(&mut self.oversized_ranges) {
                    used_bytes += est_bytes;
                    items_rev.push(item);
                }

                if matched_stop {
                    hit_compaction = true;
                    break;
                }
                if expected_id.is_none() {
                    reached_start = true;
                    break;
                }
                if items_rev.len() >= max_items {
                    hit_item_limit = true;
                    break;
                }
            }

            if !budget_exhausted && !hit_item_limit && !hit_compaction {
                if new_cursor_end == 0 {
                    reached_start = true;
                    break;
                }
                cursor_end = new_cursor_end;
            }
        }

        items_rev.reverse();
        let has_more_older = !reached_start && !hit_compaction && expected_id.is_some() && next_cursor_offset > 0;
        let older_cursor = has_more_older.then(|| encode_local_cursor(next_cursor_offset, expected_id.as_deref()));

        Ok(HistoryPagePayload {
            snapshot: self.snapshot_key(),
            items: items_rev,
            older_cursor,
            newer_cursor: None,
            has_more_older,
            has_more_newer: false,
            high_water_seq: 0,
            active_run_ids: Vec::new(),
            skipped_hidden,
            budget_exhausted,
            stale: false,
            viewport_generation,
        })
    }
}

pub fn try_direct_tree_children(
    session_path: &Path,
    idx_path: &Path,
    req: &TreeChildrenRequestPayload,
) -> Option<TreeChildrenResultPayload> {
    let idx = SessionIndex::open(session_path, idx_path).ok()?;
    if idx.tail_unindexed_bytes != 0 {
        return None;
    }
    if let Some(wanted_leaf) = req.snapshot.snapshot_leaf_id.as_deref()
        && idx.lookup_id(wanted_leaf).ok()?.is_none()
    {
        return None;
    }
    tree_children_from_index(&idx, req, None).ok()
}

fn tree_children_from_index(
    idx: &SessionIndex,
    req: &TreeChildrenRequestPayload,
    fallback_leaf: Option<&str>,
) -> io::Result<TreeChildrenResultPayload> {
    if req.window == Some(true) {
        let leaf = req.snapshot.snapshot_leaf_id.as_deref().or(fallback_leaf);
        let win = idx.build_tree_window(leaf, req.max_items as usize)?;
        return Ok(TreeChildrenResultPayload {
            snapshot: req.snapshot.clone(),
            items: win.items.into_iter().map(to_protocol_tree_item).collect(),
            next_cursor: None,
            has_more: false,
            window_complete: Some(true),
        });
    }
    let cursor = req
        .cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);
    let page = idx.read_tree_children(req.parent_id.as_deref(), cursor, req.max_items as usize)?;
    Ok(TreeChildrenResultPayload {
        snapshot: req.snapshot.clone(),
        items: page.items.into_iter().map(to_protocol_tree_item).collect(),
        next_cursor: page.next_cursor.map(|c| c.to_string()),
        has_more: page.has_more,
        window_complete: None,
    })
}

fn to_protocol_tree_item(item: TreeWindowItem) -> TreeChildItem {
    TreeChildItem {
        entry_id: item.entry_id,
        parent_id: item.parent_id,
        entry_type: item.entry_type.to_string(),
        role: item.role.map(String::from),
        timestamp: item.timestamp,
        label: item.label,
        preview: item.preview,
        child_count: u32::from(item.child_count),
    }
}

fn decode_idx_cursor(token: &str) -> Option<usize> {
    token.strip_prefix("idx:")?.parse::<usize>().ok()
}

fn decode_sqlite_cursor(token: &str) -> Option<usize> {
    token.strip_prefix("sqlite:")?.parse::<usize>().ok()
}

fn tag_metis_bin_markers(val: &mut Value, db_path: &str) {
    match val {
        Value::Object(map) => {
            if map.contains_key("$metis_bin") {
                map.insert("$metis_db".to_string(), Value::String(db_path.to_string()));
                return;
            }
            for child in map.values_mut() {
                tag_metis_bin_markers(child, db_path);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                tag_metis_bin_markers(item, db_path);
            }
        }
        _ => {}
    }
}

fn open_ro_store(path: &Path) -> io::Result<SessionStore> {
    let opts = StoreOptions {
        read_only: true,
        skip_quick_check: true,
        ..Default::default()
    };
    SessionStore::open_or_create(path, opts, false).map_err(io::Error::other)
}

fn build_sqlite_tree_item(
    store: &mut SessionStore,
    row: EntryRowMeta,
    parent_id: Option<String>,
    labels: &HashMap<String, String>,
    child_counts: &HashMap<i64, u32>,
) -> TreeChildItem {
    let preview = if row.raw_len <= MAX_INLINE_ENTRY_BYTES as i64 {
        store
            .read_entry_by_seq(row.seq, false)
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| extract_preview_and_tool_ids(&v).0)
    } else {
        None
    };
    let child_count = child_counts.get(&row.seq).copied().unwrap_or(0);
    let label = labels.get(&row.id).cloned();
    TreeChildItem {
        entry_id: row.id,
        parent_id,
        entry_type: ss_entry_type_str(row.type_code).to_string(),
        role: ss_role_str(row.role_code).map(String::from),
        timestamp: metis_session_idx::format_iso8601_ms(row.ts_ms),
        label,
        preview,
        child_count,
    }
}

fn read_sqlite_tree_children(
    path: &Path,
    req: &TreeChildrenRequestPayload,
    fallback_leaf: Option<&str>,
) -> io::Result<TreeChildrenResultPayload> {
    let mut store = open_ro_store(path)?;
    let labels = store.read_entry_labels().unwrap_or_default();
    let max_items = (req.max_items as usize).clamp(1, 512);
    if req.window == Some(true) {
        let leaf = req.snapshot.snapshot_leaf_id.as_deref().or(fallback_leaf);
        let (rows, child_counts) = store
            .read_tree_window_for_leaf(leaf, max_items)
            .map_err(io::Error::other)?;
        let mut seq_to_id: HashMap<i64, String> = HashMap::with_capacity(rows.len());
        for row in &rows {
            seq_to_id.insert(row.seq, row.id.clone());
        }
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let parent_id = if row.parent_seq > 0 {
                if let Some(pid) = seq_to_id.get(&row.parent_seq) {
                    Some(pid.clone())
                } else {
                    let fetched = store
                        .read_entry_meta_by_seq(row.parent_seq)
                        .ok()
                        .flatten()
                        .map(|m| m.id);
                    if let Some(ref pid) = fetched {
                        seq_to_id.insert(row.parent_seq, pid.clone());
                    }
                    fetched
                }
            } else {
                None
            };
            items.push(build_sqlite_tree_item(&mut store, row, parent_id, &labels, &child_counts));
        }
        return Ok(TreeChildrenResultPayload {
            snapshot: req.snapshot.clone(),
            items,
            next_cursor: None,
            has_more: false,
            window_complete: Some(true),
        });
    }
    let offset = req
        .cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);
    let parent_seq = match req.parent_id.as_deref() {
        Some(pid) => store
            .lookup_seq_by_id(pid)
            .map_err(io::Error::other)?
            .unwrap_or(-1),
        None => 0,
    };
    let rows = if parent_seq < 0 {
        Vec::new()
    } else {
        store
            .read_children_page(parent_seq, offset, max_items.saturating_add(1))
            .map_err(io::Error::other)?
    };
    let has_more = rows.len() > max_items;
    let page_rows: Vec<EntryRowMeta> = rows.into_iter().take(max_items).collect();
    let seqs: Vec<i64> = page_rows.iter().map(|r| r.seq).collect();
    let child_counts = store
        .count_children_for_seqs(&seqs)
        .map_err(io::Error::other)?;
    let mut items = Vec::with_capacity(page_rows.len());
    for row in page_rows {
        items.push(build_sqlite_tree_item(
            &mut store,
            row,
            req.parent_id.clone(),
            &labels,
            &child_counts,
        ));
    }
    Ok(TreeChildrenResultPayload {
        snapshot: req.snapshot.clone(),
        items,
        next_cursor: has_more.then(|| offset.saturating_add(max_items).to_string()),
        has_more,
        window_complete: None,
    })
}

pub fn checkpoint_sqlite_session_truncate(path: &Path) {
    if !is_sqlite_session_path(path) || !path.exists() {
        return;
    }
    let opts = StoreOptions {
        read_only: false,
        skip_quick_check: true,
        ..Default::default()
    };
    if let Ok(mut store) = SessionStore::open_or_create(path, opts, false) {
        let _ = store.seal_cold_blocks(10, false);
        let _ = store.checkpoint("TRUNCATE");
    }
}

fn encode_local_cursor(end_offset: u64, expected_id: Option<&str>) -> String {
    match expected_id {
        Some(id) => format!("local:{end_offset}:{id}"),
        None => format!("local:{end_offset}:"),
    }
}

fn decode_local_cursor(token: &str) -> Option<(u64, Option<String>)> {
    let rest = token.strip_prefix("local:")?;
    let (off_str, id_str) = rest.split_once(':')?;
    let offset = off_str.parse::<u64>().ok()?;
    let id = (!id_str.is_empty()).then(|| id_str.to_string());
    Some((offset, id))
}

fn parse_session_header_bytes(slice: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(val) = serde_json::from_slice::<Value>(slice) else {
        return (None, None);
    };
    if val.get("type").and_then(Value::as_str) != Some("session") {
        return (None, None);
    }
    let id = val.get("id").and_then(Value::as_str).map(String::from);
    let cwd = val.get("cwd").and_then(Value::as_str).map(String::from);
    (id, cwd)
}

fn read_session_header(file: &mut File) -> (Option<String>, Option<String>) {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return (None, None);
    }
    let mut buf = vec![0u8; MAX_HEADER_PROBE_BYTES];
    let Ok(n) = file.read(&mut buf) else {
        return (None, None);
    };
    buf.truncate(n);
    let line_end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
    parse_session_header_bytes(trim_cr(&buf[..line_end]))
}

fn read_chunk_lines_ending_at(
    file: &mut File,
    end_offset: u64,
    chunk_size: u64,
) -> io::Result<(Vec<ScannedLine>, u64)> {
    let start_offset = end_offset.saturating_sub(chunk_size);
    let read_len = (end_offset - start_offset) as usize;
    let mut buf = vec![0u8; read_len];
    file.seek(SeekFrom::Start(start_offset))?;
    file.read_exact(&mut buf)?;

    let first_complete_idx = if start_offset == 0 {
        0
    } else {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => pos + 1,
            None => return Ok((Vec::new(), start_offset)),
        }
    };

    let next_cursor_end = start_offset + (first_complete_idx as u64);
    let mut lines = Vec::new();
    let mut line_start = first_complete_idx;
    for (rel_idx, &b) in buf[first_complete_idx..].iter().enumerate() {
        if b == b'\n' {
            let line_end = first_complete_idx + rel_idx;
            let raw = trim_cr(&buf[line_start..line_end]);
            if !raw.is_empty() {
                lines.push(ScannedLine {
                    offset: start_offset + (line_start as u64),
                    len: raw.len(),
                    bytes: raw.to_vec(),
                });
            }
            line_start = line_end + 1;
        }
    }
    if line_start < buf.len() {
        let raw = trim_cr(&buf[line_start..]);
        if !raw.is_empty() {
            lines.push(ScannedLine {
                offset: start_offset + (line_start as u64),
                len: raw.len(),
                bytes: raw.to_vec(),
            });
        }
    }
    Ok((lines, next_cursor_end))
}

fn trim_cr(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

struct ParsedLineEntry {
    offset: u64,
    raw_bytes: u64,
    entry_id: String,
    parent_id: Option<String>,
    entry_type: String,
    role: Option<String>,
    timestamp: String,
    custom_type: Option<String>,
    tool_call_id: Option<String>,
    parent_tool_call_id: Option<String>,
    group_key: Option<String>,
    preview_text: Option<String>,
    truncated: bool,
    oversized: bool,
    body: Option<Value>,
    is_chat_visible: bool,
    estimated_wire_bytes: usize,
    provider: Option<String>,
    model_id: Option<String>,
    thinking_level: Option<String>,
    session_name: Option<String>,
    context_tokens: Option<u64>,
    first_kept_entry_id: Option<String>,
}

impl ParsedLineEntry {
    fn into_history_item(
        self,
        oversized_ranges: &mut HashMap<String, (u64, u64)>,
    ) -> Option<HistoryItem> {
        let body_ref = if self.oversized || self.truncated {
            oversized_ranges.insert(self.entry_id.clone(), (self.offset, self.raw_bytes));
            Some(BodyRef {
                entry_id: self.entry_id.clone(),
                block_id: None,
                total_bytes: self.raw_bytes,
                mime_type: Some("application/json".to_string()),
            })
        } else {
            None
        };
        Some(HistoryItem {
            entry_id: self.entry_id,
            parent_id: self.parent_id,
            entry_type: self.entry_type,
            role: self.role,
            timestamp: self.timestamp,
            custom_type: self.custom_type,
            tool_call_id: self.tool_call_id,
            parent_tool_call_id: self.parent_tool_call_id,
            group_key: self.group_key,
            preview_text: self.preview_text,
            truncated: self.truncated,
            oversized: self.oversized,
            raw_bytes: self.raw_bytes,
            body_ref,
            body: self.body,
        })
    }
}

fn update_chrome_from_entry(chrome: &mut ChromeOverlay, entry: &ParsedLineEntry) {
    if chrome.provider.is_none() && entry.provider.is_some() {
        chrome.provider = entry.provider.clone();
    }
    if chrome.model_id.is_none() && entry.model_id.is_some() {
        chrome.model_id = entry.model_id.clone();
    }
    if chrome.thinking_level.is_none() && entry.thinking_level.is_some() {
        chrome.thinking_level = entry.thinking_level.clone();
    }
    if chrome.session_name.is_none() && entry.session_name.is_some() {
        chrome.session_name = entry.session_name.clone();
    }
    if chrome.context_tokens.is_none() && entry.context_tokens.is_some() {
        chrome.context_tokens = entry.context_tokens;
    }
}

fn parse_entry_line(raw: &[u8], offset: u64, raw_len: usize) -> Option<ParsedLineEntry> {
    if raw_len > MAX_INLINE_ENTRY_BYTES {
        return parse_oversized_entry_fast(raw, offset, raw_len);
    }
    let val: Value = serde_json::from_slice(raw).ok()?;
    let entry_type = val.get("type").and_then(Value::as_str)?.to_string();
    let entry_id = val
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let parent_id = val.get("parentId").and_then(Value::as_str).map(String::from);
    let timestamp = val
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let custom_type = val.get("customType").and_then(Value::as_str).map(String::from);
    let msg = val.get("message");
    let role = msg
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(String::from);

    let is_chat_visible = match entry_type.as_str() {
        "message" => role.as_deref() != Some("system"),
        "compaction" | "branch_summary" => true,
        "custom_message" => val.get("display").and_then(Value::as_bool) != Some(false),
        "custom" => matches!(
            custom_type.as_deref(),
            Some("metis-pi:interaction-summary:v1" | "metis-turn-summary")
        ),
        _ => false,
    };

    let (preview_text, tool_call_id, parent_tool_call_id, group_key, truncated) =
        extract_preview_and_tool_ids(&val);

    let (provider, model_id, thinking_level, session_name, context_tokens) = match entry_type.as_str() {
        "model_change" => (
            val.get("provider").and_then(Value::as_str).map(String::from),
            val.get("modelId").and_then(Value::as_str).map(String::from),
            None,
            None,
            None,
        ),
        "thinking_level_change" => (
            None,
            None,
            val.get("thinkingLevel").and_then(Value::as_str).map(String::from),
            None,
            None,
        ),
        "session_info" => (
            None,
            None,
            None,
            val.get("name").and_then(Value::as_str).map(String::from),
            None,
        ),
        "message" if role.as_deref() == Some("assistant") => {
            let prov = msg.and_then(|m| m.get("provider")).and_then(Value::as_str).map(String::from);
            let mid = msg.and_then(|m| m.get("model")).and_then(Value::as_str).map(String::from);
            let ctx_tok = msg.and_then(|m| m.get("usage")).and_then(|u| {
                let total = u.get("totalTokens").and_then(Value::as_u64);
                total.or_else(|| {
                    let inp = u.get("input").and_then(Value::as_u64).unwrap_or(0);
                    let cr = u.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
                    let cw = u.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
                    let out = u.get("output").and_then(Value::as_u64).unwrap_or(0);
                    let sum = inp + cr + cw + out;
                    (sum > 0).then_some(sum)
                })
            });
            (prov, mid, None, None, ctx_tok)
        }
        _ => (None, None, None, None, None),
    };

    let first_kept_entry_id = val
        .get("firstKeptEntryId")
        .and_then(Value::as_str)
        .map(String::from);
    Some(ParsedLineEntry {
        offset,
        raw_bytes: raw_len as u64,
        entry_id,
        parent_id,
        entry_type,
        role,
        timestamp,
        custom_type,
        tool_call_id,
        parent_tool_call_id,
        group_key,
        preview_text,
        truncated,
        oversized: false,
        body: is_chat_visible.then_some(val),
        is_chat_visible,
        estimated_wire_bytes: raw_len + 256,
        provider,
        model_id,
        thinking_level,
        session_name,
        context_tokens,
        first_kept_entry_id,
    })
}

fn parse_oversized_entry_fast(raw: &[u8], offset: u64, raw_len: usize) -> Option<ParsedLineEntry> {
    let probe_len = raw.len().min(8192);
    let prefix = String::from_utf8_lossy(trim_incomplete_utf8_tail(&raw[..probe_len], probe_len == raw.len()));
    let entry_type = extract_json_str_field(&prefix, "type")?;
    let entry_id = extract_json_str_field(&prefix, "id").unwrap_or_default();
    let parent_id = extract_json_str_field(&prefix, "parentId");
    let timestamp = extract_json_str_field(&prefix, "timestamp").unwrap_or_default();
    let role = extract_json_str_field(&prefix, "role");
    let custom_type = extract_json_str_field(&prefix, "customType");
    let tool_call_id = extract_json_str_field(&prefix, "toolCallId");
    let parent_tool_call_id = extract_json_str_field(&prefix, "parentToolCallId");
    let group_key = parent_tool_call_id.clone().or_else(|| tool_call_id.clone());

    let is_chat_visible = match entry_type.as_str() {
        "message" => role.as_deref() != Some("system"),
        "compaction" | "branch_summary" | "custom_message" => true,
        _ => false,
    };

    let preview = extract_json_str_field(&prefix, "text")
        .or_else(|| extract_json_str_field(&prefix, "summary"))
        .map(|s| truncate_chars(&s, MAX_PREVIEW_CHARS))
        .unwrap_or_else(|| {
            format!("[oversized entry {entry_id} ({raw_len} bytes) — press Ctrl+O to load]")
        });

    Some(ParsedLineEntry {
        offset,
        raw_bytes: raw_len as u64,
        entry_id,
        parent_id,
        entry_type,
        role,
        timestamp,
        custom_type,
        tool_call_id,
        parent_tool_call_id,
        group_key,
        preview_text: Some(preview),
        truncated: true,
        oversized: true,
        body: None,
        is_chat_visible,
        estimated_wire_bytes: 2560,
        provider: None,
        model_id: None,
        thinking_level: None,
        session_name: None,
        context_tokens: None,
        first_kept_entry_id: extract_json_str_field(&prefix, "firstKeptEntryId"),
    })
}

fn extract_json_str_field(json_prefix: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let idx = json_prefix.find(&needle)?;
    let rest = json_prefix[idx + needle.len()..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = String::new();
    let mut i = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some(out),
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => out.push(' '),
                }
                i += 1;
            }
            _ => {
                let ch = rest[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        if out.len() >= MAX_PREVIEW_CHARS {
            return Some(out);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn extract_preview_and_tool_ids(
    val: &Value,
) -> (Option<String>, Option<String>, Option<String>, Option<String>, bool) {
    let mut raw_text = String::new();
    let mut tool_call_id = None;
    let mut parent_tool_call_id = None;
    let mut group_key = None;

    if let Some(msg) = val.get("message") {
        tool_call_id = msg.get("toolCallId").and_then(Value::as_str).map(String::from);
        parent_tool_call_id = msg
            .get("parentToolCallId")
            .and_then(Value::as_str)
            .map(String::from);
        if tool_call_id.is_some() {
            group_key = parent_tool_call_id.clone().or_else(|| tool_call_id.clone());
        }
        if msg.get("role").and_then(Value::as_str) == Some("bashExecution") {
            let cmd = msg.get("command").and_then(Value::as_str).unwrap_or("");
            let out = msg.get("output").and_then(Value::as_str).unwrap_or("");
            raw_text = if cmd.is_empty() {
                out.to_string()
            } else if out.is_empty() {
                format!("$ {cmd}")
            } else {
                format!("$ {cmd}\n{out}")
            };
        } else if let Some(content) = msg.get("content") {
            if let Some(s) = content.as_str() {
                raw_text = s.to_string();
            } else if let Some(arr) = content.as_array() {
                let mut parts = Vec::new();
                for block in arr {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                parts.push(t.to_string());
                            }
                        }
                        "thinking" => {
                            if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                                parts.push(t.to_string());
                            }
                        }
                        "toolCall" => {
                            if tool_call_id.is_none()
                                && let Some(id) = block.get("id").and_then(Value::as_str)
                            {
                                tool_call_id = Some(id.to_string());
                                if group_key.is_none() {
                                    group_key = Some(id.to_string());
                                }
                            }
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                            parts.push(format!("[tool:{name}]"));
                        }
                        _ => {}
                    }
                }
                raw_text = parts.join("\n");
            }
        }
    } else if let Some(summary) = val.get("summary").and_then(Value::as_str) {
        raw_text = summary.to_string();
    } else if let Some(content) = val.get("content").and_then(Value::as_str) {
        raw_text = content.to_string();
    }

    let char_count = raw_text.chars().count();
    if char_count > MAX_PREVIEW_CHARS {
        (
            Some(truncate_chars(&raw_text, MAX_PREVIEW_CHARS)),
            tool_call_id,
            parent_tool_call_id,
            group_key,
            true,
        )
    } else {
        (
            (!raw_text.is_empty()).then_some(raw_text),
            tool_call_id,
            parent_tool_call_id,
            group_key,
            false,
        )
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct MapEnv(HashMap<String, String>);
    impl EnvLookup for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    #[test]
    fn zero_node_default_enables_persisted_sessions_and_keeps_no_session_eager() {
        let dir = std::env::temp_dir().join(format!("metis-zn-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sess = dir.join("existing.jsonl");
        fs::write(&sess, "{}\n").unwrap();

        let default_env = MapEnv(HashMap::new());
        let off_env = MapEnv(HashMap::from([(ENV_METIS_ZERO_NODE.into(), "0".into())]));
        let force_env = MapEnv(HashMap::from([(ENV_METIS_ZERO_NODE.into(), "1".into())]));

        let existing_plan = resolve_session_plan(
            &[OsString::from("--session"), sess.clone().into_os_string()],
            &dir,
            &default_env,
        );
        assert_eq!(existing_plan, LocalSessionPlan::ExistingFile(sess));
        assert!(should_start_dormant(zero_node_mode(&default_env), &existing_plan));
        assert!(!should_start_dormant(zero_node_mode(&off_env), &existing_plan));

        let no_sess_plan = resolve_session_plan(&[OsString::from("--no-session")], &dir, &default_env);
        assert_eq!(no_sess_plan, LocalSessionPlan::EagerHost);
        assert!(!should_start_dormant(zero_node_mode(&force_env), &no_sess_plan));

        let prompt_plan = resolve_session_plan(&[OsString::from("hello")], &dir, &default_env);
        assert_eq!(prompt_plan, LocalSessionPlan::EagerHost);

        let empty_plan = resolve_session_plan(&[], &dir, &default_env);
        assert_eq!(empty_plan, LocalSessionPlan::Empty { persisted: true });
        assert!(should_start_dormant(zero_node_mode(&default_env), &empty_plan));
        assert!(!should_start_dormant(zero_node_mode(&off_env), &empty_plan));
        assert!(should_start_dormant(zero_node_mode(&force_env), &empty_plan));
        assert!(should_auto_wake_backend(zero_node_mode(&default_env)));
        assert!(!should_auto_wake_backend(zero_node_mode(&off_env)));
        assert!(!should_auto_wake_backend(zero_node_mode(&force_env)));

        let resume_env = MapEnv(HashMap::from([("PI_CODING_AGENT_DIR".into(), dir.display().to_string())]));
        let resume_plan = resolve_session_plan(&[OsString::from("-r")], &dir, &resume_env);
        assert_eq!(resume_plan, LocalSessionPlan::ResumePicker { custom_session_dir: None });
        assert!(should_start_dormant(zero_node_mode(&resume_env), &resume_plan));
        assert!(!should_start_dormant(zero_node_mode(&off_env), &resume_plan));

        let resume_conflict = resolve_session_plan(
            &[OsString::from("-r"), OsString::from("--name"), OsString::from("foo")],
            &dir,
            &resume_env,
        );
        assert_eq!(resume_conflict, LocalSessionPlan::EagerHost);

        let wake = build_wake_passthrough_args(
            &[OsString::from("-r"), OsString::from("--model"), OsString::from("m1")],
            Some(Path::new("/tmp/chosen.jsonl")),
        );
        assert_eq!(
            wake,
            vec![
                OsString::from("--model"),
                OsString::from("m1"),
                OsString::from("--session"),
                OsString::from("/tmp/chosen.jsonl"),
            ]
        );
        assert_eq!(
            build_prewarm_resume_args(&[OsString::from("-r"), OsString::from("--model"), OsString::from("m1")]),
            vec![
                OsString::from("--model"),
                OsString::from("m1"),
                OsString::from("--prewarm-resume"),
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reverse_tail_and_idx_reader_handle_side_branch_oversized_and_local_tree() {
        let dir = std::env::temp_dir().join(format!("metis-zero-node-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("2026-12-01_s-test.jsonl");
        let big_text = "A".repeat(80_000);
        let mut f = File::create(&jsonl).unwrap();
        let hdr = concat!(
            r#"{"type":"session","version":3,"id":"s-test","#,
            r#""timestamp":"2026-12-01T00:00:00Z","cwd":"/tmp/ws"}"#
        );
        writeln!(f, "{hdr}").unwrap();
        let u1 = concat!(
            r#"{"type":"message","id":"u1","parentId":null,"#,
            r#""timestamp":"2026-12-01T00:00:01Z","message":{"role":"user","content":"first"}}"#
        );
        writeln!(f, "{u1}").unwrap();
        let side1 = concat!(
            r#"{"type":"message","id":"side1","parentId":"u1","timestamp":"2026-12-01T00:00:02Z","#,
            r#""message":{"role":"assistant","content":"side branch"}}"#
        );
        writeln!(f, "{side1}").unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"tr-big","parentId":"u1","#,
                r#""timestamp":"2026-12-01T00:00:03Z","message":{{"role":"toolResult","#,
                r#""toolCallId":"tc1","content":[{{"type":"text","text":"{}"}}]}}}}"#
            ),
            big_text
        )
        .unwrap();
        let tl1 = concat!(
            r#"{"type":"thinking_level_change","id":"tl1","parentId":"tr-big","#,
            r#""timestamp":"2026-12-01T00:00:04Z","thinkingLevel":"high"}"#
        );
        writeln!(f, "{tl1}").unwrap();
        let a2 = concat!(
            r#"{"type":"message","id":"a2","parentId":"tl1","timestamp":"2026-12-01T00:00:05Z","#,
            r#""message":{"role":"assistant","provider":"p1","model":"m1","#,
            r#""content":[{"type":"text","text":"FINAL_SENTINEL"}]}}"#
        );
        writeln!(f, "{a2}").unwrap();
        drop(f);

        let env = MapEnv(HashMap::from([("PI_CODING_AGENT_DIR".into(), dir.display().to_string())]));
        let mut boot = LocalSessionReader::open(jsonl.clone(), &[], &env).unwrap();
        assert_eq!(boot.session_id, "s-test");
        assert_eq!(boot.leaf_id.as_deref(), Some("a2"));
        assert_eq!(boot.provider.as_deref(), Some("p1"));
        assert_eq!(boot.model_id.as_deref(), Some("m1"));
        assert_eq!(boot.thinking_level.as_deref(), Some("high"));

        let ids: Vec<&str> = boot
            .initial_page
            .items
            .iter()
            .map(|i| i.entry_id.as_str())
            .collect();
        assert_eq!(ids, vec!["u1", "tr-big", "a2"]);
        assert!(boot.initial_page.items[1].oversized);

        let tree_res = boot
            .reader
            .read_tree_children(&TreeChildrenRequestPayload {
                snapshot: boot.initial_page.snapshot.clone(),
                parent_id: None,
                max_items: 256,
                cursor: None,
                window: Some(true),
            })
            .unwrap();
        assert_eq!(tree_res.window_complete, Some(true));
        assert!(tree_res.items.iter().any(|it| it.entry_id == "side1"));
        assert!(tree_res.items.iter().any(|it| it.entry_id == "a2"));

        let idx_path = idx_cache_path_for(&jsonl, &[], &env).unwrap();
        build_index(&jsonl, &idx_path, 1).unwrap();
        let idx_boot = LocalSessionReader::open(jsonl.clone(), &[], &env).unwrap();
        assert_eq!(idx_boot.session_id, "s-test");
        assert_eq!(idx_boot.leaf_id.as_deref(), Some("a2"));
        assert_eq!(idx_boot.provider.as_deref(), Some("p1"));
        assert_eq!(idx_boot.model_id.as_deref(), Some("m1"));
        assert_eq!(idx_boot.thinking_level.as_deref(), Some("high"));
        assert_eq!(
            idx_boot.initial_page.items.iter().map(|i| i.entry_id.as_str()).collect::<Vec<_>>(),
            vec!["u1", "tr-big", "a2"]
        );

        let part = idx_boot
            .reader
            .read_body_part(&BodyPartRequestPayload {
                snapshot: idx_boot.initial_page.snapshot.clone(),
                entry_id: "tr-big".into(),
                block_id: None,
                byte_offset: 0,
                max_bytes: 1024,
            })
            .unwrap();
        assert!(!part.eof);
        assert!(part.text.as_deref().unwrap_or("").contains("\"id\":\"tr-big\""));

        let direct = try_direct_tree_children(
            &jsonl,
            &idx_path,
            &TreeChildrenRequestPayload {
                snapshot: idx_boot.initial_page.snapshot,
                parent_id: None,
                max_items: 256,
                cursor: None,
                window: Some(true),
            },
        )
        .unwrap();
        assert_eq!(direct.window_complete, Some(true));
        assert!(direct.items.iter().any(|it| it.entry_id == "side1"));

        let found_by_id = resolve_session_file_by_id(
            "s-test",
            &[OsString::from("--session-dir"), dir.clone().into_os_string()],
            &dir,
            &env,
        );
        assert_eq!(found_by_id, Some(jsonl));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_args_preserve_explicit_session_or_inject_recorded_path() {
        let orig = vec![OsString::from("-c"), OsString::from("--thinking"), OsString::from("high")];
        let wake = build_wake_passthrough_args(&orig, Some(Path::new("/tmp/a.jsonl")));
        assert_eq!(
            wake,
            vec![
                OsString::from("--thinking"),
                OsString::from("high"),
                OsString::from("--session"),
                OsString::from("/tmp/a.jsonl")
            ]
        );

        let explicit = vec![OsString::from("--session"), OsString::from("/tmp/b.jsonl")];
        assert_eq!(
            build_wake_passthrough_args(&explicit, Some(Path::new("/tmp/a.jsonl"))),
            vec![OsString::from("--session"), OsString::from("/tmp/a.jsonl")]
        );
        assert_eq!(build_wake_passthrough_args(&explicit, None), explicit);
    }

    #[test]
    fn wake_leaf_restore_skips_initial_boot_and_bookkeeping_but_restores_off_tail_branch() {
        let dir = std::env::temp_dir().join(format!(
            "metis-wake-leaf-restore-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("sess.jsonl");
        let mut f = File::create(&jsonl).unwrap();
        writeln!(
            f,
            r#"{{"type":"session","version":3,"id":"s-wake","timestamp":"2026-12-01T00:00:00Z","cwd":"{}"}}"#,
            dir.display()
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"message","id":"u1","parentId":null,"timestamp":"2026-12-01T00:00:01Z","message":{{"role":"user","content":"hi"}}}}"#
        )
        .unwrap();
        let side1 = concat!(
            r#"{"type":"message","id":"side1","parentId":"u1","timestamp":"2026-12-01T00:00:02Z","#,
            r#""message":{"role":"assistant","content":[{"type":"text","text":"side"}]}}"#
        );
        writeln!(f, "{side1}").unwrap();
        let a1 = concat!(
            r#"{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-12-01T00:00:03Z","#,
            r#""message":{"role":"assistant","content":[{"type":"text","text":"main"}]}}"#
        );
        writeln!(f, "{a1}").unwrap();
        let big = "Y".repeat(90 * 1024);
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"tr-big","parentId":"a1","timestamp":"2026-12-01T00:00:04Z","#,
                r#""message":{{"role":"toolResult","toolName":"bash","content":[{{"type":"text","text":"{}"}}]}}}}"#
            ),
            big
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"model_change","id":"mc1","parentId":"tr-big","timestamp":"2026-12-01T00:00:05Z","provider":"p1","modelId":"m1"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"thinking_level_change","id":"tl1","parentId":"mc1","timestamp":"2026-12-01T00:00:06Z","thinkingLevel":"high"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"custom","id":"c1","parentId":"tl1","timestamp":"2026-12-01T00:00:07Z","customType":"state","data":{{}}}}"#
        )
        .unwrap();
        drop(f);

        assert_eq!(
            resolve_wake_leaf_restore(false, Some(&jsonl), Some("side1"), Some("c1")),
            None,
            "initial boot must never trigger SessionNavigateTree"
        );
        assert_eq!(
            resolve_wake_leaf_restore(true, Some(&jsonl), Some("tr-big"), Some("c1")),
            None,
            "post-hibernate startup bookkeeping entries above an oversized leaf must not trigger navigateTree"
        );
        assert_eq!(
            resolve_wake_leaf_restore(true, Some(&jsonl), Some("side1"), Some("c1")),
            Some("side1".to_string()),
            "post-hibernate off-tail side branch must still be restored"
        );
        assert_eq!(
            resolve_wake_leaf_restore(true, Some(&jsonl), Some("u1"), Some("c1")),
            Some("u1".to_string()),
            "post-hibernate ancestor separated by real messages must still be restored"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cold_large_session_defers_auto_wake_for_idx_but_warm_tail_does_not() {
        let dir = std::env::temp_dir().join(format!(
            "metis-cold-idx-defer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("large.jsonl");
        {
            let mut f = File::create(&jsonl).unwrap();
            writeln!(
                f,
                r#"{{"type":"session","version":3,"id":"s-large","timestamp":"2026-12-01T00:00:00Z","cwd":"{}"}}"#,
                dir.display()
            )
            .unwrap();
            let payload = "Z".repeat(512 * 1024);
            let mut parent = "null".to_string();
            for i in 0..9 {
                let id = format!("m{i}");
                writeln!(
                    f,
                    concat!(
                        r#"{{"type":"message","id":"{}","parentId":{},"#,
                        r#""timestamp":"2026-12-01T00:00:0{}Z","message":{{"role":"user","content":"{}"}}}}"#
                    ),
                    id, parent, i, payload
                )
                .unwrap();
                parent = format!("\"{id}\"");
            }
        }
        assert!(fs::metadata(&jsonl).unwrap().len() >= IDX_BUILD_THRESHOLD_BYTES);

        let env = MapEnv(HashMap::from([("PI_CODING_AGENT_DIR".into(), dir.display().to_string())]));
        let cold = LocalSessionReader::open(jsonl.clone(), &[], &env).unwrap();
        assert!(cold.needs_background_idx_build);
        assert!(
            cold.defer_auto_wake_for_idx,
            "cold large session without .v1.idx must defer auto-wake until .v1.idx finishes"
        );

        let idx_path = cold.idx_path.clone().unwrap();
        build_index(&jsonl, &idx_path, 1).unwrap();
        let warm_exact = LocalSessionReader::open(jsonl.clone(), &[], &env).unwrap();
        assert!(!warm_exact.needs_background_idx_build);
        assert!(!warm_exact.defer_auto_wake_for_idx);

        {
            let mut f = fs::OpenOptions::new().append(true).open(&jsonl).unwrap();
            writeln!(
                f,
                r#"{{"type":"thinking_level_change","id":"tl-tail","parentId":"m8","timestamp":"2026-12-01T00:01:00Z","thinkingLevel":"high"}}"#
            )
            .unwrap();
        }
        let warm_tail = LocalSessionReader::open(jsonl.clone(), &[], &env).unwrap();
        assert!(warm_tail.needs_background_idx_build);
        assert!(
            !warm_tail.defer_auto_wake_for_idx,
            "warm session with usable .v1.idx and small tail must not block auto-wake"
        );

        assert_eq!(read_session_id_from_path(&jsonl).as_deref(), Some("s-large"));
        let db_path = dir.join("2026-12-01_fork-db.db");
        let mut store = SessionStore::create_new(&db_path, metis_session_store::SyncMode::Normal).unwrap();
        store
            .append_raw_line(br#"{"type":"session","version":3,"id":"fork-db","timestamp":"2026-12-01T00:00:00Z","cwd":"/tmp"}"#)
            .unwrap();
        drop(store);
        assert_eq!(read_session_id_from_path(&db_path).as_deref(), Some("fork-db"));
        assert_eq!(idx_cache_path_for(&db_path, &[], &env), None);

        let shadow_jsonl = dir.join("2026-12-01_fork-db.jsonl");
        fs::write(
            &shadow_jsonl,
            "{\"type\":\"session\",\"version\":3,\"id\":\"fork-db\",\"timestamp\":\"2026-12-01T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let dir_args = vec![OsString::from("--session-dir"), dir.as_os_str().to_os_string()];
        assert_eq!(
            resolve_session_file_by_id("fork-db", &dir_args, &dir, &env),
            Some(db_path.clone())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_and_idx_chat_pages_place_compaction_chronologically_after_kept_entries() {
        let dir = std::env::temp_dir().join(format!(
            "metis-compaction-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let env = MapEnv(HashMap::from([("PI_CODING_AGENT_DIR".into(), dir.display().to_string())]));
        let lines = [
            r#"{"type":"session","version":3,"id":"s-cmp","timestamp":"2026-12-01T00:00:00Z","cwd":"/tmp"}"#,
            r#"{"type":"message","id":"u1","parentId":null,"timestamp":"2026-12-01T00:00:01Z","message":{"role":"user","content":"old"}}"#,
            r#"{"type":"message","id":"u2","parentId":"u1","timestamp":"2026-12-01T00:00:02Z","message":{"role":"user","content":"kept-user"}}"#,
            concat!(
                r#"{"type":"message","id":"a2","parentId":"u2","timestamp":"2026-12-01T00:00:03Z","#,
                r#""message":{"role":"assistant","content":[{"type":"text","text":"kept-reply"}]}}"#,
            ),
            concat!(
                r#"{"type":"compaction","id":"c1","parentId":"a2","timestamp":"2026-12-01T00:00:04Z","#,
                r#""firstKeptEntryId":"u2","summary":"summary","tokensBefore":12000}"#,
            ),
        ];

        let db_path = dir.join("2026-12-01_s-cmp.db");
        let mut store = SessionStore::create_new(&db_path, metis_session_store::SyncMode::Normal).unwrap();
        for line in lines {
            store.append_raw_line(line.as_bytes()).unwrap();
        }
        drop(store);
        let sqlite_boot = LocalSessionReader::open(db_path, &[], &env).unwrap();
        let sqlite_ids: Vec<&str> = sqlite_boot.initial_page.items.iter().map(|i| i.entry_id.as_str()).collect();
        assert_eq!(sqlite_ids, vec!["u2", "a2", "c1"]);

        let jsonl_path = dir.join("2026-12-01_s-cmp.jsonl");
        fs::write(&jsonl_path, format!("{}\n", lines.join("\n"))).unwrap();
        let idx_path = idx_cache_path_for(&jsonl_path, &[], &env).unwrap();
        build_index(&jsonl_path, &idx_path, 1).unwrap();
        let idx_boot = LocalSessionReader::open(jsonl_path, &[], &env).unwrap();
        let idx_ids: Vec<&str> = idx_boot.initial_page.items.iter().map(|i| i.entry_id.as_str()).collect();
        assert_eq!(idx_ids, vec!["u2", "a2", "c1"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_session_file_local_removes_only_matching_goal_notes_dir() {
        let dir = std::env::temp_dir().join(format!(
            "metis-del-goal-notes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let agent_dir = dir.join("agent");
        let sessions_dir = agent_dir.join("sessions").join("--repo--");
        fs::create_dir_all(&sessions_dir).unwrap();

        let jsonl_path = sessions_dir.join("2026-12-15_sess-j1.jsonl");
        fs::write(
            &jsonl_path,
            r#"{"type":"session","version":3,"id":"sess-j1","timestamp":"2026-12-15T00:00:00Z","cwd":"/tmp"}"#,
        )
        .unwrap();
        let db_path = sessions_dir.join("2026-12-15_sess-d1.db");
        let mut store = SessionStore::create_new(&db_path, metis_session_store::SyncMode::Normal).unwrap();
        store
            .append_raw_line(
                br#"{"type":"session","version":3,"id":"sess-d1","timestamp":"2026-12-15T00:00:00Z","cwd":"/tmp"}"#,
            )
            .unwrap();
        drop(store);

        let notes_j1 = agent_dir.join("metis").join("goal-notes").join("sess-j1");
        let notes_d1 = agent_dir.join("metis").join("goal-notes").join("sess-d1");
        let notes_keep = agent_dir.join("metis").join("goal-notes").join("sess-keep");
        for d in [&notes_j1, &notes_d1, &notes_keep] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("g1.md"), "# Goal").unwrap();
        }

        delete_session_file_local(&jsonl_path, Some(&agent_dir)).unwrap();
        assert!(!jsonl_path.exists());
        assert!(!notes_j1.exists());
        assert!(notes_d1.exists());
        assert!(notes_keep.exists());

        delete_session_file_local(&db_path, Some(&agent_dir)).unwrap();
        assert!(!db_path.exists());
        assert!(!notes_d1.exists());
        assert!(notes_keep.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
