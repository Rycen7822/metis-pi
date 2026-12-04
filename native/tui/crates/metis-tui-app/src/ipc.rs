//! Dual-lane asynchronous IPC client over private Unix Domain Sockets (`0o600` + `SO_PEERCRED`)
//! or Windows Overlapped Named Pipes (raw Win32 FFI matching `metis-helper/src/ipc.rs`).
//!
//! Splits read and write tasks so high-priority control frames (`boot.reply`, `turn.abort`,
//! `decision.reply`, `op.cancel`, `session.*`) never block behind streaming deltas or slow
//! responses, automatically replenishes host flow-control credits, and coalesces contiguous
//! inbound `block.delta` chunks within an 8–16ms window.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metis_tui_protocol::{
    AckPayload, BinaryFrame, BlockDeltaPayload, CreditPayload, DEFAULT_CONTROL_CREDIT_BYTES,
    DEFAULT_DATA_CREDIT_BYTES, DEFAULT_MAX_BINARY_FRAME_BYTES, DEFAULT_MAX_JSON_LINE_BYTES,
    DualLaneScheduler, Lane, Message, WireDecoder, WireEnvelope, WireFrame, encode_json_line,
};
use tokio::sync::mpsc;

pub const DEFAULT_DELTA_COALESCE_WINDOW: Duration = Duration::from_millis(12);
const OUTBOUND_CONTROL_CAP: usize = 256;
const OUTBOUND_DATA_CAP: usize = 512;
const INBOUND_EVENT_CAP: usize = 1024;
const CREDIT_REPLENISH_THRESHOLD: usize = 64 * 1024;

static ENDPOINT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Private per-invocation IPC endpoint between Rust frontend and Node headless host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcEndpoint {
    Unix(PathBuf),
    NamedPipe(String),
}

impl IpcEndpoint {
    /// Allocate a fresh, private per-invocation endpoint path/name.
    pub fn for_invocation() -> io::Result<Self> {
        let pid = std::process::id();
        let seq = ENDPOINT_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        #[cfg(unix)]
        {
            use std::fs;
            use std::os::unix::fs::{MetadataExt, PermissionsExt};

            let uid = unsafe { libc::geteuid() };
            let root = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let dir = root.join(format!("metis-tui-{uid}"));
            fs::create_dir_all(&dir)?;
            let meta = fs::symlink_metadata(&dir)?;
            if !meta.file_type().is_dir() || meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("IPC directory {} is not a private directory owned by uid {uid}", dir.display()),
                ));
            }
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
            Ok(Self::Unix(dir.join(format!("host-{pid}-{seq}-{nanos:x}.sock"))))
        }

        #[cfg(windows)]
        {
            Ok(Self::NamedPipe(format!(r"\\.\pipe\metis-tui-{pid}-{seq}-{nanos:x}")))
        }
    }

    /// CLI flag and argument value understood by `src/tui-host/entry.ts` (`parseNativeHostArgs`).
    pub fn cli_flag_and_value(&self) -> (&'static str, String) {
        match self {
            Self::Unix(path) => ("--socket", path.display().to_string()),
            Self::NamedPipe(name) => ("--pipe", name.clone()),
        }
    }

    /// Best-effort cleanup for Unix socket files after host termination.
    pub fn cleanup(&self) {
        if let Self::Unix(path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Validates that a Windows named pipe path targets strictly the local machine (`\\.\pipe\...`).
pub fn is_local_named_pipe(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (lower.starts_with(r"\\.\pipe\") || lower.starts_with("//./pipe/")) && name.len() > 9
}

/// Events delivered from the IPC reader task to the TUI application loop.
#[derive(Debug, Clone)]
pub enum IpcEvent {
    Envelope(Box<WireEnvelope>),
    Binary(BinaryFrame),
    ProtocolError(String),
    Disconnected { reason: String },
}

/// Errors returned by IPC connect or send operations.
#[derive(Debug)]
pub enum IpcError {
    Io(io::Error),
    InvalidEndpoint(String),
    Closed,
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "IPC I/O error: {err}"),
            Self::InvalidEndpoint(msg) => write!(f, "invalid IPC endpoint: {msg}"),
            Self::Closed => write!(f, "IPC channel closed"),
        }
    }
}

impl std::error::Error for IpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for IpcError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Coalesces contiguous `block.delta` frames for the same `(run_id, live_id, part_id, block_kind)`
/// within a bounded window while letting control messages flush immediately without delay.
#[derive(Debug)]
pub struct DeltaCoalescer {
    window: Duration,
    pending: Option<(WireEnvelope, Instant)>,
}

impl DeltaCoalescer {
    pub fn new(window: Duration) -> Self {
        Self { window, pending: None }
    }

    /// Earliest instant at which a buffered delta should be flushed.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|(_, since)| *since + self.window)
    }

    /// Push an incoming envelope, returning zero, one, or two envelopes ready for immediate delivery.
    pub fn push(&mut self, env: WireEnvelope, now: Instant) -> Vec<WireEnvelope> {
        let mut out = Vec::new();
        if env.lane == Lane::Data
            && let Message::BlockDelta(next_delta) = &env.message
        {
            if let Some((prev_env, _since)) = &mut self.pending
                && let Message::BlockDelta(prev_delta) = &mut prev_env.message
                && can_coalesce_deltas(prev_delta, next_delta)
            {
                prev_delta.delta.push_str(&next_delta.delta);
                prev_env.seq = env.seq.or(prev_env.seq);
                return out;
            }
            if let Some((prev_env, _)) = self.pending.take() {
                out.push(prev_env);
            }
            self.pending = Some((env, now));
            return out;
        }

        // Control messages and non-delta structural frames flush pending deltas first so ordering holds.
        if let Some((prev_env, _)) = self.pending.take() {
            out.push(prev_env);
        }
        out.push(env);
        out
    }

    /// Flush the pending delta if its coalescing window has elapsed.
    pub fn flush_if_due(&mut self, now: Instant) -> Option<WireEnvelope> {
        let (_, since) = self.pending.as_ref()?;
        if now.duration_since(*since) >= self.window {
            self.pending.take().map(|(env, _)| env)
        } else {
            None
        }
    }

    /// Force-flush any buffered delta immediately (e.g. before binary frame or disconnect).
    pub fn flush(&mut self) -> Option<WireEnvelope> {
        self.pending.take().map(|(env, _)| env)
    }
}

const MAX_COALESCED_DELTA_BYTES: usize = 256 * 1024;

fn can_coalesce_deltas(prev: &BlockDeltaPayload, next: &BlockDeltaPayload) -> bool {
    let expected_offset = prev.offset.saturating_add(prev.delta.len() as u64);
    prev.delta.len().saturating_add(next.delta.len()) <= MAX_COALESCED_DELTA_BYTES
        && prev.run_id == next.run_id
        && prev.live_id == next.live_id
        && prev.part_id == next.part_id
        && prev.block_kind == next.block_kind
        && next.offset == expected_offset
}

/// Client handle for sending prioritized control/data envelopes and receiving decoded host events.
pub struct IpcClient {
    control_tx: mpsc::Sender<WireEnvelope>,
    data_tx: mpsc::Sender<WireEnvelope>,
    event_rx: mpsc::Receiver<IpcEvent>,
    req_counter: Arc<AtomicU64>,
    #[cfg(windows)]
    _pipe_shutdown: Option<windows_pipe::PipeCancelGuard>,
}

/// Cloneable sender half so UI helpers or background tasks can send control frames without locks.
#[derive(Clone)]
pub struct IpcSender {
    control_tx: mpsc::Sender<WireEnvelope>,
    data_tx: mpsc::Sender<WireEnvelope>,
    req_counter: Arc<AtomicU64>,
}

impl IpcSender {
    pub fn next_request_id(&self) -> String {
        let n = self.req_counter.fetch_add(1, Ordering::Relaxed);
        format!("req-{n}")
    }

    pub async fn send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        let env = WireEnvelope::control(id, None, message);
        self.control_tx.send(env).await.map_err(|_| IpcError::Closed)
    }

    pub fn try_send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        let env = WireEnvelope::control(id, None, message);
        self.control_tx.try_send(env).map_err(|_| IpcError::Closed)
    }

    pub async fn send_data(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        let env = WireEnvelope::data(id, None, message);
        self.data_tx.send(env).await.map_err(|_| IpcError::Closed)
    }

    pub fn try_send_envelope(&self, env: WireEnvelope) -> Result<(), IpcError> {
        if env.lane == Lane::Control {
            self.control_tx.try_send(env).map_err(|_| IpcError::Closed)
        } else {
            self.data_tx.try_send(env).map_err(|_| IpcError::Closed)
        }
    }

    pub fn send_credit(&self, lane: Lane, bytes: u32) -> Result<(), IpcError> {
        self.try_send_control(None, Message::Credit(CreditPayload { lane, bytes }))
    }

    pub fn send_ack(&self, lane: Lane, through_seq: u64) -> Result<(), IpcError> {
        self.try_send_control(None, Message::Ack(AckPayload { lane, through_seq }))
    }
}

impl IpcClient {
    /// Connect to a host listening on `endpoint` (Unix UDS with `SO_PEERCRED` or Win32 Overlapped Pipe).
    pub async fn connect(endpoint: &IpcEndpoint) -> Result<Self, IpcError> {
        Self::connect_with_window(endpoint, DEFAULT_DELTA_COALESCE_WINDOW).await
    }

    /// Connect with a custom inbound `block.delta` coalescing window.
    pub async fn connect_with_window(
        endpoint: &IpcEndpoint,
        coalesce_window: Duration,
    ) -> Result<Self, IpcError> {
        match endpoint {
            #[cfg(unix)]
            IpcEndpoint::Unix(path) => connect_unix_client(path, coalesce_window).await,
            #[cfg(not(unix))]
            IpcEndpoint::Unix(path) => Err(IpcError::InvalidEndpoint(format!(
                "Unix socket {} is unsupported on this OS",
                path.display()
            ))),
            #[cfg(windows)]
            IpcEndpoint::NamedPipe(name) => windows_pipe::connect_pipe_client(name, coalesce_window).await,
            #[cfg(not(windows))]
            IpcEndpoint::NamedPipe(name) => Err(IpcError::InvalidEndpoint(format!(
                "Windows named pipe {name} is unsupported on this OS"
            ))),
        }
    }

    pub fn sender(&self) -> IpcSender {
        IpcSender {
            control_tx: self.control_tx.clone(),
            data_tx: self.data_tx.clone(),
            req_counter: Arc::clone(&self.req_counter),
        }
    }

    pub fn next_request_id(&self) -> String {
        let n = self.req_counter.fetch_add(1, Ordering::Relaxed);
        format!("req-{n}")
    }

    pub async fn send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        self.sender().send_control(id, message).await
    }

    pub fn try_send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        self.sender().try_send_control(id, message)
    }

    pub async fn send_data(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        self.sender().send_data(id, message).await
    }

    pub fn try_send_envelope(&self, env: WireEnvelope) -> Result<(), IpcError> {
        self.sender().try_send_envelope(env)
    }

    pub fn send_credit(&self, lane: Lane, bytes: u32) -> Result<(), IpcError> {
        self.sender().send_credit(lane, bytes)
    }

    pub fn send_ack(&self, lane: Lane, through_seq: u64) -> Result<(), IpcError> {
        self.sender().send_ack(lane, through_seq)
    }

    pub async fn recv(&mut self) -> Option<IpcEvent> {
        self.event_rx.recv().await
    }

    pub fn try_recv(&mut self) -> Result<IpcEvent, mpsc::error::TryRecvError> {
        self.event_rx.try_recv()
    }
}

enum OutboundSink {
    #[cfg(unix)]
    Unix(tokio::net::unix::OwnedWriteHalf),
    #[cfg(windows)]
    Channel(mpsc::Sender<Vec<u8>>),
}

impl OutboundSink {
    async fn write_frame(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(writer) => {
                use tokio::io::AsyncWriteExt;
                writer.write_all(&bytes).await?;
                writer.flush().await
            }
            #[cfg(windows)]
            Self::Channel(tx) => tx
                .send(bytes)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "pipe writer closed")),
        }
    }
}

/// Shared outbound DualLaneScheduler loop writing strictly control-before-data frames.
async fn run_dual_lane_writer(
    mut control_rx: mpsc::Receiver<WireEnvelope>,
    mut data_rx: mpsc::Receiver<WireEnvelope>,
    mut sink: OutboundSink,
) {
    let mut scheduler = DualLaneScheduler::new(
        DEFAULT_CONTROL_CREDIT_BYTES as usize,
        DEFAULT_DATA_CREDIT_BYTES as usize,
        (DEFAULT_DATA_CREDIT_BYTES as usize) * 2,
    );
    let mut control_open = true;
    let mut data_open = true;

    while control_open || data_open {
        // Drain any immediately ready frames, strictly checking control ahead of data.
        while control_open {
            match control_rx.try_recv() {
                Ok(env) => enqueue_encoded(&mut scheduler, env),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => control_open = false,
            }
        }
        while data_open {
            match data_rx.try_recv() {
                Ok(env) => enqueue_encoded(&mut scheduler, env),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => data_open = false,
            }
        }

        if let Some(env) = scheduler.pop_next() {
            let lane = env.lane.clone();
            match encode_json_line(&env, DEFAULT_MAX_JSON_LINE_BYTES) {
                Ok(raw) => {
                    let len = raw.len();
                    if sink.write_frame(raw).await.is_err() {
                        break;
                    }
                    // Replenish local outbound scheduler credit once written to the OS transport.
                    scheduler.grant_credit(&lane, len as u32);
                }
                Err(_) => continue,
            }
            continue;
        }

        if !control_open && !data_open {
            break;
        }

        tokio::select! {
            biased;
            msg = control_rx.recv(), if control_open => match msg {
                Some(env) => enqueue_encoded(&mut scheduler, env),
                None => control_open = false,
            },
            msg = data_rx.recv(), if data_open => match msg {
                Some(env) => enqueue_encoded(&mut scheduler, env),
                None => data_open = false,
            },
        }
    }
}

fn enqueue_encoded(scheduler: &mut DualLaneScheduler, env: WireEnvelope) {
    if let Ok(raw) = encode_json_line(&env, DEFAULT_MAX_JSON_LINE_BYTES) {
        let _ = scheduler.enqueue(env, raw.len(), None);
    }
}

struct CreditTracker {
    control_bytes: usize,
    data_bytes: usize,
}

impl CreditTracker {
    fn new() -> Self {
        Self { control_bytes: 0, data_bytes: 0 }
    }

    fn record_frame(&mut self, lane: &Lane, approx_bytes: usize, control_tx: &mpsc::Sender<WireEnvelope>) {
        match lane {
            Lane::Control => {
                self.control_bytes = self.control_bytes.saturating_add(approx_bytes);
                if self.control_bytes >= CREDIT_REPLENISH_THRESHOLD {
                    let grant = self.control_bytes.min(u32::MAX as usize) as u32;
                    self.control_bytes = 0;
                    let _ = control_tx.try_send(WireEnvelope::control(
                        None,
                        None,
                        Message::Credit(CreditPayload { lane: Lane::Control, bytes: grant }),
                    ));
                }
            }
            Lane::Data => {
                self.data_bytes = self.data_bytes.saturating_add(approx_bytes);
                if self.data_bytes >= CREDIT_REPLENISH_THRESHOLD {
                    let grant = self.data_bytes.min(u32::MAX as usize) as u32;
                    self.data_bytes = 0;
                    let _ = control_tx.try_send(WireEnvelope::control(
                        None,
                        None,
                        Message::Credit(CreditPayload { lane: Lane::Data, bytes: grant }),
                    ));
                }
            }
            Lane::Unknown(_) => {}
        }
    }
}

async fn dispatch_decoded_frames(
    frames: Vec<WireFrame>,
    chunk_bytes: usize,
    coalescer: &mut DeltaCoalescer,
    credits: &mut CreditTracker,
    control_tx: &mpsc::Sender<WireEnvelope>,
    event_tx: &mpsc::Sender<IpcEvent>,
) -> bool {
    let per_frame_bytes = chunk_bytes.checked_div(frames.len().max(1)).unwrap_or(chunk_bytes).max(64);
    let now = Instant::now();
    for frame in frames {
        match frame {
            WireFrame::Json(env) => {
                credits.record_frame(&env.lane, per_frame_bytes, control_tx);
                for ready in coalescer.push(*env, now) {
                    if event_tx.send(IpcEvent::Envelope(Box::new(ready))).await.is_err() {
                        return false;
                    }
                }
            }
            WireFrame::Binary(bin) => {
                credits.record_frame(&Lane::Data, bin.payload.len() + 6, control_tx);
                if let Some(pending) = coalescer.flush()
                    && event_tx.send(IpcEvent::Envelope(Box::new(pending))).await.is_err()
                {
                    return false;
                }
                if event_tx.send(IpcEvent::Binary(bin)).await.is_err() {
                    return false;
                }
            }
        }
    }
    true
}

#[cfg(unix)]
async fn connect_unix_client(path: &std::path::Path, coalesce_window: Duration) -> Result<IpcClient, IpcError> {
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(path).await?;
    verify_unix_peer_uid(&stream)?;

    let (mut reader, writer) = stream.into_split();
    let (control_tx, control_rx) = mpsc::channel::<WireEnvelope>(OUTBOUND_CONTROL_CAP);
    let (data_tx, data_rx) = mpsc::channel::<WireEnvelope>(OUTBOUND_DATA_CAP);
    let (event_tx, event_rx) = mpsc::channel::<IpcEvent>(INBOUND_EVENT_CAP);

    tokio::spawn(async move {
        run_dual_lane_writer(control_rx, data_rx, OutboundSink::Unix(writer)).await;
    });

    let credit_tx = control_tx.clone();
    tokio::spawn(async move {
        let mut decoder = WireDecoder::new(DEFAULT_MAX_JSON_LINE_BYTES, DEFAULT_MAX_BINARY_FRAME_BYTES);
        let mut coalescer = DeltaCoalescer::new(coalesce_window);
        let mut credits = CreditTracker::new();
        let mut buf = vec![0u8; 16 * 1024];

        let reason = loop {
            if let Some(deadline) = coalescer.next_deadline() {
                let wait = deadline.saturating_duration_since(Instant::now());
                tokio::select! {
                    read_res = reader.read(&mut buf) => match read_res {
                        Ok(0) => break "peer_eof".to_string(),
                        Ok(n) => match decoder.push(&buf[..n]) {
                            Ok(frames) => {
                                if !dispatch_decoded_frames(
                                    frames, n, &mut coalescer, &mut credits, &credit_tx, &event_tx
                                ).await {
                                    return;
                                }
                            }
                            Err(err) => {
                                let _ = event_tx.send(IpcEvent::ProtocolError(err.to_string())).await;
                                break format!("protocol_error: {err}");
                            }
                        },
                        Err(err) => break format!("read_error: {err}"),
                    },
                    _ = tokio::time::sleep(wait) => {
                        if let Some(env) = coalescer.flush_if_due(Instant::now())
                            && event_tx.send(IpcEvent::Envelope(Box::new(env))).await.is_err()
                        {
                            return;
                        }
                    }
                }
            } else {
                match reader.read(&mut buf).await {
                    Ok(0) => break "peer_eof".to_string(),
                    Ok(n) => match decoder.push(&buf[..n]) {
                        Ok(frames) => {
                            if !dispatch_decoded_frames(
                                frames, n, &mut coalescer, &mut credits, &credit_tx, &event_tx
                            ).await {
                                return;
                            }
                        }
                        Err(err) => {
                            let _ = event_tx.send(IpcEvent::ProtocolError(err.to_string())).await;
                            break format!("protocol_error: {err}");
                        }
                    },
                    Err(err) => break format!("read_error: {err}"),
                }
            }
        };

        if let Some(pending) = coalescer.flush() {
            let _ = event_tx.send(IpcEvent::Envelope(Box::new(pending))).await;
        }
        let _ = event_tx.send(IpcEvent::Disconnected { reason }).await;
    });

    Ok(IpcClient {
        control_tx,
        data_tx,
        event_rx,
        req_counter: Arc::new(AtomicU64::new(1)),
    })
}

#[cfg(target_os = "linux")]
fn verify_unix_peer_uid(stream: &tokio::net::UnixStream) -> Result<(), IpcError> {
    use std::os::fd::AsRawFd;

    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `getsockopt(SO_PEERCRED)` writes into valid `libc::ucred` storage for live UDS fd.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(IpcError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `geteuid` is a thread-safe POSIX query.
    let expected_uid = unsafe { libc::geteuid() };
    if cred.uid != expected_uid {
        return Err(IpcError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer UID {} does not match current UID {expected_uid}", cred.uid),
        )));
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn verify_unix_peer_uid(_stream: &tokio::net::UnixStream) -> Result<(), IpcError> {
    Ok(())
}

#[cfg(windows)]
mod windows_pipe {
    use super::*;
    use std::ffi::{OsStr, c_void};
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_IO_PENDING: u32 = 997;
    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_PIPE_BUSY: u32 = 231;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: isize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut c_void,
        ) -> isize;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        fn SetNamedPipeHandleState(
            h_named_pipe: isize,
            lp_mode: *const u32,
            lp_max_collection_count: *const u32,
            lp_collect_data_timeout: *const u32,
        ) -> i32;
        fn CreateEventW(
            lp_event_attributes: *mut c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
        fn ResetEvent(h_event: isize) -> i32;
        fn GetOverlappedResult(
            h_file: isize,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CancelIoEx(h_file: isize, lp_overlapped: *mut Overlapped) -> i32;
        fn ReadFile(
            h_file: isize,
            lp_buffer: *mut u8,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            h_file: isize,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    pub(super) struct SharedPipeHandle {
        handle: isize,
    }

    // SAFETY: Win32 overlapped pipe handles allow concurrent read/write with distinct OVERLAPPED events.
    unsafe impl Send for SharedPipeHandle {}
    unsafe impl Sync for SharedPipeHandle {}

    impl Drop for SharedPipeHandle {
        fn drop(&mut self) {
            // SAFETY: closing the owned Win32 pipe handle exactly once when all users drop.
            unsafe {
                let _ = CancelIoEx(self.handle, ptr::null_mut());
                let _ = CloseHandle(self.handle as *mut c_void);
            }
        }
    }

    pub(super) struct PipeCancelGuard {
        pipe: Arc<SharedPipeHandle>,
    }

    impl Drop for PipeCancelGuard {
        fn drop(&mut self) {
            // SAFETY: cancel any blocked overlapped read/write when client drops.
            unsafe {
                let _ = CancelIoEx(self.pipe.handle, ptr::null_mut());
            }
        }
    }

    struct OverlappedPipeIo {
        pipe: Arc<SharedPipeHandle>,
        event: isize,
    }

    // SAFETY: Each `OverlappedPipeIo` owns its dedicated Win32 event handle.
    unsafe impl Send for OverlappedPipeIo {}

    impl OverlappedPipeIo {
        fn new(pipe: Arc<SharedPipeHandle>) -> io::Result<Self> {
            // SAFETY: manual-reset, non-signaled anonymous Win32 event.
            let event = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
            if event == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { pipe, event })
        }
    }

    impl Drop for OverlappedPipeIo {
        fn drop(&mut self) {
            // SAFETY: closing owned event handle.
            unsafe {
                let _ = CloseHandle(self.event as *mut c_void);
            }
        }
    }

    impl Read for OverlappedPipeIo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let to_read = buf.len().min(u32::MAX as usize) as u32;
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: self.event,
            };
            let mut transferred = 0u32;
            // SAFETY: valid handle, buffer, and dedicated OVERLAPPED event.
            unsafe {
                ResetEvent(self.event);
                let ok = ReadFile(self.pipe.handle, buf.as_mut_ptr(), to_read, &mut transferred, &mut ov);
                if ok != 0 {
                    return Ok(transferred as usize);
                }
                let err = GetLastError();
                if err != ERROR_IO_PENDING {
                    return if err == ERROR_BROKEN_PIPE {
                        Ok(0)
                    } else {
                        Err(io::Error::from_raw_os_error(err as i32))
                    };
                }
                if GetOverlappedResult(self.pipe.handle, &mut ov, &mut transferred, 1) != 0 {
                    Ok(transferred as usize)
                } else {
                    let gerr = GetLastError();
                    if gerr == ERROR_BROKEN_PIPE {
                        Ok(0)
                    } else {
                        Err(io::Error::from_raw_os_error(gerr as i32))
                    }
                }
            }
        }
    }

    impl Write for OverlappedPipeIo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let to_write = buf.len().min(u32::MAX as usize) as u32;
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: self.event,
            };
            let mut transferred = 0u32;
            // SAFETY: valid handle, readable slice, and dedicated OVERLAPPED event.
            unsafe {
                ResetEvent(self.event);
                let ok = WriteFile(self.pipe.handle, buf.as_ptr(), to_write, &mut transferred, &mut ov);
                if ok != 0 {
                    return Ok(transferred as usize);
                }
                let err = GetLastError();
                if err != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
                if GetOverlappedResult(self.pipe.handle, &mut ov, &mut transferred, 1) != 0 {
                    Ok(transferred as usize)
                } else {
                    Err(io::Error::from_raw_os_error(GetLastError() as i32))
                }
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Create a local-only overlapped named pipe server handle rejecting remote clients.
    #[allow(dead_code)]
    pub(super) fn create_local_pipe_server(name: &str) -> io::Result<isize> {
        if !is_local_named_pipe(name) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "pipe must be local"));
        }
        let wide: Vec<u16> = OsStr::new(name).encode_wide().chain(Some(0)).collect();
        let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        // SAFETY: valid NUL-terminated UTF-16 pipe name with local-only flags.
        let h = unsafe {
            CreateNamedPipeW(wide.as_ptr(), open_mode, pipe_mode, 1, 65536, 65536, 0, ptr::null_mut())
        };
        if h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(h)
        }
    }

    fn open_overlapped_pipe(name: &str) -> Result<Arc<SharedPipeHandle>, IpcError> {
        if !is_local_named_pipe(name) {
            return Err(IpcError::InvalidEndpoint(format!(
                "named pipe must start with \\\\.\\pipe\\: {name}"
            )));
        }
        let wide: Vec<u16> = OsStr::new(name).encode_wide().chain(Some(0)).collect();
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
        for _ in 0..4 {
            // SAFETY: valid NUL-terminated UTF-16 local pipe name and standard Win32 flags.
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null_mut(),
                    OPEN_EXISTING,
                    flags,
                    0,
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                let mode = PIPE_READMODE_BYTE;
                // SAFETY: `handle` is an open named pipe handle.
                unsafe {
                    let _ = SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null());
                }
                return Ok(Arc::new(SharedPipeHandle { handle }));
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_BUSY {
                unsafe {
                    let _ = WaitNamedPipeW(wide.as_ptr(), 100);
                }
                continue;
            }
            return Err(IpcError::Io(io::Error::from_raw_os_error(err as i32)));
        }
        Err(IpcError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "named pipe remained busy",
        )))
    }

    pub(super) async fn connect_pipe_client(
        name: &str,
        coalesce_window: Duration,
    ) -> Result<IpcClient, IpcError> {
        let pipe = open_overlapped_pipe(name)?;
        let mut r_io = OverlappedPipeIo::new(Arc::clone(&pipe))?;
        let mut w_io = OverlappedPipeIo::new(Arc::clone(&pipe))?;

        let (control_tx, control_rx) = mpsc::channel::<WireEnvelope>(OUTBOUND_CONTROL_CAP);
        let (data_tx, data_rx) = mpsc::channel::<WireEnvelope>(OUTBOUND_DATA_CAP);
        let (event_tx, event_rx) = mpsc::channel::<IpcEvent>(INBOUND_EVENT_CAP);
        let (raw_tx, mut raw_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_CONTROL_CAP + OUTBOUND_DATA_CAP);
        let (chunk_tx, mut chunk_rx) = mpsc::channel::<io::Result<Vec<u8>>>(128);

        // Blocking overlapped write thread.
        std::thread::Builder::new()
            .name("metis-pipe-tx".into())
            .spawn(move || {
                while let Some(bytes) = raw_rx.blocking_recv() {
                    if w_io.write_all(&bytes).is_err() {
                        break;
                    }
                }
            })
            .map_err(IpcError::Io)?;

        // Blocking overlapped read thread.
        std::thread::Builder::new()
            .name("metis-pipe-rx".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match r_io.read(&mut buf) {
                        Ok(0) => {
                            let _ = chunk_tx.blocking_send(Ok(Vec::new()));
                            break;
                        }
                        Ok(n) => {
                            if chunk_tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = chunk_tx.blocking_send(Err(err));
                            break;
                        }
                    }
                }
            })
            .map_err(IpcError::Io)?;

        tokio::spawn(async move {
            run_dual_lane_writer(control_rx, data_rx, OutboundSink::Channel(raw_tx)).await;
        });

        let credit_tx = control_tx.clone();
        tokio::spawn(async move {
            let mut decoder = WireDecoder::new(DEFAULT_MAX_JSON_LINE_BYTES, DEFAULT_MAX_BINARY_FRAME_BYTES);
            let mut coalescer = DeltaCoalescer::new(coalesce_window);
            let mut credits = CreditTracker::new();

            let reason = loop {
                let next_chunk = if let Some(deadline) = coalescer.next_deadline() {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    tokio::select! {
                        item = chunk_rx.recv() => item,
                        _ = tokio::time::sleep(wait) => {
                            if let Some(env) = coalescer.flush_if_due(Instant::now())
                                && event_tx.send(IpcEvent::Envelope(Box::new(env))).await.is_err()
                            {
                                return;
                            }
                            continue;
                        }
                    }
                } else {
                    chunk_rx.recv().await
                };

                match next_chunk {
                    None => break "peer_eof".to_string(),
                    Some(Ok(bytes)) if bytes.is_empty() => break "peer_eof".to_string(),
                    Some(Ok(bytes)) => match decoder.push(&bytes) {
                        Ok(frames) => {
                            let n = bytes.len();
                            if !dispatch_decoded_frames(
                                frames, n, &mut coalescer, &mut credits, &credit_tx, &event_tx
                            ).await {
                                return;
                            }
                        }
                        Err(err) => {
                            let _ = event_tx.send(IpcEvent::ProtocolError(err.to_string())).await;
                            break format!("protocol_error: {err}");
                        }
                    },
                    Some(Err(err)) => break format!("read_error: {err}"),
                }
            };

            if let Some(pending) = coalescer.flush() {
                let _ = event_tx.send(IpcEvent::Envelope(Box::new(pending))).await;
            }
            let _ = event_tx.send(IpcEvent::Disconnected { reason }).await;
        });

        Ok(IpcClient {
            control_tx,
            data_tx,
            event_rx,
            req_counter: Arc::new(AtomicU64::new(1)),
            _pipe_shutdown: Some(PipeCancelGuard { pipe }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_protocol::TurnAbortPayload;

    fn delta_env(seq: u64, offset: u64, delta: &str) -> WireEnvelope {
        WireEnvelope::data(
            None,
            Some(seq),
            Message::BlockDelta(BlockDeltaPayload {
                run_id: "r1".into(),
                live_id: "l1".into(),
                part_id: "0".into(),
                block_kind: "text".into(),
                offset,
                delta: delta.into(),
            }),
        )
    }

    #[test]
    fn delta_coalescer_merges_contiguous_deltas_and_flushes_before_control() {
        let mut c = DeltaCoalescer::new(Duration::from_millis(12));
        let t0 = Instant::now();
        assert!(c.push(delta_env(1, 0, "hel"), t0).is_empty());
        assert!(c.push(delta_env(2, 3, "lo "), t0 + Duration::from_millis(2)).is_empty());
        assert!(c.push(delta_env(3, 6, "world"), t0 + Duration::from_millis(4)).is_empty());
        assert!(c.flush_if_due(t0 + Duration::from_millis(5)).is_none());

        // Control frame immediately flushes pending coalesced delta ahead of itself.
        let abort = WireEnvelope::control(
            Some("a1".into()),
            Some(4),
            Message::TurnAbort(TurnAbortPayload { target_run_id: Some("r1".into()) }),
        );
        let ready = c.push(abort.clone(), t0 + Duration::from_millis(6));
        assert_eq!(ready.len(), 2);
        match &ready[0].message {
            Message::BlockDelta(p) => {
                assert_eq!(p.offset, 0);
                assert_eq!(p.delta, "hello world");
                assert_eq!(ready[0].seq, Some(3));
            }
            other => panic!("expected coalesced BlockDelta, got {other:?}"),
        }
        assert_eq!(ready[1], abort);
        assert!(c.next_deadline().is_none());
    }

    #[test]
    fn local_named_pipe_validation_rejects_remote_unc() {
        assert!(is_local_named_pipe(r"\\.\pipe\metis-tui-123"));
        assert!(is_local_named_pipe("//./pipe/metis-tui-123"));
        assert!(!is_local_named_pipe(r"\\remote-host\pipe\metis-tui-123"));
        assert!(!is_local_named_pipe(r"\\.\pipe\"));
    }
}
