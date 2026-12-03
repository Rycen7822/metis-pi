mod bash_parse;
mod bpe;
mod condense_blob;
mod condense_engine;
mod git_changes;
mod git_exec;
mod ipc;
mod write_diff;

use std::env;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::bash_parse::BashParser;
use crate::bpe::{BpeService, TokenCompareRequest, TokenCountRequest};
use crate::condense_engine::{
    CondenseCloseSessionRequest, CondenseDedupLookupRequest, CondenseEngine,
    CondensePlanRewriteRequest, CondenseSummaryLookupRequest, CondenseSyncJsonlRequest,
    plan_rewrite,
};
use crate::git_changes::{GitChangesCache, GitChangesRequest, GitChangesResult};
use crate::git_exec::{ActiveChildren, GitExecRequest, run_git_exec};

const MAX_CONCURRENT_GIT_JOBS: usize = 16;
const DEFAULT_IPC_IDLE_MS: u64 = 60_000;

#[derive(Deserialize)]
struct RpcRequest {
    id: Value,
    op: String,
    #[serde(flatten)]
    payload: Value,
}

#[derive(Serialize)]
struct RpcResponse {
    id: Value,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
}

impl RpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self { id, ok: true, result: Some(result), error: None, code: None }
    }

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
    pub bpe: Mutex<BpeService>,
    pub bash_parser: Mutex<Option<BashParser>>,
    pub condense: Mutex<CondenseEngine>,
    pub active_children: Arc<ActiveChildren>,
    pub git_limiter: Arc<JobLimiter>,
}

impl HelperRuntime {
    fn new() -> Self {
        Self {
            bpe: Mutex::new(BpeService::new()),
            bash_parser: Mutex::new(None),
            condense: Mutex::new(CondenseEngine::new()),
            active_children: Arc::new(ActiveChildren::default()),
            git_limiter: Arc::new(JobLimiter::new(MAX_CONCURRENT_GIT_JOBS)),
        }
    }
}

fn write_response<W: Write>(writer: &Arc<Mutex<BufWriter<W>>>, resp: &RpcResponse) -> bool {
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

fn run_parse_bash_cli() -> Result<()> {
    let mut script = String::new();
    io::stdin()
        .read_to_string(&mut script)
        .context("failed to read bash script from stdin")?;
    let mut parser = BashParser::new()?;
    let commands = parser.parse_plain_commands(&script);
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    serde_json::to_writer(&mut out, &commands)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn run_token_count_cli(encoder_path: String) -> Result<()> {
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .context("failed to read token_count JSON from stdin")?;
    let req: TokenCountCliInput =
        serde_json::from_str(&input).context("invalid token_count JSON on stdin")?;
    let mut bpe = BpeService::new();
    let resp = bpe.token_count(TokenCountRequest {
        encoder_path,
        texts: req.texts,
        stop_after: req.stop_after,
        max_bpe_run: req.max_bpe_run,
    })?;
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    serde_json::to_writer(&mut out, &resp)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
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

        let req: RpcRequest = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(err) => {
                let _ = write_response(
                    &writer,
                    &RpcResponse::err(Value::Null, format!("invalid request JSON: {err}")),
                );
                continue;
            }
        };

        match req.op.as_str() {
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
                let resp = match serde_json::from_value::<TokenCompareRequest>(req.payload) {
                    Ok(params) => {
                        let mut bpe = runtime.bpe.lock().unwrap_or_else(|e| e.into_inner());
                        match bpe.token_compare(params) {
                            Ok(result) => RpcResponse::ok(req.id, serde_json::to_value(result)?),
                            Err(err) => RpcResponse::err(req.id, err.to_string()),
                        }
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid token_compare params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "token_count" => {
                let resp = match serde_json::from_value::<TokenCountRequest>(req.payload) {
                    Ok(params) => {
                        let mut bpe = runtime.bpe.lock().unwrap_or_else(|e| e.into_inner());
                        match bpe.token_count(params) {
                            Ok(result) => RpcResponse::ok(req.id, serde_json::to_value(result)?),
                            Err(err) => RpcResponse::err(req.id, err.to_string()),
                        }
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid token_count params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "parse_bash" => {
                let resp = match serde_json::from_value::<ParseBashRequest>(req.payload) {
                    Ok(params) => {
                        let mut guard = runtime.bash_parser.lock().unwrap_or_else(|e| e.into_inner());
                        let parser_res = match guard.as_mut() {
                            Some(p) => Ok(p),
                            None => match BashParser::new() {
                                Ok(p) => {
                                    *guard = Some(p);
                                    Ok(guard.as_mut().expect("parser initialized"))
                                }
                                Err(err) => Err(err),
                            },
                        };
                        match parser_res {
                            Ok(parser) => RpcResponse::ok(
                                req.id,
                                json!({ "commands": parser.parse_plain_commands(&params.script) }),
                            ),
                            Err(err) => RpcResponse::err(req.id, err.to_string()),
                        }
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid parse_bash params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "git_exec" => {
                let params = match serde_json::from_value::<GitExecRequest>(req.payload) {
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
                    let resp = RpcResponse::ok(req_id, serde_json::to_value(result).unwrap_or(Value::Null));
                    let _ = write_response(&writer_clone, &resp);
                });
            }
            "git_changes" => {
                let params = match serde_json::from_value::<GitChangesRequest>(req.payload) {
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
                        let resp = match serde_json::to_value(result) {
                            Ok(value) => RpcResponse::ok(req.id, value),
                            Err(err) => RpcResponse::err(req.id, err.to_string()),
                        };
                        let _ = write_response(&writer, &resp);
                    });
                } else if !write_response(&writer, &RpcResponse::ok(req.id, json!({ "kind": "error" }))) {
                    break;
                }
            }
            "condense_sync_jsonl" => {
                let resp = match serde_json::from_value::<CondenseSyncJsonlRequest>(req.payload) {
                    Ok(params) => {
                        let mut eng = runtime.condense.lock().unwrap_or_else(|e| e.into_inner());
                        match eng.sync_jsonl(params) {
                            Ok(result) => RpcResponse::ok(req.id, serde_json::to_value(result)?),
                            Err(err) => RpcResponse::err(req.id, err.to_string()),
                        }
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid condense_sync_jsonl params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "condense_summary_lookup" => {
                let resp = match serde_json::from_value::<CondenseSummaryLookupRequest>(req.payload) {
                    Ok(params) => {
                        let eng = runtime.condense.lock().unwrap_or_else(|e| e.into_inner());
                        match eng.summary_lookup(params) {
                            Ok(result) => RpcResponse::ok(req.id, result),
                            Err(err) => RpcResponse::err(req.id, err.to_string()),
                        }
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid condense_summary_lookup params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "condense_dedup_lookup" => {
                let resp = match serde_json::from_value::<CondenseDedupLookupRequest>(req.payload) {
                    Ok(params) => {
                        let eng = runtime.condense.lock().unwrap_or_else(|e| e.into_inner());
                        let matches = eng.dedup_lookup(params);
                        RpcResponse::ok(req.id, serde_json::to_value(matches)?)
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid condense_dedup_lookup params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "condense_plan_rewrite" => {
                let resp = match serde_json::from_value::<CondensePlanRewriteRequest>(req.payload) {
                    Ok(params) => {
                        let mut bpe = runtime.bpe.lock().unwrap_or_else(|e| e.into_inner());
                        match plan_rewrite(&mut bpe, params) {
                            Ok(result) => RpcResponse::ok(req.id, serde_json::to_value(result)?),
                            Err(err) => RpcResponse::err(req.id, err.to_string()),
                        }
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid condense_plan_rewrite params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "condense_close_session" => {
                let resp = match serde_json::from_value::<CondenseCloseSessionRequest>(req.payload) {
                    Ok(params) => {
                        let mut eng = runtime.condense.lock().unwrap_or_else(|e| e.into_inner());
                        RpcResponse::ok(req.id, json!({ "closed": eng.close_session(params) }))
                    }
                    Err(err) => RpcResponse::err(req.id, format!("invalid condense_close_session params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            other => {
                let resp = if let Some(res) = write_diff::dispatch_op(other, req.payload.clone()) {
                    match res {
                        Ok(result) => RpcResponse::ok(req.id, result),
                        Err(err) => RpcResponse::err(req.id, err),
                    }
                } else {
                    match condense_blob::dispatch_op(other, req.payload) {
                        Some(Ok(result)) => RpcResponse::ok(req.id, result),
                        Some(Err(err)) => match err.code {
                            Some(code) => RpcResponse::err_code(req.id, err.message, code),
                            None => RpcResponse::err(req.id, err.message),
                        },
                        None => RpcResponse::err_code(req.id, format!("unknown op: {other}"), "UNSUPPORTED_OP"),
                    }
                };
                if !write_response(&writer, &resp) {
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
        .ok_or_else(|| anyhow::anyhow!("--serve-ipc requires <endpoint>"))?;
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
            other => anyhow::bail!("unknown --serve-ipc flag: {other}"),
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
        Some("--serve-ipc") => run_ipc_cli(args),
        None => run_ndjson_server(),
        Some(flag) => Err(anyhow::anyhow!("unknown argument: {flag}")),
    };

    if let Err(err) = outcome {
        let _ = writeln!(io::stderr(), "metis_helper error: {err:#}");
        std::process::exit(1);
    }
}
