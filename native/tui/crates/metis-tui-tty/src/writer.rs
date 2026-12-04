//! ConPTY-safe chunked terminal writer (`<= 16 KiB`), DEC 2026 sync output, and OSC/CSI formatters.

use std::fmt;
use std::io;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use sha2::{Digest, Sha256};

/// Hard per-write byte cap for Windows ConPTY hosts, which lose viewport tracking on larger writes.
pub const MAX_CONPTY_WRITE_CHUNK_BYTES: usize = 16_384;

pub const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
pub const EXIT_ALT_SCREEN: &str = "\x1b[?1049l";
pub const DISABLE_AUTOWRAP: &str = "\x1b[?7l";
pub const ENABLE_AUTOWRAP: &str = "\x1b[?7h";
pub const HIDE_CURSOR: &str = "\x1b[?25l";
pub const SHOW_CURSOR: &str = "\x1b[?25h";
pub const CLEAR_SCREEN_HOME: &str = "\x1b[2J\x1b[H";
pub const CLEAR_LINE: &str = "\x1b[K";
pub const CLEAR_FROM_CURSOR: &str = "\x1b[J";

pub const ENABLE_BRACKETED_PASTE: &str = "\x1b[?2004h";
pub const DISABLE_BRACKETED_PASTE: &str = "\x1b[?2004l";

pub const BEGIN_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026h";
pub const END_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";

pub const ENABLE_BUTTON_MOTION_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1004h\x1b[?1006h";
pub const ENABLE_ALL_MOTION_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1004h\x1b[?1006h";
pub const DISABLE_MOUSE: &str = "\x1b[?1006l\x1b[?1004l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

pub const PROGRAM_STATUS_QUERY: &str = "\x1b]7501;?\x1b\\";
pub const PROGRAM_RESUME_TOKEN_ENV: &str = "OSC7577_TOKEN";

const MAX_PROGRAM_STATUS_MESSAGE_BYTES: usize = 2048;
const MAX_PROGRAM_RESUME_SEQUENCE_BYTES: usize = 2048;
const MAX_PROGRAM_RESUME_ARGV_ELEMENTS: usize = 64;
const TMUX_SYNC_RENEWAL_INTERVAL: Duration = Duration::from_millis(200);

/// Environment lookup helper so detection logic is deterministically testable without env mutation.
pub trait EnvLookup {
    fn get(&self, key: &str) -> Option<String>;
}

/// Real process environment lookup.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// Returns `true` when running inside tmux, zellij, or GNU screen where `?1003h` all-motion tracking
/// would flood the multiplexer and cause lag.
pub fn is_multiplexer_env(env: &impl EnvLookup) -> bool {
    if env.get("TMUX").is_some() || env.get("ZELLIJ").is_some() || env.get("STY").is_some() {
        return true;
    }
    let term = env.get("TERM").unwrap_or_default().to_ascii_lowercase();
    term.starts_with("tmux") || term.starts_with("screen")
}

/// Select the appropriate SGR mouse enable sequence, gating `?1003h` outside tmux/zellij/screen.
pub fn mouse_enable_sequence(env: &impl EnvLookup) -> &'static str {
    if is_multiplexer_env(env) {
        ENABLE_BUTTON_MOTION_MOUSE
    } else {
        ENABLE_ALL_MOTION_MOUSE
    }
}

/// Policy for DEC 2026 synchronized output (`\x1b[?2026h` .. `\x1b[?2026l`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutputPolicy {
    /// Wrap each frame with `\x1b[?2026h` .. `\x1b[?2026l`.
    Enabled,
    /// Wrap frames for tmux and renew the sync gate on long/chunked frames so tmux's ~1s timeout
    /// does not flush partial output mid-frame.
    TmuxRenew,
    /// Do not emit DEC 2026 markers (unsupported terminals or explicit opt-out).
    Disabled,
}

impl SyncOutputPolicy {
    /// Detect DEC 2026 policy from environment variables.
    pub fn detect(env: &impl EnvLookup) -> Self {
        if let Some(val) = env.get("PI_TUI_SYNC_OUTPUT") {
            match val.as_str() {
                "0" | "false" | "off" => return Self::Disabled,
                "1" | "true" | "on" => return Self::Enabled,
                _ => {}
            }
        }
        let term = env.get("TERM").unwrap_or_default().to_ascii_lowercase();
        if term == "dumb" || term.starts_with("screen") || env.get("STY").is_some() {
            return Self::Disabled;
        }
        if env.get("TMUX").is_some() || term.starts_with("tmux") {
            return Self::TmuxRenew;
        }
        Self::Enabled
    }
}

/// DECSCUSR cursor shapes (`\x1b[<n> q`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Default = 0,
    BlinkingBlock = 1,
    SteadyBlock = 2,
    BlinkingUnderline = 3,
    SteadyUnderline = 4,
    BlinkingBar = 5,
    SteadyBar = 6,
}

impl CursorShape {
    pub const fn as_sequence(self) -> &'static str {
        match self {
            Self::Default => "\x1b[0 q",
            Self::BlinkingBlock => "\x1b[1 q",
            Self::SteadyBlock => "\x1b[2 q",
            Self::BlinkingUnderline => "\x1b[3 q",
            Self::SteadyUnderline => "\x1b[4 q",
            Self::BlinkingBar => "\x1b[5 q",
            Self::SteadyBar => "\x1b[6 q",
        }
    }
}

/// Relative vertical cursor movement (`lines < 0` moves up, `lines > 0` moves down).
pub fn format_move_by(lines: i32) -> String {
    if lines > 0 {
        format!("\x1b[{lines}B")
    } else if lines < 0 {
        format!("\x1b[{}A", lines.unsigned_abs())
    } else {
        String::new()
    }
}

/// Replace each contiguous run of C0 (`0x00..=0x1F`) and DEL/C1 (`0x7F..=0x9F`) control characters
/// with a single ASCII space.
pub fn replace_control_characters(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ctrl = false;
    for ch in input.chars() {
        let code = ch as u32;
        if code <= 0x1F || (0x7F..=0x9F).contains(&code) {
            if !in_ctrl {
                out.push(' ');
                in_ctrl = true;
            }
        } else {
            in_ctrl = false;
            out.push(ch);
        }
    }
    out
}

/// Format an OSC 0 window title sequence with C0/C1 control characters sanitized.
pub fn format_osc_title(title: &str) -> String {
    format!("\x1b]0;{}\x07", replace_control_characters(title))
}

/// OSC 9;4 terminal progress indicator states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    Clear,
    Normal(u8),
    Error(u8),
    Indeterminate,
    Paused(u8),
}

/// Format an OSC 9;4 progress indicator sequence.
pub fn format_progress(state: ProgressState) -> String {
    match state {
        ProgressState::Clear => "\x1b]9;4;0\x07".to_string(),
        ProgressState::Normal(pct) => format!("\x1b]9;4;1;{}\x07", pct.min(100)),
        ProgressState::Error(pct) => format!("\x1b]9;4;2;{}\x07", pct.min(100)),
        ProgressState::Indeterminate => "\x1b]9;4;3\x07".to_string(),
        ProgressState::Paused(pct) => format!("\x1b]9;4;4;{}\x07", pct.min(100)),
    }
}

/// OSC 7501 Program Status states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramStatusState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
    Clear,
}

impl ProgramStatusState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
            Self::Clear => "clear",
        }
    }
}

/// Reason a program is blocked (OSC 7501 `kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl BlockedKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }
}

/// Structured OSC 7501 Program Status report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatus {
    pub state: ProgramStatusState,
    pub app: Option<String>,
    pub kind: Option<BlockedKind>,
    pub message: Option<String>,
}

fn is_valid_program_status_app(app: &str) -> bool {
    !app.is_empty()
        && app.len() <= 32
        && app.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Format an OSC 7501 program status escape sequence.
pub fn format_program_status(status: &ProgramStatus) -> String {
    let mut pairs = Vec::with_capacity(4);
    pairs.push(format!("state={}", status.state.as_str()));
    if let Some(app) = status.app.as_deref()
        && is_valid_program_status_app(app)
    {
        pairs.push(format!("app={app}"));
    }
    if status.state == ProgramStatusState::Blocked
        && let Some(kind) = status.kind
    {
        pairs.push(format!("kind={}", kind.as_str()));
    }
    if let Some(msg) = status.message.as_deref() {
        let sanitized = replace_control_characters(msg);
        let trimmed = sanitized.trim();
        let bounded = truncate_utf8_bytes(trimmed, MAX_PROGRAM_STATUS_MESSAGE_BYTES);
        if !bounded.is_empty() {
            pairs.push(format!("msg={}", BASE64_STD.encode(bounded.as_bytes())));
        }
    }
    format!("\x1b]7501;{}\x1b\\", pairs.join(":"))
}

/// Private, redacted authentication token for OSC 7577 Program Resume reports.
///
/// Never expose this token to child processes, host backends, or diagnostic logs.
#[derive(Clone, PartialEq, Eq)]
pub struct ProgramResumeToken(String);

impl ProgramResumeToken {
    /// Wrap a non-empty token string. Returns `None` if empty.
    pub fn new(token: String) -> Option<Self> {
        if token.is_empty() { None } else { Some(Self(token)) }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProgramResumeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProgramResumeToken([REDACTED])")
    }
}

/// Remove `OSC7577_TOKEN` from the current process environment and return it privately.
///
/// Must be called early at startup (single-threaded) before spawning any child processes so
/// descendants cannot inherit the token and hijack terminal resume registration.
pub fn take_program_resume_token_from_process_env() -> Option<ProgramResumeToken> {
    let token = std::env::var(PROGRAM_RESUME_TOKEN_ENV).ok();
    // SAFETY: Caller invokes this at process startup before spawning child threads/processes to
    // prevent credential leakage of `OSC7577_TOKEN` into child environments.
    unsafe {
        std::env::remove_var(PROGRAM_RESUME_TOKEN_ENV);
    }
    token.and_then(ProgramResumeToken::new)
}

/// Command to register via OSC 7577 Program Resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramResumeCommand {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

/// Sender identity for OSC 7577 Program Resume reports.
#[derive(Debug, Clone)]
pub struct ProgramResumeSender {
    pub token: ProgramResumeToken,
    pub pid: u32,
    pub time_secs: u64,
}

fn has_control_character(text: &str) -> bool {
    text.chars().any(|c| {
        let code = c as u32;
        code <= 0x1F || (0x7F..=0x9F).contains(&code)
    })
}

fn is_absolute_resume_path(path: &str) -> bool {
    if path.starts_with('/') || path.starts_with("\\\\") {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/')
}

fn is_reportable_resume_command(cmd: &ProgramResumeCommand) -> bool {
    let Some(program) = cmd.argv.first() else {
        return false;
    };
    if cmd.argv.len() > MAX_PROGRAM_RESUME_ARGV_ELEMENTS {
        return false;
    }
    let is_bare_name =
        !program.is_empty() && !program.starts_with('-') && !program.contains('/') && !program.contains('\\');
    if !is_bare_name && !is_absolute_resume_path(program) {
        return false;
    }
    if let Some(cwd) = cmd.cwd.as_deref()
        && (!is_absolute_resume_path(cwd) || has_control_character(cwd))
    {
        return false;
    }
    cmd.argv.iter().all(|arg| !has_control_character(arg))
}

fn format_program_resume_report(pairs: &[String], sender: &ProgramResumeSender) -> String {
    let mut parts = Vec::with_capacity(2 + pairs.len());
    parts.push(format!("pid={}", sender.pid));
    parts.push(format!("time={}", sender.time_secs));
    parts.extend(pairs.iter().cloned());
    let body = parts.join(":");
    // Spec uses plain SHA-256 of `"{body}:{token}"` so shell scripts can compute it with sha256sum.
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(sender.token.as_str().as_bytes());
    let digest = hasher.finalize();
    let mut mac = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut mac, "{byte:02x}");
    }
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

/// Encode an OSC 7577 program resume report. Returns `None` if the command violates protocol limits.
pub fn format_program_resume(cmd: &ProgramResumeCommand, sender: &ProgramResumeSender) -> Option<String> {
    if !is_reportable_resume_command(cmd) {
        return None;
    }
    let encoded_argv = cmd
        .argv
        .iter()
        .map(|arg| BASE64_STD.encode(arg.as_bytes()))
        .collect::<Vec<_>>()
        .join(",");
    let mut pairs = vec![format!("argv={encoded_argv}")];
    if let Some(cwd) = cmd.cwd.as_deref() {
        pairs.push(format!("cwd={}", BASE64_STD.encode(cwd.as_bytes())));
    }
    let seq = format_program_resume_report(&pairs, sender);
    (seq.len() <= MAX_PROGRAM_RESUME_SEQUENCE_BYTES).then_some(seq)
}

/// Encode an OSC 7577 report that clears any previously registered resume command.
pub fn format_program_resume_clear(sender: &ProgramResumeSender) -> String {
    format_program_resume_report(&["clear=1".to_string()], sender)
}

/// Choose the safe cut point in `data` (strictly `<= max_bytes`) preferring row boundaries (`\n` or
/// standalone `\r`), then avoiding splitting UTF-8 codepoints or trailing `\r\n` pairs.
pub fn conpty_cut_point(data: &[u8], max_bytes: usize) -> usize {
    debug_assert!(max_bytes > 0);
    if data.len() <= max_bytes {
        return data.len();
    }
    let mut limit = max_bytes;
    // Never separate a `\r\n` pair across chunks.
    if limit > 1 && data[limit - 1] == b'\r' && data.get(limit) == Some(&b'\n') {
        limit -= 1;
    }
    // First preference: end right after the last row boundary (`\n` or non-CRLF `\r`).
    if let Some(pos) = memchr::memrchr2(b'\n', b'\r', &data[..limit]) {
        return pos + 1;
    }
    // Fallback for a single row exceeding `max_bytes`: avoid splitting mid-UTF-8 character.
    let mut cut = limit;
    while cut > 0 && (data[cut] & 0b1100_0000) == 0b1000_0000 {
        cut -= 1;
    }
    if cut == 0 {
        // Malformed UTF-8 leading continuation bytes: guarantee forward progress.
        return limit;
    }
    // Also avoid splitting a short trailing CSI/OSC escape sequence at the seam if we can step back.
    if let Some(esc_pos) = find_unclosed_escape_near_end(&data[..cut])
        && esc_pos > 0
    {
        return esc_pos;
    }
    cut
}

/// Scan up to 64 bytes before the cut for an ESC that starts an unfinished ANSI sequence.
fn find_unclosed_escape_near_end(prefix: &[u8]) -> Option<usize> {
    let scan_start = prefix.len().saturating_sub(64);
    let esc_rel = memchr::memrchr(0x1b, &prefix[scan_start..])?;
    let esc_pos = scan_start + esc_rel;
    let tail = &prefix[esc_pos + 1..];
    if tail.is_empty() {
        return Some(esc_pos);
    }
    match tail[0] {
        b'[' => {
            let complete = tail.len() >= 2 && (0x40..=0x7E).contains(&tail[tail.len() - 1]);
            (!complete).then_some(esc_pos)
        }
        b']' => {
            let complete = tail.ends_with(b"\x07") || tail.ends_with(b"\x1b\\");
            (!complete).then_some(esc_pos)
        }
        b'P' | b'_' => {
            let complete = tail.ends_with(b"\x1b\\");
            (!complete).then_some(esc_pos)
        }
        _ => None,
    }
}

/// Iterator yielding ConPTY-safe byte chunks, each strictly `<= max_chunk_bytes`.
pub struct ConPtyChunks<'a> {
    remaining: &'a [u8],
    max_chunk_bytes: usize,
}

impl<'a> Iterator for ConPtyChunks<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.is_empty() {
            return None;
        }
        let cut = conpty_cut_point(self.remaining, self.max_chunk_bytes);
        let (head, tail) = self.remaining.split_at(cut);
        self.remaining = tail;
        Some(head)
    }
}

/// Split `data` into ConPTY-safe chunks (`<= 16_384` bytes) respecting row and UTF-8 boundaries.
pub fn split_conpty_chunks(data: &[u8]) -> ConPtyChunks<'_> {
    split_conpty_chunks_with_cap(data, MAX_CONPTY_WRITE_CHUNK_BYTES)
}

/// Split `data` into chunks bounded by `max_chunk_bytes` (clamped to `1..=MAX_CONPTY_WRITE_CHUNK_BYTES`).
pub fn split_conpty_chunks_with_cap(data: &[u8], max_chunk_bytes: usize) -> ConPtyChunks<'_> {
    let cap = max_chunk_bytes.clamp(1, MAX_CONPTY_WRITE_CHUNK_BYTES);
    ConPtyChunks { remaining: data, max_chunk_bytes: cap }
}

/// High-level frame writer that enforces ConPTY `<= 16 KiB` chunking and DEC 2026 synchronization.
#[derive(Debug, Clone)]
pub struct TerminalWriter {
    sync_policy: SyncOutputPolicy,
    max_chunk_bytes: usize,
    tmux_renew_interval: Duration,
}

impl Default for TerminalWriter {
    fn default() -> Self {
        Self::new(SyncOutputPolicy::Enabled)
    }
}

impl TerminalWriter {
    pub fn new(sync_policy: SyncOutputPolicy) -> Self {
        Self {
            sync_policy,
            max_chunk_bytes: MAX_CONPTY_WRITE_CHUNK_BYTES,
            tmux_renew_interval: TMUX_SYNC_RENEWAL_INTERVAL,
        }
    }

    pub fn from_env(env: &impl EnvLookup) -> Self {
        Self::new(SyncOutputPolicy::detect(env))
    }

    pub fn with_max_chunk_bytes(mut self, max_chunk_bytes: usize) -> Self {
        self.max_chunk_bytes = max_chunk_bytes.clamp(16, MAX_CONPTY_WRITE_CHUNK_BYTES);
        self
    }

    pub fn with_tmux_renew_interval(mut self, interval: Duration) -> Self {
        self.tmux_renew_interval = interval;
        self
    }

    pub fn sync_policy(&self) -> SyncOutputPolicy {
        self.sync_policy
    }

    /// Write raw bytes through `sink`, strictly capping each sink call to `<= max_chunk_bytes`.
    pub fn write_chunked<F>(&self, data: &[u8], mut sink: F) -> io::Result<()>
    where
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        for chunk in split_conpty_chunks_with_cap(data, self.max_chunk_bytes) {
            sink(chunk)?;
        }
        Ok(())
    }

    /// Write a complete rendered frame, wrapping in DEC 2026 synchronized output according to policy
    /// while keeping every individual sink write `<= max_chunk_bytes`.
    pub fn write_frame<F>(&self, frame: &[u8], mut sink: F) -> io::Result<()>
    where
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        match self.sync_policy {
            SyncOutputPolicy::Disabled => self.write_chunked(frame, sink),
            SyncOutputPolicy::Enabled => {
                let begin = BEGIN_SYNCHRONIZED_OUTPUT.as_bytes();
                let end = END_SYNCHRONIZED_OUTPUT.as_bytes();
                if begin.len() + frame.len() + end.len() <= self.max_chunk_bytes {
                    let mut combined = Vec::with_capacity(begin.len() + frame.len() + end.len());
                    combined.extend_from_slice(begin);
                    combined.extend_from_slice(frame);
                    combined.extend_from_slice(end);
                    sink(&combined)
                } else {
                    sink(begin)?;
                    let res = self.write_chunked(frame, &mut sink);
                    let end_res = sink(end);
                    res.and(end_res)
                }
            }
            SyncOutputPolicy::TmuxRenew => {
                let begin = BEGIN_SYNCHRONIZED_OUTPUT.as_bytes();
                let end = END_SYNCHRONIZED_OUTPUT.as_bytes();
                if begin.len() + frame.len() + end.len() <= self.max_chunk_bytes {
                    let mut combined = Vec::with_capacity(begin.len() + frame.len() + end.len());
                    combined.extend_from_slice(begin);
                    combined.extend_from_slice(frame);
                    combined.extend_from_slice(end);
                    return sink(&combined);
                }
                sink(begin)?;
                let mut last_sync = Instant::now();
                for chunk in split_conpty_chunks_with_cap(frame, self.max_chunk_bytes) {
                    if last_sync.elapsed() >= self.tmux_renew_interval {
                        // Renew tmux's sync window before writing the next chunk.
                        sink(begin)?;
                        last_sync = Instant::now();
                    }
                    if let Err(err) = sink(chunk) {
                        let _ = sink(end);
                        return Err(err);
                    }
                }
                sink(end)
            }
        }
    }
}
