mod bash_parse;
mod bpe;
mod condense_blob;
mod git_exec;

use std::env;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::bash_parse::BashParser;
use crate::bpe::{BpeService, TokenCompareRequest, TokenCountRequest};
use crate::git_exec::{ActiveChildren, GitExecRequest, run_git_exec};

const MAX_CONCURRENT_GIT_JOBS: usize = 16;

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

struct JobLimiter {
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

    fn release(&self) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_sub(1);
        self.cv.notify_one();
    }
}

fn write_response(writer: &Arc<Mutex<BufWriter<io::Stdout>>>, resp: &RpcResponse) -> bool {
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

fn run_ndjson_server() -> Result<()> {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let writer = Arc::new(Mutex::new(BufWriter::new(io::stdout())));
    let active_children = Arc::new(ActiveChildren::default());
    let git_limiter = Arc::new(JobLimiter::new(MAX_CONCURRENT_GIT_JOBS));

    let mut bpe = BpeService::new();
    let mut bash_parser: Option<BashParser> = None;

    let mut line = String::new();
    loop {
        line.clear();
        let read = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(_) => break,
        };
        if read == 0 {
            break;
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
            "shutdown" => {
                active_children.kill_all();
                let _ = write_response(&writer, &RpcResponse::ok(req.id, Value::Null));
                break;
            }
            "token_compare" => {
                let resp = match serde_json::from_value::<TokenCompareRequest>(req.payload) {
                    Ok(params) => match bpe.token_compare(params) {
                        Ok(result) => RpcResponse::ok(req.id, serde_json::to_value(result)?),
                        Err(err) => RpcResponse::err(req.id, err.to_string()),
                    },
                    Err(err) => RpcResponse::err(req.id, format!("invalid token_compare params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "token_count" => {
                let resp = match serde_json::from_value::<TokenCountRequest>(req.payload) {
                    Ok(params) => match bpe.token_count(params) {
                        Ok(result) => RpcResponse::ok(req.id, serde_json::to_value(result)?),
                        Err(err) => RpcResponse::err(req.id, err.to_string()),
                    },
                    Err(err) => RpcResponse::err(req.id, format!("invalid token_count params: {err}")),
                };
                if !write_response(&writer, &resp) {
                    break;
                }
            }
            "parse_bash" => {
                let resp = match serde_json::from_value::<ParseBashRequest>(req.payload) {
                    Ok(params) => {
                        let parser_res = match bash_parser.as_mut() {
                            Some(p) => Ok(p),
                            None => match BashParser::new() {
                                Ok(p) => {
                                    bash_parser = Some(p);
                                    Ok(bash_parser.as_mut().expect("parser initialized"))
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
                        if !write_response(&writer, &RpcResponse::err(req.id, format!("invalid git_exec params: {err}"))) {
                            break;
                        }
                        continue;
                    }
                };
                let writer_clone = Arc::clone(&writer);
                let active_clone = Arc::clone(&active_children);
                let limiter_clone = Arc::clone(&git_limiter);
                let req_id = req.id;
                limiter_clone.acquire();
                thread::spawn(move || {
                    let result = run_git_exec(params, &active_clone);
                    limiter_clone.release();
                    let resp = RpcResponse::ok(req_id, serde_json::to_value(result).unwrap_or(Value::Null));
                    let _ = write_response(&writer_clone, &resp);
                });
            }
            other => {
                let resp = match condense_blob::dispatch_op(other, req.payload) {
                    Some(Ok(result)) => RpcResponse::ok(req.id, result),
                    Some(Err(err)) => match err.code {
                        Some(code) => RpcResponse::err_code(req.id, err.message, code),
                        None => RpcResponse::err(req.id, err.message),
                    },
                    None => RpcResponse::err_code(req.id, format!("unknown op: {other}"), "UNSUPPORTED_OP"),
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

    active_children.kill_all();
    Ok(())
}

fn main() {
    let mut args = env::args().skip(1);
    let outcome = match args.next().as_deref() {
        Some("--parse-bash") => run_parse_bash_cli(),
        Some("--token-count") => match args.next() {
            Some(encoder_path) => run_token_count_cli(encoder_path),
            None => Err(anyhow::anyhow!("--token-count requires <encoder_path>")),
        },
        None => run_ndjson_server(),
        Some(flag) => Err(anyhow::anyhow!("unknown argument: {flag}")),
    };

    if let Err(err) = outcome {
        let _ = writeln!(io::stderr(), "metis_helper error: {err:#}");
        std::process::exit(1);
    }
}
