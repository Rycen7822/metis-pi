#[cfg(target_os = "linux")]
mod cache_page;
mod entities;
mod html_md;
mod http_fetch;
mod ipc;
mod pdf;
mod ssrf;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(crate) const MAX_REQUEST_LINE_BYTES: usize = 80 * 1024 * 1024;
pub(crate) const WORKER_CONCURRENCY: usize = 6;
const MAX_PDF_FILE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_PDF_PAGES: usize = 100;

#[derive(Debug, Deserialize)]
struct RequestEnvelope {
    #[serde(default)]
    id: Value,
    op: String,
    #[serde(flatten)]
    payload: Value,
}

#[derive(Debug, Deserialize)]
struct ExtractHtmlPayload {
    #[serde(default)]
    html: Option<String>,
    #[serde(default, alias = "htmlBase64")]
    html_base64: Option<String>,
    #[serde(default)]
    charset: Option<String>,
    url: String,
    #[serde(default, alias = "linkHeader")]
    link_header: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExtractPdfPayload {
    #[serde(default)]
    path: Option<String>,
    #[serde(default, alias = "bytesBase64")]
    bytes_base64: Option<String>,
    #[serde(default, alias = "maxPages")]
    max_pages: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct CheckSsrfIpPayload {
    ip: String,
    #[serde(default, alias = "allowRanges")]
    allow_ranges: Vec<String>,
}

#[derive(Debug, Serialize)]
struct OkResponse<T: Serialize> {
    id: Value,
    ok: bool,
    result: T,
}

#[derive(Debug, Serialize)]
struct ErrResponse {
    id: Value,
    ok: bool,
    error: String,
}

pub(crate) enum StdinEvent {
    Line(Vec<u8>),
    TooLong,
    Eof,
    IoError,
}

struct CliConfig {
    idle_ms: u64,
    serve_ipc: Option<String>,
    notify_ready: bool,
}

fn parse_cli_config() -> CliConfig {
    let mut idle_ms = 0u64;
    let mut serve_ipc = None;
    let mut notify_ready = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--idle-ms" {
            if let Some(val) = args.next() {
                if let Ok(ms) = val.parse::<u64>() {
                    idle_ms = ms;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--idle-ms=") {
            if let Ok(ms) = val.parse::<u64>() {
                idle_ms = ms;
            }
        } else if arg == "--serve-ipc" {
            if let Some(val) = args.next() {
                if !val.trim().is_empty() {
                    serve_ipc = Some(val);
                }
            }
        } else if let Some(val) = arg.strip_prefix("--serve-ipc=") {
            if !val.trim().is_empty() {
                serve_ipc = Some(val.to_string());
            }
        } else if arg == "--notify-ready" {
            notify_ready = true;
        }
    }
    CliConfig {
        idle_ms,
        serve_ipc,
        notify_ready,
    }
}

pub(crate) fn read_line_bounded<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<StdinEvent> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if exceeded {
                return Ok(StdinEvent::TooLong);
            }
            if buf.is_empty() {
                return Ok(StdinEvent::Eof);
            }
            return Ok(StdinEvent::Line(buf));
        }

        if let Some(nl) = memchr::memchr(b'\n', available) {
            if !exceeded {
                if buf.len().saturating_add(nl) > limit {
                    exceeded = true;
                } else {
                    buf.extend_from_slice(&available[..nl]);
                }
            }
            reader.consume(nl + 1);
            if exceeded {
                return Ok(StdinEvent::TooLong);
            }
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            return Ok(StdinEvent::Line(buf));
        }

        let chunk_len = available.len();
        if !exceeded {
            if buf.len().saturating_add(chunk_len) > limit {
                exceeded = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(chunk_len);
    }
}

pub(crate) fn write_json_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writer.write_all(b"\n")?;
    writer.flush()
}

pub(crate) fn decode_html_bytes(bytes: &[u8], charset: Option<&str>) -> String {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (decoded, _, _) = enc.decode(&bytes[bom_len..]);
        return decoded.into_owned();
    }
    if let Some(label) = charset {
        if let Some(enc) = encoding_rs::Encoding::for_label(label.trim().as_bytes()) {
            let (decoded, _, _) = enc.decode(bytes);
            return decoded.into_owned();
        }
    }
    let (decoded, _, _) = encoding_rs::UTF_8.decode(bytes);
    decoded.into_owned()
}

fn read_pdf_file_bounded(path: &str) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Failed to stat PDF path: {e}"))?;
    if !meta.is_file() {
        return Err("PDF path is not a regular file".to_string());
    }
    if meta.len() > MAX_PDF_FILE_BYTES {
        return Err(format!(
            "PDF file exceeds maximum worker limit ({MAX_PDF_FILE_BYTES} bytes)"
        ));
    }
    let file = File::open(path).map_err(|e| format!("Failed to open PDF file: {e}"))?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_PDF_FILE_BYTES) as usize);
    let mut limited = file.take(MAX_PDF_FILE_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read PDF file: {e}"))?;
    if bytes.len() as u64 > MAX_PDF_FILE_BYTES {
        return Err(format!(
            "PDF file exceeds maximum worker limit ({MAX_PDF_FILE_BYTES} bytes)"
        ));
    }
    Ok(bytes)
}

fn handle_request(req: RequestEnvelope) -> (Result<Value, String>, bool) {
    match req.op.as_str() {
        "ping" => (
            Ok(serde_json::json!({
                "pong": true,
                "pid": std::process::id(),
                "version": env!("CARGO_PKG_VERSION"),
            })),
            false,
        ),
        "shutdown" => (Ok(serde_json::json!({ "shuttingDown": true })), true),
        #[cfg(target_os = "linux")]
        "read_fetch_cache_page" => (
            serde_json::from_value(req.payload)
                .map_err(|e| format!("Invalid cache page payload: {e}"))
                .and_then(cache_page::read_page),
            false,
        ),
        "extract_html" => {
            let parsed: Result<ExtractHtmlPayload, _> = serde_json::from_value(req.payload);
            match parsed {
                Ok(p) => {
                    let html_res = if let Some(html) = p.html {
                        Ok(html)
                    } else if let Some(b64) = p.html_base64.as_deref() {
                        base64::engine::general_purpose::STANDARD
                            .decode(b64.trim())
                            .map_err(|e| format!("Invalid base64 HTML payload: {e}"))
                            .map(|bytes| decode_html_bytes(&bytes, p.charset.as_deref()))
                    } else {
                        Err("extract_html requires either 'html' or 'html_base64'".to_string())
                    };
                    match html_res {
                        Ok(html) => {
                            let res =
                                html_md::extract_html(&html, &p.url, p.link_header.as_deref());
                            (
                                serde_json::to_value(res).map_err(|e| {
                                    format!("Failed to serialize extract_html result: {e}")
                                }),
                                false,
                            )
                        }
                        Err(e) => (Err(e), false),
                    }
                }
                Err(e) => (Err(format!("Invalid extract_html payload: {e}")), false),
            }
        }
        "extract_pdf" => {
            let parsed: Result<ExtractPdfPayload, _> = serde_json::from_value(req.payload);
            match parsed {
                Ok(p) => {
                    let max_pages = p.max_pages.unwrap_or(DEFAULT_MAX_PDF_PAGES).max(1);
                    let bytes_res = if let Some(b64) = p.bytes_base64.as_deref() {
                        base64::engine::general_purpose::STANDARD
                            .decode(b64.trim())
                            .map_err(|e| format!("Invalid base64 PDF payload: {e}"))
                    } else if let Some(path) = p.path.as_deref() {
                        read_pdf_file_bounded(path)
                    } else {
                        Err("extract_pdf requires either 'bytes_base64' or 'path'".to_string())
                    };
                    match bytes_res {
                        Ok(bytes) => {
                            let res = pdf::extract_pdf(&bytes, max_pages);
                            (
                                serde_json::to_value(res).map_err(|e| {
                                    format!("Failed to serialize extract_pdf result: {e}")
                                }),
                                false,
                            )
                        }
                        Err(e) => (Err(e), false),
                    }
                }
                Err(e) => (Err(format!("Invalid extract_pdf payload: {e}")), false),
            }
        }
        "check_ssrf_ip" => {
            let parsed: Result<CheckSsrfIpPayload, _> = serde_json::from_value(req.payload);
            match parsed {
                Ok(p) => match ssrf::check_ssrf_ip(&p.ip, &p.allow_ranges) {
                    Ok(res) => (
                        serde_json::to_value(res).map_err(|e| {
                            format!("Failed to serialize check_ssrf_ip result: {e}")
                        }),
                        false,
                    ),
                    Err(e) => (Err(e), false),
                },
                Err(e) => (Err(format!("Invalid check_ssrf_ip payload: {e}")), false),
            }
        }
        "fetch_and_extract" => {
            let parsed: Result<http_fetch::FetchAndExtractPayload, _> =
                serde_json::from_value(req.payload);
            match parsed {
                Ok(p) => match http_fetch::fetch_and_extract(p) {
                    Ok(res) => (
                        serde_json::to_value(res).map_err(|e| {
                            format!("Failed to serialize fetch_and_extract result: {e}")
                        }),
                        false,
                    ),
                    Err(e) => (Err(e), false),
                },
                Err(e) => (Err(format!("Invalid fetch_and_extract payload: {e}")), false),
            }
        }
        other => (Err(format!("Unknown op: {other}")), false),
    }
}

pub(crate) fn process_line(line: &[u8]) -> (Option<Value>, bool) {
    let trimmed = trim_ascii_ws(line);
    if trimmed.is_empty() {
        return (None, false);
    }

    let req: RequestEnvelope = match serde_json::from_slice(trimmed) {
        Ok(r) => r,
        Err(e) => {
            let err = serde_json::to_value(ErrResponse {
                id: Value::Null,
                ok: false,
                error: format!("Malformed JSON request: {e}"),
            })
            .ok();
            return (err, false);
        }
    };

    let id = req.id.clone();
    let outcome = catch_unwind(AssertUnwindSafe(|| handle_request(req)));
    match outcome {
        Ok((Ok(result), should_exit)) => (
            serde_json::to_value(OkResponse {
                id,
                ok: true,
                result,
            })
            .ok(),
            should_exit,
        ),
        Ok((Err(error), should_exit)) => (
            serde_json::to_value(ErrResponse {
                id,
                ok: false,
                error,
            })
            .ok(),
            should_exit,
        ),
        Err(_) => (
            serde_json::to_value(ErrResponse {
                id,
                ok: false,
                error: "Worker internal panic while processing request".to_string(),
            })
            .ok(),
            false,
        ),
    }
}

fn trim_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

pub(crate) struct ConcurrentDispatcher {
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    workers: Vec<thread::JoinHandle<()>>,
    in_flight: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    write_failed: Arc<AtomicBool>,
}

impl ConcurrentDispatcher {
    pub(crate) fn new<W: Write + Send + 'static>(
        writer: Arc<Mutex<W>>,
        concurrency: usize,
        on_done: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let count = concurrency.max(1);
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(count * 2);
        let rx = Arc::new(Mutex::new(rx));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let write_failed = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let rx = Arc::clone(&rx);
            let writer = Arc::clone(&writer);
            let in_flight = Arc::clone(&in_flight);
            let shutdown = Arc::clone(&shutdown);
            let write_failed = Arc::clone(&write_failed);
            let on_done = on_done.clone();
            let handle = thread::Builder::new()
                .name(format!("web-worker-{idx}"))
                .spawn(move || {
                    loop {
                        let line = match rx.lock() {
                            Ok(guard) => match guard.recv() {
                                Ok(line) => line,
                                Err(_) => break,
                            },
                            Err(_) => break,
                        };
                        let (resp_opt, should_exit) = process_line(&line);
                        if let Some(resp) = resp_opt {
                            let failed = match writer.lock() {
                                Ok(mut w) => write_json_line(&mut *w, &resp).is_err(),
                                Err(_) => true,
                            };
                            if failed {
                                write_failed.store(true, Ordering::Release);
                            }
                        }
                        if should_exit {
                            shutdown.store(true, Ordering::Release);
                        }
                        in_flight.fetch_sub(1, Ordering::AcqRel);
                        if let Some(cb) = on_done.as_ref() {
                            cb();
                        }
                    }
                })
                .expect("spawn web worker thread");
            workers.push(handle);
        }
        Self {
            tx: Some(tx),
            workers,
            in_flight,
            shutdown,
            write_failed,
        }
    }

    pub(crate) fn submit(&self, line: Vec<u8>) -> bool {
        let Some(tx) = self.tx.as_ref() else {
            return false;
        };
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        if tx.send(line).is_err() {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub(crate) fn should_stop(&self) -> bool {
        self.shutdown.load(Ordering::Acquire) || self.write_failed.load(Ordering::Acquire)
    }

    pub(crate) fn shutdown_requested(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    pub(crate) fn finish(mut self) {
        self.tx.take();
        for w in self.workers {
            let _ = w.join();
        }
    }
}

fn main() {
    let cfg = parse_cli_config();
    if let Some(endpoint) = cfg.serve_ipc.as_deref() {
        let idle = if cfg.idle_ms > 0 { cfg.idle_ms } else { 60_000 };
        if let Err(err) = ipc::serve_ipc(endpoint, idle, cfg.notify_ready) {
            eprintln!("metis_web_worker IPC server error: {err}");
            std::process::exit(1);
        }
        return;
    }
    let idle_ms = cfg.idle_ms;
    let (tx, rx) = mpsc::sync_channel::<StdinEvent>(WORKER_CONCURRENCY * 2);

    thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = BufReader::with_capacity(64 * 1024, stdin.lock());
        loop {
            match read_line_bounded(&mut reader, MAX_REQUEST_LINE_BYTES) {
                Ok(StdinEvent::Eof) => {
                    let _ = tx.send(StdinEvent::Eof);
                    break;
                }
                Ok(ev) => {
                    if tx.send(ev).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(StdinEvent::IoError);
                    break;
                }
            }
        }
    });

    let writer = Arc::new(Mutex::new(BufWriter::with_capacity(64 * 1024, io::stdout())));
    let dispatcher = ConcurrentDispatcher::new(Arc::clone(&writer), WORKER_CONCURRENCY, None);

    loop {
        if dispatcher.should_stop() {
            break;
        }
        let ev = if idle_ms > 0 {
            match rx.recv_timeout(Duration::from_millis(idle_ms)) {
                Ok(ev) => ev,
                Err(RecvTimeoutError::Timeout) => {
                    if dispatcher.in_flight() == 0 {
                        break;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(ev) => ev,
                Err(_) => break,
            }
        };

        match ev {
            StdinEvent::Eof | StdinEvent::IoError => break,
            StdinEvent::TooLong => {
                let resp = ErrResponse {
                    id: Value::Null,
                    ok: false,
                    error: format!(
                        "Request exceeds maximum line limit ({MAX_REQUEST_LINE_BYTES} bytes)"
                    ),
                };
                let failed = match writer.lock() {
                    Ok(mut w) => write_json_line(&mut *w, &resp).is_err(),
                    Err(_) => true,
                };
                if failed {
                    break;
                }
            }
            StdinEvent::Line(line) => {
                if !dispatcher.submit(line) {
                    break;
                }
            }
        }
    }
    dispatcher.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatches_ndjson_ping_ssrf_and_extract_html() {
        let (ping_resp, exit) = process_line(br#"{"id":1,"op":"ping"}"#);
        assert!(!exit);
        let ping = ping_resp.unwrap();
        assert_eq!(ping["id"], 1);
        assert_eq!(ping["ok"], true);
        assert_eq!(ping["result"]["pong"], true);

        let (ssrf_resp, _) = process_line(
            br#"{"id":"s1","op":"check_ssrf_ip","ip":"192.168.1.10","allow_ranges":[]}"#,
        );
        let ssrf = ssrf_resp.unwrap();
        assert_eq!(ssrf["id"], "s1");
        assert_eq!(ssrf["ok"], true);
        assert_eq!(ssrf["result"]["allowed"], false);

        let (shutdown_resp, should_exit) = process_line(br#"{"id":99,"op":"shutdown"}"#);
        assert!(should_exit);
        assert_eq!(shutdown_resp.unwrap()["ok"], true);
    }

    #[test]
    fn decodes_non_utf8_html_base64_via_encoding_rs() {
        // Windows-1252: 0x93 = “, 0x94 = ”, 0xE9 = é
        let mut raw = b"<html><head><title>Caf\xe9</title></head><body><article><p>\x93".to_vec();
        for _ in 0..30 {
            raw.extend_from_slice(b"Caf\xe9 guide covers encoding_rs decoding cleanly. ");
        }
        raw.extend_from_slice(b"\x94</p></article></body></html>");
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        let req = serde_json::json!({
            "id": 7,
            "op": "extract_html",
            "html_base64": b64,
            "charset": "windows-1252",
            "url": "https://example.com/cafe"
        });
        let (resp_opt, exit) = process_line(req.to_string().as_bytes());
        assert!(!exit);
        let resp = resp_opt.unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["result"]["title"], "Caf\u{00E9}");
        assert_eq!(resp["result"]["useful"], true);
        assert!(resp["result"]["content"]
            .as_str()
            .unwrap()
            .contains("\u{201C}Caf\u{00E9} guide"));
    }

    #[test]
    fn bounded_line_reader_rejects_oversized_lines() {
        let data = b"abcdefg\nshort\n";
        let mut reader = BufReader::new(&data[..]);
        match read_line_bounded(&mut reader, 4).unwrap() {
            StdinEvent::TooLong => {}
            _ => panic!("expected TooLong"),
        }
        match read_line_bounded(&mut reader, 10).unwrap() {
            StdinEvent::Line(l) => assert_eq!(l, b"short"),
            _ => panic!("expected short line"),
        }
    }

    #[test]
    fn concurrent_dispatcher_completes_fast_url_before_slow_url() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let mut handles = Vec::new();
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    handles.push(thread::spawn(move || {
                        let mut buf = [0u8; 512];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if req.contains("GET /slow") {
                            thread::sleep(Duration::from_millis(350));
                        }
                        let body = if req.contains("GET /slow") { "slow-body" } else { "fast-body" };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }));
                }
            }
            for h in handles {
                let _ = h.join();
            }
        });

        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let dispatcher = ConcurrentDispatcher::new(Arc::clone(&out), 3, None);
        let slow_req = serde_json::json!({
            "id": "slow",
            "op": "fetch_and_extract",
            "url": format!("http://{addr}/slow"),
            "allow_ranges": ["127.0.0.0/8"],
            "timeout_ms": 3000,
            "extract_html": false,
            "extract_pdf": false
        });
        let fast_req = serde_json::json!({
            "id": "fast",
            "op": "fetch_and_extract",
            "url": format!("http://{addr}/fast"),
            "allow_ranges": ["127.0.0.0/8"],
            "timeout_ms": 3000,
            "extract_html": false,
            "extract_pdf": false
        });
        assert!(dispatcher.submit(slow_req.to_string().into_bytes()));
        assert!(dispatcher.submit(fast_req.to_string().into_bytes()));
        dispatcher.finish();
        let _ = server.join();

        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let ids: Vec<String> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["fast".to_string(), "slow".to_string()]);
    }
}
