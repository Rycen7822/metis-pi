mod config;
mod guard;
mod ipc;
mod pi_host;
mod process;
mod schema;
#[cfg(windows)]
mod win_os;

use std::path::PathBuf;
use std::process::ExitCode;

use crate::config::{compute_runtime_revision, package_dir_from_backend_main};
use crate::ipc::DaemonLauncher;
use crate::pi_host::{PiHostConfig, serve_pi};
use crate::process::resolve_path;

enum CommandMode {
    WorkerGuard {
        spec_path: PathBuf,
    },
    PiHost {
        home: PathBuf,
        runtime_revision: Option<String>,
        python: String,
        backend_main: Option<PathBuf>,
    },
}

fn parse_args() -> Result<CommandMode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Err(concat!(
            "Usage: metis_subagent_bridge worker-guard <spec_path> | ",
            "--home <home> [--runtime-revision <rev>] [--python <py>] [--backend-main <main.py>] pi-host"
        )
        .to_string());
    }

    if args[0] == "worker-guard" {
        if args.len() != 2 {
            return Err("Usage: metis_subagent_bridge worker-guard <spec_path>".to_string());
        }
        return Ok(CommandMode::WorkerGuard {
            spec_path: PathBuf::from(&args[1]),
        });
    }

    let mut home: Option<PathBuf> = None;
    let mut runtime_revision: Option<String> = None;
    let mut python: String = "python3".to_string();
    let mut backend_main: Option<PathBuf> = None;
    let mut saw_pi_host = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "pi-host" => {
                saw_pi_host = true;
                i += 1;
            }
            "--home" => {
                let val = args.get(i + 1).ok_or("--home requires a value")?;
                home = Some(PathBuf::from(val));
                i += 2;
            }
            "--runtime-revision" => {
                let val = args.get(i + 1).ok_or("--runtime-revision requires a value")?;
                runtime_revision = Some(val.clone());
                i += 2;
            }
            "--python" => {
                let val = args.get(i + 1).ok_or("--python requires a value")?;
                python = val.clone();
                i += 2;
            }
            "--backend-main" => {
                let val = args.get(i + 1).ok_or("--backend-main requires a value")?;
                backend_main = Some(PathBuf::from(val));
                i += 2;
            }
            other => {
                return Err(format!("Unknown argument: {other}"));
            }
        }
    }

    if !saw_pi_host {
        return Err("Expected subcommand 'worker-guard' or 'pi-host'".to_string());
    }
    let home = home.ok_or("--home is required for pi-host")?;
    Ok(CommandMode::PiHost {
        home,
        runtime_revision,
        python,
        backend_main,
    })
}

fn main() -> ExitCode {
    let mode = match parse_args() {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("metis-subagent bridge: {msg}");
            return ExitCode::from(2);
        }
    };

    match mode {
        CommandMode::WorkerGuard { spec_path } => {
            // Single-threaded synchronous execution: no Tokio runtime threads, so
            // /proc/<pid>/task/<pid>/children sees every adopted child deterministically.
            match guard::run_worker_guard(&spec_path) {
                Ok(code) => ExitCode::from((code & 0xff) as u8),
                Err(msg) => {
                    eprintln!("metis-subagent worker guard: {msg}");
                    ExitCode::from(75)
                }
            }
        }
        CommandMode::PiHost {
            home,
            runtime_revision,
            python,
            backend_main,
        } => {
            let resolved_home = match resolve_path(&home) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("metis-subagent bridge: cannot resolve --home: {e}");
                    return ExitCode::from(1);
                }
            };
            let resolved_main = backend_main
                .as_deref()
                .map(|p| resolve_path(p).unwrap_or_else(|_| p.to_path_buf()));
            let package_dir = resolved_main
                .as_deref()
                .and_then(package_dir_from_backend_main);
            let rev = match runtime_revision {
                Some(r) if !r.is_empty() => r,
                _ => match resolved_main.as_deref() {
                    Some(main_py) => match compute_runtime_revision(main_py) {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("metis-subagent bridge: cannot compute runtime revision: {e}");
                            return ExitCode::from(1);
                        }
                    },
                    None => {
                        eprintln!("metis-subagent bridge: --runtime-revision or --backend-main is required");
                        return ExitCode::from(2);
                    }
                },
            };

            let cfg = PiHostConfig {
                home: resolved_home,
                runtime_revision: rev,
                launcher: DaemonLauncher {
                    python,
                    backend_main: resolved_main,
                    package_dir,
                },
            };

            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("metis-subagent bridge: cannot start async runtime: {e}");
                    return ExitCode::from(1);
                }
            };

            let local = tokio::task::LocalSet::new();
            match local.block_on(&rt, serve_pi(cfg)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("metis-subagent bridge: {e}");
                    ExitCode::from(1)
                }
            }
        }
    }
}
