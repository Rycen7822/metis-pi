use std::ffi::OsString;
use std::process::ExitCode;

use metis_tui_app::app::run_tui;
use metis_tui_app::cli::{
    CliRoute, classify_cli_args, exec_passthrough, resolve_paired_host_entry,
    resolve_paired_pi_cli, run_session_cli, run_version, stdio_tty_state,
};
use metis_tui_tty::writer::{ProcessEnv, take_program_resume_token_from_process_env};

fn main() -> ExitCode {
    // SAFETY: Runs at the very start of `main` while single-threaded, before spawning any threads
    // or child processes, so stripping `OSC7577_TOKEN` from the process env is data-race-free.
    let _private_resume_token = unsafe { take_program_resume_token_from_process_env() };

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (stdin_is_tty, stdout_is_tty) = stdio_tty_state();
    let exe_path = std::env::current_exe().ok();
    let env = ProcessEnv;

    match classify_cli_args(&args, stdin_is_tty, stdout_is_tty) {
        CliRoute::Version => {
            let paired = match resolve_paired_pi_cli(exe_path.as_deref(), &env) {
                Ok(cmd) => cmd,
                Err(err) => {
                    eprintln!("metis: {err}");
                    return ExitCode::from(1);
                }
            };
            match run_version(&paired) {
                Ok(code) => ExitCode::from((code & 0xff) as u8),
                Err(err) => {
                    eprintln!("metis: {err}");
                    ExitCode::from(1)
                }
            }
        }
        CliRoute::Session(cmd) => match run_session_cli(cmd) {
            Ok(code) => ExitCode::from((code & 0xff) as u8),
            Err(err) => {
                eprintln!("metis session: {err}");
                ExitCode::from(1)
            }
        },
        CliRoute::NonInteractive { args, .. } => {
            let paired = match resolve_paired_pi_cli(exe_path.as_deref(), &env) {
                Ok(cmd) => cmd,
                Err(err) => {
                    eprintln!("metis: {err}");
                    return ExitCode::from(1);
                }
            };
            match exec_passthrough(&paired, &args) {
                Ok(code) => ExitCode::from((code & 0xff) as u8),
                Err(err) => {
                    eprintln!("metis: {err}");
                    ExitCode::from(1)
                }
            }
        }
        CliRoute::Interactive { passthrough_args } => {
            let host_cmd = match resolve_paired_host_entry(exe_path.as_deref(), &env) {
                Ok(cmd) => cmd,
                Err(err) => {
                    eprintln!("metis: {err}");
                    return ExitCode::from(1);
                }
            };
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    eprintln!("metis: failed to initialize async runtime: {err}");
                    return ExitCode::from(1);
                }
            };
            match runtime.block_on(run_tui(host_cmd, passthrough_args)) {
                Ok(code) => ExitCode::from((code & 0xff) as u8),
                Err(err) => {
                    eprintln!("metis: {err}");
                    ExitCode::from(1)
                }
            }
        }
    }
}
