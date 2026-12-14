use crate::html_md::{self, DeclaredWebLink};
use crate::pdf::{self, PdfExtractResult};
use crate::ssrf::{self, DomainPolicy};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, NextTimeout, RustlsConnector, SocksConnector,
    TcpConnector, Transport, TransportAdapter,
};
use ureq::{Agent, Error as UreqError, Proxy, ProxyProtocol};
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_ALLOWED_BYTES: usize = 64 * 1024 * 1024;
const MAX_SPILL_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_MAX_REDIRECTS: usize = 5;
const DEFAULT_MAX_PDF_PAGES: usize = 100;
const MAX_RSC_HTML_BYTES: usize = 4 * 1024 * 1024;
static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthCookieEntry {
    pub name: String,
    pub value: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyRoutingConfig {
    #[serde(default)]
    pub explicit_proxy: Option<String>,
    #[serde(default)]
    pub configured_proxy: Option<String>,
    #[serde(default)]
    pub scoped_proxy_set: bool,
    #[serde(default)]
    pub scoped_proxy: Option<String>,
    #[serde(default)]
    pub env_http_proxy: Option<String>,
    #[serde(default)]
    pub env_https_proxy: Option<String>,
    #[serde(default)]
    pub env_all_proxy: Option<String>,
    #[serde(default)]
    pub no_proxy: Option<String>,
    #[serde(default)]
    pub trust_env_proxy: bool,
}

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
    #[serde(default, alias = "domainPolicy")]
    pub domain_policy: Option<DomainPolicy>,
    #[serde(default, alias = "proxyUrl")]
    pub proxy_url: Option<String>,
    #[serde(default, alias = "proxyRouting")]
    pub proxy_routing: Option<ProxyRoutingConfig>,
    #[serde(default, alias = "rawMode")]
    pub raw_mode: Option<bool>,
    #[serde(default, alias = "sameOriginRedirectsOnly")]
    pub same_origin_redirects_only: Option<bool>,
    #[serde(default, alias = "authCookies")]
    pub auth_cookies: Option<Vec<AuthCookieEntry>>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProxyBypassTarget {
    scheme: String,
    host: String,
    port: u16,
}

impl ProxyBypassTarget {
    fn from_proxy_url(parsed: &Url) -> Option<Self> {
        let host = ssrf::normalize_ip_input(parsed.host_str()?);
        let scheme = parsed.scheme().to_ascii_lowercase();
        let port = parsed.port().unwrap_or_else(|| default_port_for_scheme(&scheme));
        Some(Self { scheme, host, port })
    }

    fn matches_uri(&self, uri: &Uri) -> bool {
        let scheme = uri
            .scheme_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        if scheme != self.scheme {
            return false;
        }
        let Some(host) = uri.host() else {
            return false;
        };
        let port = uri
            .port_u16()
            .unwrap_or_else(|| default_port_for_scheme(&scheme));
        port == self.port && ssrf::normalize_ip_input(host) == self.host
    }
}

fn default_port_for_scheme(scheme: &str) -> u16 {
    match scheme {
        "https" => 443,
        "http" => 80,
        "socks4" | "socks4a" | "socks5" | "socks5h" => 1080,
        _ => 80,
    }
}

#[derive(Debug)]
struct SsrfResolver {
    allow_ranges: Vec<String>,
    bypass_proxy: Option<ProxyBypassTarget>,
    proxy_hint: bool,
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
        if self
            .bypass_proxy
            .as_ref()
            .is_some_and(|target| target.matches_uri(uri))
        {
            return default.resolve(uri, config, timeout);
        }
        let host = uri
            .host()
            .map(ssrf::normalize_ip_input)
            .unwrap_or_default();
        let addrs = match default.resolve(uri, config, timeout) {
            Ok(addrs) => addrs,
            Err(err) => {
                let hint = if self.proxy_hint {
                    ". If your configured proxy resolves hostnames, set webAccess.ssrf.trustEnvProxy to true in metis-pi.toml."
                } else {
                    ""
                };
                let msg = format!("Failed to resolve {host}: {err}{hint}");
                if let Ok(mut slot) = self.last_error.lock() {
                    *slot = Some(msg);
                }
                return Err(err);
            }
        };
        let fail = |kind: std::io::ErrorKind, msg: String| -> UreqError {
            if let Ok(mut slot) = self.last_error.lock() {
                *slot = Some(msg.clone());
            }
            UreqError::Other(std::io::Error::new(kind, msg).into())
        };
        for addr in addrs.iter() {
            let ip_str = addr.ip().to_string();
            let host_opt = (!host.is_empty()).then_some(host.as_str());
            match ssrf::check_ssrf_ip_for_host(&ip_str, host_opt, &self.allow_ranges) {
                Ok(res) if res.allowed => {}
                Ok(res) => {
                    let msg = res
                        .reason
                        .unwrap_or_else(|| format!("Blocked internal address: {ip_str}"));
                    return Err(fail(std::io::ErrorKind::PermissionDenied, msg));
                }
                Err(msg) => return Err(fail(std::io::ErrorKind::InvalidInput, msg)),
            }
        }
        Ok(addrs)
    }
}

#[derive(Default)]
struct PinnedConnectProxyConnector;

impl fmt::Debug for PinnedConnectProxyConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedConnectProxyConnector").finish()
    }
}

#[derive(Debug)]
struct TunnelTransport(Box<dyn Transport>);

impl Transport for TunnelTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), UreqError> {
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, UreqError> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        false
    }
}

fn format_connect_authority(host: &str, ip: Option<IpAddr>, port: u16) -> String {
    match ip {
        Some(IpAddr::V4(v4)) => format!("{v4}:{port}"),
        Some(IpAddr::V6(v6)) => format!("[{v6}]:{port}"),
        None => {
            if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            }
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

impl<In: Transport> Connector<In> for PinnedConnectProxyConnector {
    type Out = Either<In, Box<dyn Transport>>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, UreqError> {
        if let Some(transport) = chained {
            return Ok(Some(Either::A(transport)));
        }
        let Some(proxy) = details.config.proxy() else {
            return Ok(None);
        };
        if !matches!(proxy.protocol(), ProxyProtocol::Http | ProxyProtocol::Https) {
            return Ok(None);
        }

        let connect_uri = proxy.uri();
        let proxy_addrs = details
            .resolver
            .resolve(connect_uri, details.config, details.timeout)?;
        let proxy_config = Config::builder()
            .proxy(None)
            .timeout_global(details.config.timeouts().global)
            .build();
        let proxy_details = ConnectionDetails {
            uri: connect_uri,
            addrs: proxy_addrs,
            config: &proxy_config,
            request_level: details.request_level,
            resolver: details.resolver,
            now: details.now,
            timeout: details.timeout,
            current_time: details.current_time.clone(),
            run_connector: details.run_connector.clone(),
            register_shutdown: details.register_shutdown.clone(),
        };
        let transport = (details.run_connector)(&proxy_details)?;

        let target = details.uri;
        let host = target.host().ok_or(UreqError::BadUri("missing host".into()))?;
        let scheme = target.scheme_str().unwrap_or("http");
        let port = target
            .port_u16()
            .unwrap_or_else(|| default_port_for_scheme(scheme));
        let pinned_ip = if proxy.resolve_target() {
            Some(
                details
                    .addrs
                    .first()
                    .ok_or(UreqError::HostNotFound)?
                    .ip(),
            )
        } else {
            None
        };
        let authority = format_connect_authority(host, pinned_ip, port);

        let mut w = TransportAdapter::new(transport, details.current_time.clone());
        write!(w, "CONNECT {authority} HTTP/1.1\r\n")?;
        write!(w, "Host: {authority}\r\n")?;
        write!(w, "Proxy-Connection: Keep-Alive\r\n")?;
        if proxy.username().is_some() || proxy.password().is_some() {
            let user = proxy.username().unwrap_or_default();
            let pass = proxy.password().unwrap_or_default();
            let creds = BASE64_STANDARD.encode(format!("{user}:{pass}"));
            write!(w, "Proxy-Authorization: Basic {creds}\r\n")?;
        }
        write!(w, "\r\n")?;
        w.flush()?;

        let mut transport = w.into_inner();
        let header_block = loop {
            let made_progress = transport.maybe_await_input(details.timeout)?;
            let buffers = transport.buffers();
            let input = buffers.input();
            if let Some(end) = find_header_end(input) {
                let head = String::from_utf8_lossy(&input[..end]).into_owned();
                buffers.input_consume(end);
                break head;
            }
            if input.len() > 16 * 1024 {
                return Err(UreqError::ConnectProxyFailed(
                    "proxy response headers too large".to_string(),
                ));
            }
            if !made_progress {
                return Err(UreqError::ConnectProxyFailed(
                    "proxy server did not respond".to_string(),
                ));
            }
        };

        let status_line = header_block.lines().next().unwrap_or("").trim();
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        if status_code != 200 {
            return Err(UreqError::ConnectProxyFailed(format!(
                "proxy server responded {status_line}"
            )));
        }

        Ok(Some(Either::B(Box::new(TunnelTransport(transport)))))
    }
}

fn normalize_proxy_url(raw: &str, source: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut parsed = Url::parse(trimmed)
        .map_err(|_| format!("{source} must be a valid proxy URL: \"{trimmed}\""))?;
    match parsed.scheme() {
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h" => {}
        _ => {
            return Err(format!(
                "{source} must use the http://, https://, or socks scheme: {trimmed}"
            ));
        }
    }
    if parsed.host_str().is_none() {
        return Err(format!("{source} must include a proxy host: {trimmed}"));
    }
    parsed.set_fragment(None);
    parsed.set_query(None);
    Ok(Some(parsed.to_string()))
}

fn redact_proxy_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return raw.to_string();
    };
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("redacted");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("redacted"));
    }
    parsed.to_string()
}

fn no_proxy_entry_matches(hostname: &str, port: u16, entry: &str) -> bool {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "*" {
        return true;
    }
    let (host_part, entry_port) = if trimmed.starts_with('[') {
        let Some(close) = trimmed.find(']') else {
            return false;
        };
        let suffix = &trimmed[close + 1..];
        let parsed_port = if suffix.is_empty() {
            None
        } else if let Some(rest) = suffix.strip_prefix(':') {
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            rest.parse::<u16>().ok()
        } else {
            return false;
        };
        (&trimmed[..=close], parsed_port)
    } else if let Some(colon) = trimmed.rfind(':') {
        let rest = &trimmed[colon + 1..];
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            (&trimmed[..colon], rest.parse::<u16>().ok())
        } else {
            (trimmed, None)
        }
    } else {
        (trimmed, None)
    };
    if let Some(ep) = entry_port
        && ep != port
    {
        return false;
    }
    let host = ssrf::normalize_ip_input(host_part);
    if host.is_empty() {
        return false;
    }
    if hostname == host {
        return true;
    }
    let suffix = if let Some(stripped) = host.strip_prefix("*.") {
        format!(".{stripped}")
    } else if host.starts_with('.') {
        host
    } else {
        format!(".{host}")
    };
    hostname.ends_with(&suffix)
}

fn is_proxy_bypassed(url: &Url, no_proxy: Option<&str>) -> bool {
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let hostname = ssrf::normalize_ip_input(raw_host);
    if ssrf::is_loopback_hostname(&hostname) {
        return true;
    }
    let port = url
        .port()
        .unwrap_or_else(|| default_port_for_scheme(url.scheme()));
    no_proxy.is_some_and(|list| {
        list.split(',')
            .any(|entry| no_proxy_entry_matches(&hostname, port, entry))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HopProxyRoute {
    proxy_url: Option<String>,
    operator_controlled: bool,
    remote_dns: bool,
    trust_remote_dns: bool,
}

fn resolve_hop_proxy(
    url: &Url,
    routing: Option<&ProxyRoutingConfig>,
    legacy_proxy_url: Option<&str>,
) -> Result<HopProxyRoute, String> {
    if let Some(cfg) = routing {
        let configured = match cfg.configured_proxy.as_deref() {
            Some(p) => normalize_proxy_url(p, "webAccess.proxy")?,
            None => None,
        };
        let mut proxy = if let Some(explicit) = cfg.explicit_proxy.as_deref() {
            normalize_proxy_url(explicit, "proxy")?
        } else if cfg.scoped_proxy_set {
            match cfg.scoped_proxy.as_deref() {
                Some(p) => normalize_proxy_url(p, "proxy")?,
                None => None,
            }
        } else {
            configured.clone()
        };
        let mut environment = false;
        if proxy.is_none()
            && cfg.explicit_proxy.is_none()
            && !cfg.scoped_proxy_set
            && configured.is_none()
        {
            let candidates: &[Option<&str>] = if url.scheme() == "https" {
                &[
                    cfg.env_https_proxy.as_deref(),
                    cfg.env_http_proxy.as_deref(),
                    cfg.env_all_proxy.as_deref(),
                ]
            } else {
                &[cfg.env_http_proxy.as_deref(), cfg.env_all_proxy.as_deref()]
            };
            for candidate in candidates.iter().flatten() {
                if let Ok(Some(norm)) = normalize_proxy_url(candidate, "proxy environment") {
                    proxy = Some(norm);
                    environment = true;
                    break;
                }
            }
        }
        if is_proxy_bypassed(url, cfg.no_proxy.as_deref()) {
            proxy = None;
        }
        let operator_controlled =
            proxy.is_some() && (environment || proxy == configured);
        let remote_dns = proxy.as_deref().is_some_and(|p| {
            Url::parse(p)
                .ok()
                .is_some_and(|u| matches!(u.scheme(), "http" | "https" | "socks4a" | "socks5h"))
        });
        let trust_remote_dns = cfg.trust_env_proxy && operator_controlled && remote_dns;
        return Ok(HopProxyRoute {
            proxy_url: proxy,
            operator_controlled,
            remote_dns,
            trust_remote_dns,
        });
    }

    let legacy = match legacy_proxy_url {
        Some(p) => normalize_proxy_url(p, "proxy")?,
        None => None,
    };
    let remote_dns = legacy.as_deref().is_some_and(|p| {
        Url::parse(p)
            .ok()
            .is_some_and(|u| matches!(u.scheme(), "http" | "https" | "socks4a" | "socks5h"))
    });
    Ok(HopProxyRoute {
        proxy_url: legacy.clone(),
        operator_controlled: false,
        remote_dns,
        trust_remote_dns: legacy.is_some() && remote_dns,
    })
}

fn build_ureq_proxy(proxy_url: &str, resolve_target: bool) -> Result<(Proxy, ProxyBypassTarget), String> {
    let parsed = Url::parse(proxy_url).map_err(|e| format!("Invalid proxy URL: {e}"))?;
    let proto = match parsed.scheme() {
        "http" => ProxyProtocol::Http,
        "https" => ProxyProtocol::Https,
        "socks4" => ProxyProtocol::Socks4,
        "socks4a" => ProxyProtocol::Socks4A,
        "socks5" => ProxyProtocol::Socks5,
        "socks5h" => ProxyProtocol::Socks5h,
        other => return Err(format!("Unsupported proxy scheme: {other}")),
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| "Proxy URL must include a host".to_string())?;
    let port = parsed
        .port()
        .unwrap_or_else(|| default_port_for_scheme(parsed.scheme()));
    let mut builder = Proxy::builder(proto)
        .host(host)
        .port(port)
        .resolve_target(resolve_target);
    if !parsed.username().is_empty() {
        builder = builder.username(parsed.username());
    }
    if let Some(pass) = parsed.password() {
        builder = builder.password(pass);
    }
    let proxy = builder
        .build()
        .map_err(|e| format!("Invalid proxy URL: {e}"))?;
    let bypass = ProxyBypassTarget::from_proxy_url(&parsed)
        .ok_or_else(|| "Proxy URL must include a host".to_string())?;
    Ok((proxy, bypass))
}

fn build_hop_agent(
    timeout_ms: u64,
    allow_ranges: &[String],
    route: &HopProxyRoute,
    ssrf_err: &Arc<Mutex<Option<String>>>,
) -> Result<Agent, String> {
    let mut cfg_builder = Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_millis(timeout_ms)));

    let connector = ()
        .chain(SocksConnector::default())
        .chain(PinnedConnectProxyConnector)
        .chain(TcpConnector::default())
        .chain(RustlsConnector::default());

    if let Some(proxy_url) = route.proxy_url.as_deref() {
        let resolve_target = !route.trust_remote_dns;
        let (proxy, bypass) = build_ureq_proxy(proxy_url, resolve_target)?;
        cfg_builder = cfg_builder.proxy(Some(proxy));
        let resolver = SsrfResolver {
            allow_ranges: allow_ranges.to_vec(),
            bypass_proxy: Some(bypass),
            proxy_hint: route.operator_controlled && route.remote_dns,
            last_error: Arc::clone(ssrf_err),
        };
        Ok(Agent::with_parts(cfg_builder.build(), connector, resolver))
    } else {
        cfg_builder = cfg_builder.proxy(None);
        let resolver = SsrfResolver {
            allow_ranges: allow_ranges.to_vec(),
            bypass_proxy: None,
            proxy_hint: false,
            last_error: Arc::clone(ssrf_err),
        };
        Ok(Agent::with_parts(cfg_builder.build(), connector, resolver))
    }
}

fn url_origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

fn cookie_path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    if cookie_path.ends_with('/') {
        return true;
    }
    request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

fn build_hop_cookie_header(url: &Url, cookies: &[AuthCookieEntry]) -> Option<String> {
    let req_path = if url.path().is_empty() { "/" } else { url.path() };
    let mut matched: Vec<&AuthCookieEntry> = cookies
        .iter()
        .filter(|c| cookie_path_matches(req_path, &c.path))
        .collect();
    if matched.is_empty() {
        return None;
    }
    matched.sort_by(|a, b| b.path.len().cmp(&a.path.len()));
    Some(
        matched
            .into_iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn is_text_content_type(mime_type: &str) -> bool {
    mime_type.starts_with("text/")
        || matches!(
            mime_type,
            "application/json"
                | "application/ld+json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/javascript"
                | "application/x-javascript"
        )
        || mime_type.ends_with("+json")
        || mime_type.ends_with("+xml")
}

fn validate_url_scheme_and_ip(
    raw_url: &str,
    allow_ranges: &[String],
    domain_policy: Option<&DomainPolicy>,
) -> Result<Url, String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("Invalid URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err("Only HTTP and HTTPS URLs can be fetched remotely".to_string()),
    }
    let Some(host) = parsed.host_str() else {
        return Err("URL must include a hostname".to_string());
    };
    let normalized = ssrf::normalize_ip_input(host);
    if normalized.is_empty() {
        return Err("URL must include a hostname".to_string());
    }
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return Err(format!("Blocked internal hostname: {normalized}"));
    }
    ssrf::assert_domain_policy(&normalized, domain_policy)?;
    if normalized.parse::<IpAddr>().is_ok() {
        let check = ssrf::check_ssrf_ip_for_host(&normalized, Some(&normalized), allow_ranges)?;
        if !check.allowed {
            return Err(check
                .reason
                .unwrap_or_else(|| format!("Blocked internal address for {normalized}: {normalized}")));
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

struct TempFileGuard {
    path: Option<std::path::PathBuf>,
}

impl TempFileGuard {
    fn disarm(&mut self) -> std::path::PathBuf {
        self.path.take().expect("TempFileGuard already disarmed")
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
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
    let mut guard = TempFileGuard { path: Some(path) };
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n);
                if total > max_bytes {
                    drop(file);
                    return Ok(Err(total));
                }
                if let Err(err) = file.write_all(&buf[..n]) {
                    drop(file);
                    return Err(format!("Failed to write temp spill file: {err}"));
                }
            }
            Err(err) => {
                drop(file);
                return Err(format!("Failed to read HTTP response body: {err}"));
            }
        }
    }
    if let Err(err) = file.flush() {
        drop(file);
        return Err(format!("Failed to flush temp spill file: {err}"));
    }
    drop(file);
    Ok(Ok(guard.disarm().to_string_lossy().into_owned()))
}

pub fn fetch_and_extract(payload: FetchAndExtractPayload) -> Result<FetchAndExtractResult, String> {
    ssrf::parse_allow_ranges(&payload.allow_ranges)?;

    let timeout_ms = payload.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).clamp(100, 300_000);
    let max_bytes = payload
        .max_bytes
        .unwrap_or(DEFAULT_MAX_BYTES)
        .clamp(1024, MAX_ALLOWED_BYTES);
    let max_redirects = payload.max_redirects.unwrap_or(DEFAULT_MAX_REDIRECTS).min(10);
    let raw_mode = payload.raw_mode.unwrap_or(false);
    let same_origin_only = payload.same_origin_redirects_only.unwrap_or(false);
    let extract_html = !raw_mode && payload.extract_html.unwrap_or(true);
    let extract_pdf = !raw_mode && payload.extract_pdf.unwrap_or(false);
    let max_pdf_pages = payload.max_pdf_pages.unwrap_or(DEFAULT_MAX_PDF_PAGES).max(1);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let ssrf_err = Arc::new(Mutex::new(None::<String>));

    let mut current_url = validate_url_scheme_and_ip(
        &payload.url,
        &payload.allow_ranges,
        payload.domain_policy.as_ref(),
    )?;
    let mut active_headers = payload.headers.clone();
    let mut cached_agent: Option<(HopProxyRoute, Agent)> = None;
    let mut redirects = 0usize;

    let response = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("The operation was aborted.".to_string());
        }
        let route = resolve_hop_proxy(
            &current_url,
            payload.proxy_routing.as_ref(),
            payload.proxy_url.as_deref(),
        )?;
        let agent = match &cached_agent {
            Some((prev, agent)) if *prev == route => agent,
            _ => {
                let built = build_hop_agent(
                    remaining.as_millis().clamp(100, 300_000) as u64,
                    &payload.allow_ranges,
                    &route,
                    &ssrf_err,
                )?;
                cached_agent = Some((route.clone(), built));
                &cached_agent.as_ref().unwrap().1
            }
        };

        if let Ok(mut slot) = ssrf_err.lock() {
            *slot = None;
        }
        let mut req = agent.get(current_url.as_str());
        for (k, v) in &active_headers {
            if payload.auth_cookies.is_some() && k.eq_ignore_ascii_case("cookie") {
                continue;
            }
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(cookies) = payload.auth_cookies.as_deref() {
            let cookie_header = build_hop_cookie_header(&current_url, cookies)
                .ok_or_else(|| "Authenticated fetch profile could not build a cookie header".to_string())?;
            req = req.header("Cookie", &cookie_header);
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
                    UreqError::ConnectProxyFailed(reason) => {
                        let via = route
                            .proxy_url
                            .as_deref()
                            .map(redact_proxy_url)
                            .unwrap_or_default();
                        let pin_hint = if !route.trust_remote_dns
                            && route.proxy_url.as_deref().is_some_and(|p| {
                                p.starts_with("http://") || p.starts_with("https://")
                            })
                        {
                            ". Strict DNS pinning requires CONNECT support; for an operator-controlled remote-DNS proxy, set ssrf.trustEnvProxy=true."
                        } else {
                            ""
                        };
                        format!("Proxy CONNECT failed via {via}: {reason}{pin_hint}")
                    }
                    other => format!("HTTP fetch failed: {other}"),
                });
            }
        };

        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
                if redirects >= max_redirects {
                    return Err(format!("Too many redirects fetching {current_url}"));
                }
                redirects += 1;
                let next_url = current_url
                    .join(loc.trim())
                    .map_err(|e| format!("Invalid redirect location: {e}"))?;
                let from_origin = url_origin(&current_url);
                let to_origin = url_origin(&next_url);
                let same_origin = from_origin == to_origin;
                if same_origin_only && !same_origin {
                    return Err(format!(
                        "Authenticated fetch refused cross-origin redirect: {from_origin} -> {to_origin}"
                    ));
                }
                current_url = validate_url_scheme_and_ip(
                    next_url.as_str(),
                    &payload.allow_ranges,
                    payload.domain_policy.as_ref(),
                )?;
                if !same_origin {
                    active_headers.retain(|k, _| {
                        !k.eq_ignore_ascii_case("cookie")
                            && !k.eq_ignore_ascii_case("authorization")
                            && !k.eq_ignore_ascii_case("proxy-authorization")
                    });
                }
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

    // Non-2xx responses return immediately before size-limit / MIME checks or body reads
    // unless raw_mode is enabled (raw mode returns non-2xx text bodies with status preserved).
    if !raw_mode && !(200..300).contains(&status) {
        return Ok(base("error"));
    }

    let is_html = mime_type == "text/html" || mime_type == "application/xhtml+xml";
    let is_pdf =
        is_pdf_content(&payload.url, &mime_type) || is_pdf_content(&final_url, &mime_type);

    let size_limit_error = |bytes: usize| {
        let mb = ((bytes as f64) / (1024.0 * 1024.0)).round().max(1.0) as usize;
        let mut err_res = base("error");
        err_res.error = Some(format!("Response too large ({mb}MB)"));
        err_res.failure = Some("size-limit".to_string());
        err_res
    };

    if raw_mode {
        if is_pdf && payload.pdf_max_bytes == Some(0) {
            let mut res = base("pdf");
            res.useful = Some(false);
            return Ok(res);
        }
        let raw_limit = if is_pdf {
            payload
                .pdf_max_bytes
                .unwrap_or(max_bytes)
                .clamp(1024, MAX_SPILL_BYTES)
        } else {
            max_bytes
        };
        if let Some(len) = content_length
            && len > raw_limit
        {
            if is_pdf {
                let mut res = base("pdf");
                res.failure = Some("pdf-size-limit".to_string());
                return Ok(res);
            }
            return Ok(size_limit_error(len));
        }
        if !is_text_content_type(&mime_type) {
            let mut res = base("unsupported");
            let label = if mime_type.is_empty() {
                "missing"
            } else {
                &mime_type
            };
            res.error = Some(format!("Unsupported content type in raw mode: {label}"));
            return Ok(res);
        }
        let bytes = match read_body_bounded(response.into_body().into_reader(), raw_limit)? {
            Ok(b) => b,
            Err(_) => return Ok(size_limit_error(raw_limit)),
        };
        let charset = extract_charset(&content_type);
        let text = crate::decode_html_bytes(&bytes, charset.as_deref());
        let mut res = base("text");
        res.body_text = Some(text);
        return Ok(res);
    }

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
            if let Some(len) = content_length
                && len > limit
            {
                return Ok(size_limit_error(len));
            }
            match stream_body_to_temp_file(
                response.into_body().into_reader(),
                limit,
                payload.spill_path.as_deref(),
                "img",
            )? {
                Ok(path) => res.body_path = Some(path),
                Err(_) => return Ok(size_limit_error(limit)),
            }
        }
        return Ok(res);
    }

    if let Some(len) = content_length
        && len > max_bytes
    {
        return Ok(size_limit_error(len));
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
        Err(_) => return Ok(size_limit_error(max_bytes)),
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

    fn test_payload(url: String) -> FetchAndExtractPayload {
        FetchAndExtractPayload {
            url,
            headers: HashMap::new(),
            timeout_ms: Some(3_000),
            max_bytes: None,
            max_redirects: None,
            allow_ranges: vec!["127.0.0.0/8".to_string()],
            domain_policy: None,
            proxy_url: None,
            proxy_routing: None,
            raw_mode: None,
            same_origin_redirects_only: None,
            auth_cookies: None,
            extract_html: Some(true),
            extract_pdf: Some(false),
            max_pdf_pages: None,
            pdf_max_bytes: None,
            image_max_bytes: None,
            spill_path: None,
        }
    }

    fn spawn_single_response(resp: Vec<u8>) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
            }
        });
        (addr, handle)
    }

    #[test]
    fn blocks_loopback_by_default_and_extracts_html_when_allowed() {
        let body = format!(
            "<!doctype html><html><head><title>Rust Fetch</title></head><body><article><h1>Hello</h1><p>{}</p></article></body></html>",
            "Pure Rust ureq + rustls extraction keeps raw HTML out of Node V8 heap. ".repeat(12)
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let (addr, handle) = spawn_single_response(resp.into_bytes());

        let url = format!("http://{addr}/page");
        let mut blocked_payload = test_payload(url.clone());
        blocked_payload.allow_ranges = vec![];
        let blocked = fetch_and_extract(blocked_payload);
        assert!(blocked.is_err());
        assert!(blocked.unwrap_err().contains("Blocked internal address"));

        let allowed = fetch_and_extract(test_payload(url)).unwrap();
        assert_eq!(allowed.status, 200);
        assert_eq!(allowed.kind, "html");
        assert_eq!(allowed.title.as_deref(), Some("Rust Fetch"));
        assert_eq!(allowed.useful, Some(true));
        assert!(allowed.content.unwrap().contains("Pure Rust ureq + rustls"));
        let _ = handle.join();
    }

    #[test]
    fn preserves_pdf_kind_when_extract_pdf_is_disabled() {
        let body = b"%PDF-1.7\n1 0 obj <<>> endobj\n%%EOF";
        let mut resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(body);
        let (addr, handle) = spawn_single_response(resp);

        let res = fetch_and_extract(test_payload(format!("http://{addr}/doc.pdf"))).unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.kind, "pdf");
        assert_eq!(res.useful, Some(false));
        assert!(res.body_text.is_none());
        let _ = handle.join();
    }

    #[test]
    fn strict_resolver_ignores_implicit_env_proxy() {
        let body = "hello direct without env proxy";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let (addr, handle) = spawn_single_response(resp.into_bytes());

        let prev = std::env::var_os("HTTP_PROXY");
        unsafe { std::env::set_var("HTTP_PROXY", "http://10.255.255.1:8080") };
        let mut p = test_payload(format!("http://{addr}/plain"));
        p.extract_html = Some(false);
        let res = fetch_and_extract(p);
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
        assert!(validate_url_scheme_and_ip("http://localhost:8080/secret", &[], None).is_err());
        assert!(validate_url_scheme_and_ip("http://sub.localhost./secret", &[], None).is_err());
        let resp = b"HTTP/1.1 302 Found\r\nLocation: http://localhost:1/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (addr, handle) = spawn_single_response(resp.to_vec());
        let mut p = test_payload(format!("http://{addr}/start"));
        p.extract_html = Some(false);
        let err = fetch_and_extract(p).unwrap_err();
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
                        concat!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\n",
                            "Content-Length: 6291456\r\nConnection: close\r\n\r\n"
                        )
                    } else {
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

        let mut p1 = test_payload(format!("http://{addr}/large-report"));
        p1.max_bytes = Some(5 * 1024 * 1024);
        let large_pdf = fetch_and_extract(p1).unwrap();
        assert_eq!(large_pdf.status, 200);
        assert_eq!(large_pdf.kind, "pdf");
        assert!(large_pdf.error.is_none());

        let mut p2 = test_payload(format!("http://{addr}/paper.pdf"));
        p2.max_bytes = Some(5 * 1024 * 1024);
        let octet_pdf = fetch_and_extract(p2).unwrap();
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

        let mut p_pdf = test_payload(format!("http://{addr}/download"));
        p_pdf.pdf_max_bytes = Some(1024 * 1024);
        p_pdf.image_max_bytes = Some(1024 * 1024);
        let pdf_res = fetch_and_extract(p_pdf).unwrap();
        assert_eq!(pdf_res.kind, "pdf");
        let pdf_path = pdf_res.body_path.expect("expected spilled pdf temp file");
        assert_eq!(std::fs::read(&pdf_path).unwrap(), pdf_bytes);
        let _ = std::fs::remove_file(&pdf_path);

        let mut p_img = test_payload(format!("http://{addr}/photo"));
        p_img.pdf_max_bytes = Some(1024 * 1024);
        p_img.image_max_bytes = Some(1024 * 1024);
        let img_res = fetch_and_extract(p_img).unwrap();
        assert_eq!(img_res.kind, "image");
        let img_path = img_res.body_path.expect("expected spilled image temp file");
        assert_eq!(std::fs::read(&img_path).unwrap(), png_bytes);
        let _ = std::fs::remove_file(&img_path);

        let cf_res = fetch_and_extract(test_payload(format!("http://{addr}/cf"))).unwrap();
        assert_eq!(cf_res.status, 200);
        assert!(cf_res.is_cloudflare);

        let mut p_404 = test_payload(format!("http://{addr}/missing"));
        p_404.max_bytes = Some(1024);
        let not_found = fetch_and_extract(p_404).unwrap();
        assert_eq!(not_found.status, 404);
        assert!(not_found.failure.is_none());
        let _ = handle.join();
    }

    #[test]
    fn enforces_domain_policy_raw_mode_and_auth_cookie_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_cookies = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_cookies);
        let handle = thread::spawn(move || {
            for _ in 0..5 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req_buf = [0u8; 2048];
                    let n = stream.read(&mut req_buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if let Some(cookie_line) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                    {
                        seen_clone
                            .lock()
                            .unwrap()
                            .push(cookie_line[7..].trim().to_string());
                    }
                    let resp = if first_line.contains("GET /raw-404 ") {
                        concat!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\n",
                            "Content-Length: 12\r\nConnection: close\r\n\r\nraw 404 body"
                        )
                        .to_string()
                    } else if first_line.contains("GET /raw-bin ") {
                        concat!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n",
                            "Content-Length: 4\r\nConnection: close\r\n\r\n\x00\x01\x02\x03"
                        )
                        .to_string()
                    } else if first_line.contains("GET /start/page ") {
                        "HTTP/1.1 302 Found\r\nLocation: /next/page\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else if first_line.contains("GET /next/page ") {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nauthed-ok!".to_string()
                    } else {
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.2:80/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }
        });

        // 1. Domain policy blocks disallowed host before connecting.
        let mut p_policy = test_payload(format!("http://{addr}/blocked"));
        p_policy.domain_policy = Some(DomainPolicy {
            allow: vec!["example.com".to_string()],
            deny: vec![],
        });
        let err = fetch_and_extract(p_policy).unwrap_err();
        assert!(err.contains("Hostname not allowed by fetch_content domain policy"));

        // 2. Raw mode preserves non-2xx text bodies and rejects binary content types.
        let mut p_raw_404 = test_payload(format!("http://{addr}/raw-404"));
        p_raw_404.raw_mode = Some(true);
        let raw_404 = fetch_and_extract(p_raw_404).unwrap();
        assert_eq!(raw_404.status, 404);
        assert_eq!(raw_404.kind, "text");
        assert_eq!(raw_404.body_text.as_deref(), Some("raw 404 body"));

        let mut p_raw_bin = test_payload(format!("http://{addr}/raw-bin"));
        p_raw_bin.raw_mode = Some(true);
        let raw_bin = fetch_and_extract(p_raw_bin).unwrap();
        assert_eq!(raw_bin.kind, "unsupported");
        assert!(raw_bin
            .error
            .as_deref()
            .unwrap_or("")
            .contains("Unsupported content type in raw mode: application/octet-stream"));

        // 3. Auth cookies recompute per same-origin redirect hop.
        let mut p_auth = test_payload(format!("http://{addr}/start/page"));
        p_auth.raw_mode = Some(true);
        p_auth.same_origin_redirects_only = Some(true);
        p_auth.auth_cookies = Some(vec![
            AuthCookieEntry {
                name: "start".to_string(),
                value: "1".to_string(),
                path: "/start".to_string(),
            },
            AuthCookieEntry {
                name: "next".to_string(),
                value: "2".to_string(),
                path: "/next".to_string(),
            },
        ]);
        let authed = fetch_and_extract(p_auth).unwrap();
        assert_eq!(authed.body_text.as_deref(), Some("authed-ok!"));
        assert_eq!(
            *seen_cookies.lock().unwrap(),
            vec!["start=1".to_string(), "next=2".to_string()]
        );

        // 4. Cross-origin redirect refused when same_origin_redirects_only is set.
        let mut p_cross = test_payload(format!("http://{addr}/cross"));
        p_cross.same_origin_redirects_only = Some(true);
        let cross_err = fetch_and_extract(p_cross).unwrap_err();
        assert!(cross_err.contains("Authenticated fetch refused cross-origin redirect"));

        let _ = handle.join();
    }

    #[test]
    fn resolves_per_hop_proxy_routing_and_connect_pinning() {
        let u = Url::parse("http://api.example.com:8080/v1").unwrap();
        let cfg = ProxyRoutingConfig {
            env_http_proxy: Some("http://127.0.0.1:9999".to_string()),
            no_proxy: Some("api.example.com:8080".to_string()),
            trust_env_proxy: true,
            ..Default::default()
        };
        let bypassed = resolve_hop_proxy(&u, Some(&cfg), None).unwrap();
        assert_eq!(bypassed.proxy_url, None);
        assert!(!bypassed.trust_remote_dns);

        let u2 = Url::parse("http://api.example.com:9090/v1").unwrap();
        let routed = resolve_hop_proxy(&u2, Some(&cfg), None).unwrap();
        assert_eq!(routed.proxy_url.as_deref(), Some("http://127.0.0.1:9999/"));
        assert!(routed.trust_remote_dns);

        // Mock HTTP CONNECT proxy verifying CONNECT authority + tunnel forwarding.
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = origin.accept() {
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req);
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nvia-tunnel";
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let tunnels = Arc::new(Mutex::new(Vec::<String>::new()));
        let tunnels_clone = Arc::clone(&tunnels);
        let proxy_handle = thread::spawn(move || {
            if let Ok((mut client, _)) = proxy.accept() {
                let mut buf = [0u8; 1024];
                let n = client.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let target = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                tunnels_clone.lock().unwrap().push(target.clone());
                let mut upstream = std::net::TcpStream::connect(&target).unwrap();
                let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                let _ = client.flush();
                let mut c_read = client.try_clone().unwrap();
                let mut u_write = upstream.try_clone().unwrap();
                let t1 = thread::spawn(move || {
                    let _ = std::io::copy(&mut c_read, &mut u_write);
                });
                let _ = std::io::copy(&mut upstream, &mut client);
                let _ = t1.join();
            }
        });

        // Target uses non-loopback check bypass via legacy proxy_url? Use 127.0.0.2 with allow_ranges
        // or test explicit_proxy on non-loopback? Loopback bypasses proxy by policy, so test via
        // proxy_url (direct CONNECT proxy) targeting 127.0.0.1.
        let mut p_tunnel = test_payload(format!("http://{origin_addr}/proxied"));
        p_tunnel.proxy_url = Some(format!("http://{proxy_addr}"));
        p_tunnel.raw_mode = Some(true);
        let res = fetch_and_extract(p_tunnel).unwrap();
        assert_eq!(res.body_text.as_deref(), Some("via-tunnel"));
        assert_eq!(*tunnels.lock().unwrap(), vec![origin_addr.to_string()]);
        let _ = proxy_handle.join();
        let _ = origin_handle.join();
    }
}
