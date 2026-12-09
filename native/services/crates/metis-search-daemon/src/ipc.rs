use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use metis_ipc::{AlreadyRunningPolicy, IdleTracker, IpcListener, IpcServerConfig};
use parking_lot::Mutex;

use crate::protocol::{MAX_LINE_BYTES, Request, Response};
use crate::{
    ConnContext, DaemonState, ReadLineStatus, SharedWriter, WorkQueue, dispatch_request,
    read_bounded_line, send_response, spawn_workers,
};

fn serve_ipc_connection<R, W>(
    mut reader: R,
    writer: W,
    state: Arc<DaemonState>,
    queue: Arc<WorkQueue>,
    tracker: Arc<IdleTracker>,
) where
    R: BufRead,
    W: Write + Send + 'static,
{
    let shared_writer: SharedWriter = Arc::new(Mutex::new(Box::new(writer)));
    let conn_ctx = Arc::new(ConnContext::new_ipc());

    loop {
        match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
            Ok(ReadLineStatus::Eof) => break,
            Ok(ReadLineStatus::TooLong) => {
                send_response(
                    &shared_writer,
                    &state,
                    &Response::err(0, "Request exceeds maximum frame size"),
                    false,
                );
            }
            Ok(ReadLineStatus::Line(line)) => {
                tracker.touch();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match Request::parse(trimmed) {
                    Ok(req) => {
                        if !dispatch_request(req, &state, &queue, &shared_writer, Some(&conn_ctx)) {
                            break;
                        }
                    }
                    Err((request_id, error)) => {
                        send_response(
                            &shared_writer,
                            &state,
                            &Response::err(request_id, error),
                            false,
                        );
                    }
                }
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::InvalidData {
                    send_response(
                        &shared_writer,
                        &state,
                        &Response::err(0, error.to_string()),
                        false,
                    );
                    continue;
                }
                break;
            }
        }
    }

    let leaked = conn_ctx.close_and_drain();
    for handle in leaked {
        if let Some(instance) = state.detach_instance(handle) {
            instance.close_resources();
        }
    }
}

pub fn run_ipc_server(
    endpoint: &str,
    idle_timeout_ms: u64,
    cache_budget_mb: u64,
    notify_ready: bool,
) -> Result<(), String> {
    let mut cfg = IpcServerConfig::new(endpoint, idle_timeout_ms, "metis_search_daemon");
    cfg.ready_line = notify_ready.then(|| "READY".to_string());
    cfg.already_running = AlreadyRunningPolicy::EmitReadyAndExit;

    let Some(mut listener) = IpcListener::bind(cfg)
        .map_err(|e| format!("Failed to bind search daemon IPC {endpoint}: {e}"))?
    else {
        return Ok(());
    };

    let state = Arc::new(DaemonState::new(cache_budget_mb));
    let queue = Arc::new(WorkQueue::new());
    let workers = spawn_workers(&queue);

    let st_q = Arc::clone(&state);
    let st_h = Arc::clone(&state);
    let q_h = Arc::clone(&queue);
    listener.serve(
        move || st_q.is_quiescent(),
        || false,
        move |reader, writer, tracker| {
            serve_ipc_connection(reader, writer, Arc::clone(&st_h), Arc::clone(&q_h), tracker);
        },
    );

    state.request_shutdown(None);
    state.close_all_handles();
    queue.close();
    for worker in workers {
        let _ = worker.join();
    }
    state.wait_for_in_flight_zero(Duration::from_secs(2));
    Ok(())
}
