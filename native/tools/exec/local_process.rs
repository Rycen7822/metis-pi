use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::sync::Arc;
use std::time::Duration;

use codex_utils_pty::{ProcessHandle, TerminalSize};
use tokio::sync::{Mutex, Notify};

use crate::delivery::{CleanDelivery, PROMOTION_CHARS};
use crate::output::{NativeOutputArchive, PipeSanitizer, Utf8StreamDecoder};
use crate::protocol::{
    ArchiveAction, ArchiveParams, ArchiveResponse, DeliveryParams, ExecOutputStream, ExecParams, ExecResponse,
    ProcessOutputChunk, ReadParams, ReadResponse, TerminateParams, TerminateResponse, WriteParams,
    WriteResponse, WriteStatus,
};
use crate::{ExecServerError, ProcessId};

const DEFAULT_ARCHIVE_THRESHOLD_BYTES: usize = 32 * 1024;
const MAX_EXITED_ARCHIVES: usize = 512;

const RETAINED_OUTPUT_BYTES_PER_PROCESS: usize = 8 * 1024 * 1024;
#[cfg(test)]
const EXITED_PROCESS_RETENTION: Duration = Duration::from_millis(25);
#[cfg(not(test))]
const EXITED_PROCESS_RETENTION: Duration = Duration::from_secs(30);

struct RetainedOutputChunk {
    seq: u64,
    stream: ExecOutputStream,
    chunk: Vec<u8>,
}

struct RunningProcess {
    session: ProcessHandle,
    tty: bool,
    pipe_stdin: bool,
    sanitize_pipe: bool,
    archive: Option<NativeOutputArchive>,
    delivery_pending: Option<(DeliveryParams, u64)>,
    delivery: Option<CleanDelivery>,
    output: VecDeque<RetainedOutputChunk>,
    retained_bytes: usize,
    evicted_through_seq: u64,
    next_seq: u64,
    exit_code: Option<i32>,
    output_notify: Arc<Notify>,
    open_streams: usize,
    closed: bool,
}

enum ProcessEntry {
    Starting,
    Running(Box<RunningProcess>),
}

struct ExitedArchives {
    entries: HashMap<ProcessId, NativeOutputArchive>,
    order: VecDeque<ProcessId>,
}

impl Default for ExitedArchives {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl ExitedArchives {
    fn insert(&mut self, process_id: ProcessId, archive: NativeOutputArchive) {
        if self.entries.insert(process_id.clone(), archive).is_some() {
            self.order.retain(|id| id != &process_id);
        }
        self.order.push_back(process_id);
        while self.entries.len() > MAX_EXITED_ARCHIVES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(mut evicted) = self.entries.remove(&oldest) {
                evicted.close();
            }
        }
    }

    fn get_mut(&mut self, process_id: &ProcessId) -> Option<&mut NativeOutputArchive> {
        self.entries.get_mut(process_id)
    }

    fn remove(&mut self, process_id: &ProcessId) -> Option<NativeOutputArchive> {
        let removed = self.entries.remove(process_id);
        if removed.is_some() {
            self.order.retain(|id| id != process_id);
        }
        removed
    }

    fn clear(&mut self) {
        for (_, mut archive) in self.entries.drain() {
            archive.close();
        }
        self.order.clear();
    }
}

struct Inner {
    processes: Mutex<HashMap<ProcessId, ProcessEntry>>,
    exited_archives: Mutex<ExitedArchives>,
}

#[derive(Clone, Default)]
pub struct LocalProcess {
    inner: Arc<Inner>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            processes: Mutex::new(HashMap::new()),
            exited_archives: Mutex::new(ExitedArchives::default()),
        }
    }
}

impl LocalProcess {
    pub async fn shutdown(&self) {
        let remaining = {
            let mut processes = self.inner.processes.lock().await;
            self.inner.exited_archives.lock().await.clear();
            processes
                .drain()
                .filter_map(|(_, process)| match process {
                    ProcessEntry::Starting => None,
                    ProcessEntry::Running(process) => Some(process),
                })
                .collect::<Vec<_>>()
        };
        drop(remaining);
    }

    pub async fn exec(&self, params: ExecParams) -> Result<ExecResponse, ExecServerError> {
        self.exec_with_delivery(params, None).await
    }

    pub async fn exec_with_delivery(
        &self,
        params: ExecParams,
        delivery: Option<DeliveryParams>,
    ) -> Result<ExecResponse, ExecServerError> {
        let process_id = params.process_id.clone();
        let (program, args) = params
            .argv
            .split_first()
            .ok_or_else(|| ExecServerError::Message("argv must not be empty".to_string()))?;
        {
            let mut process_map = self.inner.processes.lock().await;
            if process_map.contains_key(&process_id) {
                return Err(ExecServerError::Message(format!(
                    "process {process_id} already exists"
                )));
            }
            if let Some(mut stale) = self.inner.exited_archives.lock().await.remove(&process_id) {
                stale.close();
            }
            process_map.insert(process_id.clone(), ProcessEntry::Starting);
        }

        let spawned_result = if params.tty {
            codex_utils_pty::spawn_pty_process(
                program,
                args,
                params.cwd.as_path(),
                &params.env,
                &params.arg0,
                TerminalSize::default(),
                /*inherited_fds*/ &[],
            )
            .await
        } else if params.pipe_stdin {
            codex_utils_pty::spawn_pipe_process(
                program,
                args,
                params.cwd.as_path(),
                &params.env,
                &params.arg0,
                /*inherited_fds*/ &[],
            )
            .await
        } else {
            codex_utils_pty::spawn_pipe_process_no_stdin(
                program,
                args,
                params.cwd.as_path(),
                &params.env,
                &params.arg0,
                /*inherited_fds*/ &[],
            )
            .await
        };
        let spawned = match spawned_result {
            Ok(spawned) => spawned,
            Err(err) => {
                let mut process_map = self.inner.processes.lock().await;
                if matches!(process_map.get(&process_id), Some(ProcessEntry::Starting)) {
                    process_map.remove(&process_id);
                }
                return Err(ExecServerError::Message(err.to_string()));
            }
        };

        let sanitize_pipe = params.sanitize_pipe && !params.tty;
        let has_native_archive = params.archive_path.is_some();
        let delivery_pending = delivery
            .filter(|spec| cfg!(target_os = "linux") && sanitize_pipe && has_native_archive && !params.pipe_stdin && spec.max_chars > 0)
            .map(|spec| (spec, 0));
        let archive = params.archive_path.map(|path| {
            NativeOutputArchive::new(
                path,
                params
                    .archive_threshold_bytes
                    .unwrap_or(DEFAULT_ARCHIVE_THRESHOLD_BYTES),
            )
        });

        let output_notify = Arc::new(Notify::new());
        {
            let mut process_map = self.inner.processes.lock().await;
            process_map.insert(
                process_id.clone(),
                ProcessEntry::Running(Box::new(RunningProcess {
                    session: spawned.session,
                    tty: params.tty,
                    pipe_stdin: params.pipe_stdin,
                    sanitize_pipe,
                    archive,
                    delivery_pending,
                    delivery: None,
                    output: VecDeque::new(),
                    retained_bytes: 0,
                    evicted_through_seq: 0,
                    next_seq: 1,
                    exit_code: None,
                    output_notify: Arc::clone(&output_notify),
                    open_streams: if params.tty { 1 } else { 2 },
                    closed: false,
                })),
            );
        }

        tokio::spawn(stream_output(
            process_id.clone(),
            if params.tty {
                ExecOutputStream::Pty
            } else {
                ExecOutputStream::Stdout
            },
            sanitize_pipe,
            has_native_archive,
            spawned.stdout_rx,
            Arc::clone(&self.inner),
            Arc::clone(&output_notify),
        ));
        if !params.tty {
            tokio::spawn(stream_output(
                process_id.clone(),
                ExecOutputStream::Stderr,
                sanitize_pipe,
                has_native_archive,
                spawned.stderr_rx,
                Arc::clone(&self.inner),
                Arc::clone(&output_notify),
            ));
        } else {
            drop(spawned.stderr_rx);
        }
        tokio::spawn(watch_exit(
            process_id.clone(),
            spawned.exit_rx,
            Arc::clone(&self.inner),
            output_notify,
        ));
        Ok(ExecResponse { process_id })
    }

    pub async fn exec_read(&self, params: ReadParams) -> Result<ReadResponse, ExecServerError> {
        let after_seq = params.after_seq.unwrap_or(0);
        let max_bytes = params.max_bytes.unwrap_or(usize::MAX);
        let wait = Duration::from_millis(params.wait_ms.unwrap_or(0));
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let output_wait = {
                let mut process_map = self.inner.processes.lock().await;
                let process = process_map.get_mut(&params.process_id).ok_or_else(|| {
                    ExecServerError::Message(format!("unknown process id {}", params.process_id))
                })?;
                let ProcessEntry::Running(process) = process else {
                    return Err(ExecServerError::Message(format!(
                        "process id {} is starting",
                        params.process_id
                    )));
                };
                let mut chunks = Vec::new();
                let mut total_bytes = 0;
                let mut next_seq = process.next_seq;
                for retained in process.output.iter().filter(|chunk| chunk.seq > after_seq) {
                    let chunk_len = retained.chunk.len();
                    if !chunks.is_empty() && total_bytes + chunk_len > max_bytes {
                        break;
                    }
                    total_bytes += chunk_len;
                    chunks.push(ProcessOutputChunk {
                        seq: retained.seq,
                        stream: retained.stream,
                        chunk: retained.chunk.clone().into(),
                    });
                    next_seq = retained.seq + 1;
                    if total_bytes >= max_bytes {
                        break;
                    }
                }
                let archive = process.archive.as_ref().and_then(|arch| {
                    let snap = arch.snapshot();
                    if process.closed || process.exit_code.is_some() || snap.path.is_some() || snap.error.is_some() {
                        Some(ArchiveResponse {
                            path: snap.path,
                            bytes: snap.bytes,
                            complete: snap.complete,
                            error: snap.error,
                        })
                    } else {
                        None
                    }
                });
                let new_event = after_seq < next_seq.saturating_sub(1);
                if !chunks.is_empty()
                    || process.closed
                    || (new_event && (process.exit_code.is_some() || process.delivery.is_some()))
                    || tokio::time::Instant::now() >= deadline
                {
                    let delivery = process.delivery.as_mut().map(|delivery| {
                        delivery.publish();
                        delivery.snapshot()
                    });
                    let failure = if process.delivery.as_ref().is_some_and(CleanDelivery::failed) {
                        Some("Cleaned output delivery spool is incomplete.".to_string())
                    } else if after_seq < process.evicted_through_seq {
                        Some("Earlier output was omitted because the output retention limit was exceeded.".to_string())
                    } else {
                        None
                    };
                    return Ok(ReadResponse {
                        chunks,
                        next_seq,
                        exited: process.exit_code.is_some(),
                        exit_code: process.exit_code,
                        closed: process.closed,
                        failure,
                        sanitized: process.sanitize_pipe,
                        native_archive: process.archive.is_some(),
                        archive,
                        delivery,
                    });
                }
                // Register while the producer is still locked so no wakeup is missed.
                Arc::clone(&process.output_notify).notified_owned()
            };
            let _ = tokio::time::timeout_at(deadline, output_wait).await;
        }
    }

    pub async fn exec_write(&self, params: WriteParams) -> Result<WriteResponse, ExecServerError> {
        let writer_tx = {
            let process_map = self.inner.processes.lock().await;
            let Some(process) = process_map.get(&params.process_id) else {
                return Ok(WriteResponse {
                    status: WriteStatus::UnknownProcess,
                });
            };
            let ProcessEntry::Running(process) = process else {
                return Ok(WriteResponse {
                    status: WriteStatus::Starting,
                });
            };
            if !process.tty && !process.pipe_stdin {
                return Ok(WriteResponse {
                    status: WriteStatus::StdinClosed,
                });
            }
            process.session.writer_sender()
        };
        writer_tx
            .send(params.chunk.into_inner())
            .await
            .map_err(|_| {
                ExecServerError::Message("failed to write to process stdin".to_string())
            })?;
        Ok(WriteResponse {
            status: WriteStatus::Accepted,
        })
    }

    pub async fn terminate_process(
        &self,
        params: TerminateParams,
    ) -> Result<TerminateResponse, ExecServerError> {
        let running = {
            let process_map = self.inner.processes.lock().await;
            match process_map.get(&params.process_id) {
                Some(ProcessEntry::Running(process)) => {
                    if process.exit_code.is_some() {
                        return Ok(TerminateResponse { running: false });
                    }
                    process.session.terminate();
                    true
                }
                Some(ProcessEntry::Starting) | None => false,
            }
        };
        Ok(TerminateResponse { running })
    }
    pub async fn exec_archive(
        &self,
        params: ArchiveParams,
    ) -> Result<ArchiveResponse, ExecServerError> {
        let apply_action = |archive: &mut NativeOutputArchive,
                            action: ArchiveAction,
                            incomplete_reason: Option<String>| {
            if let Some(reason) = incomplete_reason {
                archive.mark_incomplete(reason);
            }
            match action {
                ArchiveAction::Preserve => {
                    archive.preserve();
                    archive.close();
                }
                ArchiveAction::PreserveOpen => {
                    archive.preserve();
                }
                ArchiveAction::Close => {
                    archive.close();
                }
                ArchiveAction::Status => {}
            }
            let snap = archive.snapshot();
            ArchiveResponse {
                path: snap.path,
                bytes: snap.bytes,
                complete: snap.complete,
                error: snap.error,
            }
        };

        // Hold `processes` while checking `exited_archives` (matching eviction's lock order)
        // so a concurrent eviction cannot move the archive between the two lookups.
        let mut process_map = self.inner.processes.lock().await;
        if let Some(ProcessEntry::Running(process)) = process_map.get_mut(&params.process_id) {
            if matches!(params.action, ArchiveAction::Preserve | ArchiveAction::Close) {
                process.delivery_pending = None;
                process.delivery = None;
            }
            let Some(archive) = process.archive.as_mut() else {
                return Ok(ArchiveResponse {
                    path: None,
                    bytes: 0,
                    complete: true,
                    error: None,
                });
            };
            return Ok(apply_action(archive, params.action, params.incomplete_reason));
        }

        let mut exited = self.inner.exited_archives.lock().await;
        drop(process_map);
        match params.action {
            ArchiveAction::Preserve | ArchiveAction::Close => {
                if let Some(mut archive) = exited.remove(&params.process_id) {
                    return Ok(apply_action(
                        &mut archive,
                        params.action,
                        params.incomplete_reason,
                    ));
                }
            }
            ArchiveAction::PreserveOpen | ArchiveAction::Status => {
                if let Some(archive) = exited.get_mut(&params.process_id) {
                    return Ok(apply_action(archive, params.action, params.incomplete_reason));
                }
            }
        }
        Ok(ArchiveResponse {
            path: None,
            bytes: 0,
            complete: true,
            error: None,
        })
    }
}

fn push_retained_chunk(process: &mut RunningProcess, stream: ExecOutputStream, chunk: Vec<u8>) {
    let seq = process.next_seq;
    process.next_seq += 1;
    process.retained_bytes += chunk.len();
    process
        .output
        .push_back(RetainedOutputChunk { seq, stream, chunk });
    while process.retained_bytes > RETAINED_OUTPUT_BYTES_PER_PROCESS {
        let Some(evicted) = process.output.pop_front() else {
            break;
        };
        process.retained_bytes = process.retained_bytes.saturating_sub(evicted.chunk.len());
        process.evicted_through_seq = evicted.seq;
    }
}

fn push_decoded_output(process: &mut RunningProcess, stream: ExecOutputStream, text: String) {
    if let Some(delivery) = process.delivery.as_mut() {
        delivery.append(&text);
        process.next_seq += 1;
        return;
    }
    if let Some((_, length)) = process.delivery_pending.as_mut() {
        *length += if text.is_ascii() { text.len() } else { text.encode_utf16().count() } as u64;
    }
    push_retained_chunk(process, stream, text.into_bytes());
    if !process.delivery_pending.as_ref().is_some_and(|(_, length)| *length > PROMOTION_CHARS) {
        return;
    }
    let (spec, _) = process.delivery_pending.take().expect("pending delivery");
    if process.evicted_through_seq != 0 {
        return;
    }
    let mut delivery = CleanDelivery::new(spec.directory, spec.max_chars);
    for chunk in &process.output {
        let text = std::str::from_utf8(&chunk.chunk).expect("decoded output");
        delivery.append(text);
        if delivery.failed() {
            // No view has been published: the legacy chunks still cover this output.
            return;
        }
    }
    process.output.clear();
    process.retained_bytes = 0;
    process.delivery = Some(delivery);
}

async fn stream_output(
    process_id: ProcessId,
    stream: ExecOutputStream,
    sanitize_pipe: bool,
    has_native_archive: bool,
    mut receiver: tokio::sync::mpsc::Receiver<Vec<u8>>,
    inner: Arc<Inner>,
    output_notify: Arc<Notify>,
) {
    let decode_utf8 = sanitize_pipe || has_native_archive;
    let mut decoder = Utf8StreamDecoder::default();
    let mut sanitizer = PipeSanitizer::default();

    while let Some(chunk) = receiver.recv().await {
        let decoded = decode_utf8.then(|| decoder.push(&chunk));
        let sanitized = decoded.as_ref().filter(|_| sanitize_pipe).map(|text| sanitizer.push(text));
        let notified = {
            let mut processes = inner.processes.lock().await;
            let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) else {
                break;
            };
            if let (Some(text), Some(archive)) = (decoded.as_deref(), process.archive.as_mut()) {
                archive.append(text);
            }
            if let Some(text) = sanitized.or(decoded) {
                if text.is_empty() {
                    false
                } else {
                    push_decoded_output(process, stream, text);
                    true
                }
            } else {
                push_retained_chunk(process, stream, chunk);
                true
            }
        };
        if notified {
            output_notify.notify_waiters();
        }
    }

    if decode_utf8 {
        let tail_raw = decoder.finish();
        let tail_out = if sanitize_pipe {
            let mut s = sanitizer.push(&tail_raw);
            s.push_str(&sanitizer.finish());
            s
        } else {
            tail_raw.clone()
        };
        let mut notified = false;
        if !tail_raw.is_empty() || !tail_out.is_empty() {
            let mut processes = inner.processes.lock().await;
            if let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) {
                if !tail_raw.is_empty() {
                    if let Some(archive) = process.archive.as_mut() {
                        archive.append(&tail_raw);
                    }
                }
                if !tail_out.is_empty() {
                    push_decoded_output(process, stream, tail_out);
                    notified = true;
                }
            }
        }
        if notified {
            output_notify.notify_waiters();
        }
    }

    finish_output_stream(process_id, inner).await;
}

async fn watch_exit(
    process_id: ProcessId,
    exit_rx: tokio::sync::oneshot::Receiver<i32>,
    inner: Arc<Inner>,
    output_notify: Arc<Notify>,
) {
    let exit_code = exit_rx.await.unwrap_or(-1);
    {
        let mut processes = inner.processes.lock().await;
        if let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) {
            process.next_seq += 1;
            process.exit_code = Some(exit_code);
        }
    }
    output_notify.notify_waiters();
    maybe_emit_closed(process_id, inner).await;
}

async fn finish_output_stream(process_id: ProcessId, inner: Arc<Inner>) {
    {
        let mut processes = inner.processes.lock().await;
        let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) else {
            return;
        };
        if process.open_streams > 0 {
            process.open_streams -= 1;
        }
    }
    maybe_emit_closed(process_id, inner).await;
}

async fn maybe_emit_closed(process_id: ProcessId, inner: Arc<Inner>) {
    let output_notify = {
        let mut processes = inner.processes.lock().await;
        let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) else {
            return;
        };
        if process.closed || process.open_streams != 0 || process.exit_code.is_none() {
            return;
        }
        if let Some(archive) = process.archive.as_mut() {
            archive.flush_if_open();
        }
        process.closed = true;
        process.next_seq += 1;
        Arc::clone(&process.output_notify)
    };
    output_notify.notify_waiters();
    tokio::spawn(async move {
        tokio::time::sleep(EXITED_PROCESS_RETENTION).await;
        let mut processes = inner.processes.lock().await;
        let retained_archive = match processes.entry(process_id.clone()) {
            Entry::Occupied(entry) => {
                if matches!(entry.get(), ProcessEntry::Running(process) if process.closed) {
                    match entry.remove() {
                        ProcessEntry::Running(mut process) => process
                            .archive
                            .take()
                            .filter(|archive| !archive.is_closed()),
                        ProcessEntry::Starting => None,
                    }
                } else {
                    None
                }
            }
            Entry::Vacant(_) => None,
        };
        if let Some(archive) = retained_archive {
            inner
                .exited_archives
                .lock()
                .await
                .insert(process_id, archive);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ByteChunk;

    #[tokio::test]
    async fn local_process_runs_and_reads_output() {
        let backend = LocalProcess::default();
        let process_id = ProcessId::from("hello");
        backend
            .exec(ExecParams {
                process_id: process_id.clone(),
                argv: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "printf hello".to_string(),
                ],
                cwd: std::env::current_dir().unwrap(),
                env: HashMap::new(),
                tty: false,
                pipe_stdin: false,
                arg0: None,
                sanitize_pipe: false,
                archive_path: None,
                archive_threshold_bytes: None,
            })
            .await
            .unwrap();

        let response = backend
            .exec_read(ReadParams {
                process_id,
                after_seq: None,
                max_bytes: None,
                wait_ms: Some(5_000),
            })
            .await
            .unwrap();
        let output = response
            .chunks
            .into_iter()
            .flat_map(|chunk| chunk.chunk.into_inner())
            .collect::<Vec<_>>();
        assert_eq!(String::from_utf8(output).unwrap(), "hello");
    }

    #[tokio::test]
    async fn pull_reads_retain_tail_after_root_exit_until_streams_close() {
        let backend = LocalProcess::default();
        let process_id = ProcessId::from("exit-before-output-close");
        backend
            .exec(ExecParams {
                process_id: process_id.clone(),
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "exec 3<&0; (IFS= read -r line; printf '%s' \"$line\") <&3 & exit 7".into(),
                ],
                cwd: std::env::current_dir().unwrap(),
                env: HashMap::new(),
                tty: false,
                pipe_stdin: true,
                arg0: None,
                sanitize_pipe: false,
                archive_path: None,
                archive_threshold_bytes: None,
            })
            .await
            .unwrap();

        // FD 3 preserves stdin across the shell's background-job /dev/null default.
        // The descendant cannot produce its tail until this test sends stdin.
        let exited = backend
            .exec_read(ReadParams {
                process_id: process_id.clone(),
                after_seq: None,
                max_bytes: None,
                wait_ms: Some(2_000),
            })
            .await
            .unwrap();
        assert!(exited.exited);
        assert_eq!(exited.exit_code, Some(7));
        assert!(!exited.closed);
        assert!(exited.chunks.is_empty());

        let write = backend
            .exec_write(WriteParams {
                process_id: process_id.clone(),
                chunk: ByteChunk(b"tail\n".to_vec()),
            })
            .await
            .unwrap();
        assert_eq!(write.status, WriteStatus::Accepted);
        let mut cursor = exited.next_seq.saturating_sub(1);
        let mut output = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let response = backend
                    .exec_read(ReadParams {
                        process_id: process_id.clone(),
                        after_seq: Some(cursor),
                        max_bytes: Some(8_192),
                        wait_ms: Some(20),
                    })
                    .await
                    .unwrap();
                assert!(response.exited);
                assert_eq!(response.exit_code, Some(7));
                for chunk in response.chunks {
                    assert!(chunk.seq > cursor);
                    output.extend_from_slice(&chunk.chunk.0);
                }
                cursor = response.next_seq.saturating_sub(1);
                if response.closed {
                    break;
                }
            }
        })
        .await
        .expect("output streams close after the descendant writes its tail");
        assert_eq!(output, b"tail");
        backend.shutdown().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn reports_unread_output_eviction_without_changing_exit() {
        for bytes in [65_536usize, 12 * 1024 * 1024] {
            let backend = LocalProcess::default();
            let process_id = ProcessId::from(format!("retention-{bytes}"));
            backend.exec(ExecParams {
                process_id: process_id.clone(),
                argv: vec!["sh".into(), "-c".into(), format!("head -c {bytes} /dev/zero")],
                cwd: std::env::current_dir().unwrap(), env: HashMap::new(),
                tty: false, pipe_stdin: false, arg0: None,
                sanitize_pipe: false, archive_path: None, archive_threshold_bytes: None,
            }).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let response = backend.exec_read(ReadParams {
                        process_id: process_id.clone(), after_seq: Some(0),
                        max_bytes: Some(1), wait_ms: Some(20),
                    }).await.unwrap();
                    if response.closed { break; }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }).await.expect("the finite producer closes its output streams");
            let response = backend.exec_read(ReadParams {
                process_id: process_id.clone(), after_seq: Some(0),
                max_bytes: None, wait_ms: None,
            }).await.unwrap();
            assert_eq!(response.exit_code, Some(0));
            assert!(response.closed);
            let captured: usize = response.chunks.iter().map(|chunk| chunk.chunk.0.len()).sum();
            if bytes == 65_536 {
                assert_eq!(captured, bytes);
                assert!(response.failure.is_none(), "fully retained output is not a capture failure");
            } else {
                assert!(captured < bytes, "the lagging cursor actually misses producer output");
                assert!(response.failure.is_some(), "omitted unread bytes must be explicitly reported");
            }
            let caught_up = backend.exec_read(ReadParams {
                process_id, after_seq: Some(response.next_seq.saturating_sub(1)),
                max_bytes: None, wait_ms: None,
            }).await.unwrap();
            assert!(caught_up.failure.is_none(), "an up-to-date cursor does not lose unread data");
            assert!(caught_up.chunks.is_empty());
            backend.shutdown().await;
        }
    }

    #[tokio::test]
    async fn local_process_accepts_stdin_when_requested() {
        let backend = LocalProcess::default();
        let process_id = ProcessId::from("stdin");
        backend
            .exec(ExecParams {
                process_id: process_id.clone(),
                argv: vec!["cat".to_string()],
                cwd: std::env::current_dir().unwrap(),
                env: HashMap::new(),
                tty: false,
                pipe_stdin: true,
                arg0: None,
                sanitize_pipe: false,
                archive_path: None,
                archive_threshold_bytes: None,
            })
            .await
            .unwrap();

        let write = backend
            .exec_write(WriteParams {
                process_id: process_id.clone(),
                chunk: ByteChunk(b"ping".to_vec()),
            })
            .await
            .unwrap();
        assert_eq!(write.status, WriteStatus::Accepted);
        let response = backend
            .exec_read(ReadParams {
                process_id,
                after_seq: None,
                max_bytes: None,
                wait_ms: Some(5_000),
            })
            .await
            .unwrap();
        let output = response
            .chunks
            .into_iter()
            .flat_map(|chunk| chunk.chunk.into_inner())
            .collect::<Vec<_>>();
        assert_eq!(String::from_utf8(output).unwrap(), "ping");
        backend.shutdown().await;
    }

    #[tokio::test]
    async fn native_sanitize_and_archive_separates_raw_from_clean() {
        let dir = std::env::temp_dir().join(format!("metis-exec-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let archive_path = dir.join("exec-native.log");
        let backend = LocalProcess::default();
        let process_id = ProcessId::from("native-san");
        backend
            .exec(ExecParams {
                process_id: process_id.clone(),
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf 'A\\r\\n\\033[31mRED\\033[0m\\r\\n'".into(),
                ],
                cwd: std::env::current_dir().unwrap(),
                env: HashMap::new(),
                tty: false,
                pipe_stdin: false,
                arg0: None,
                sanitize_pipe: true,
                archive_path: Some(archive_path.clone()),
                archive_threshold_bytes: Some(4),
            })
            .await
            .unwrap();

        let mut cursor = 0;
        let mut clean = Vec::new();
        let mut saw_sanitized = false;
        let mut saw_archive = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let resp = backend
                    .exec_read(ReadParams {
                        process_id: process_id.clone(),
                        after_seq: Some(cursor),
                        max_bytes: None,
                        wait_ms: Some(100),
                    })
                    .await
                    .unwrap();
                saw_sanitized |= resp.sanitized;
                saw_archive |= resp.native_archive;
                for c in resp.chunks {
                    clean.extend_from_slice(&c.chunk.0);
                }
                cursor = resp.next_seq.saturating_sub(1);
                if resp.closed {
                    break;
                }
            }
        })
        .await
        .unwrap();

        let arch = backend
            .exec_archive(ArchiveParams {
                process_id,
                action: ArchiveAction::Close,
                incomplete_reason: None,
            })
            .await
            .unwrap();
        assert!(saw_sanitized);
        assert!(saw_archive);
        assert_eq!(String::from_utf8(clean).unwrap(), "A\nRED\n");
        assert_eq!(arch.path.as_deref(), Some(archive_path.to_string_lossy().as_ref()));
        assert!(arch.complete);
        assert_eq!(std::fs::read_to_string(&archive_path).unwrap(), "A\r\n\x1b[31mRED\x1b[0m\r\n");
        backend.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn preserve_open_flushes_below_threshold_and_keeps_appending() {
        let dir = std::env::temp_dir().join(format!(
            "exec-bridge-preserve-open-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let archive_path = dir.join("live.log");
        let backend = LocalProcess::default();
        let process_id = ProcessId::from("live-preserve");
        backend
            .exec(ExecParams {
                process_id: process_id.clone(),
                argv: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "printf 'FIRST_CHUNK\\n'; sleep 0.25; printf 'SECOND_CHUNK\\n'".to_string(),
                ],
                cwd: std::env::current_dir().unwrap(),
                env: HashMap::new(),
                tty: false,
                pipe_stdin: false,
                arg0: None,
                sanitize_pipe: true,
                archive_path: Some(archive_path.clone()),
                archive_threshold_bytes: Some(32_768),
            })
            .await
            .unwrap();

        // Wait until first chunk arrives while process is still running.
        let mut cursor = 0;
        let mut saw_first = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !saw_first {
                let resp = backend
                    .exec_read(ReadParams {
                        process_id: process_id.clone(),
                        after_seq: Some(cursor),
                        max_bytes: None,
                        wait_ms: Some(100),
                    })
                    .await
                    .unwrap();
                for c in resp.chunks {
                    if String::from_utf8_lossy(&c.chunk.0).contains("FIRST_CHUNK") {
                        saw_first = true;
                    }
                }
                cursor = resp.next_seq.saturating_sub(1);
            }
        })
        .await
        .unwrap();

        let live = backend
            .exec_archive(ArchiveParams {
                process_id: process_id.clone(),
                action: ArchiveAction::PreserveOpen,
                incomplete_reason: None,
            })
            .await
            .unwrap();
        assert_eq!(live.path.as_deref(), Some(archive_path.to_string_lossy().as_ref()));

        // Wait for process exit and verify ReadResponse carries cached archive receipt.
        let mut exit_archive = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let resp = backend
                    .exec_read(ReadParams {
                        process_id: process_id.clone(),
                        after_seq: Some(cursor),
                        max_bytes: None,
                        wait_ms: Some(100),
                    })
                    .await
                    .unwrap();
                cursor = resp.next_seq.saturating_sub(1);
                if resp.closed {
                    exit_archive = resp.archive;
                    break;
                }
            }
        })
        .await
        .unwrap();

        let receipt = exit_archive.expect("closed ReadResponse must carry archive receipt");
        assert_eq!(receipt.path.as_deref(), Some(archive_path.to_string_lossy().as_ref()));
        assert!(receipt.complete);
        assert_eq!(
            std::fs::read_to_string(&archive_path).unwrap(),
            "FIRST_CHUNK\nSECOND_CHUNK\n"
        );
        backend.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn retains_pending_archive_past_exited_process_eviction_until_finalized() {
        let dir = std::env::temp_dir().join(format!(
            "exec-bridge-evicted-archive-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let preserve_path = dir.join("preserved.log");
        let close_path = dir.join("closed.log");
        let backend = LocalProcess::default();
        let chunk = "0123456789abcdef".repeat(12) + "ABCDEFGH"; // 200 bytes
        let expected = chunk.repeat(100); // 20_000 bytes (< 40_000 threshold)
        let cmd = concat!(
            "s=\"$CHUNK$CHUNK$CHUNK$CHUNK$CHUNK$CHUNK$CHUNK$CHUNK$CHUNK$CHUNK\"; ",
            "printf '%s%s%s%s%s%s%s%s%s%s' ",
            "\"$s\" \"$s\" \"$s\" \"$s\" \"$s\" \"$s\" \"$s\" \"$s\" \"$s\" \"$s\""
        );
        let mut env = HashMap::new();
        env.insert("CHUNK".to_string(), chunk);

        for (id, path) in [
            ("evicted-preserve", &preserve_path),
            ("evicted-close", &close_path),
        ] {
            let process_id = ProcessId::from(id);
            backend
                .exec(ExecParams {
                    process_id: process_id.clone(),
                    argv: vec!["sh".to_string(), "-c".to_string(), cmd.to_string()],
                    cwd: std::env::current_dir().unwrap(),
                    env: env.clone(),
                    tty: false,
                    pipe_stdin: false,
                    arg0: None,
                    sanitize_pipe: true,
                    archive_path: Some(path.clone()),
                    archive_threshold_bytes: Some(40_000),
                })
                .await
                .unwrap();

            let mut cursor = 0;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let resp = backend
                        .exec_read(ReadParams {
                            process_id: process_id.clone(),
                            after_seq: Some(cursor),
                            max_bytes: None,
                            wait_ms: Some(100),
                        })
                        .await
                        .unwrap();
                    cursor = resp.next_seq.saturating_sub(1);
                    if resp.closed {
                        break;
                    }
                }
            })
            .await
            .unwrap();
        }

        // Wait past EXITED_PROCESS_RETENTION (25ms in tests) until both processes are evicted.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if backend.inner.processes.lock().await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!preserve_path.exists());
        assert!(!close_path.exists());

        let preserved = backend
            .exec_archive(ArchiveParams {
                process_id: ProcessId::from("evicted-preserve"),
                action: ArchiveAction::Preserve,
                incomplete_reason: None,
            })
            .await
            .unwrap();
        assert_eq!(
            preserved.path.as_deref(),
            Some(preserve_path.to_string_lossy().as_ref())
        );
        assert_eq!(preserved.bytes, expected.len() as u64);
        assert!(preserved.complete);
        assert_eq!(std::fs::read_to_string(&preserve_path).unwrap(), expected);

        let closed = backend
            .exec_archive(ArchiveParams {
                process_id: ProcessId::from("evicted-close"),
                action: ArchiveAction::Close,
                incomplete_reason: None,
            })
            .await
            .unwrap();
        assert!(closed.path.is_none());
        assert!(!close_path.exists());

        {
            let exited = backend.inner.exited_archives.lock().await;
            assert!(exited.entries.is_empty());
            assert!(exited.order.is_empty());
        }

        backend.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
