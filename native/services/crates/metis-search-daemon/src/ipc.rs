use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use metis_ipc::{AlreadyRunningPolicy, IdleTracker, IpcListener, IpcServerConfig};
use parking_lot::Mutex;

use crate::{ConnContext, DaemonState, SharedWriter, WorkQueue, serve_ndjson_reader, spawn_workers};

fn serve_ipc_connection<R, W>(
    reader: R,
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
    serve_ndjson_reader(reader, &state, &queue, &shared_writer, Some(&conn_ctx), || {
        tracker.touch();
    });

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
