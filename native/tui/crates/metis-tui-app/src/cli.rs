//! Standalone `metis` CLI router and release-paired Node backend resolver.
//!
//! Routes non-interactive invocations (`-p`/`--print`, `--mode rpc|json`, subcommands,
//! info/export flags, or non-TTY stdio) directly to the paired Node Pi CLI with zero
//! TUI escape sequences, and routes interactive TTY sessions to the Rust Fullscreen TUI.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use metis_tui_tty::writer::EnvLookup;

pub const ENV_METIS_PI_CLI: &str = "METIS_PI_CLI";
pub const ENV_METIS_TUI_HOST_ENTRY: &str = "METIS_TUI_HOST_ENTRY";
pub const ENV_METIS_NODE_BIN: &str = "METIS_NODE_BIN";
pub const ENV_METIS_EXIT_DUMP: &str = "METIS_EXIT_DUMP";
pub const ENV_METIS_RELEASE: &str = "METIS_RELEASE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughReason {
    PrintFlag,
    ModeFlag,
    Subcommand,
    InfoFlag,
    ExportFlag,
    NonTty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCliCommand {
    Dump {
        db_path: PathBuf,
    },
    Page {
        db_path: PathBuf,
        after_seq: Option<i64>,
        max_bytes: usize,
    },
    Export {
        db_path: PathBuf,
        out_path: PathBuf,
    },
    Migrate {
        jsonl_path: PathBuf,
        out_path: PathBuf,
        sync_full: bool,
        keep_backup: bool,
    },
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliRoute {
    Version,
    Session(SessionCliCommand),
    Interactive {
        passthrough_args: Vec<OsString>,
    },
    NonInteractive {
        reason: PassthroughReason,
        args: Vec<OsString>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedCommand {
    pub program: PathBuf,
    pub prefix_args: Vec<OsString>,
}

#[derive(Debug)]
pub enum CliError {
    MissingPairedPiCli { searched: Vec<PathBuf> },
    MissingPairedHostEntry { searched: Vec<PathBuf> },
    ExplicitPathNotFound { env_var: &'static str, path: PathBuf },
    ExecFailed { program: PathBuf, source: io::Error },
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPairedPiCli { searched } => {
                write!(
                    f,
                    "no release-paired Pi CLI found (checked {}; set {ENV_METIS_PI_CLI} to override)",
                    format_paths(searched)
                )
            }
            Self::MissingPairedHostEntry { searched } => {
                write!(
                    f,
                    "no release-paired headless host found (checked {}; set {ENV_METIS_TUI_HOST_ENTRY} to override)",
                    format_paths(searched)
                )
            }
            Self::ExplicitPathNotFound { env_var, path } => {
                write!(f, "{env_var} points to missing file: {}", path.display())
            }
            Self::ExecFailed { program, source } => {
                write!(f, "failed to launch {}: {source}", program.display())
            }
        }
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ExecFailed { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn format_paths(paths: &[PathBuf]) -> String {
    if paths.is_empty() {
        return "<no executable directory>".to_string();
    }
    paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
}

/// Returns `(stdin_is_tty, stdout_is_tty)` for the current process.
pub fn stdio_tty_state() -> (bool, bool) {
    (io::stdin().is_terminal(), io::stdout().is_terminal())
}

/// Pure, deterministic classifier for `metis` CLI arguments and stdio TTY status.
///
/// Never mutates or consumes user arguments: all arguments are preserved verbatim for
/// downstream Pi CLI / headless host parsing (including unknown extension flags).
pub fn classify_cli_args(args: &[OsString], stdin_is_tty: bool, stdout_is_tty: bool) -> CliRoute {
    if let Some(cmd) = parse_session_cli_args(args) {
        return CliRoute::Session(cmd);
    }
    let mut i = 0usize;
    let mut seen_positional = false;

    while i < args.len() {
        let Some(token) = args[i].to_str() else {
            seen_positional = true;
            i += 1;
            continue;
        };

        if token == "--" {
            break;
        }

        if token == "-p" || token == "--print" {
            return CliRoute::NonInteractive {
                reason: PassthroughReason::PrintFlag,
                args: args.to_vec(),
            };
        }
        if matches!(token, "-v" | "--version") {
            return CliRoute::Version;
        }
        if matches!(token, "-h" | "--help" | "--list-models") {
            return CliRoute::NonInteractive {
                reason: PassthroughReason::InfoFlag,
                args: args.to_vec(),
            };
        }
        if token == "--export" || token.starts_with("--export=") {
            return CliRoute::NonInteractive {
                reason: PassthroughReason::ExportFlag,
                args: args.to_vec(),
            };
        }
        if token == "--mode" {
            if let Some(val) = args.get(i + 1).and_then(|s| s.to_str())
                && is_non_interactive_mode(val)
            {
                return CliRoute::NonInteractive {
                    reason: PassthroughReason::ModeFlag,
                    args: args.to_vec(),
                };
            }
            i += 2;
            continue;
        }
        if let Some(val) = token.strip_prefix("--mode=") {
            if is_non_interactive_mode(val) {
                return CliRoute::NonInteractive {
                    reason: PassthroughReason::ModeFlag,
                    args: args.to_vec(),
                };
            }
            i += 1;
            continue;
        }

        if token == "--tui-mode" {
            if let Some(val) = args.get(i + 1).and_then(|s| s.to_str())
                && val.eq_ignore_ascii_case("regular")
            {
                return CliRoute::NonInteractive {
                    reason: PassthroughReason::ModeFlag,
                    args: args.to_vec(),
                };
            }
            i += 2;
            continue;
        }
        if let Some(val) = token.strip_prefix("--tui-mode=") {
            if val.eq_ignore_ascii_case("regular") {
                return CliRoute::NonInteractive {
                    reason: PassthroughReason::ModeFlag,
                    args: args.to_vec(),
                };
            }
            i += 1;
            continue;
        }

        if takes_separate_value(token) {
            i += 2;
            continue;
        }

        if token.starts_with('-') {
            i += 1;
            continue;
        }

        if !seen_positional {
            seen_positional = true;
            if is_passthrough_subcommand(token) {
                return CliRoute::NonInteractive {
                    reason: PassthroughReason::Subcommand,
                    args: args.to_vec(),
                };
            }
        }
        i += 1;
    }

    if !stdin_is_tty || !stdout_is_tty {
        return CliRoute::NonInteractive {
            reason: PassthroughReason::NonTty,
            args: args.to_vec(),
        };
    }

    CliRoute::Interactive {
        passthrough_args: args.to_vec(),
    }
}

fn is_non_interactive_mode(mode: &str) -> bool {
    mode.eq_ignore_ascii_case("rpc")
        || mode.eq_ignore_ascii_case("json")
        || mode.eq_ignore_ascii_case("text")
}

fn is_passthrough_subcommand(token: &str) -> bool {
    matches!(
        token,
        "auth" | "install" | "remove" | "uninstall" | "update" | "list" | "mcp" | "config"
    )
}

fn parse_session_cli_args(args: &[OsString]) -> Option<SessionCliCommand> {
    if args.first().and_then(|s| s.to_str()) != Some("session") {
        return None;
    }
    let Some(sub) = args.get(1).and_then(|s| s.to_str()) else {
        return Some(SessionCliCommand::Help);
    };
    match sub {
        "dump" => {
            let Some(db) = args.get(2) else {
                return Some(SessionCliCommand::Help);
            };
            Some(SessionCliCommand::Dump {
                db_path: PathBuf::from(db),
            })
        }
        "page" => {
            let Some(db) = args.get(2) else {
                return Some(SessionCliCommand::Help);
            };
            let mut after_seq: Option<i64> = None;
            let mut max_bytes: usize = 512 * 1024;
            let mut i = 3usize;
            while i < args.len() {
                let tok = args[i].to_str().unwrap_or("");
                match tok {
                    "--after-seq" => {
                        if let Some(val) = args.get(i + 1).and_then(|s| s.to_str()) {
                            after_seq = val.parse::<i64>().ok().filter(|&v| v >= 0);
                            i += 1;
                        }
                    }
                    "--max-bytes" => {
                        if let Some(val) = args.get(i + 1).and_then(|s| s.to_str()) {
                            if let Ok(parsed) = val.parse::<usize>() {
                                max_bytes = parsed.clamp(1024, 8 * 1024 * 1024);
                            }
                            i += 1;
                        }
                    }
                    t if t.starts_with("--after-seq=") => {
                        after_seq = t["--after-seq=".len()..]
                            .parse::<i64>()
                            .ok()
                            .filter(|&v| v >= 0);
                    }
                    t if t.starts_with("--max-bytes=") => {
                        if let Ok(parsed) = t["--max-bytes=".len()..].parse::<usize>() {
                            max_bytes = parsed.clamp(1024, 8 * 1024 * 1024);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            Some(SessionCliCommand::Page {
                db_path: PathBuf::from(db),
                after_seq,
                max_bytes,
            })
        }
        "export" => {
            let (Some(db), Some(out)) = (args.get(2), args.get(3)) else {
                return Some(SessionCliCommand::Help);
            };
            Some(SessionCliCommand::Export {
                db_path: PathBuf::from(db),
                out_path: PathBuf::from(out),
            })
        }
        "migrate" => {
            let Some(src_arg) = args.get(2) else {
                return Some(SessionCliCommand::Help);
            };
            let src = PathBuf::from(src_arg);
            let mut out_path = src.with_extension("db");
            let mut sync_full = false;
            let mut keep_backup = true;
            let mut i = 3usize;
            while i < args.len() {
                let tok = args[i].to_str().unwrap_or("");
                match tok {
                    "--backup" => keep_backup = true,
                    "--no-backup" => keep_backup = false,
                    "--output" | "-o" => {
                        if let Some(val) = args.get(i + 1) {
                            out_path = PathBuf::from(val);
                            i += 1;
                        }
                    }
                    "--sync" => {
                        if let Some(val) = args.get(i + 1).and_then(|s| s.to_str()) {
                            sync_full = val.eq_ignore_ascii_case("full");
                            i += 1;
                        }
                    }
                    t if t.starts_with("--output=") => {
                        out_path = PathBuf::from(&t["--output=".len()..]);
                    }
                    t if t.starts_with("--sync=") => {
                        sync_full = t["--sync=".len()..].eq_ignore_ascii_case("full");
                    }
                    _ => {}
                }
                i += 1;
            }
            Some(SessionCliCommand::Migrate {
                jsonl_path: src,
                out_path,
                sync_full,
                keep_backup,
            })
        }
        _ => Some(SessionCliCommand::Help),
    }
}

pub fn run_session_cli(cmd: SessionCliCommand) -> Result<i32, String> {
    use metis_session_store::{SessionStore, StoreOptions, SyncMode};

    match cmd {
        SessionCliCommand::Help => {
            println!(concat!(
                "Usage:\n",
                "  metis session dump <session.db>\n",
                "  metis session export <session.db> <out.jsonl>\n",
                "  metis session migrate <session.jsonl> [--output <out.db>] ",
                "[--sync normal|full] [--backup|--no-backup]"
            ));
            Ok(0)
        }
        SessionCliCommand::Dump { db_path } => {
            let opts = StoreOptions {
                read_only: true,
                skip_quick_check: true,
                ..Default::default()
            };
            let mut store = SessionStore::open_or_create(&db_path, opts, false)?;
            let stdout = io::stdout();
            let mut handle = io::BufWriter::with_capacity(256 * 1024, stdout.lock());
            store.dump_jsonl_to_writer(&mut handle)?;
            Ok(0)
        }
        SessionCliCommand::Page {
            db_path,
            after_seq,
            max_bytes,
        } => {
            let page = build_session_page_json(&db_path, after_seq, max_bytes)?;
            println!("{page}");
            Ok(0)
        }
        SessionCliCommand::Export { db_path, out_path } => {
            if paths_match_or_sidecar(&db_path, &out_path) {
                return Err(format!(
                    "refusing to overwrite source SQLite database or sidecar: {}",
                    out_path.display()
                ));
            }
            let opts = StoreOptions {
                read_only: true,
                skip_quick_check: true,
                ..Default::default()
            };
            let mut store = SessionStore::open_or_create(&db_path, opts, false)?;
            let count = store.export_to_jsonl(&out_path)?;
            eprintln!("Exported {count} lines to {}", out_path.display());
            Ok(0)
        }
        SessionCliCommand::Migrate {
            jsonl_path,
            out_path,
            sync_full,
            keep_backup,
        } => {
            if metis_session_store::is_sqlite_file(&jsonl_path) {
                return Err(format!(
                    "refusing to migrate SQLite file as JSONL: {}",
                    jsonl_path.display()
                ));
            }
            if paths_match_or_sidecar(&jsonl_path, &out_path) {
                return Err(format!(
                    "refusing to migrate source onto itself: {}",
                    out_path.display()
                ));
            }
            let sync = if sync_full {
                SyncMode::Full
            } else {
                SyncMode::Normal
            };
            let stats =
                SessionStore::migrate_jsonl_to_sqlite(&jsonl_path, &out_path, sync, keep_backup)?;
            if stats.import.skipped_lines > 0 {
                eprintln!(
                    "Warning: skipped {} unparseable JSONL line(s); source backup preserved",
                    stats.import.skipped_lines
                );
            }
            eprintln!(
                "Migrated {} entries: {} ({} bytes) -> {} ({} bytes), backup={}",
                stats.import.count,
                jsonl_path.display(),
                stats.source_bytes,
                out_path.display(),
                stats.target_bytes,
                stats.backup_preserved
            );
            Ok(0)
        }
    }
}

fn build_session_page_json(
    db_path: &Path,
    after_seq: Option<i64>,
    max_bytes: usize,
) -> Result<serde_json::Value, String> {
    use metis_session_store::{SessionStore, StoreOptions};

    let opts = StoreOptions {
        read_only: true,
        skip_quick_check: true,
        ..Default::default()
    };
    let mut store = SessionStore::open_or_create(db_path, opts, false)?;
    let max_seq = store.max_seq;
    if let Some(after) = after_seq {
        if after > max_seq {
            return Ok(serde_json::json!({
                "lines": [],
                "nextCursor": 0,
                "hasMore": false,
                "historyPruned": false,
                "reset": true,
            }));
        }
        let mut selected = Vec::new();
        let mut used = 0usize;
        let mut last_seq = after;
        let mut pruned = false;
        {
            let mut stmt = store
                .conn
                .prepare("SELECT seq, raw_len FROM entries WHERE seq > ?1 ORDER BY seq ASC")
                .map_err(|e| format!("prepare page fwd: {e}"))?;
            let rows = stmt
                .query_map([after], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
                .map_err(|e| format!("query page fwd: {e}"))?;
            for row in rows {
                let (seq, raw_len) = row.map_err(|e| format!("row page fwd: {e}"))?;
                let len = raw_len.max(0) as usize + 1;
                if len > max_bytes {
                    if selected.is_empty() {
                        pruned = true;
                        last_seq = seq;
                    }
                    break;
                }
                if !selected.is_empty() && used.saturating_add(len) > max_bytes {
                    break;
                }
                used = used.saturating_add(len);
                selected.push(seq);
                last_seq = seq;
            }
        }
        let mut lines = Vec::with_capacity(selected.len());
        for seq in selected {
            if let Some(raw) = store.read_entry_by_seq(seq, false)?
                && let Ok(text) = String::from_utf8(raw)
            {
                lines.push(text);
            }
        }
        return Ok(serde_json::json!({
            "lines": lines,
            "nextCursor": last_seq,
            "hasMore": last_seq < max_seq,
            "historyPruned": pruned,
            "reset": false,
        }));
    }

    let mut selected_rev = Vec::new();
    let mut used = 0usize;
    let mut pruned = false;
    let mut earliest_seq = max_seq.saturating_add(1);
    {
        let mut stmt = store
            .conn
            .prepare("SELECT seq, raw_len FROM entries ORDER BY seq DESC")
            .map_err(|e| format!("prepare page tail: {e}"))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| format!("query page tail: {e}"))?;
        for row in rows {
            let (seq, raw_len) = row.map_err(|e| format!("row page tail: {e}"))?;
            let len = raw_len.max(0) as usize + 1;
            if len > max_bytes || (!selected_rev.is_empty() && used.saturating_add(len) > max_bytes) {
                pruned = true;
                break;
            }
            used = used.saturating_add(len);
            selected_rev.push(seq);
            earliest_seq = seq;
        }
    }
    if earliest_seq > 1 && max_seq > 0 {
        pruned = true;
    }
    selected_rev.reverse();
    let mut lines = Vec::with_capacity(selected_rev.len());
    for seq in selected_rev {
        if let Some(raw) = store.read_entry_by_seq(seq, false)?
            && let Ok(text) = String::from_utf8(raw)
        {
            lines.push(text);
        }
    }
    Ok(serde_json::json!({
        "lines": lines,
        "nextCursor": max_seq,
        "hasMore": false,
        "historyPruned": pruned,
        "reset": false,
    }))
}

fn paths_match_or_sidecar(base: &Path, target: &Path) -> bool {
    let same = |a: &Path, b: &Path| {
        if a == b {
            return true;
        }
        matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(ca), Ok(cb)) if ca == cb
        )
    };
    if same(base, target) {
        return true;
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = base.as_os_str().to_os_string();
        s.push(suffix);
        if same(Path::new(&s), target) {
            return true;
        }
    }
    false
}

fn takes_separate_value(flag: &str) -> bool {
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
            | "--session"
            | "--session-id"
            | "--session-dir"
            | "--fork"
            | "--agent-dir"
            | "--cwd"
            | "--tools"
            | "--exclude-tools"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--prompt-template"
            | "--tui-mode"
    )
}

fn is_script_entry(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs" | "ts"))
}

fn is_windows_batch(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "cmd" | "bat"))
}

fn parent_join(dir: &Path, segments: &[&str]) -> Option<PathBuf> {
    let mut out = dir.parent()?.to_path_buf();
    for seg in segments {
        out.push(seg);
    }
    Some(out)
}

/// Resolve the Node interpreter strictly preferring `METIS_NODE_BIN`, then a release-sibling
/// `node` binary, and finally `"node"` only to run an already release-pinned script path.
pub fn resolve_node_binary(exe_dir: Option<&Path>, env: &impl EnvLookup) -> PathBuf {
    if let Some(explicit) = env.get(ENV_METIS_NODE_BIN)
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    if let Some(dir) = exe_dir {
        let name = if cfg!(windows) { "node.exe" } else { "node" };
        let direct = dir.join(name);
        if direct.is_file() {
            return direct;
        }
        if let Some(parent_node) = parent_join(dir, &[name])
            && parent_node.is_file()
        {
            return parent_node;
        }
    }
    PathBuf::from("node")
}

fn build_command_for_entry(entry: PathBuf, exe_dir: Option<&Path>, env: &impl EnvLookup) -> PairedCommand {
    if is_script_entry(&entry) {
        return PairedCommand {
            program: resolve_node_binary(exe_dir, env),
            prefix_args: vec![entry.into_os_string()],
        };
    }
    if cfg!(windows) && is_windows_batch(&entry) {
        return PairedCommand {
            program: PathBuf::from("cmd.exe"),
            prefix_args: vec![
                OsString::from("/D"),
                OsString::from("/S"),
                OsString::from("/C"),
                entry.into_os_string(),
            ],
        };
    }
    PairedCommand {
        program: entry,
        prefix_args: Vec::new(),
    }
}

fn resolve_paired_entry(
    exe_path: Option<&Path>,
    env: &impl EnvLookup,
    env_var: &'static str,
    build_candidates: impl FnOnce(&Path) -> Vec<PathBuf>,
    missing_err: impl FnOnce(Vec<PathBuf>) -> CliError,
) -> Result<PairedCommand, CliError> {
    let exe_dir = exe_path.and_then(Path::parent);
    if let Some(explicit) = env.get(env_var)
        && !explicit.trim().is_empty()
    {
        let path = PathBuf::from(explicit);
        if !path.is_file() {
            return Err(CliError::ExplicitPathNotFound { env_var, path });
        }
        return Ok(build_command_for_entry(path, exe_dir, env));
    }

    let mut searched = Vec::new();
    let Some(dir) = exe_dir else {
        return Err(missing_err(searched));
    };

    for cand in build_candidates(dir) {
        if cand.is_file() {
            return Ok(build_command_for_entry(cand, Some(dir), env));
        }
        searched.push(cand);
    }

    Err(missing_err(searched))
}

/// Resolve the paired Node Pi CLI strictly from `METIS_PI_CLI` or the same release directory
/// as `exe_path`. Never searches arbitrary `PATH` entries for `pi`.
pub fn resolve_paired_pi_cli(exe_path: Option<&Path>, env: &impl EnvLookup) -> Result<PairedCommand, CliError> {
    resolve_paired_entry(
        exe_path,
        env,
        ENV_METIS_PI_CLI,
        |dir| {
            // Prefer direct JS bundle over shell/`.cmd` wrappers so argv quoting and METIS_NODE_BIN stay exact.
            let mut candidates = Vec::new();
            if let Some(p) = parent_join(dir, &["@earendil-works", "pi-coding-agent", "dist", "bundle", "cli.js"]) {
                candidates.push(p);
            }
            candidates.push(dir.join("dist").join("bundle").join("cli.js"));
            if let Some(p) = parent_join(dir, &["dist", "bundle", "cli.js"]) {
                candidates.push(p);
            }
            if cfg!(windows) {
                candidates.push(dir.join("pi.exe"));
                candidates.push(dir.join("pi.cmd"));
            } else {
                candidates.push(dir.join("pi"));
            }
            candidates
        },
        |searched| CliError::MissingPairedPiCli { searched },
    )
}

pub fn resolve_paired_host_entry(
    exe_path: Option<&Path>,
    env: &impl EnvLookup,
) -> Result<PairedCommand, CliError> {
    resolve_paired_entry(
        exe_path,
        env,
        ENV_METIS_TUI_HOST_ENTRY,
        |dir| {
            let mut candidates = vec![
                dir.join("metis-tui-host.mjs"),
                dir.join("metis-tui-host.js"),
                dir.join("tui-host").join("entry.mjs"),
                dir.join("tui-host").join("entry.js"),
            ];
            if let Some(p) = parent_join(dir, &["tui-host", "entry.mjs"]) {
                candidates.push(p);
            }
            if let Some(p) = parent_join(dir, &["tui-host", "entry.js"]) {
                candidates.push(p);
            }
            if let Some(p) =
                parent_join(dir, &["@earendil-works", "pi-coding-agent", "dist", "bundle", "native-host.js"])
            {
                candidates.push(p);
            }
            candidates
        },
        |searched| CliError::MissingPairedHostEntry { searched },
    )
}

pub fn exit_dump_enabled(env: &impl EnvLookup) -> bool {
    env.get(ENV_METIS_EXIT_DUMP)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

pub fn format_metis_version(metis_version: &str, pi_version: &str) -> String {
    format!("metis {metis_version} (pi {pi_version})")
}

pub fn run_version(paired: &PairedCommand) -> Result<i32, CliError> {
    let output = Command::new(&paired.program)
        .args(&paired.prefix_args)
        .arg("--version")
        .output()
        .map_err(|source| CliError::ExecFailed {
            program: paired.program.clone(),
            source,
        })?;
    if !output.status.success() {
        let _ = io::stderr().write_all(&output.stderr);
        return Ok(output.status.code().unwrap_or(1));
    }
    let pi_version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if pi_version.is_empty() {
        let _ = io::stderr().write_all(&output.stderr);
        return Ok(1);
    }
    println!("{}", format_metis_version(env!("CARGO_PKG_VERSION"), &pi_version));
    Ok(0)
}

/// Execute non-interactive passthrough to the paired Node Pi CLI.
///
/// On Unix, replaces the current process via `exec` (zero wrapper overhead).
/// On Windows, spawns a child process, waits for completion, and returns its exit code.
pub fn exec_passthrough(paired: &PairedCommand, user_args: &[OsString]) -> Result<i32, CliError> {
    let mut cmd = Command::new(&paired.program);
    cmd.args(&paired.prefix_args).args(user_args);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(CliError::ExecFailed {
            program: paired.program.clone(),
            source: err,
        })
    }

    #[cfg(not(unix))]
    {
        let status = cmd.status().map_err(|source| CliError::ExecFailed {
            program: paired.program.clone(),
            source,
        })?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MapEnv(HashMap<String, String>);

    impl EnvLookup for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    fn os_vec(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn routing_matrix_detects_all_non_interactive_triggers() {
        let cases: &[(&[&str], bool, bool, PassthroughReason)] = &[
            (&["-p", "hi"], true, true, PassthroughReason::PrintFlag),
            (&["--print", "hi"], true, true, PassthroughReason::PrintFlag),
            (&["--mode", "rpc"], true, true, PassthroughReason::ModeFlag),
            (&["--mode", "json"], true, true, PassthroughReason::ModeFlag),
            (&["--mode=RPC"], true, true, PassthroughReason::ModeFlag),
            (&["--mode=json"], true, true, PassthroughReason::ModeFlag),
            (&["auth", "login"], true, true, PassthroughReason::Subcommand),
            (&["install", "pkg"], true, true, PassthroughReason::Subcommand),
            (&["remove", "pkg"], true, true, PassthroughReason::Subcommand),
            (&["uninstall", "pkg"], true, true, PassthroughReason::Subcommand),
            (&["update"], true, true, PassthroughReason::Subcommand),
            (&["list"], true, true, PassthroughReason::Subcommand),
            (&["mcp", "list"], true, true, PassthroughReason::Subcommand),
            (&["config"], true, true, PassthroughReason::Subcommand),
            (&["--agent-dir", "/tmp/a", "auth"], true, true, PassthroughReason::Subcommand),
            (&["-h"], true, true, PassthroughReason::InfoFlag),
            (&["--help"], true, true, PassthroughReason::InfoFlag),
            (&["--list-models"], true, true, PassthroughReason::InfoFlag),
            (&["--export", "out.html"], true, true, PassthroughReason::ExportFlag),
            (&["--export=out.html"], true, true, PassthroughReason::ExportFlag),
            (&[], false, true, PassthroughReason::NonTty),
            (&[], true, false, PassthroughReason::NonTty),
            (&["hello"], false, false, PassthroughReason::NonTty),
        ];

        for (argv, in_tty, out_tty, expected) in cases {
            let args = os_vec(argv);
            match classify_cli_args(&args, *in_tty, *out_tty) {
                CliRoute::NonInteractive { reason, args: got } => {
                    assert_eq!(reason, *expected, "case {argv:?} tty=({in_tty},{out_tty})");
                    assert_eq!(got, args);
                }
                other => panic!("expected NonInteractive for {argv:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn routing_matrix_preserves_interactive_prompts_flags_and_double_dash() {
        let interactive_cases: &[&[&str]] = &[
            &[],
            &["--agent-dir", "/tmp/agent", "--offline", "--custom-ext-flag"],
            &["--model", "list", "--session", "auth"],
            &["explain", "config", "and", "list"],
            &["@README.md", "summarize", "auth"],
            &["--", "-p", "--help", "auth"],
        ];

        for argv in interactive_cases {
            let args = os_vec(argv);
            assert_eq!(
                classify_cli_args(&args, true, true),
                CliRoute::Interactive {
                    passthrough_args: args.clone(),
                },
                "case {argv:?}"
            );
        }
    }

    #[test]
    fn paired_pi_cli_resolves_from_release_dir_and_never_searches_path() {
        let dir = unique_temp_dir("metis-cli-test");
        let bin_dir = dir.join("node_modules").join(".bin");
        let bundle_dir = dir
            .join("node_modules")
            .join("@earendil-works")
            .join("pi-coding-agent")
            .join("dist")
            .join("bundle");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&bundle_dir).unwrap();
        let exe_path = bin_dir.join("metis");
        let empty_env = MapEnv(HashMap::new());

        let err = resolve_paired_pi_cli(Some(&exe_path), &empty_env).expect_err("must fail closed");
        assert!(matches!(err, CliError::MissingPairedPiCli { .. }));

        let cli_js = bundle_dir.join("cli.js");
        fs::write(&cli_js, "console.log('ok');\n").unwrap();
        let resolved = resolve_paired_pi_cli(Some(&exe_path), &empty_env).expect("resolve cli.js");
        assert_eq!(resolved.program, PathBuf::from("node"));
        assert_eq!(resolved.prefix_args, vec![cli_js.into_os_string()]);

        let override_js = dir.join("custom-pi.mjs");
        fs::write(&override_js, "export {};\n").unwrap();
        let mut map = HashMap::new();
        map.insert(ENV_METIS_PI_CLI.to_string(), override_js.display().to_string());
        let env = MapEnv(map);
        let overridden = resolve_paired_pi_cli(Some(&exe_path), &env).expect("resolve override");
        assert_eq!(overridden.prefix_args, vec![override_js.into_os_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn paired_host_entry_resolves_release_sibling_and_fails_closed_when_missing() {
        let dir = unique_temp_dir("metis-host-entry-test");
        let bin_dir = dir.join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let exe_path = bin_dir.join(if cfg!(windows) { "metis.exe" } else { "metis" });
        let empty_env = MapEnv(HashMap::new());

        let err = resolve_paired_host_entry(Some(&exe_path), &empty_env).expect_err("must fail closed");
        assert!(matches!(err, CliError::MissingPairedHostEntry { .. }));

        let host_mjs = bin_dir.join("metis-tui-host.mjs");
        fs::write(&host_mjs, "export {};\n").unwrap();
        let resolved = resolve_paired_host_entry(Some(&exe_path), &empty_env).expect("resolve sibling host");
        assert_eq!(resolved.program, PathBuf::from("node"));
        assert_eq!(resolved.prefix_args, vec![host_mjs.into_os_string()]);

        let mut missing_map = HashMap::new();
        missing_map.insert(
            ENV_METIS_TUI_HOST_ENTRY.to_string(),
            dir.join("does-not-exist.mjs").display().to_string(),
        );
        let missing_err = resolve_paired_host_entry(Some(&exe_path), &MapEnv(missing_map))
            .expect_err("explicit missing env must fail");
        assert!(matches!(missing_err, CliError::ExplicitPathNotFound { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_flag_routes_to_combined_version_formatter() {
        for (argv, in_tty, out_tty) in [
            (&["-v"][..], true, true),
            (&["--version"][..], true, true),
            (&["--version"][..], false, false),
            (&["--agent-dir", "/tmp/a", "--version"][..], true, true),
        ] {
            assert_eq!(classify_cli_args(&os_vec(argv), in_tty, out_tty), CliRoute::Version);
        }
        assert_eq!(format_metis_version("0.25.0", "1.11.0"), "metis 0.25.0 (pi 1.11.0)");
    }

    #[test]
    fn session_subcommands_route_and_roundtrip_jsonl_losslessly() {
        let dir = unique_temp_dir("metis-session-cli-test");
        let src = dir.join("sess.jsonl");
        let db = dir.join("sess.db");
        let exported = dir.join("exported.jsonl");
        let sample = concat!(
            r#"{"type":"session","version":3,"id":"cli-1","timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp/ws"}"#,
            "\n",
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-01T00:00:01.000Z","message":{"role":"user","content":"hello"}}"#,
            "\n",
            r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-01T00:00:02.000Z","#,
            r#""message":{"role":"assistant","content":[{"type":"text","text":"world"}]}}"#,
            "\n"
        );
        fs::write(&src, sample).unwrap();

        let mig_route = classify_cli_args(
            &os_vec(&["session", "migrate", src.to_str().unwrap(), "--output", db.to_str().unwrap()]),
            false,
            false,
        );
        match mig_route {
            CliRoute::Session(cmd) => assert_eq!(run_session_cli(cmd).unwrap(), 0),
            other => panic!("expected Session route, got {other:?}"),
        }
        assert!(src.exists());
        assert!(db.exists());

        let exp_route = classify_cli_args(
            &os_vec(&["session", "export", db.to_str().unwrap(), exported.to_str().unwrap()]),
            false,
            false,
        );
        match exp_route {
            CliRoute::Session(cmd) => assert_eq!(run_session_cli(cmd).unwrap(), 0),
            other => panic!("expected Session export route, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&exported).unwrap(), sample);

        let dump_route = classify_cli_args(
            &os_vec(&["session", "dump", db.to_str().unwrap()]),
            false,
            false,
        );
        assert!(matches!(dump_route, CliRoute::Session(SessionCliCommand::Dump { .. })));

        assert_eq!(
            classify_cli_args(&os_vec(&["session", "page"]), false, false),
            CliRoute::Session(SessionCliCommand::Help)
        );
        assert!(run_session_cli(SessionCliCommand::Export {
            db_path: db.clone(),
            out_path: db.clone(),
        })
        .is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_page_handles_tail_forward_reset_and_oversized_entries() {
        use metis_session_store::{SessionStore, SyncMode};

        let dir = unique_temp_dir("metis-session-page-test");
        let db = dir.join("paged.db");
        {
            let mut store = SessionStore::create_new(&db, SyncMode::Normal).unwrap();
            let hdr = concat!(
                r#"{"type":"session","version":3,"id":"pg-1","#,
                r#""timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp"}"#
            );
            store.set_header(hdr.as_bytes()).unwrap();
            let big = "x".repeat(2048);
            let lines = [
                concat!(
                    r#"{"type":"message","id":"e1","parentId":null,"#,
                    r#""timestamp":"2026-12-01T00:00:01.000Z","message":{"role":"user","content":"one"}}"#
                )
                .to_string(),
                format!(
                    concat!(
                        r#"{{"type":"message","id":"e2","parentId":"e1","#,
                        r#""timestamp":"2026-12-01T00:00:02.000Z","message":{{"role":"assistant","content":"{big}"}}}}"#
                    ),
                    big = big
                ),
                concat!(
                    r#"{"type":"message","id":"e3","parentId":"e2","#,
                    r#""timestamp":"2026-12-01T00:00:03.000Z","message":{"role":"user","content":"three"}}"#
                )
                .to_string(),
            ];
            for l in &lines {
                store.append_raw_line(l.as_bytes()).unwrap();
            }
            store.checkpoint("TRUNCATE").unwrap();
        }

        let tail = build_session_page_json(&db, None, 1024).unwrap();
        assert_eq!(tail["lines"].as_array().unwrap().len(), 1);
        assert!(tail["lines"][0].as_str().unwrap().contains("\"e3\""));
        assert_eq!(tail["nextCursor"], 3);
        assert_eq!(tail["historyPruned"], true);
        assert_eq!(tail["reset"], false);

        let fwd1 = build_session_page_json(&db, Some(0), 1024).unwrap();
        assert_eq!(fwd1["lines"].as_array().unwrap().len(), 1);
        assert_eq!(fwd1["nextCursor"], 1);
        assert_eq!(fwd1["hasMore"], true);

        let fwd2 = build_session_page_json(&db, Some(1), 1024).unwrap();
        assert_eq!(fwd2["lines"].as_array().unwrap().len(), 0);
        assert_eq!(fwd2["nextCursor"], 2);
        assert_eq!(fwd2["historyPruned"], true);
        assert_eq!(fwd2["hasMore"], true);

        let fwd3 = build_session_page_json(&db, Some(2), 1024).unwrap();
        assert_eq!(fwd3["lines"].as_array().unwrap().len(), 1);
        assert_eq!(fwd3["nextCursor"], 3);
        assert_eq!(fwd3["hasMore"], false);

        let reset = build_session_page_json(&db, Some(99), 1024).unwrap();
        assert_eq!(reset["reset"], true);
        assert_eq!(reset["nextCursor"], 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
