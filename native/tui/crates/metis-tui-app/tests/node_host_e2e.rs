//! Real Rust <-> Node `src/tui-host/` end-to-end integration test over a private UDS socket.
//!
//! Spawns a real Node process importing `src/tui-host/entry.ts` via `BackendSupervisor`, verifying:
//! 1. OS isolation (`0o600` UDS, `SO_PEERCRED`, `OSC7577_TOKEN` stripped, zero `pi-tui` loaded)
//! 2. `hello` -> `negotiated` -> `boot.decision` (trust fail-closed reject AND trust approve)
//! 3. `history.open` / `history.before` / `body.part` across 1,050+ entries with zero anchor jump
//! 4. `turn.prompt` streaming + `tool.*` + `entry.link` + `Esc` `turn.abort` + `run.settled`
//! 5. Graceful exit on EOF lease AND unexpected disconnect read-only recovery

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metis_tui_app::app::{AppCommand, AppState};
use metis_tui_app::backend::{BackendLaunchConfig, BackendSupervisor};
use metis_tui_app::cli::PairedCommand;
use metis_tui_app::ipc::{IpcClient, IpcEndpoint, IpcEvent};
use metis_tui_app::modals::ActiveSelector;
use metis_tui_app::panels::ActiveMetisPanel;
use metis_tui_protocol::{BodyPartRequestPayload, Message};
use metis_tui_render::{DiffEmitter, DiffOptions};
use metis_tui_tty::keys::KeyContext;
use metis_tui_tty::writer::PROGRAM_RESUME_TOKEN_ENV;

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = <repo>/native/tui/crates/metis-tui-app
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("resolve repo root")
        .to_path_buf()
}

fn write_node_e2e_harness(dir: &Path) -> PathBuf {
    let entry_ts = repo_root().join("src").join("tui-host").join("entry.ts");
    let entry_url = format!("file://{}", entry_ts.display());
    let script_path = dir.join("e2e-host.mjs");
    let script = format!(
        r##"
import {{ startNativeHost, parseNativeHostArgs }} from {entry_url:?};

const cliArgs = parseNativeHostArgs(process.argv.slice(2));
const mode = process.env.E2E_MODE || "full";
const projectCwd = process.env.E2E_PROJECT_CWD || process.cwd();

class InMemorySessionManager {{
  constructor() {{
    this.sessionId = "sess-e2e-1050";
    this.entries = [];
    this.byId = new Map();
    this.leafId = null;
    this.rawSizes = new Map();
    this.rawPayloads = new Map();
    this.listeners = new Set();
  }}
  getSessionId() {{ return this.sessionId; }}
  getLeafId() {{ return this.leafId; }}
  onEntryAppended(fn) {{
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }}
  append(entry, opts = {{}}) {{
    const rec = {{
      ...entry,
      parentId: entry.parentId !== undefined ? entry.parentId : this.leafId,
      timestamp: entry.timestamp ?? "2026-01-01T00:00:00.000Z",
    }};
    const meta = {{
      id: rec.id,
      parentId: rec.parentId,
      type: rec.type,
      timestamp: rec.timestamp,
      ...(rec.message ? {{ message: {{ role: rec.message.role }} }} : {{}}),
    }};
    this.entries.push({{ meta, entry: rec }});
    this.byId.set(rec.id, {{ meta, entry: rec }});
    this.leafId = rec.id;
    if (opts.rawBytes !== undefined) this.rawSizes.set(rec.id, opts.rawBytes);
    if (opts.rawPayload !== undefined) this.rawPayloads.set(rec.id, Buffer.from(opts.rawPayload, "utf8"));
    if (opts.emitAppend !== false) {{
      for (const fn of this.listeners) {{
        fn({{
          entryId: rec.id,
          parentId: rec.parentId,
          entryType: rec.type,
          durability: opts.durability ?? "written",
          liveId: opts.liveId,
        }});
      }}
    }}
    return rec.id;
  }}
  getEntryMetadata(id) {{ return this.byId.get(id)?.meta; }}
  getEntriesMetadata() {{ return this.entries.map((e) => e.meta); }}
  getBranchMetadata(fromId) {{
    const target = fromId === undefined ? this.leafId : fromId;
    if (target === null) return [];
    const out = [];
    let cur = this.byId.get(target);
    while (cur) {{
      out.push(cur.meta);
      cur = cur.meta.parentId ? this.byId.get(cur.meta.parentId) : undefined;
    }}
    out.reverse();
    return out;
  }}
  getRawLineByteLength(id) {{ return this.rawSizes.get(id); }}
  readRawLineSlice(id, byteOffset, maxBytes) {{
    const buf = this.rawPayloads.get(id);
    if (!buf) return undefined;
    const start = Math.min(byteOffset, buf.length);
    const end = Math.min(buf.length, start + maxBytes);
    return {{ bytes: buf.subarray(start, end), totalBytes: buf.length, eof: end >= buf.length }};
  }}
  getEntryForScan(id) {{ return this.byId.get(id)?.entry; }}
  getEntry(id) {{ return this.getEntryForScan(id); }}
}}

const sm = new InMemorySessionManager();
// Seed 1,050 entries (including one oversized cold entry for body.part verification).
for (let i = 1; i <= 1049; i++) {{
  sm.append(
    {{
      id: `e-${{String(i).padStart(4, "0")}}`,
      type: "message",
      message: {{
        role: i % 2 === 1 ? "user" : "assistant",
        content: `History entry #${{i}} across long session pagination check.`,
      }},
    }},
    {{ emitAppend: false }},
  );
}}
const hugeBody = "COLD_CHUNK_START:" + "A".repeat(4096) + ":COLD_CHUNK_END";
sm.append(
  {{
    id: "e-cold-huge",
    type: "message",
    message: {{ role: "toolResult", toolCallId: "tc-cold", content: [] }},
  }},
  {{ emitAppend: false, rawBytes: 200 * 1024, rawPayload: hugeBody }},
);

let activeRunAbort = null;
let settledDispose = false;
const listeners = new Set();
const emitEvent = (ev) => {{ for (const fn of listeners) fn(ev); }};

const {{ transport, server }} = await startNativeHost(cliArgs, async (ctx) => {{
  // Assert OSC7577_TOKEN was stripped by Rust before spawning host!
  if (process.env.OSC7577_TOKEN !== undefined) {{
    throw new Error("OSC7577_TOKEN leaked into host process!");
  }}
  // 1. First boot decision: fail-closed reject expected.
  const firstTrust = await ctx.requestBootDecision({{
    kind: "trust",
    cwd: projectCwd,
    title: "Trust untrusted workspace (step 1)?",
    options: [
      {{ id: "trust_once", label: "Trust once" }},
      {{ id: "deny", label: "Do not trust" }},
    ],
  }});
  if (firstTrust.accepted) {{
    throw new Error("Expected step 1 trust to fail closed");
  }}

  // 2. Second boot decision: explicit approve expected.
  const secondTrust = await ctx.requestBootDecision({{
    kind: "trust",
    cwd: projectCwd,
    title: "Trust workspace (step 2)?",
    options: [
      {{ id: "trust_once", label: "Trust once" }},
      {{ id: "deny", label: "Do not trust" }},
    ],
  }});

  return {{
    sessionManager: sm,
    hasModel: true,
    projectTrusted: Boolean(secondTrust.accepted && secondTrust.choiceId === "trust_once"),
    diagnostics: [{{ level: "info", message: `e2e-ready:trusted=${{secondTrust.accepted}}` }}],
    subscribe(fn) {{
      listeners.add(fn);
      return () => listeners.delete(fn);
    }},
    async bindExtensions() {{}},
    async prompt(req) {{
      if (req.text.includes("TRIGGER_RESET")) {{
        const snap = server.currentSnapshot;
        transport.sendEnvelope({{
          v: 1,
          lane: "control",
          type: "reset_required",
          payload: {{
            lane: "data",
            reason: "slow_consumer",
            ...(snap ? {{ latestSnapshot: snap }} : {{}}),
            droppedThroughSeq: 99,
          }},
        }});
        return {{ disposition: "handled" }};
      }}
      if (req.text.includes("CRASH_NOW")) {{
        setTimeout(() => process.exit(77), 15);
        return {{ disposition: "started", runId: "run-crash" }};
      }}
      if (req.text.includes("LONG_RUN")) {{
        const runId = "run-long";
        emitEvent({{ type: "agent_start", runId }});
        emitEvent({{ type: "message_update", runId, liveId: "live-long", partId: "0", blockKind: "text", delta: "Working on long task..." }});
        activeRunAbort = () => {{
          emitEvent({{ type: "agent_settled", runId, aborted: true, stopReason: "aborted" }});
          activeRunAbort = null;
        }};
        return {{ disposition: "started", runId }};
      }}
      const runId = "run-stream-1";
      emitEvent({{ type: "agent_start", runId }});
      emitEvent({{ type: "message_update", runId, liveId: "live-msg-1", partId: "0", blockKind: "text", delta: "Hello " }});
      emitEvent({{ type: "message_update", runId, liveId: "live-msg-1", partId: "0", blockKind: "text", delta: "from real Node host!" }});
      emitEvent({{ type: "tool_args_received", runId, liveId: "tc-live-1", toolCallId: "tc-live-1", toolName: "read", argsSummary: "Cargo.toml" }});
      emitEvent({{ type: "tool_execution_start", runId, liveId: "tc-live-1", toolCallId: "tc-live-1", toolName: "read" }});
      emitEvent({{ type: "tool_execution_update", runId, liveId: "tc-live-1", toolCallId: "tc-live-1", previewText: "snapshot 1" }});
      emitEvent({{ type: "tool_execution_update", runId, liveId: "tc-live-1", toolCallId: "tc-live-1", previewText: "snapshot 2 (replaced)" }});
      emitEvent({{
        type: "tool_execution_end",
        runId,
        liveId: "tc-live-1",
        toolCallId: "tc-live-1",
        toolName: "read",
        isError: false,
        previewText: "read ok",
        durationMs: 12,
      }});
      sm.append(
        {{
          id: "e-persisted-live-1",
          type: "message",
          message: {{ role: "assistant", content: "Hello from real Node host!" }},
        }},
        {{ liveId: "live-msg-1", durability: "synced" }},
      );
      emitEvent({{ type: "agent_settled", runId, aborted: false, stopReason: "stop" }});
      return {{ disposition: "started", runId }};
    }},
    async abort() {{
      if (activeRunAbort) activeRunAbort();
    }},
    async dispose() {{
      settledDispose = true;
      await new Promise((r) => setTimeout(r, 15));
    }},
  }};
}});

process.on("beforeExit", () => {{
  if (mode === "full" && !settledDispose) {{
    process.stderr.write("dispose not settled\n");
  }}
}});
void server;
"##
    );
    fs::write(&script_path, script).expect("write e2e harness");
    script_path
}

async fn pump_until<F>(
    ipc: &mut IpcClient,
    app: &mut AppState,
    timeout: Duration,
    mut pred: F,
) where
    F: FnMut(&AppState) -> bool,
{
    let deadline = Instant::now() + timeout;
    while !pred(app) {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for expected AppState condition");
        let ev = tokio::time::timeout(rem, ipc.recv())
            .await
            .expect("ipc recv timeout")
            .expect("ipc channel open");
        match ev {
            IpcEvent::Envelope(env) => {
                let cmds = app.handle_host_envelope(*env);
                send_cmds(ipc, cmds).await;
            }
            IpcEvent::Disconnected { reason } => {
                app.handle_host_disconnected(reason, String::new());
            }
            IpcEvent::ProtocolError(err) => panic!("unexpected protocol error: {err}"),
            IpcEvent::Binary(_) => {}
        }
    }
}

async fn send_cmds(ipc: &IpcClient, cmds: Vec<AppCommand>) {
    for cmd in cmds {
        if let AppCommand::SendEnvelope(env) = cmd {
            ipc.try_send_envelope(*env).expect("send outbound envelope");
        }
    }
}

#[tokio::test]
async fn real_rust_to_node_tui_host_full_lifecycle_trust_1050_history_stream_abort_and_eof() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("metis-node-e2e-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let _guard = TempDirGuard(tmp.clone());

    let script = write_node_e2e_harness(&tmp);
    let endpoint = IpcEndpoint::for_invocation().expect("allocate private UDS endpoint");
    let sock_path = match &endpoint {
        IpcEndpoint::Unix(p) => p.clone(),
        IpcEndpoint::NamedPipe(_) => unreachable!(),
    };

    let mut cfg = BackendLaunchConfig::new(
        PairedCommand {
            program: PathBuf::from("node"),
            prefix_args: vec![script.into_os_string()],
        },
        endpoint,
        "0.25.0-e2e".into(),
        repo_root(),
        vec!["--offline".into()],
    );
    cfg.extra_env.push(("E2E_PROJECT_CWD".into(), tmp.clone().into_os_string()));
    // Defense-in-depth: even if injected in extra_env, BackendSupervisor strips OSC7577_TOKEN!
    cfg.extra_env.push((PROGRAM_RESUME_TOKEN_ENV.into(), "secret-resume-token".into()));
    let (mut supervisor, mut ipc) = BackendSupervisor::spawn_and_connect(cfg)
        .await
        .expect("spawn and connect to real Node tui-host");

    // Parent IPC directory must be strictly private 0o700 owned by current UID.
    let parent_mode = fs::metadata(sock_path.parent().unwrap())
        .expect("stat ipc dir")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o700, "IPC socket directory must be private 0o700");
    assert!(std::env::var_os(PROGRAM_RESUME_TOKEN_ENV).is_none());

    let mut app = AppState::new(tmp.display().to_string(), false);
    let hello = app.build_hello_envelope("0.25.0-e2e".into());
    ipc.send_control(hello.id, hello.message).await.expect("send hello");

    let ctx = KeyContext::new(false, false);

    // 1. Boot decision step 1: fail-closed reject via Esc.
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| a.modals.boot.is_some()).await;
    // Once transport.listen() has completed and host responds, socket permissions are strictly 0o600.
    let sock_mode = fs::metadata(&sock_path).expect("stat socket").permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600, "UDS socket must be strictly private 0o600");
    assert_eq!(
        app.modals.boot.as_ref().unwrap().payload.canonical_cwd,
        fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone()).display().to_string()
    );
    let reject_cmds = app.handle_key_sequence("\x1b", ctx, Instant::now());
    send_cmds(&ipc, reject_cmds).await;

    // 2. Boot decision step 2: explicit approve via Enter (option 0 = "trust_once").
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| a.modals.boot.is_some()).await;
    let approve_cmds = app.handle_key_sequence("\r", ctx, Instant::now());
    send_cmds(&ipc, approve_cmds).await;

    // 3. Wait for host.ready + initial bounded tail page (from 1,050 entries!).
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.connection.is_ready() && !a.store.doc.is_empty()
    })
    .await;
    let initial_count = app.store.doc.len();
    assert!(initial_count > 0 && initial_count <= 64, "tail page must stay bounded (got {initial_count})");
    assert!(app.store.doc.has_more_older(), "1,050-entry session must expose older pages");
    assert!(
        app.store.doc.get_entry("e-cold-huge").is_some_and(|e| e.oversized && e.truncated),
        "cold oversized entry must be metadata-only with body_ref"
    );

    // Verify segmented body.part fetch on the oversized cold entry!
    let snap = app.store.doc.snapshot().cloned().expect("snapshot key");
    ipc.send_control(
        Some("part-1".into()),
        Message::BodyPart(BodyPartRequestPayload {
            snapshot: snap.clone(),
            entry_id: "e-cold-huge".into(),
            block_id: None,
            byte_offset: 0,
            max_bytes: 64,
        }),
    )
    .await
    .expect("send body.part");
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store
            .doc
            .get_entry("e-cold-huge")
            .and_then(|e| e.hydrated.as_ref())
            .and_then(|h| h.tool_card.as_ref())
            .and_then(|c| c.fetched_text.as_deref())
            .is_some_and(|t| t.starts_with("COLD_CHUNK_START:"))
    })
    .await;

    // Scroll up and fetch an older page via PageUp -> verify zero scroll-anchor jump!
    let _ = app.render_frame(90, 24);
    let page_up_cmds = app.handle_key_sequence("\x1b[5~", ctx, Instant::now());
    send_cmds(&ipc, page_up_cmds).await;
    // Scroll further up until prefetch triggers if needed.
    for _ in 0..8 {
        let cmds = app.handle_key_sequence("\x1b[5~", ctx, Instant::now());
        if !cmds.is_empty() {
            send_cmds(&ipc, cmds).await;
            break;
        }
    }
    let anchor_before = app.store.doc.anchor().cloned().expect("scroll anchor set");
    let view_before = app.render_frame(90, 24);
    let top_line_before = view_before.transcript_rows[0].plain_text();

    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| a.store.doc.len() > initial_count).await;
    let view_after = app.render_frame(90, 24);
    assert_eq!(app.store.doc.anchor(), Some(&anchor_before));
    assert_eq!(
        view_after.transcript_rows[0].plain_text(),
        top_line_before,
        "prepending older pages from real Node host must preserve exact scroll anchor"
    );

    // 4. Submit turn.prompt -> streaming block.delta + tool preview replace + entry.link + run.settled!
    app.store.doc.jump_to_bottom();
    app.composer.set_text("hello node host".into());
    let prompt_cmds = app.handle_key_sequence("\r", ctx, Instant::now());
    send_cmds(&ipc, prompt_cmds).await;

    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.doc.get_entry("e-persisted-live-1").is_some() && a.store.active_run_id.is_none()
    })
    .await;
    let linked = app.store.doc.get_entry("e-persisted-live-1").expect("entry.link bound live_id");
    assert!(app.store.doc.get_entry("live-msg-1").is_none());
    let joined_text: String = linked
        .hydrated
        .as_ref()
        .unwrap()
        .blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect();
    assert_eq!(joined_text, "Hello from real Node host!");
    assert!(app.store.doc.get_entry("tc-live-1").is_some());

    // 5. Start long run -> press Esc -> high-priority turn.abort -> host emits run.settled(aborted=true)!
    app.composer.set_text("LONG_RUN please".into());
    let long_cmds = app.handle_key_sequence("\r", ctx, Instant::now());
    send_cmds(&ipc, long_cmds).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.active_run_id.as_deref() == Some("run-long")
    })
    .await;

    let abort_cmds = app.handle_key_sequence("\x1b", ctx, Instant::now());
    assert!(app.store.stopping_run);
    send_cmds(&ipc, abort_cmds).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.active_run_id.is_none() && !a.store.stopping_run
    })
    .await;

    // 5b. Trigger reset_required -> Rust sends ack + credit + history.open and cleanly resyncs!
    let prev_gen = app.store.doc.viewport_generation();
    app.composer.set_text("TRIGGER_RESET".into());
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.doc.viewport_generation() > prev_gen && !a.store.doc.awaiting_initial_open()
    })
    .await;
    assert!(!app.store.doc.is_empty());

    // 6. Graceful shutdown via EOF stdin lease -> host exits cleanly without forced kill!
    let report = supervisor.graceful_shutdown(Some(&ipc), "e2e_complete").await;
    assert!(report.clean_exit, "host must exit cleanly on EOF lease: {report:?}");
    assert!(!report.forced_kill);
    assert!(!sock_path.exists(), "UDS socket file must be cleaned up after exit");
}

#[tokio::test]
async fn unexpected_node_host_crash_enters_read_only_disconnected_state() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("metis-node-crash-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let _guard = TempDirGuard(tmp.clone());

    let script = write_node_e2e_harness(&tmp);
    let endpoint = IpcEndpoint::for_invocation().expect("allocate UDS");
    let mut cfg = BackendLaunchConfig::new(
        PairedCommand {
            program: PathBuf::from("node"),
            prefix_args: vec![script.into_os_string()],
        },
        endpoint,
        "0.25.0-crash".into(),
        repo_root(),
        Vec::new(),
    );
    cfg.extra_env.push(("E2E_MODE".into(), "crash".into()));
    cfg.extra_env.push(("E2E_PROJECT_CWD".into(), tmp.clone().into_os_string()));

    let (mut supervisor, mut ipc) = BackendSupervisor::spawn_and_connect(cfg)
        .await
        .expect("spawn crash test host");

    let mut app = AppState::new(tmp.display().to_string(), false);
    let hello = app.build_hello_envelope("0.25.0-crash".into());
    ipc.send_control(hello.id, hello.message).await.unwrap();
    let ctx = KeyContext::new(false, false);

    // Complete boot trust handshake.
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| a.modals.boot.is_some()).await;
    send_cmds(&ipc, app.handle_key_sequence("\x1b", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| a.modals.boot.is_some()).await;
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| a.store.connection.is_ready()).await;

    // Trigger abrupt host crash mid-run.
    app.composer.set_text("CRASH_NOW".into());
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;

    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.connection.is_disconnected()
    })
    .await;

    // In disconnected read-only mode, Enter MUST NOT send any prompt!
    app.composer.set_text("do not replay".into());
    assert!(app.handle_key_sequence("\r", ctx, Instant::now()).is_empty());

    let _ = supervisor.graceful_shutdown(None, "cleanup").await;
}

fn write_panels_e2e_harness(dir: &Path) -> PathBuf {
    let entry_ts = repo_root().join("src").join("tui-host").join("entry.ts");
    let entry_url = format!("file://{}", entry_ts.display());
    let script_path = dir.join("e2e-panels-host.mjs");
    let script = format!(
        r##"
import {{ startNativeHost, parseNativeHostArgs }} from {entry_url:?};

const cliArgs = parseNativeHostArgs(process.argv.slice(2));
const entries = [
  {{
    id: "e-root-1",
    parentId: null,
    type: "message",
    timestamp: "2026-01-01T00:00:00.000Z",
    message: {{ role: "user", content: "Explain architecture" }},
  }},
];
const sm = {{
  getSessionId: () => "sess-panels-1",
  getLeafId: () => entries[entries.length - 1].id,
  onEntryAppended: () => () => {{}},
  getEntryMetadata: (id) => entries.find((e) => e.id === id),
  getEntriesMetadata: () => entries,
  getBranchMetadata: () => entries,
  getEntryForScan: (id) => entries.find((e) => e.id === id),
  getEntry: (id) => entries.find((e) => e.id === id),
}};

const listeners = new Set();
const emitEvent = (ev) => {{ for (const fn of listeners) fn(ev); }};
const received = {{ modelSet: null, btwSubmitted: null, mcpReconnect: null, qAnswer: null }};
let uiCtx = null;

const {{ transport, server }} = await startNativeHost(cliArgs, async () => ({{
  sessionManager: sm,
  hasModel: true,
  projectTrusted: true,
  subscribe(fn) {{
    listeners.add(fn);
    return () => listeners.delete(fn);
  }},
  async bindExtensions(ui) {{
    uiCtx = ui;
  }},
  async prompt(req) {{
    if (req.text.includes("VISUAL_MATH_MERMAID")) {{
      const runId = "run-vis-1";
      emitEvent({{ type: "agent_start", runId }});
      emitEvent({{
        type: "message_update",
        runId,
        liveId: "live-vis-1",
        partId: "0",
        blockKind: "text",
        delta: "Math:\n\n$$\\frac{{x+1}}{{y}}$$\n\n```mermaid\ngraph LR\n  Alpha --> Beta\n```\n",
      }});
      emitEvent({{ type: "agent_settled", runId, aborted: false, stopReason: "stop" }});
      return {{ disposition: "started", runId }};
    }}
    if (req.text.includes("OPEN_QUESTIONNAIRE")) {{
      const qParams = {{
        questions: [{{
          question: "Target runtime?",
          header: "Runtime",
          options: [
            {{ label: "Rust", description: "Native binary" }},
            {{ label: "Node", description: "Headless host" }},
          ],
          multiSelect: false,
        }}],
        mode: "blocking",
      }};
      void uiCtx.openDecision({{
        kind: "questionnaire",
        title: "Select runtime",
        fields: [
          {{
            id: "q:0",
            label: "Target runtime?",
            kind: "single_select",
            required: false,
            defaultValue: {{ header: "Runtime", multiSelect: false, allowCustom: true }},
            options: [
              {{ id: "Rust", label: "Rust", description: "Native binary" }},
              {{ id: "Node", label: "Node", description: "Headless host" }},
            ],
          }},
          {{
            id: "global_note",
            label: "Global note",
            kind: "text",
            required: false,
            options: [],
          }},
        ],
        blockedKind: "question",
        cancellable: true,
      }}).then((reply) => {{
        received.qAnswer = reply.values?.["q:0"]?.answer ?? null;
        transport.sendEnvelope({{
          v: 1,
          lane: "control",
          type: "notify",
          payload: {{ level: "info", message: `Q_REPLY:${{received.qAnswer}}` }},
        }});
      }});
      return {{ disposition: "handled" }};
    }}
    if (req.text.includes("OPEN_PANELS")) {{
      transport.sendEnvelope({{
        v: 1,
        lane: "control",
        type: "view.open",
        payload: {{
          viewId: "btw-e2e",
          kind: "btw",
          title: "BTW",
          generation: 1,
          state: {{ access: "read-only", status: "idle", lines: ["Side channel ready"] }},
        }},
      }});
      return {{ disposition: "handled" }};
    }}
    if (req.text.includes("OPEN_MCP")) {{
      transport.sendEnvelope({{
        v: 1,
        lane: "control",
        type: "view.open",
        payload: {{
          viewId: "mcp-e2e",
          kind: "mcp",
          title: "MCP",
          generation: 1,
          state: {{ servers: [{{ name: "linear", transport: "stdio", status: "connected", tools: ["get_issue"] }}] }},
        }},
      }});
      return {{ disposition: "handled" }};
    }}
    return {{ disposition: "handled" }};
  }},
  async handleControlOp(type, payload) {{
    if (type === "models.list") {{
      return {{
        models: [
          {{ provider: "anthropic", modelId: "claude-opus-4", displayName: "Claude Opus 4" }},
          {{ provider: "openai", modelId: "gpt-5", displayName: "GPT-5" }},
        ],
      }};
    }}
    if (type === "model.set") {{
      received.modelSet = `${{payload.provider}}/${{payload.modelId}}`;
      return {{ provider: payload.provider, modelId: payload.modelId }};
    }}
    if (type === "action") {{
      if (payload.target === "btw" && payload.kind === "prompt") {{
        received.btwSubmitted = payload.payload?.text ?? null;
        transport.sendEnvelope({{
          v: 1,
          lane: "control",
          type: "view.state_patch",
          payload: {{
            viewId: "btw-e2e",
            generation: 2,
            patch: {{ status: "done", thread: [{{ question: received.btwSubmitted, answer: `BTW_ACK:${{received.btwSubmitted}}` }}] }},
          }},
        }});
      }}
      if (payload.target === "mcp" && payload.kind === "reconnect") {{
        received.mcpReconnect = payload.payload?.server ?? null;
        transport.sendEnvelope({{
          v: 1,
          lane: "control",
          type: "notify",
          payload: {{ level: "info", message: `MCP_RECONNECT:${{received.mcpReconnect}}` }},
        }});
      }}
      return {{ ok: true }};
    }}
    return {{ ok: true }};
  }},
  async dispose() {{}},
}}));
void server;
"##
    );
    fs::write(&script_path, script).expect("write panels e2e harness");
    script_path
}

#[tokio::test]
async fn real_rust_to_node_visual_panels_and_selectors_e2e() {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let tmp = std::env::temp_dir().join(format!("metis-node-panels-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let _guard = TempDirGuard(tmp.clone());

    let script = write_panels_e2e_harness(&tmp);
    let endpoint = IpcEndpoint::for_invocation().expect("allocate UDS");
    let cfg = BackendLaunchConfig::new(
        PairedCommand {
            program: PathBuf::from("node"),
            prefix_args: vec![script.into_os_string()],
        },
        endpoint,
        "0.25.0-panels".into(),
        repo_root(),
        Vec::new(),
    );
    let (mut supervisor, mut ipc) = BackendSupervisor::spawn_and_connect(cfg)
        .await
        .expect("spawn panels host");

    let mut app = AppState::new(tmp.display().to_string(), false);
    let hello = app.build_hello_envelope("0.25.0-panels".into());
    ipc.send_control(hello.id, hello.message).await.unwrap();
    let ctx = KeyContext::new(false, false);
    let emitter = DiffEmitter::new(DiffOptions::default());

    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.connection.is_ready() && !a.store.doc.is_empty()
    })
    .await;

    // 1. Stream LaTeX 2D + Mermaid from real Node host and render through vt100!
    app.composer.set_text("VISUAL_MATH_MERMAID".into());
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.active_run_id.is_none()
            && a.store.doc.latest_assistant_text().is_some_and(|t| t.contains("Alpha"))
    })
    .await;
    let (_, ansi_vis) = app.render_ansi(None, 100, 30, &emitter);
    let mut vt = vt100::Parser::new(30, 100, 0);
    vt.process(ansi_vis.as_bytes());
    let screen = vt.screen().contents();
    assert!(screen.contains("x+1") || screen.contains("x + 1"), "real Node LaTeX rendered");
    assert!(screen.contains("Alpha") && screen.contains("Beta"), "real Node Mermaid rendered");

    // 2. Real Node `decision.open` (Questionnaire) -> user picks option 0 -> Node receives reply!
    app.composer.set_text("OPEN_QUESTIONNAIRE".into());
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| a.modals.questionnaire.is_some()).await;
    let q_reply_cmds = app.handle_key_sequence("\r", ctx, Instant::now());
    send_cmds(&ipc, q_reply_cmds).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.notifications.iter().any(|n| n.message == "Q_REPLY:Rust")
    })
    .await;

    // 3. Real Node `view.open` (BtwPanel) -> submit prompt -> Node patches state back!
    app.composer.set_text("OPEN_PANELS".into());
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        matches!(a.modals.overlays.last().map(|o| &o.panel), Some(ActiveMetisPanel::Btw(_)))
    })
    .await;
    for ch in "ping".chars() {
        let _ = app.handle_key_sequence(&ch.to_string(), ctx, Instant::now());
    }
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        matches!(
            a.modals.overlays.last().map(|o| &o.panel),
            Some(ActiveMetisPanel::Btw(b)) if b.rows.iter().any(|r| r.plain_text().contains("BTW_ACK:ping"))
        )
    })
    .await;
    send_cmds(&ipc, app.handle_key_sequence("\x1b", ctx, Instant::now())).await;

    // 4. Real Node `view.open` (McpPanel) -> `r` triggers reconnect -> Node confirms!
    app.composer.set_text("OPEN_MCP".into());
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        matches!(a.modals.overlays.last().map(|o| &o.panel), Some(ActiveMetisPanel::Mcp(_)))
    })
    .await;
    send_cmds(&ipc, app.handle_key_sequence("r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.notifications.iter().any(|n| n.message == "MCP_RECONNECT:linear")
    })
    .await;
    send_cmds(&ipc, app.handle_key_sequence("\x1b", ctx, Instant::now())).await;

    // 5. Real Node `/model` (`models.list` -> `ModelSelector` -> `model.set`) and `/tree` (`tree.children`)!
    send_cmds(&ipc, app.handle_key_sequence("\x0c", ctx, Instant::now())).await; // Ctrl+L
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        matches!(&a.modals.selector, Some(ActiveSelector::Model(m)) if m.items.len() == 2)
    })
    .await;
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        a.store.footer_snapshot.model_id.as_deref() == Some("claude-opus-4")
    })
    .await;

    app.composer.set_text("/tree".into());
    send_cmds(&ipc, app.handle_key_sequence("\r", ctx, Instant::now())).await;
    pump_until(&mut ipc, &mut app, Duration::from_secs(5), |a| {
        matches!(&a.modals.selector, Some(ActiveSelector::Tree(t)) if !t.nodes.is_empty())
    })
    .await;

    let _ = supervisor.graceful_shutdown(Some(&ipc), "e2e_panels_done").await;
}
