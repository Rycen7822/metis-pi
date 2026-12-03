use crate::html_md::{self, DeclaredWebLink};
use crate::pdf::{self, PdfExtractResult};
use crate::ssrf;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::NextTimeout;
use ureq::{Agent, Error as UreqError, Proxy};
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_ALLOWED_BYTES: usize = 64 * 1024 * 1024;
const MAX_SPILL_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_MAX_REDIRECTS: usize = 5;
const DEFAULT_MAX_PDF_PAGES: usize = 100;
const MAX_RSC_HTML_BYTES: usize = 4 * 1024 * 1024;
static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Deserialize)]
pub struct FetchAndExtractPayload {
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default, alias = "timeoutMs")]
    pub timeout_ms: Option<u64>,
    #[serde(default, alias = "maxBytes")]
    pub max_bytes: Option<usize>,
    #[serde(default, alias = "maxRedirects")]
    pub max_redirects: Option<usize>,
    #[serde(default, alias = "allowRanges")]
    pub allow_ranges: Vec<String>,
    #[serde(default, alias = "proxyUrl")]
    pub proxy_url: Option<String>,
    #[serde(default, alias = "extractHtml")]
    pub extract_html: Option<bool>,
    #[serde(default, alias = "extractPdf")]
    pub extract_pdf: Option<bool>,
    #[serde(default, alias = "maxPdfPages")]
    pub max_pdf_pages: Option<usize>,
    #[serde(default, alias = "pdfMaxBytes")]
    pub pdf_max_bytes: Option<usize>,
    #[serde(default, alias = "imageMaxBytes")]
    pub image_max_bytes: Option<usize>,
    #[serde(default, alias = "spillPath")]
    pub spill_path: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchAndExtractResult {
    pub status: u16,
    pub status_text: String,
    pub final_url: String,
    pub content_type: String,
    pub mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_header: Option<String>,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_links: Option<Vec<DeclaredWebLink>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub useful: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_cloudflare: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_js_rendered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rsc_html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pdf: Option<PdfExtractResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

#[derive(Debug)]
struct SsrfResolver {
    allow_ranges: Vec<String>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl Resolver for SsrfResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, UreqError> {
        let default = DefaultResolver::default();
        let addrs = default.resolve(uri, config, timeout)?;
        for addr in addrs.iter() {
            let ip_str = addr.ip().to_string();
            match ssrf::check_ssrf_ip(&ip_str, &self.allow_ranges) {
                Ok(res) if res.allowed => {}
                Ok(res) => {
                    let msg = res
                        .reason
                        .unwrap_or_else(|| format!("Blocked internal address: {ip_str}"));
                    if let Ok(mut slot) = self.last_error.lock() {
                        *slot = Some(msg.clone());
                    }
                    return Err(UreqError::Other(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        msg,
                    )
                    .into()));
                }
                Err(msg) => {
                    if let Ok(mut slot) = self.last_error.lock() {
                        *slot = Some(msg.clone());
                    }
                    return Err(UreqError::Other(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        msg,
                    )
                    .into()));
                }
            }
        }
        Ok(addrs)
    }
}

fn validate_url_scheme_and_ip(raw_url: &str, allow_ranges: &[String]) -> Result<Url, String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("Invalid URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("Unsupported URL protocol: {other}:")),
    }
    let Some(host) = parsed.host_str() else {
        return Err("URL must include a hostname".to_string());
    };
    let normalized = ssrf::normalize_ip_input(host);
    let lowered = normalized.trim_end_matches('.').to_ascii_lowercase();
    if lowered == "localhost" || lowered.ends_with(".localhost") {
        return Err(format!("Blocked internal hostname: {lowered}"));
    }
    if normalized.parse::<std::net::IpAddr>().is_ok() {
        let check = ssrf::check_ssrf_ip(&normalized, allow_ranges)?;
        if !check.allowed {
            return Err(check
                .reason
                .unwrap_or_else(|| format!("Blocked internal address: {normalized}")));
        }
    }
    Ok(parsed)
}

fn extract_charset(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("charset=").or_else(|| {
            trimmed
                .get(..8)
                .filter(|p| p.eq_ignore_ascii_case("charset="))
                .map(|_| &trimmed[8..])
        }) {
            let val = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn is_cloudflare_challenge(status: u16, cf_mitigated: Option<&str>, body: &str, is_html: bool) -> bool {
    // Match `extract.ts`: Cloudflare interstitials served with HTTP 200.
    if status != 200 {
        return false;
    }
    if cf_mitigated.is_some_and(|v| v.trim().eq_ignore_ascii_case("challenge")) {
        return true;
    }
    if !is_html {
        return false;
    }
    let has_just_a_moment = find_tag_inner_ascii(body, "title")
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("just a moment..."));
    has_just_a_moment
        && body.contains("window._cf_chl_opt")
        && body.contains("/cdn-cgi/challenge-platform/")
}

fn find_tag_inner_ascii<'a>(html: &'a str, tag: &str) -> Option<&'a str> {
    let lower = html.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let start = lower.find(&open_pat)?;
    let after_open = lower[start..].find('>')? + start + 1;
    let end = lower[after_open..].find(&close_pat)? + after_open;
    html.get(after_open..end)
}

fn strip_tag_blocks(input: &str, tag: &str) -> String {
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while let Some(rel_start) = lower[pos..].find(&open_pat) {
        let start = pos + rel_start;
        out.push_str(&input[pos..start]);
        if let Some(rel_end) = lower[start..].find(&close_pat) {
            pos = start + rel_end + close_pat.len();
        } else {
            return out;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn is_likely_js_rendered(html: &str) -> bool {
    // Match `extract.ts`: strip script/style/tags inside <body> and require
    // visible text < 500 chars AND more than 3 <script tags.
    let Some(body_html) = find_tag_inner_ascii(html, "body") else {
        return false;
    };
    let no_script = strip_tag_blocks(body_html, "script");
    let no_style = strip_tag_blocks(&no_script, "style");
    let mut text_len = 0usize;
    let mut in_tag = false;
    let mut prev_space = true;
    for ch in no_style.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if in_tag => {}
            c if c.is_whitespace() => {
                if !prev_space {
                    text_len += 1;
                    prev_space = true;
                }
            }
            _ => {
                text_len += 1;
                prev_space = false;
            }
        }
    }
    let script_count = html.to_ascii_lowercase().matches("<script").count();
    text_len < 500 && script_count > 3
}

fn is_pdf_content(url: &str, mime_type: &str) -> bool {
    if mime_type == "application/pdf" {
        return true;
    }
    Url::parse(url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase().ends_with(".pdf"))
        .unwrap_or(false)
}

fn read_body_bounded(reader: impl Read, max_bytes: usize) -> Result<Result<Vec<u8>, usize>, String> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_bytes as u64).saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read HTTP response body: {e}"))?;
    if buf.len() > max_bytes {
        return Ok(Err(buf.len()));
    }
    Ok(Ok(buf))
}

fn open_private_new_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn create_private_temp_file(ext: &str) -> Result<(std::path::PathBuf, std::fs::File), String> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..8 {
        let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = dir.join(format!("metis-web-{pid}-{seq}-{nanos}.{ext}"));
        match open_private_new_file(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("Failed to create temp spill file: {err}")),
        }
    }
    Err("Failed to allocate unique temp spill file".to_string())
}

fn stream_body_to_temp_file(
    mut reader: impl Read,
    max_bytes: usize,
    spill_path: Option<&str>,
    ext: &str,
) -> Result<Result<String, usize>, String> {
    let (path, mut file) = match spill_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => {
            let p = std::path::PathBuf::from(custom);
            let f = open_private_new_file(&p)
                .map_err(|err| format!("Failed to create temp spill file: {err}"))?;
            (p, f)
        }
        None => create_private_temp_file(ext)?,
    };
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n);
                if total > max_bytes {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Ok(Err(total));
                }
                if let Err(err) = file.write_all(&buf[..n]) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(format!("Failed to write temp spill file: {err}"));
                }
            }
            Err(err) => {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(format!("Failed to read HTTP response body: {err}"));
            }
        }
    }
    if let Err(err) = file.flush() {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(format!("Failed to flush temp spill file: {err}"));
    }
    Ok(Ok(path.to_string_lossy().into_owned()))
}

pub fn fetch_and_extract(payload: FetchAndExtractPayload) -> Result<FetchAndExtractResult, String> {
    ssrf::parse_allow_ranges(&payload.allow_ranges)?;

    let timeout_ms = payload.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).clamp(100, 300_000);
    let max_bytes = payload
        .max_bytes
        .unwrap_or(DEFAULT_MAX_BYTES)
        .clamp(1024, MAX_ALLOWED_BYTES);
    let max_redirects = payload.max_redirects.unwrap_or(DEFAULT_MAX_REDIRECTS).min(10);
    let extract_html = payload.extract_html.unwrap_or(true);
    let extract_pdf = payload.extract_pdf.unwrap_or(false);
    let max_pdf_pages = payload.max_pdf_pages.unwrap_or(DEFAULT_MAX_PDF_PAGES).max(1);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let ssrf_err = Arc::new(Mutex::new(None::<String>));

    let mut cfg_builder = Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_millis(timeout_ms)));

    let use_proxy = payload
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let agent = if let Some(proxy_str) = use_proxy {
        let proxy = Proxy::new(proxy_str).map_err(|e| format!("Invalid proxy URL: {e}"))?;
        cfg_builder = cfg_builder.proxy(Some(proxy));
        Agent::new_with_config(cfg_builder.build())
    } else {
        // Explicitly disable ureq's automatic environment-proxy selection so
        // SsrfResolver validates the destination rather than an untrusted env proxy.
        cfg_builder = cfg_builder.proxy(None);
        let resolver = SsrfResolver {
            allow_ranges: payload.allow_ranges.clone(),
            last_error: Arc::clone(&ssrf_err),
        };
        Agent::with_parts(
            cfg_builder.build(),
            ureq::unversioned::transport::DefaultConnector::default(),
            resolver,
        )
    };

    let mut current_url = validate_url_scheme_and_ip(&payload.url, &payload.allow_ranges)?;
    let mut redirects = 0usize;

    let response = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("The operation was aborted.".to_string());
        }
        let mut req = agent.get(current_url.as_str());
        for (k, v) in &payload.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(err) => {
                if let Ok(guard) = ssrf_err.lock() {
                    if let Some(msg) = guard.as_ref() {
                        return Err(msg.clone());
                    }
                }
                return Err(match err {
                    UreqError::Timeout(_) => "The operation was aborted.".to_string(),
                    other => format!("HTTP fetch failed: {other}"),
                });
            }
        };

        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
                if redirects >= max_redirects {
                    return Err(format!("Too many redirects (max {max_redirects})"));
                }
                redirects += 1;
                let next_url = current_url
                    .join(loc.trim())
                    .map_err(|e| format!("Invalid redirect location: {e}"))?;
                current_url = validate_url_scheme_and_ip(next_url.as_str(), &payload.allow_ranges)?;
                continue;
            }
        }
        break resp;
    };

    let status = response.status().as_u16();
    let status_text = response
        .status()
        .canonical_reason()
        .unwrap_or("")
        .to_string();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mime_type = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let link_header = response
        .headers()
        .get("link")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let cf_mitigated = response
        .headers()
        .get("cf-mitigated")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok());

    let final_url = current_url.to_string();
    let base = |kind: &str| FetchAndExtractResult {
        status,
        status_text: status_text.clone(),
        final_url: final_url.clone(),
        content_type: content_type.clone(),
        mime_type: mime_type.clone(),
        link_header: link_header.clone(),
        kind: kind.to_string(),
        title: None,
        content: None,
        declared_links: None,
        useful: None,
        is_cloudflare: false,
        is_js_rendered: false,
        rsc_html: None,
        pdf: None,
        body_text: None,
        body_path: None,
        error: None,
        failure: None,
    };

    // Non-2xx responses return immediately before size-limit / MIME checks or body reads,
    // matching JS `extractViaHttp`'s `if (!response.ok)` fast path.
    if !(200..300).contains(&status) {
        return Ok(base("error"));
    }

    let is_html = mime_type == "text/html" || mime_type == "application/xhtml+xml";
    let is_pdf =
        is_pdf_content(&payload.url, &mime_type) || is_pdf_content(&final_url, &mime_type);

    // When the caller defers PDF extraction to the JS pipeline, enforce the PDF size cap
    // and stream the body directly to a private temp file so no second GET is needed.
    if is_pdf && !extract_pdf {
        let mut res = base("pdf");
        res.useful = Some(false);
        if let Some(raw_limit) = payload.pdf_max_bytes {
            if raw_limit == 0 {
                return Ok(res);
            }
            let limit = raw_limit.min(MAX_SPILL_BYTES);
            if content_length.is_some_and(|len| len > limit) {
                res.failure = Some("pdf-size-limit".to_string());
                return Ok(res);
            }
            match stream_body_to_temp_file(
                response.into_body().into_reader(),
                limit,
                payload.spill_path.as_deref(),
                "pdf",
            )? {
                Ok(path) => res.body_path = Some(path),
                Err(_) => res.failure = Some("pdf-size-limit".to_string()),
            }
        }
        return Ok(res);
    }

    if !is_pdf && mime_type_is_image(&mime_type) {
        let mut res = base("image");
        if let Some(raw_limit) = payload.image_max_bytes {
            if raw_limit == 0 {
                return Ok(res);
            }
            let limit = raw_limit.min(MAX_ALLOWED_BYTES);
            if let Some(len) = content_length {
                if len > limit {
                    let mb = (len / (1024 * 1024)).max(1);
                    let mut err_res = base("error");
                    err_res.error = Some(format!("Response too large ({mb}MB)"));
                    err_res.failure = Some("size-limit".to_string());
                    return Ok(err_res);
                }
            }
            match stream_body_to_temp_file(
                response.into_body().into_reader(),
                limit,
                payload.spill_path.as_deref(),
                "img",
            )? {
                Ok(path) => res.body_path = Some(path),
                Err(_) => {
                    let mb = (limit / (1024 * 1024)).max(1);
                    let mut err_res = base("error");
                    err_res.error = Some(format!("Response too large ({mb}MB)"));
                    err_res.failure = Some("size-limit".to_string());
                    return Ok(err_res);
                }
            }
        }
        return Ok(res);
    }

    if let Some(len) = content_length {
        if len > max_bytes {
            let mb = (len / (1024 * 1024)).max(1);
            let mut err_res = base("error");
            err_res.error = Some(format!("Response too large ({mb}MB)"));
            err_res.failure = Some("size-limit".to_string());
            return Ok(err_res);
        }
    }

    if !is_pdf
        && (mime_type.starts_with("image/")
            || mime_type.starts_with("audio/")
            || mime_type.starts_with("video/")
            || mime_type == "application/octet-stream"
            || mime_type == "application/zip")
    {
        return Ok(base("unsupported"));
    }

    let bytes = match read_body_bounded(response.into_body().into_reader(), max_bytes)? {
        Ok(b) => b,
        Err(_) => {
            let mb = (max_bytes / (1024 * 1024)).max(1);
            let mut err_res = base("error");
            err_res.error = Some(format!("Response too large ({mb}MB)"));
            err_res.failure = Some("size-limit".to_string());
            return Ok(err_res);
        }
    };

    if is_pdf {
        let extracted = pdf::extract_pdf(&bytes, max_pdf_pages);
        let mut res = base("pdf");
        res.title = extracted.title.clone();
        res.content = Some(extracted.text.clone());
        res.useful = Some(extracted.supported);
        res.pdf = Some(extracted);
        return Ok(res);
    }

    let charset = extract_charset(&content_type);
    let text = crate::decode_html_bytes(&bytes, charset.as_deref());
    let cf = is_cloudflare_challenge(status, cf_mitigated.as_deref(), &text, is_html);

    if is_html && extract_html {
        if cf {
            let mut res = base("html");
            res.useful = Some(false);
            res.is_cloudflare = true;
            res.error = Some(format!("HTTP {status}: Blocked by Cloudflare challenge page"));
            return Ok(res);
        }
        let extracted = html_md::extract_html(&text, &final_url, link_header.as_deref());
        let js_rendered = !extracted.useful && is_likely_js_rendered(&text);
        let rsc_html = if !extracted.useful
            && text.len() <= MAX_RSC_HTML_BYTES
            && text.contains("__next_f")
        {
            Some(text)
        } else {
            None
        };
        let mut res = base("html");
        res.title = Some(extracted.title);
        res.content = Some(extracted.content);
        res.declared_links = Some(extracted.declared_links);
        res.useful = Some(extracted.useful);
        res.is_js_rendered = js_rendered;
        res.rsc_html = rsc_html;
        return Ok(res);
    }

    let mut res = base("text");
    res.is_cloudflare = cf;
    res.body_text = Some(text);
    Ok(res)
}

fn mime_type_is_image(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn blocks_loopback_by_default_and_extracts_html_when_allowed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = format!(
            "<!doctype html><html><head><title>Rust Fetch</title></head><body><article><h1>Hello</h1><p>{}</p></article></body></html>",
            "Pure Rust ureq + rustls extraction keeps raw HTML out of Node V8 heap. ".repeat(12)
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let url = format!("http://{addr}/page");
        // 1. Blocked by default SSRF rules (127.0.0.1)
        let blocked = fetch_and_extract(FetchAndExtractPayload {
            url: url.clone(),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec![],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        });
        assert!(blocked.is_err());
        assert!(blocked.unwrap_err().contains("Blocked internal address"));

        // 2. Allowed when 127.0.0.0/8 is explicitly permitted
        let allowed = fetch_and_extract(FetchAndExtractPayload {
            url,
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        })
        .unwrap();
        assert_eq!(allowed.status, 200);
        assert_eq!(allowed.kind, "html");
        assert_eq!(allowed.title.as_deref(), Some("Rust Fetch"));
        assert_eq!(allowed.useful, Some(true));
        assert!(allowed.content.unwrap().contains("Pure Rust ureq + rustls"));
        let _ = handle.join();
    }

    #[test]
    fn preserves_pdf_kind_when_extract_pdf_is_disabled() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = b"%PDF-1.7\n1 0 obj <<>> endobj\n%%EOF";
        let resp_head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(resp_head.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });

        let res = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/doc.pdf"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        })
        .unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.kind, "pdf");
        assert_eq!(res.useful, Some(false));
        assert!(res.body_text.is_none());
        let _ = handle.join();
    }

    #[test]
    fn strict_resolver_ignores_implicit_env_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = "hello direct without env proxy";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        // Point HTTP_PROXY at an unallowed private IP; strict branch with proxy_url=None must ignore it.
        let prev = std::env::var_os("HTTP_PROXY");
        unsafe { std::env::set_var("HTTP_PROXY", "http://10.255.255.1:8080") };
        let res = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/plain"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(false),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        });
        match prev {
            Some(v) => unsafe { std::env::set_var("HTTP_PROXY", v) },
            None => unsafe { std::env::remove_var("HTTP_PROXY") },
        }
        let ok = res.expect("strict resolver must ignore untrusted env HTTP_PROXY");
        assert_eq!(ok.kind, "text");
        assert_eq!(ok.body_text.as_deref(), Some(body));
        let _ = handle.join();
    }

    #[test]
    fn rejects_localhost_and_dot_localhost_redirects() {
        assert!(validate_url_scheme_and_ip("http://localhost:8080/secret", &[]).is_err());
        assert!(validate_url_scheme_and_ip("http://sub.localhost./secret", &[]).is_err());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let resp = "HTTP/1.1 302 Found\r\nLocation: http://localhost:1/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        let err = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/start"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(false),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        })
        .unwrap_err();
        assert!(err.contains("Blocked internal hostname"));
        let _ = handle.join();
    }

    #[test]
    fn deferred_pdf_handoff_runs_before_generic_size_and_octet_stream_checks() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for i in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req_buf = [0u8; 1024];
                    let _ = stream.read(&mut req_buf);
                    let resp = if i == 0 {
                        // 6 MiB application/pdf > default 5 MiB generic max_bytes
                        concat!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\n",
                            "Content-Length: 6291456\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        // .pdf URL served with generic octet-stream MIME
                        concat!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n",
                            "Content-Length: 16\r\nConnection: close\r\n\r\n%PDF-1.4\n%%EOF\n"
                        )
                    };
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }
        });

        let large_pdf = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/large-report"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: Some(5 * 1024 * 1024),
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        })
        .unwrap();
        assert_eq!(large_pdf.status, 200);
        assert_eq!(large_pdf.kind, "pdf");
        assert!(large_pdf.error.is_none());

        let octet_pdf = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/paper.pdf"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: Some(5 * 1024 * 1024),
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        })
        .unwrap();
        assert_eq!(octet_pdf.status, 200);
        assert_eq!(octet_pdf.kind, "pdf");
        assert!(octet_pdf.error.is_none());
        let _ = handle.join();
    }

    #[test]
    fn spills_pdf_and_image_to_temp_files_and_handles_200_cloudflare_and_non_2xx() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pdf_bytes = b"%PDF-1.7\n1 0 obj <<>> endobj\n%%EOF";
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-body";
        let cf_html = concat!(
            "<html><head><title>Just a moment...</title></head><body>",
            "<script>window._cf_chl_opt={};</script>",
            "<script src=\"/cdn-cgi/challenge-platform/h/b\"></script></body></html>"
        );
        let handle = thread::spawn(move || {
            for i in 0..4 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req_buf = [0u8; 1024];
                    let _ = stream.read(&mut req_buf);
                    match i {
                        0 => {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                pdf_bytes.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(pdf_bytes);
                        }
                        1 => {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                png_bytes.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(png_bytes);
                        }
                        2 => {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                cf_html.len(),
                                cf_html
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        _ => {
                            let resp = concat!(
                                "HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\n",
                                "Content-Length: 99999999\r\nConnection: close\r\n\r\n"
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                    }
                    let _ = stream.flush();
                }
            }
        });

        let pdf_res = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/download"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: Some(1024 * 1024),
            image_max_bytes: Some(1024 * 1024),
            spill_path: None,
        })
        .unwrap();
        assert_eq!(pdf_res.kind, "pdf");
        let pdf_path = pdf_res.body_path.expect("expected spilled pdf temp file");
        assert_eq!(std::fs::read(&pdf_path).unwrap(), pdf_bytes);
        let _ = std::fs::remove_file(&pdf_path);

        let img_res = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/photo"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: Some(1024 * 1024),
            image_max_bytes: Some(1024 * 1024),
            spill_path: None,
        })
        .unwrap();
        assert_eq!(img_res.kind, "image");
        let img_path = img_res.body_path.expect("expected spilled image temp file");
        assert_eq!(std::fs::read(&img_path).unwrap(), png_bytes);
        let _ = std::fs::remove_file(&img_path);

        let cf_res = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/cf"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        })
        .unwrap();
        assert_eq!(cf_res.status, 200);
        assert!(cf_res.is_cloudflare);

        let not_found = fetch_and_extract(FetchAndExtractPayload {
            url: format!("http://{addr}/missing"),
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: Some(1024),
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            proxy_url: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        })
        .unwrap();
        assert_eq!(not_found.status, 404);
        assert!(not_found.failure.is_none());
        let _ = handle.join();
    }
}
