//! Dual-lane asynchronous IPC client over private Unix Domain Sockets (`0o600` + `SO_PEERCRED`)
//! or Windows Overlapped Named Pipes (raw Win32 FFI matching `metis-helper/src/ipc.rs`).
//!
//! Splits read and write tasks so high-priority control frames (`boot.reply`, `turn.abort`,
//! `decision.reply`, `op.cancel`, `session.*`) never block behind streaming deltas or slow
//! responses, automatically replenishes host flow-control credits, and coalesces contiguous
//! inbound `block.delta` chunks within an 8–16ms window.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metis_tui_protocol::{
    BinaryBlobKind, BinaryFrame, BlockDeltaPayload, CreditPayload, DEFAULT_DATA_CREDIT_BYTES,
    DEFAULT_MAX_BINARY_FRAME_BYTES, DEFAULT_MAX_JSON_LINE_BYTES, Lane, Message, WireDecoder,
    WireEnvelope, WireFrame, decode_binary_block_delta_payload, encode_json_line,
};
pub use metis_tui_widgets::is_local_named_pipe;
use tokio::sync::mpsc;

pub const DEFAULT_DELTA_COALESCE_WINDOW: Duration = Duration::from_millis(12);
const OUTBOUND_CONTROL_CAP: usize = 256;
const OUTBOUND_DATA_CAP: usize = 512;
const INBOUND_EVENT_CAP: usize = 1024;
const CREDIT_REPLENISH_THRESHOLD: usize = 64 * 1024;

static ENDPOINT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcEndpoint {
    Unix(PathBuf),
    NamedPipe(String),
}

impl IpcEndpoint {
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
            let filename = format!("host-{pid}-{seq}-{nanos:x}.sock");
            let xdg = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty());
            let temp_dir = std::env::temp_dir();
            let (dir, socket_path) = resolve_unix_socket_path(xdg.as_deref(), &temp_dir, uid, &filename);
            fs::create_dir_all(&dir)?;
            let meta = fs::symlink_metadata(&dir)?;
            if !meta.file_type().is_dir() || meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("IPC directory {} is not a private directory owned by uid {uid}", dir.display()),
                ));
            }
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
            Ok(Self::Unix(socket_path))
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

    pub fn cleanup(&self) {
        if let Self::Unix(path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

#[cfg(unix)]
fn resolve_unix_socket_path(
    xdg_runtime: Option<&std::ffi::OsStr>,
    temp_dir: &std::path::Path,
    uid: u32,
    filename: &str,
) -> (PathBuf, PathBuf) {
    use std::os::unix::ffi::OsStrExt;

    let subdir = format!("metis-tui-{uid}");
    let fits = |root: &std::path::Path| -> Option<(PathBuf, PathBuf)> {
        let dir = root.join(&subdir);
        let sock = dir.join(filename);
        (sock.as_os_str().as_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES).then_some((dir, sock))
    };
    if let Some(xdg) = xdg_runtime
        && let Some(pair) = fits(std::path::Path::new(xdg))
    {
        return pair;
    }
    if let Some(pair) = fits(temp_dir) {
        return pair;
    }
    let dir = PathBuf::from("/tmp").join(subdir);
    let sock = dir.join(filename);
    (dir, sock)
}

#[derive(Debug, Clone)]
pub enum IpcEvent {
    Envelope(Box<WireEnvelope>),
    Binary(BinaryFrame),
    ProtocolError(String),
    Disconnected { reason: String },
}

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

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|(_, since)| *since + self.window)
    }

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

        if let Some((prev_env, _)) = self.pending.take() {
            out.push(prev_env);
        }
        out.push(env);
        out
    }

    pub fn flush_if_due(&mut self, now: Instant) -> Option<WireEnvelope> {
        let (_, since) = self.pending.as_ref()?;
        if now.duration_since(*since) >= self.window {
            self.pending.take().map(|(env, _)| env)
        } else {
            None
        }
    }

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

pub struct IpcClient {
    sender: IpcSender,
    event_rx: mpsc::Receiver<IpcEvent>,
    #[cfg(windows)]
    _pipe_shutdown: Option<windows_pipe::PipeCancelGuard>,
}

#[derive(Clone)]
pub struct IpcSender {
    control_tx: mpsc::Sender<WireEnvelope>,
    data_tx: mpsc::Sender<WireEnvelope>,
}

impl IpcSender {
    pub async fn send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        let env = WireEnvelope::control(id, None, message);
        self.control_tx.send(env).await.map_err(|_| IpcError::Closed)
    }

    pub fn try_send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        let env = WireEnvelope::control(id, None, message);
        self.control_tx.try_send(env).map_err(|_| IpcError::Closed)
    }

    pub fn try_send_envelope(&self, env: WireEnvelope) -> Result<(), IpcError> {
        if env.lane == Lane::Control {
            self.control_tx.try_send(env).map_err(|_| IpcError::Closed)
        } else {
            self.data_tx.try_send(env).map_err(|_| IpcError::Closed)
        }
    }
}

impl IpcClient {
    pub async fn connect(endpoint: &IpcEndpoint) -> Result<Self, IpcError> {
        Self::connect_with_window(endpoint, DEFAULT_DELTA_COALESCE_WINDOW).await
    }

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
        self.sender.clone()
    }

    pub async fn send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        self.sender.send_control(id, message).await
    }

    pub fn try_send_control(&self, id: Option<String>, message: Message) -> Result<(), IpcError> {
        self.sender.try_send_control(id, message)
    }

    pub fn try_send_envelope(&self, env: WireEnvelope) -> Result<(), IpcError> {
        self.sender.try_send_envelope(env)
    }

    pub async fn recv(&mut self) -> Option<IpcEvent> {
        self.event_rx.recv().await
    }

    pub fn try_recv(&mut self) -> Result<IpcEvent, mpsc::error::TryRecvError> {
        self.event_rx.try_recv()
    }
}

const WRITER_BATCH_MAX_BYTES: usize = 64 * 1024;

enum OutboundSink {
    #[cfg(unix)]
    Unix(tokio::net::unix::OwnedWriteHalf),
    #[cfg(windows)]
    Channel(mpsc::Sender<Vec<u8>>),
}

impl OutboundSink {
    async fn write_batch(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(writer) => {
                use tokio::io::AsyncWriteExt;
                writer.write_all(bytes).await?;
                writer.flush().await
            }
            #[cfg(windows)]
            Self::Channel(tx) => tx
                .send(bytes.to_vec())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "pipe writer closed")),
        }
    }
}

async fn run_dual_lane_writer(
    mut control_rx: mpsc::Receiver<WireEnvelope>,
    mut data_rx: mpsc::Receiver<WireEnvelope>,
    mut sink: OutboundSink,
) {
    let max_data_bytes = (DEFAULT_DATA_CREDIT_BYTES as usize) * 2;
    let mut control_queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut data_queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut write_buf: Vec<u8> = Vec::with_capacity(WRITER_BATCH_MAX_BYTES);
    let mut data_queued_bytes = 0usize;
    let mut control_open = true;
    let mut data_open = true;

    while control_open || data_open {
        while control_open {
            match control_rx.try_recv() {
                Ok(env) => {
                    if let Ok(raw) = encode_json_line(&env, DEFAULT_MAX_JSON_LINE_BYTES) {
                        control_queue.push_back(raw);
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => control_open = false,
            }
        }
        while data_open {
            match data_rx.try_recv() {
                Ok(env) => {
                    if let Ok(raw) = encode_json_line(&env, DEFAULT_MAX_JSON_LINE_BYTES)
                        && data_queued_bytes.saturating_add(raw.len()) <= max_data_bytes
                    {
                        data_queued_bytes += raw.len();
                        data_queue.push_back(raw);
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => data_open = false,
            }
        }

        write_buf.clear();
        while !control_queue.is_empty() || !data_queue.is_empty() {
            let next_len = control_queue
                .front()
                .or_else(|| data_queue.front())
                .map_or(0, Vec::len);
            if !write_buf.is_empty() && write_buf.len().saturating_add(next_len) > WRITER_BATCH_MAX_BYTES {
                break;
            }
            if let Some(raw) = control_queue.pop_front() {
                write_buf.extend_from_slice(&raw);
            } else if let Some(raw) = data_queue.pop_front() {
                data_queued_bytes = data_queued_bytes.saturating_sub(raw.len());
                write_buf.extend_from_slice(&raw);
            }
        }

        if !write_buf.is_empty() {
            if sink.write_batch(&write_buf).await.is_err() {
                break;
            }
            continue;
        }

        if !control_open && !data_open {
            break;
        }

        tokio::select! {
            biased;
            msg = control_rx.recv(), if control_open => match msg {
                Some(env) => {
                    if let Ok(raw) = encode_json_line(&env, DEFAULT_MAX_JSON_LINE_BYTES) {
                        control_queue.push_back(raw);
                    }
                }
                None => control_open = false,
            },
            msg = data_rx.recv(), if data_open => match msg {
                Some(env) => {
                    if let Ok(raw) = encode_json_line(&env, DEFAULT_MAX_JSON_LINE_BYTES)
                        && data_queued_bytes.saturating_add(raw.len()) <= max_data_bytes
                    {
                        data_queued_bytes += raw.len();
                        data_queue.push_back(raw);
                    }
                }
                None => data_open = false,
            },
        }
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
                    if control_tx
                        .try_send(WireEnvelope::control(
                            None,
                            None,
                            Message::Credit(CreditPayload { lane: Lane::Control, bytes: grant }),
                        ))
                        .is_ok()
                    {
                        self.control_bytes = self.control_bytes.saturating_sub(grant as usize);
                    }
                }
            }
            Lane::Data => {
                self.data_bytes = self.data_bytes.saturating_add(approx_bytes);
                if self.data_bytes >= CREDIT_REPLENISH_THRESHOLD {
                    let grant = self.data_bytes.min(u32::MAX as usize) as u32;
                    if control_tx
                        .try_send(WireEnvelope::control(
                            None,
                            None,
                            Message::Credit(CreditPayload { lane: Lane::Data, bytes: grant }),
                        ))
                        .is_ok()
                    {
                        self.data_bytes = self.data_bytes.saturating_sub(grant as usize);
                    }
                }
            }
            Lane::Unknown(_) => {}
        }
    }

    async fn flush_lane(
        lane: Lane,
        pending: &mut usize,
        control_tx: &mpsc::Sender<WireEnvelope>,
        event_tx: &mpsc::Sender<IpcEvent>,
    ) -> bool {
        if *pending == 0 {
            return true;
        }
        let grant = (*pending).min(u32::MAX as usize) as u32;
        let env = WireEnvelope::control(None, None, Message::Credit(CreditPayload { lane, bytes: grant }));
        tokio::select! {
            biased;
            _ = event_tx.closed() => false,
            res = control_tx.send(env) => {
                if res.is_ok() {
                    *pending = pending.saturating_sub(grant as usize);
                }
                true
            }
        }
    }

    async fn flush_pending(
        &mut self,
        control_tx: &mpsc::Sender<WireEnvelope>,
        event_tx: &mpsc::Sender<IpcEvent>,
    ) -> bool {
        Self::flush_lane(Lane::Control, &mut self.control_bytes, control_tx, event_tx).await
            && Self::flush_lane(Lane::Data, &mut self.data_bytes, control_tx, event_tx).await
    }
}

enum DispatchOutcome {
    Continue,
    ReceiverClosed,
    ProtocolError(String),
}

async fn dispatch_decoded_frames(
    frames: Vec<(WireFrame, usize)>,
    coalescer: &mut DeltaCoalescer,
    credits: &mut CreditTracker,
    control_tx: &mpsc::Sender<WireEnvelope>,
    event_tx: &mpsc::Sender<IpcEvent>,
) -> DispatchOutcome {
    let now = Instant::now();
    let mut saw_binary_delta = false;
    for (frame, wire_bytes) in frames {
        match frame {
            WireFrame::Json(env) => {
                credits.record_frame(&env.lane, wire_bytes, control_tx);
                for ready in coalescer.push(*env, now) {
                    if event_tx.send(IpcEvent::Envelope(Box::new(ready))).await.is_err() {
                        return DispatchOutcome::ReceiverClosed;
                    }
                }
            }
            WireFrame::Binary(bin) if bin.kind == BinaryBlobKind::BlockDelta => {
                credits.record_frame(&Lane::Data, wire_bytes, control_tx);
                match decode_binary_block_delta_payload(&bin.payload) {
                    Ok((seq, payload)) => {
                        saw_binary_delta = true;
                        let env = WireEnvelope::data(None, Some(seq), Message::BlockDelta(payload));
                        for ready in coalescer.push(env, now) {
                            if event_tx.send(IpcEvent::Envelope(Box::new(ready))).await.is_err() {
                                return DispatchOutcome::ReceiverClosed;
                            }
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let _ = event_tx.send(IpcEvent::ProtocolError(msg.clone())).await;
                        return DispatchOutcome::ProtocolError(msg);
                    }
                }
            }
            WireFrame::Binary(bin) => {
                credits.record_frame(&Lane::Data, wire_bytes, control_tx);
                if let Some(pending) = coalescer.flush()
                    && event_tx.send(IpcEvent::Envelope(Box::new(pending))).await.is_err()
                {
                    return DispatchOutcome::ReceiverClosed;
                }
                if event_tx.send(IpcEvent::Binary(bin)).await.is_err() {
                    return DispatchOutcome::ReceiverClosed;
                }
            }
        }
    }
    if saw_binary_delta
        && let Some(pending) = coalescer.flush()
        && event_tx.send(IpcEvent::Envelope(Box::new(pending))).await.is_err()
    {
        return DispatchOutcome::ReceiverClosed;
    }
    if !credits.flush_pending(control_tx, event_tx).await {
        return DispatchOutcome::ReceiverClosed;
    }
    DispatchOutcome::Continue
}

enum InboundSource {
    #[cfg(unix)]
    Unix {
        reader: tokio::net::unix::OwnedReadHalf,
        buf: Vec<u8>,
    },
    #[cfg(windows)]
    Channel {
        rx: mpsc::Receiver<io::Result<(Vec<u8>, usize)>>,
        recycle_tx: mpsc::Sender<Vec<u8>>,
        buf: Vec<u8>,
        buf_len: usize,
    },
}

impl InboundSource {
    async fn next_chunk(&mut self) -> io::Result<&[u8]> {
        match self {
            #[cfg(unix)]
            Self::Unix { reader, buf } => {
                use tokio::io::AsyncReadExt;
                let n = reader.read(buf).await?;
                Ok(&buf[..n])
            }
            #[cfg(windows)]
            Self::Channel {
                rx,
                recycle_tx,
                buf,
                buf_len,
            } => {
                if buf.capacity() >= 16 * 1024 {
                    let recycled = std::mem::take(buf);
                    let _ = recycle_tx.try_send(recycled);
                }
                *buf_len = 0;
                match rx.recv().await {
                    None => Ok(&[]),
                    Some(Ok((bytes, n))) => {
                        *buf = bytes;
                        *buf_len = n;
                        Ok(&buf[..*buf_len])
                    }
                    Some(Err(err)) => Err(err),
                }
            }
        }
    }
}

async fn run_reader_loop(
    mut source: InboundSource,
    coalesce_window: Duration,
    credit_tx: mpsc::Sender<WireEnvelope>,
    event_tx: mpsc::Sender<IpcEvent>,
) {
    let mut decoder = WireDecoder::new(DEFAULT_MAX_JSON_LINE_BYTES, DEFAULT_MAX_BINARY_FRAME_BYTES);
    let mut coalescer = DeltaCoalescer::new(coalesce_window);
    let mut credits = CreditTracker::new();

    let reason = loop {
        let read_res = if let Some(deadline) = coalescer.next_deadline() {
            let wait = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                _ = event_tx.closed() => return,
                res = source.next_chunk() => res,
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
            tokio::select! {
                _ = event_tx.closed() => return,
                res = source.next_chunk() => res,
            }
        };

        match read_res {
            Ok([]) => break "peer_eof".to_string(),
            Ok(bytes) => {
                match decoder.push_with_sizes(bytes) {
                    Ok(frames) => {
                        match dispatch_decoded_frames(
                            frames,
                            &mut coalescer,
                            &mut credits,
                            &credit_tx,
                            &event_tx,
                        )
                        .await
                        {
                            DispatchOutcome::Continue => {}
                            DispatchOutcome::ReceiverClosed => return,
                            DispatchOutcome::ProtocolError(msg) => {
                                break format!("protocol_error: {msg}");
                            }
                        }
                    }
                    Err(err) => {
                        let _ = event_tx.send(IpcEvent::ProtocolError(err.to_string())).await;
                        break format!("protocol_error: {err}");
                    }
                }
            }
            Err(err) => break format!("read_error: {err}"),
        }
    };

    if let Some(pending) = coalescer.flush() {
        let _ = event_tx.send(IpcEvent::Envelope(Box::new(pending))).await;
    }
    let _ = event_tx.send(IpcEvent::Disconnected { reason }).await;
}

#[cfg(unix)]
async fn connect_unix_client(path: &std::path::Path, coalesce_window: Duration) -> Result<IpcClient, IpcError> {
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(path).await?;
    verify_unix_peer_uid(&stream)?;

    let (reader, writer) = stream.into_split();
    let (control_tx, control_rx) = mpsc::channel::<WireEnvelope>(OUTBOUND_CONTROL_CAP);
    let (data_tx, data_rx) = mpsc::channel::<WireEnvelope>(OUTBOUND_DATA_CAP);
    let (event_tx, event_rx) = mpsc::channel::<IpcEvent>(INBOUND_EVENT_CAP);

    tokio::spawn(run_dual_lane_writer(control_rx, data_rx, OutboundSink::Unix(writer)));
    tokio::spawn(run_reader_loop(
        InboundSource::Unix {
            reader,
            buf: vec![0u8; 16 * 1024],
        },
        coalesce_window,
        control_tx.clone(),
        event_tx,
    ));

    Ok(IpcClient {
        sender: IpcSender { control_tx, data_tx },
        event_rx,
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
        let (chunk_tx, chunk_rx) = mpsc::channel::<io::Result<(Vec<u8>, usize)>>(128);
        let (recycle_tx, mut recycle_rx) = mpsc::channel::<Vec<u8>>(8);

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

        std::thread::Builder::new()
            .name("metis-pipe-rx".into())
            .spawn(move || {
                loop {
                    let mut buf = recycle_rx.try_recv().unwrap_or_else(|_| vec![0u8; 16 * 1024]);
                    if buf.len() < 16 * 1024 {
                        buf.resize(16 * 1024, 0);
                    }
                    match r_io.read(&mut buf) {
                        Ok(0) => {
                            let _ = chunk_tx.blocking_send(Ok((Vec::new(), 0)));
                            break;
                        }
                        Ok(n) => {
                            if chunk_tx.blocking_send(Ok((buf, n))).is_err() {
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

        tokio::spawn(run_dual_lane_writer(control_rx, data_rx, OutboundSink::Channel(raw_tx)));
        tokio::spawn(run_reader_loop(
            InboundSource::Channel {
                rx: chunk_rx,
                recycle_tx,
                buf: Vec::new(),
                buf_len: 0,
            },
            coalesce_window,
            control_tx.clone(),
            event_tx,
        ));

        Ok(IpcClient {
            sender: IpcSender { control_tx, data_tx },
            event_rx,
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

    #[cfg(unix)]
    #[test]
    fn long_xdg_runtime_dir_falls_back_to_short_unix_socket_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let long_xdg = "/home/user/very/deep/project/workspace/.work/stress-1g/env/runtime-dir";
        let (dir, sock) = resolve_unix_socket_path(
            Some(OsStr::new(long_xdg)),
            std::path::Path::new("/tmp"),
            1000,
            "host-123456-1-1234567890abcdef.sock",
        );
        assert_eq!(dir, PathBuf::from("/tmp/metis-tui-1000"));
        assert!(sock.as_os_str().as_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES);

        let (short_dir, short_sock) = resolve_unix_socket_path(
            Some(OsStr::new("/run/user/1000")),
            std::path::Path::new("/tmp"),
            1000,
            "host-1-0-ab.sock",
        );
        assert_eq!(short_dir, PathBuf::from("/run/user/1000/metis-tui-1000"));
        assert!(short_sock.starts_with("/run/user/1000/metis-tui-1000"));
    }

    #[tokio::test]
    async fn multi_chunk_frames_replenish_full_wire_bytes_past_initial_data_credit() {
        use metis_tui_protocol::{DEFAULT_DATA_CREDIT_BYTES, NotifyLevel, NotifyPayload, encode_json_line};

        let mut decoder = WireDecoder::default();
        let mut coalescer = DeltaCoalescer::new(Duration::ZERO);
        let mut credits = CreditTracker::new();
        let (credit_tx, mut credit_rx) = mpsc::channel(128);
        let (event_tx, mut event_rx) = mpsc::channel(256);

        let mut total_data_wire = 0usize;
        let mut total_ctrl_wire = 0usize;
        let mut wire = Vec::new();
        for i in 0..24u64 {
            let data_env = delta_env(i * 2 + 1, i * 26_000, &"x".repeat(26_000));
            let data_bytes = encode_json_line(&data_env, DEFAULT_MAX_JSON_LINE_BYTES).unwrap();
            total_data_wire += data_bytes.len();
            wire.extend_from_slice(&data_bytes);

            let ctrl_env = WireEnvelope::control(
                None,
                Some(i * 2 + 2),
                Message::Notify(NotifyPayload {
                    level: NotifyLevel::Info,
                    message: format!("ping-{i}"),
                }),
            );
            let ctrl_bytes = encode_json_line(&ctrl_env, DEFAULT_MAX_JSON_LINE_BYTES).unwrap();
            total_ctrl_wire += ctrl_bytes.len();
            wire.extend_from_slice(&ctrl_bytes);
        }
        assert!(total_data_wire > DEFAULT_DATA_CREDIT_BYTES as usize);

        for chunk in wire.chunks(16 * 1024) {
            let frames = decoder.push_with_sizes(chunk).unwrap();
            assert!(matches!(
                dispatch_decoded_frames(frames, &mut coalescer, &mut credits, &credit_tx, &event_tx).await,
                DispatchOutcome::Continue
            ));
        }

        let mut credited_data = 0usize;
        let mut credited_ctrl = 0usize;
        while let Ok(env) = credit_rx.try_recv() {
            if let Message::Credit(c) = env.message {
                match c.lane {
                    Lane::Data => credited_data += c.bytes as usize,
                    Lane::Control => credited_ctrl += c.bytes as usize,
                    Lane::Unknown(_) => {}
                }
            }
        }
        let mut delivered = 0usize;
        while event_rx.try_recv().is_ok() {
            delivered += 1;
        }
        assert_eq!(delivered, 48);
        assert_eq!(credited_data + credits.data_bytes, total_data_wire);
        assert_eq!(credited_ctrl + credits.control_bytes, total_ctrl_wire);
        assert!(credited_data >= DEFAULT_DATA_CREDIT_BYTES as usize);
    }
}
