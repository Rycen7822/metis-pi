use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};

use crate::process::{
    DEFAULT_WAIT_SECONDS, AgentError, expand_user, hex_lower, home_dir, resolve_path,
};

pub const BASE_TIMEOUT: u64 = 45;

const BOOT_OPS: &[&str] = &[
    "spawn",
    "respawn",
    "close",
    "interrupt",
    "soft_interrupt",
    "send",
    "message",
    "followup",
];

const FALLBACK_BUNDLED_TOML: &str = r#"
[subagents]
enabled = true
maxResidentAgents = 4
maxAgentsPerScope = 16
rpcTimeoutSeconds = 20
startupTimeoutSeconds = 30
defaultIdleTimeoutSeconds = 1800
maxWaitSeconds = 3600
residentIdleTimeoutSeconds = 1800
eventMaxCountPerAgent = 20000
childEnv = []

[subagents.profiles.default]
extensions = []
skills = []
ambientExtensions = true
ambientSkills = true
tools = ["read", "bash", "edit", "write", "grep", "find", "ls"]

[subagents.profiles.reader]
extensions = []
skills = []
ambientExtensions = true
ambientSkills = true
tools = ["read", "grep", "find", "ls"]
"#;

#[derive(Debug, Clone)]
pub struct SubagentConfig {
    pub startup_timeout_seconds: u64,
    pub rpc_timeout_seconds: u64,
    pub child_env: Vec<String>,
}

fn snake_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for ch in key.chars() {
        if ch.is_ascii_uppercase() {
            out.push('_');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn package_dir_from_backend_main(backend_main: &Path) -> Option<PathBuf> {
    let resolved = resolve_path(backend_main).ok()?;
    // <PACKAGE_DIR>/src/subagents/backend/main.py
    let backend_dir = resolved.parent()?;
    let subagents_dir = backend_dir.parent()?;
    let src_dir = subagents_dir.parent()?;
    let package_dir = src_dir.parent()?;
    Some(package_dir.to_path_buf())
}

fn load_bundled_subagents_table(package_dir: Option<&Path>) -> Result<toml::map::Map<String, toml::Value>, AgentError> {
    let text = match package_dir {
        Some(dir) => {
            let p = dir.join("metis-pi.toml");
            if p.is_file() {
                fs::read_to_string(&p).map_err(|e| {
                    AgentError::new("invalid_config", format!("Cannot read bundled config {}: {e}", p.display()))
                })?
            } else {
                FALLBACK_BUNDLED_TOML.to_string()
            }
        }
        None => FALLBACK_BUNDLED_TOML.to_string(),
    };
    let clean = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed: toml::Value = toml::from_str(clean)
        .map_err(|e| AgentError::new("invalid_config", format!("Cannot parse bundled config: {e}")))?;
    parsed
        .get("subagents")
        .and_then(|v| v.as_table())
        .cloned()
        .ok_or_else(|| AgentError::new("invalid_config", "Bundled config missing [subagents] table"))
}

fn translate_table(
    raw: &toml::map::Map<String, toml::Value>,
    allowed: &BTreeSet<String>,
    name: &str,
) -> Result<BTreeMap<String, toml::Value>, AgentError> {
    let unknown: Vec<String> = raw
        .keys()
        .filter(|k| !allowed.contains(*k))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let mut sorted = unknown;
        sorted.sort();
        return Err(AgentError::new(
            "invalid_config",
            format!("Unknown {name} keys: {sorted:?}"),
        ));
    }
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        out.insert(snake_key(k), v.clone());
    }
    Ok(out)
}

fn native_config(
    raw: &toml::map::Map<String, toml::Value>,
    bundled_keys: &BTreeSet<String>,
    profile_fields: &BTreeSet<String>,
) -> Result<BTreeMap<String, toml::Value>, AgentError> {
    let mut result = translate_table(raw, bundled_keys, "subagents")?;
    if let Some(enabled) = result.remove("enabled") {
        if !enabled.is_bool() {
            return Err(AgentError::new("invalid_config", "subagents.enabled must be a boolean"));
        }
    }
    if let Some(profiles_val) = result.get("profiles").cloned() {
        let profiles = profiles_val
            .as_table()
            .ok_or_else(|| AgentError::new("invalid_config", "subagents.profiles must be a table"))?;
        let mut translated = toml::map::Map::new();
        for (name, profile_val) in profiles {
            let tbl = profile_val.as_table().ok_or_else(|| {
                AgentError::new("invalid_config", format!("subagents.profiles.{name} must be a table"))
            })?;
            let mapped = translate_table(tbl, profile_fields, &format!("subagents.profiles.{name}"))?;
            let mut inner = toml::map::Map::new();
            for (k, v) in mapped {
                inner.insert(k, v);
            }
            translated.insert(name.clone(), toml::Value::Table(inner));
        }
        result.insert("profiles".to_string(), toml::Value::Table(translated));
    }
    Ok(result)
}

pub fn metis_config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("METIS_PI_CONFIG") {
        if !explicit.is_empty() {
            let p = PathBuf::from(explicit);
            return resolve_path(&p).unwrap_or_else(|_| expand_user(&p));
        }
    }
    let agent_dir = match std::env::var("PI_CODING_AGENT_DIR") {
        Ok(dir) => {
            let p = PathBuf::from(dir);
            resolve_path(&p).unwrap_or_else(|_| expand_user(&p))
        }
        Err(_) => {
            let base = home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".pi/agent");
            resolve_path(&base).unwrap_or(base)
        }
    };
    agent_dir.join("metis-pi.toml")
}

/// Exact parity with `metis_subagent.config.load_config(home)`.
pub fn load_config(package_dir: Option<&Path>) -> Result<SubagentConfig, AgentError> {
    let bundled = load_bundled_subagents_table(package_dir)?;
    let bundled_keys: BTreeSet<String> = bundled.keys().cloned().collect();
    let mut profile_fields: BTreeSet<String> = bundled
        .get("profiles")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("default"))
        .and_then(|v| v.as_table())
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default();
    for extra in ["model", "provider", "thinking", "env"] {
        profile_fields.insert(extra.to_string());
    }

    let mut result = native_config(&bundled, &bundled_keys, &profile_fields)?;
    let default_keys: BTreeSet<String> = result.keys().cloned().collect();

    let native_path = metis_config_path();
    let user_table = match fs::read_to_string(&native_path) {
        Ok(text) => {
            let clean = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let doc: toml::Value = toml::from_str(clean).map_err(|_| {
                AgentError::new(
                    "invalid_config",
                    format!("Cannot read subagent configuration at {}: TOMLDecodeError", native_path.display()),
                )
            })?;
            let tbl = doc.as_table().ok_or_else(|| {
                AgentError::new(
                    "invalid_config",
                    format!("Cannot read subagent configuration at {}: ValueError", native_path.display()),
                )
            })?;
            match tbl.get("subagents") {
                None => Some(toml::map::Map::new()),
                Some(v) => {
                    let sub = v.as_table().ok_or_else(|| {
                        AgentError::new("invalid_config", "subagents must be a table")
                    })?;
                    Some(sub.clone())
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            return Err(AgentError::new(
                "invalid_config",
                format!("Cannot read subagent configuration at {}: OSError", native_path.display()),
            ));
        }
    };

    if let Some(raw_sub) = user_table {
        let raw = native_config(&raw_sub, &bundled_keys, &profile_fields)?;
        let unknown: Vec<String> = raw
            .keys()
            .filter(|k| !default_keys.contains(*k))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            return Err(AgentError::new(
                "invalid_config",
                format!("Unknown config keys: {unknown:?}"),
            ));
        }
        for (key, value) in raw {
            if key == "profiles" {
                let user_profiles = value
                    .as_table()
                    .ok_or_else(|| AgentError::new("invalid_config", "subagents.profiles must be a table"))?;
                let res_profiles = result
                    .entry("profiles".to_string())
                    .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                    .as_table_mut()
                    .ok_or_else(|| AgentError::new("invalid_config", "subagents.profiles must be a table"))?;
                if let Some(user_default) = user_profiles.get("default").and_then(|v| v.as_table()) {
                    let merged = res_profiles
                        .entry("default".to_string())
                        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                        .as_table_mut()
                        .unwrap();
                    for (k, v) in user_default {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                let default_profile = res_profiles
                    .get("default")
                    .and_then(|v| v.as_table())
                    .cloned()
                    .unwrap_or_default();
                for (name, profile_val) in user_profiles {
                    if name == "default" {
                        continue;
                    }
                    let profile = profile_val.as_table().ok_or_else(|| {
                        AgentError::new("invalid_config", format!("Profile {name} must be a table"))
                    })?;
                    let mut base = res_profiles
                        .get(name)
                        .and_then(|v| v.as_table())
                        .cloned()
                        .unwrap_or_else(|| default_profile.clone());
                    for (k, v) in profile {
                        base.insert(k.clone(), v.clone());
                    }
                    res_profiles.insert(name.clone(), toml::Value::Table(base));
                }
            } else {
                result.insert(key, value);
            }
        }
    }

    for key in &default_keys {
        if key == "profiles" || key == "child_env" {
            continue;
        }
        let val = result.get(key);
        let ok = val
            .and_then(|v| v.as_integer())
            .is_some_and(|n| (1..=10_000_000).contains(&n));
        if !ok {
            return Err(AgentError::new(
                "invalid_config",
                format!("{key} must be a positive bounded integer"),
            ));
        }
    }

    if let Some(profiles) = result.get("profiles").and_then(|v| v.as_table()) {
        for (name, profile_val) in profiles {
            let profile = profile_val.as_table().ok_or_else(|| {
                AgentError::new("invalid_config", format!("Profile {name} must be a table"))
            })?;
            for bool_key in ["ambient_extensions", "ambient_skills"] {
                if let Some(v) = profile.get(bool_key) {
                    if !v.is_bool() {
                        return Err(AgentError::new(
                            "invalid_config",
                            format!("{name}.{bool_key} must be a TOML boolean, not text"),
                        ));
                    }
                }
            }
        }
    }

    let child_env_val = result.get("child_env");
    let child_env_arr = child_env_val
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            AgentError::new(
                "invalid_config",
                "subagents.childEnv must be a list of environment variable names",
            )
        })?;
    let mut child_env = Vec::with_capacity(child_env_arr.len());
    for item in child_env_arr {
        let s = item.as_str().ok_or_else(|| {
            AgentError::new(
                "invalid_config",
                "subagents.childEnv must be a list of environment variable names",
            )
        })?;
        if s.trim().is_empty() {
            return Err(AgentError::new(
                "invalid_config",
                "subagents.childEnv must be a list of environment variable names",
            ));
        }
        child_env.push(s.to_string());
    }

    let startup_timeout_seconds = result
        .get("startup_timeout_seconds")
        .and_then(|v| v.as_integer())
        .unwrap_or(30) as u64;
    let rpc_timeout_seconds = result
        .get("rpc_timeout_seconds")
        .and_then(|v| v.as_integer())
        .unwrap_or(20) as u64;

    Ok(SubagentConfig {
        startup_timeout_seconds,
        rpc_timeout_seconds,
        child_env,
    })
}

pub fn boot_budget(package_dir: Option<&Path>) -> u64 {
    let (startup, rpc) = match load_config(package_dir) {
        Ok(cfg) => (cfg.startup_timeout_seconds, cfg.rpc_timeout_seconds),
        Err(_) => (30, 20),
    };
    2 * startup + rpc + 10
}

pub fn call_timeout(op: &str, params: &serde_json::Map<String, JsonValue>, package_dir: Option<&Path>) -> u64 {
    if BOOT_OPS.contains(&op) {
        return BASE_TIMEOUT.max(boot_budget(package_dir));
    }
    let seconds = if op == "wait" {
        params
            .get("timeout_seconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_WAIT_SECONDS)
    } else {
        0
    };
    BASE_TIMEOUT.max(seconds.saturating_add(10))
}

/// Write canonical JSON matching Python's `json.dumps(val, sort_keys=True, separators=(',', ':'))`
/// (ASCII-escaped, recursively sorted object keys, no whitespace).
fn write_python_canonical_json(val: &toml::Value, out: &mut String) -> Result<(), String> {
    match val {
        toml::Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        toml::Value::Integer(i) => out.push_str(&i.to_string()),
        toml::Value::Float(f) => {
            if !f.is_finite() {
                return Err("Non-finite float in TOML defaults".to_string());
            }
            let s = f.to_string();
            out.push_str(&s);
            if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                out.push_str(".0");
            }
        }
        toml::Value::String(s) => write_python_ascii_json_string(s, out),
        toml::Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_python_canonical_json(item, out)?;
            }
            out.push(']');
        }
        toml::Value::Table(tbl) => {
            out.push('{');
            let sorted: BTreeMap<&String, &toml::Value> = tbl.iter().collect();
            for (i, (k, v)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_python_ascii_json_string(k, out);
                out.push(':');
                write_python_canonical_json(v, out)?;
            }
            out.push('}');
        }
        toml::Value::Datetime(dt) => write_python_ascii_json_string(&dt.to_string(), out),
    }
    Ok(())
}

fn write_python_ascii_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) <= 0x7f => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
}

fn sorted_files_with_ext(dir: &Path, ext: &str) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(e) => return Err(format!("Cannot list {}: {e}", dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("Cannot read entry in {}: {e}", dir.display()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with('.') && name_str.ends_with(ext) {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

/// Computes the exact SHA-256 `RUNTIME_REVISION` identical to `metis_subagent/__init__.py`.
pub fn compute_runtime_revision(backend_main: &Path) -> Result<String, String> {
    let entrypoint = resolve_path(backend_main)
        .map_err(|e| format!("Cannot resolve backend main {}: {e}", backend_main.display()))?;
    let backend_dir = entrypoint
        .parent()
        .ok_or_else(|| "Invalid backend main path".to_string())?;
    let module_dir = backend_dir.join("metis_subagent");
    let subagents_dir = backend_dir
        .parent()
        .ok_or_else(|| "Invalid backend parent directory".to_string())?;
    let worker_dir = subagents_dir.join("worker");
    let package_dir = subagents_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| "Invalid package directory".to_string())?;

    let toml_path = package_dir.join("metis-pi.toml");
    let toml_text = fs::read_to_string(&toml_path)
        .map_err(|e| format!("Cannot read {}: {e}", toml_path.display()))?;
    let clean = toml_text.strip_prefix('\u{feff}').unwrap_or(&toml_text);
    let parsed: toml::Value = toml::from_str(clean)
        .map_err(|e| format!("Cannot parse {}: {e}", toml_path.display()))?;
    let defaults = parsed
        .get("subagents")
        .ok_or_else(|| format!("{} missing [subagents]", toml_path.display()))?;

    let mut canonical = String::new();
    write_python_canonical_json(defaults, &mut canonical)?;

    let mut digest = Sha256::new();
    digest.update(b"subagents\0");
    digest.update(canonical.as_bytes());

    let mut files = vec![
        package_dir.join("src").join("extension-paths.ts"),
        package_dir.join("src").join("presentation").join("tool-source.mjs"),
        entrypoint.clone(),
    ];
    files.extend(sorted_files_with_ext(&module_dir, ".py")?);
    files.extend(sorted_files_with_ext(&worker_dir, ".ts")?);
    files.extend(sorted_files_with_ext(&worker_dir, ".mjs")?);

    for file in files {
        let rel = file
            .strip_prefix(package_dir)
            .map_err(|e| format!("Path {} not under {}: {e}", file.display(), package_dir.display()))?;
        let rel_str = rel
            .to_str()
            .ok_or_else(|| format!("Non-UTF-8 path {}", rel.display()))?;
        let content = fs::read(&file)
            .map_err(|e| format!("Cannot read {}: {e}", file.display()))?;
        digest.update(rel_str.as_bytes());
        digest.update(b"\0");
        digest.update(&content);
    }

    Ok(hex_lower(&digest.finalize()))
}
