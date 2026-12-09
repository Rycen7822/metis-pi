//! Same-user shared IPC server for `metis_web_worker`.

use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use metis_ipc::{AlreadyRunningPolicy, IdleTracker, IpcListener, IpcServerConfig};

use crate::{
    ConcurrentDispatcher, MAX_REQUEST_LINE_BYTES, StdinEvent, WORKER_CONCURRENCY,
    read_line_bounded, write_json_line,
};

fn serve_connection<R: BufRead, W: Write + Send + 'static>(
    mut reader: R,
    writer: W,
    tracker: Arc<IdleTracker>,
    shutdown: Arc<AtomicBool>,
) {
    let shared_writer = Arc::new(Mutex::new(writer));
    let on_done_tracker = Arc::clone(&tracker);
    let dispatcher = ConcurrentDispatcher::new(
        Arc::clone(&shared_writer),
        WORKER_CONCURRENCY,
        Some(Arc::new(move || on_done_tracker.touch())),
    );

    loop {
        if shutdown.load(Ordering::Acquire) || dispatcher.should_stop() {
            break;
        }
        match read_line_bounded(&mut reader, MAX_REQUEST_LINE_BYTES) {
            Ok(StdinEvent::Eof) | Ok(StdinEvent::IoError) | Err(_) => break,
            Ok(StdinEvent::TooLong) => {
                tracker.touch();
                let resp = serde_json::json!({
                    "id": null,
                    "ok": false,
                    "error": format!(
                        "Request exceeds maximum line limit ({MAX_REQUEST_LINE_BYTES} bytes)"
                    ),
                });
                let failed = match shared_writer.lock() {
                    Ok(mut w) => write_json_line(&mut *w, &resp).is_err(),
                    Err(_) => true,
                };
                if failed {
                    break;
                }
            }
            Ok(StdinEvent::Line(line)) => {
                tracker.touch();
                if !dispatcher.submit(line) {
                    break;
                }
            }
        }
    }

    let shutdown_req = dispatcher.shutdown_requested();
    dispatcher.finish();
    if shutdown_req {
        shutdown.store(true, Ordering::Release);
    }
}

pub fn serve_ipc(endpoint: &str, idle_ms: u64, notify_ready: bool) -> io::Result<()> {
    let mut cfg = IpcServerConfig::new(endpoint, idle_ms, "metis_web_worker");
    cfg.poll_interval = Duration::from_millis(20);
    cfg.ready_line = notify_ready.then(|| format!("READY {}", std::process::id()));
    cfg.already_running = AlreadyRunningPolicy::ReturnAddrInUse;
    cfg.thread_name = Some("web-ipc-conn".to_string());
    cfg.read_buf_cap = 64 * 1024;
    cfg.write_buf_cap = 64 * 1024;

    let Some(mut listener) = IpcListener::bind(cfg)? else {
        return Ok(());
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let stop_check = Arc::clone(&shutdown);
    let stop_conn = Arc::clone(&shutdown);
    listener.serve(
        || true,
        move || stop_check.load(Ordering::Acquire),
        move |reader, writer, tracker| {
            serve_connection(reader, writer, tracker, Arc::clone(&stop_conn));
        },
    );
    Ok(())
}
