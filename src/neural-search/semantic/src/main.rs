mod chunk;
mod digest;
mod index;
mod lexical;
mod models;
mod paths;
mod ranking;
mod readiness;
mod request;
mod search;
mod service;
mod source;

use chunk::Chunk;
use clap::Parser;
use models::{ModelChoice, ModelKind};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

#[derive(Parser)]
#[command(
    version,
    about = "Search code and text with ripgrep and local CPU semantic models.",
    after_help = "Installation: --check-runtime loads and scores both prepared models without a corpus or service."
)]
struct Args {
    /// Store models, parsers and search indexes under this directory.
    #[arg(long, value_name = "DIR")]
    cache_dir: Option<PathBuf>,
    /// Use the same-user model service; at most three requests run at once.
    #[arg(long)]
    shared_service: bool,
    /// Service idle shutdown, measured after all running/queued work finishes.
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=86400))]
    idle_timeout_seconds: u64,
    /// Shared request deadline, including queue time.
    #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u64).range(1..=3600))]
    service_timeout_seconds: u64,
    /// Recompute and replace this corpus's search index before searching.
    #[arg(long, conflicts_with = "no_cache")]
    refresh_cache: bool,
    /// Download assets into a disposable cache and compute embeddings without reuse.
    #[arg(long, conflicts_with = "cache_dir")]
    fresh_assets: bool,
    query: String,
    #[arg(default_value = ".")]
    path: PathBuf,
    #[arg(short = 'n', default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
    count: u32,
    #[arg(long)]
    json: bool,
    /// Auto uses text embeddings for prose-only candidates, code embeddings otherwise.
    #[arg(long, value_enum, default_value_t = ModelChoice::Auto)]
    model: ModelChoice,
    /// Add ripgrep --json matches and context from a file, or - for stdin.
    #[arg(long, value_name = "FILE")]
    rg_json: Option<PathBuf>,
    /// Rank only ripgrep --json passages read from standard input.
    #[arg(long, conflicts_with = "rg_json")]
    stdin: bool,
    /// Search without reading or writing the search index.
    #[arg(long)]
    no_cache: bool,
    /// Include lexical, semantic and fused scores in JSON output.
    #[arg(long, requires = "json")]
    explain: bool,
    /// Opt in to the Metis host wire contract; unsupported versions fail closed.
    #[arg(long, requires = "json", value_parser = clap::value_parser!(u8).range(1..=1))]
    metis_protocol: Option<u8>,
}

fn run() -> Result<ExitCode> {
    if std::env::args().nth(1).as_deref() == Some("--check-runtime") {
        if std::env::args_os().count() != 2 {
            return Err("--check-runtime does not accept search arguments".into());
        }
        search::check_runtime()?;
        println!(
            "{}",
            serde_json::json!({
                "runtime_check": 1,
                "models": [ModelKind::Text.asset_name(), ModelKind::Code.asset_name()]
            })
        );
        return Ok(ExitCode::SUCCESS);
    }
    if std::env::args().nth(1).as_deref() == Some("--service-control") {
        service::control()?;
        return Ok(ExitCode::SUCCESS);
    }
    let args = Args::parse();
    if args.shared_service {
        let (stdout, stderr, exit) = service::client(&args)?;
        io::stdout().lock().write_all(stdout.as_bytes())?;
        io::stderr().lock().write_all(stderr.as_bytes())?;
        return Ok(ExitCode::from(exit));
    }
    let results = search::run(&args, None)?;
    write_results(
        &args,
        &results,
        &mut io::BufWriter::new(io::stdout().lock()),
    )?;
    Ok(ExitCode::from(result_exit(&args, &results)))
}

// An empty host response is successful; ordinary CLI keeps its no-match status.
fn result_exit(args: &Args, results: &[Chunk]) -> u8 {
    u8::from(results.is_empty() && args.metis_protocol.is_none())
}

fn write_results(args: &Args, results: &[Chunk], mut out: impl Write) -> Result<()> {
    if let Some(protocol) = args.metis_protocol {
        #[derive(Serialize)]
        struct HostOutput<'a> {
            protocol: u8,
            results: &'a [Chunk],
        }
        // Serialize borrowed records directly; do not duplicate the result text
        // into an intermediate JSON Value or a second complete output string.
        serde_json::to_writer(
            &mut out,
            &HostOutput {
                protocol,
                results: &results,
            },
        )?;
        writeln!(out)?;
    } else if args.json {
        writeln!(out, "{}", serde_json::to_string(&results)?)?;
    } else {
        for c in results {
            writeln!(
                out,
                "{}:{}-{}\n{}\n",
                c.path,
                c.start,
                c.end,
                c.content.trim_end()
            )?;
        }
    }
    out.flush()?;
    Ok(())
}

fn format_results(args: &Args, results: &[Chunk]) -> Result<String> {
    struct Bounded(Vec<u8>);
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self
                .0
                .len()
                .checked_add(bytes.len())
                .is_none_or(|n| n > 16 << 20)
            {
                return Err(io::Error::other(
                    "RAM_BUDGET: shared result exceeds16MiB; no partial output returned",
                ));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut out = Bounded(Vec::new());
    write_results(args, results, &mut out)?;
    Ok(String::from_utf8(out.0)?)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
            {
                return ExitCode::SUCCESS;
            }
            crate::request::diagnostic(format_args!("sgrep: {e}"));
            ExitCode::from(2)
        }
    }
}
