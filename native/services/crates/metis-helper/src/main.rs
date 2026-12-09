mod condense_blob;
mod git_changes;
mod git_exec;
mod ipc;

use metis_helper::{bash_parse, bpe, result_hash, write_diff};

use std::env;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

use crate::bash_parse::BashParser;
use crate::bpe::{BpeService, TokenCompareRequest, TokenCountRequest};
use crate::git_changes::{GitChangesCache, GitChangesRequest, GitChangesResult};
use crate::git_exec::{ActiveChildren, GitExecRequest, run_git_exec};

const MAX_CONCURRENT_GIT_JOBS: usize = 16;
const DEFAULT_IPC_IDLE_MS: u64 = 60_000;

#[derive(Deserialize)]
struct RpcHeader<'a> {
    id: Value,
    op: &'a str,
}

#[derive(Serialize)]
struct RpcResponse<T: Serialize = Value> {
    id: Value,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
}

impl<T: Serialize> RpcResponse<T> {
    fn ok(id: Value, result: T) -> Self {
        Self { id, ok: true, result: Some(result), error: None, code: None }
    }
}

impl RpcResponse<Value> {
    fn err(id: Value, error: impl Into<String>) -> Self {
        Self { id, ok: false, result: None, error: Some(error.into()), code: None }
    }

    fn err_code(id: Value, error: impl Into<String>, code: impl Into<String>) -> Self {
        Self { id, ok: false, result: None, error: Some(error.into()), code: Some(code.into()) }
    }
}

#[derive(Deserialize)]
struct ParseBashRequest {
    script: String,
}

#[derive(Deserialize)]
struct TokenCountCliInput {
    texts: Vec<String>,
    #[serde(default)]
    stop_after: Option<f64>,
    #[serde(default)]
    max_bpe_run: Option<usize>,
}

pub struct JobLimiter {
    limit: usize,
    active: Mutex<usize>,
    cv: Condvar,
}

impl JobLimiter {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            active: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        while *guard >= self.limit {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        *guard += 1;
    }

    fn try_acquire(self: &Arc<Self>) -> Option<GitJobPermit> {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if *guard >= self.limit {
            return None;
        }
        *guard += 1;
        Some(GitJobPermit(Arc::clone(self)))
    }

    fn release(&self) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_sub(1);
        self.cv.notify_one();
    }
}

struct GitJobPermit(Arc<JobLimiter>);

impl Drop for GitJobPermit {
    fn drop(&mut self) {
        self.0.release();
    }
}

// Footer clients own their connection, not the whole daemon. Never share their
// cached paths or cancellation across streams, even for the same repository.
#[derive(Default)]
struct FooterJobs {
    cache: Arc<Mutex<GitChangesCache>>,
    cancelled: Arc<AtomicBool>,
    jobs: Vec<thread::JoinHandle<()>>,
}

impl FooterJobs {
    fn submit(&mut self, params: GitChangesRequest, permit: GitJobPermit, respond: impl FnOnce(GitChangesResult) + Send + 'static) {
        self.jobs.retain(|job| !job.is_finished());
        let cache = Arc::clone(&self.cache);
        let cancelled = Arc::clone(&self.cancelled);
        self.jobs.push(thread::spawn(move || {
            let result = match cache.try_lock() {
                Ok(mut cache) => cache.sample(params, &cancelled),
                Err(_) => GitChangesResult::Error,
            };
            drop(permit);
            if !cancelled.load(Ordering::Relaxed) {
                respond(result);
            }
        }));
    }

    fn stop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        for job in self.jobs.drain(..) {
            let _ = job.join();
        }
    }
}

impl Drop for FooterJobs {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct HelperRuntime {
    pub bpe: BpeService,
    pub bash_parser: Mutex<Option<BashParser>>,
    pub active_children: Arc<ActiveChildren>,
    pub git_limiter: Arc<JobLimiter>,
}

impl HelperRuntime {
    fn new() -> Self {
        Self {
            bpe: BpeService::new(),
            bash_parser: Mutex::new(None),
            active_children: Arc::new(ActiveChildren::default()),
            git_limiter: Arc::new(JobLimiter::new(MAX_CONCURRENT_GIT_JOBS)),
        }
    }
}

fn write_response<W: Write, T: Serialize>(writer: &Arc<Mutex<BufWriter<W>>>, resp: &RpcResponse<T>) -> bool {
    let Ok(mut out) = writer.lock() else {
        return false;
    };
    if serde_json::to_writer(&mut *out, resp).is_err() {
        return false;
    }
    if out.write_all(b"\n").is_err() {
        return false;
    }
    out.flush().is_ok()
}

fn write_json_stdout<T: Serialize>(value: &T) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn respond_json_op<Req, Res, W>(
    writer: &Arc<Mutex<BufWriter<W>>>,
    id: Value,
    op: &str,
    raw: &str,
    handler: impl FnOnce(Req) -> Result<Res>,
) -> bool
where
    Req: serde::de::DeserializeOwned,
    Res: Serialize,
    W: Write,
{
    match serde_json::from_str::<Req>(raw) {
        Ok(params) => match handler(params) {
            Ok(result) => write_response(writer, &RpcResponse::ok(id, result)),
            Err(err) => write_response(writer, &RpcResponse::err(id, err.to_string())),
        },
        Err(err) => write_response(writer, &RpcResponse::err(id, format!("invalid {op} params: {err}"))),
    }
}

fn run_parse_bash_cli() -> Result<()> {
    let mut script = String::new();
    io::stdin()
        .read_to_string(&mut script)
        .context("failed to read bash script from stdin")?;
    let mut parser = BashParser::new()?;
    write_json_stdout(&parser.parse_plain_commands(&script))
}

fn run_token_count_cli(encoder_path: String) -> Result<()> {
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .context("failed to read token_count JSON from stdin")?;
    let req: TokenCountCliInput =
        serde_json::from_str(&input).context("invalid token_count JSON on stdin")?;
    let resp = BpeService::new().token_count(TokenCountRequest {
        encoder_path,
        texts: req.texts,
        stop_after: req.stop_after,
        max_bpe_run: req.max_bpe_run,
    })?;
    write_json_stdout(&resp)
}

pub fn serve_ndjson_stream<R: BufRead, W: Write + Send + 'static>(
    mut reader: R,
    writer: Arc<Mutex<BufWriter<W>>>,
    runtime: Arc<HelperRuntime>,
    kill_children_on_shutdown: bool,
    on_activity: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<()> {
    let mut line = String::new();
    let mut footer_jobs = FooterJobs::default();
    loop {
        line.clear();
        let read = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(_) => break,
        };
        if read == 0 {
            break;
        }
        if let Some(ref touch) = on_activity {
            touch();
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: RpcHeader<'_> = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(err) => {
                let _ = write_response(
                    &writer,
                    &RpcResponse::err(Value::Null, format!("invalid request JSON: {err}")),
                );
                continue;
            }
        };

        match req.op {
            "ping" => {
                if !write_response(
                    &writer,
                    &RpcResponse::ok(req.id, json!({ "ok": true, "pid": std::process::id() })),
                ) {
                    break;
                }
            }
            "shutdown" => {
                footer_jobs.stop();
                if kill_children_on_shutdown {
                    runtime.active_children.kill_all();
                }
                let _ = write_response(&writer, &RpcResponse::ok(req.id, Value::Null));
                break;
            }
            "token_compare" => {
                if !respond_json_op::<TokenCompareRequest, _, _>(&writer, req.id, "token_compare", trimmed, |p| {
                    runtime.bpe.token_compare(p)
                }) {
                    break;
                }
            }
            "token_count" => {
                if !respond_json_op::<TokenCountRequest, _, _>(&writer, req.id, "token_count", trimmed, |p| {
                    runtime.bpe.token_count(p)
                }) {
                    break;
                }
            }
            "parse_bash" => {
                #[derive(Serialize)]
                struct BashResp {
                    commands: Option<Vec<Vec<String>>>,
                }
                let ok = respond_json_op::<ParseBashRequest, _, _>(&writer, req.id, "parse_bash", trimmed, |params| {
                    let mut guard = runtime.bash_parser.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.is_none() {
                        *guard = Some(BashParser::new()?);
                    }
                    Ok(BashResp {
                        commands: guard.as_mut().expect("parser initialized").parse_plain_commands(&params.script),
                    })
                });
                if !ok {
                    break;
                }
            }
            "git_exec" => {
                let params = match serde_json::from_str::<GitExecRequest>(trimmed) {
                    Ok(params) => params,
                    Err(err) => {
                        if !write_response(
                            &writer,
                            &RpcResponse::err(req.id, format!("invalid git_exec params: {err}")),
                        ) {
                            break;
                        }
                        continue;
                    }
                };
                let writer_clone = Arc::clone(&writer);
                let active_clone = Arc::clone(&runtime.active_children);
                let limiter_clone = Arc::clone(&runtime.git_limiter);
                let on_act_clone = on_activity.clone();
                let req_id = req.id;
                limiter_clone.acquire();
                thread::spawn(move || {
                    let result = run_git_exec(params, &active_clone);
                    limiter_clone.release();
                    if let Some(ref touch) = on_act_clone {
                        touch();
                    }
                    let resp = RpcResponse::ok(req_id, result);
                    let _ = write_response(&writer_clone, &resp);
                });
            }
            "git_changes" => {
                let params = match serde_json::from_str::<GitChangesRequest>(trimmed) {
                    Ok(params) => params,
                    Err(err) => {
                        if !write_response(&writer, &RpcResponse::err(req.id, format!("invalid git_changes params: {err}"))) {
                            break;
                        }
                        continue;
                    }
                };
                if let Some(permit) = runtime.git_limiter.try_acquire() {
                    let writer = Arc::clone(&writer);
                    footer_jobs.submit(params, permit, move |result| {
                        let resp = RpcResponse::ok(req.id, result);
                        let _ = write_response(&writer, &resp);
                    });
                } else if !write_response(
                    &writer,
                    &RpcResponse::ok(req.id, json!({ "kind": "error" })),
                ) {
                    break;
                }
            }
            other => {
                let ok = if let Some(res) = write_diff::dispatch_op_raw(other, trimmed) {
                    match res {
                        Ok(result) => write_response::<_, Box<RawValue>>(&writer, &RpcResponse::ok(req.id, result)),
                        Err(err) => write_response(&writer, &RpcResponse::err(req.id, err)),
                    }
                } else {
                    match condense_blob::dispatch_op_raw(other, trimmed) {
                        Some(Ok(result)) => write_response::<_, Box<RawValue>>(&writer, &RpcResponse::ok(req.id, result)),
                        Some(Err(err)) => match err.code {
                            Some(code) => write_response(&writer, &RpcResponse::err_code(req.id, err.message, code)),
                            None => write_response(&writer, &RpcResponse::err(req.id, err.message)),
                        },
                        None => write_response(
                            &writer,
                            &RpcResponse::err_code(req.id, format!("unknown op: {other}"), "UNSUPPORTED_OP"),
                        ),
                    }
                };
                if !ok {
                    break;
                }
            }
        }
        if line.capacity() > 64 * 1024 {
            line = String::new();
        }
    }

    if kill_children_on_shutdown {
        runtime.active_children.kill_all();
    }
    Ok(())
}

fn run_ndjson_server() -> Result<()> {
    let stdin = io::stdin();
    let reader = BufReader::new(stdin.lock());
    let writer = Arc::new(Mutex::new(BufWriter::new(io::stdout())));
    let runtime = Arc::new(HelperRuntime::new());
    serve_ndjson_stream(reader, writer, runtime, true, None)
}

fn run_ipc_cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let endpoint = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("--listen requires <endpoint>"))?;
    let mut idle_ms = DEFAULT_IPC_IDLE_MS;
    let mut notify_ready = false;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--idle-ms" => {
                let val = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--idle-ms requires a number"))?;
                idle_ms = val.parse::<u64>().context("invalid --idle-ms")?;
            }
            "--notify-ready" => {
                notify_ready = true;
            }
            other => anyhow::bail!("unknown --listen flag: {other}"),
        }
    }
    let runtime = Arc::new(HelperRuntime::new());
    ipc::run_ipc_daemon(&endpoint, idle_ms, notify_ready, runtime)
}

fn main() {
    let mut args = env::args().skip(1);
    let outcome = match args.next().as_deref() {
        Some("--parse-bash") => run_parse_bash_cli(),
        Some("--token-count") => match args.next() {
            Some(encoder_path) => run_token_count_cli(encoder_path),
            None => Err(anyhow::anyhow!("--token-count requires <encoder_path>")),
        },
        Some("--listen") => run_ipc_cli(args),
        None => run_ndjson_server(),
        Some(flag) => Err(anyhow::anyhow!("unknown argument: {flag}")),
    };

    if let Err(err) = outcome {
        let _ = writeln!(io::stderr(), "metis_serve_ipc error: {err:#}");
        std::process::exit(1);
    }
}
