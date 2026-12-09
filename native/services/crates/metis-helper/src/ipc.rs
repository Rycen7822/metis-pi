use std::io::BufWriter;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use metis_ipc::{AlreadyRunningPolicy, IpcListener, IpcServerConfig};

use crate::{HelperRuntime, serve_ndjson_stream};

pub fn run_ipc_daemon(
    endpoint: &str,
    idle_ms: u64,
    notify_ready: bool,
    runtime: Arc<HelperRuntime>,
) -> Result<()> {
    let mut cfg = IpcServerConfig::new(endpoint, idle_ms, "metis_serve_ipc");
    cfg.ready_line = notify_ready.then(|| "READY".to_string());
    cfg.already_running = AlreadyRunningPolicy::EmitReadyAndExit;

    let Some(mut listener) = IpcListener::bind(cfg)
        .with_context(|| format!("failed to bind IPC endpoint {endpoint}"))?
    else {
        return Ok(());
    };

    let rt_serve = Arc::clone(&runtime);
    listener.serve(
        || true,
        || false,
        move |reader, writer, tracker| {
            let rt = Arc::clone(&rt_serve);
            let on_act: Arc<dyn Fn() + Send + Sync> = {
                let t = Arc::clone(&tracker);
                Arc::new(move || t.touch())
            };
            let shared_writer = Arc::new(Mutex::new(BufWriter::new(writer)));
            let _ = serve_ndjson_stream(reader, shared_writer, rt, false, Some(on_act));
        },
    );

    runtime.active_children.kill_all();
    Ok(())
}
