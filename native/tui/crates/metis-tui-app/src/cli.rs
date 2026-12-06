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
pub enum CliRoute {
    Version,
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
    mode.eq_ignore_ascii_case("rpc") || mode.eq_ignore_ascii_case("json")
}

fn is_passthrough_subcommand(token: &str) -> bool {
    matches!(
        token,
        "auth" | "install" | "remove" | "uninstall" | "update" | "list" | "mcp" | "config"
    )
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
        assert_eq!(format_metis_version("0.25.0", "1.8.0"), "metis 0.25.0 (pi 1.8.0)");
    }
}
