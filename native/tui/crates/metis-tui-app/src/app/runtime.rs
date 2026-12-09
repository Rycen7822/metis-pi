use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metis_tui_protocol::{
    BinaryBlobKind, BootReplyPayload, Message, NotifyLevel, ResponsePayload, SessionOpPayload,
    WireEnvelope,
};
use metis_tui_render::{DiffEmitter, DiffOptions};
use metis_tui_tty::keys::{KeyContext, matches_key};
use metis_tui_tty::mouse::{WheelScrollAccelerator, WheelScrollLines, parse_mouse_event};
use metis_tui_tty::paste_burst::{CharDecision, FlushResult, PasteBurst};
#[cfg(unix)]
use metis_tui_tty::platform::unix::WakePipe;
#[cfg(windows)]
use metis_tui_tty::platform::TtyBackend;
use metis_tui_tty::platform::{NativeTty, TerminalSize, parse_editor_argv};
use metis_tui_tty::protocol::CELL_PIXEL_SIZE_QUERY;
use metis_tui_tty::stdin_buffer::StdinEvent;
use metis_tui_tty::writer::{EnvLookup, ProcessEnv};
use metis_tui_tty::{SessionOptions, TtySession};
use metis_tui_visual::{ClipboardEnv, ClipboardError, ClipboardSession, parse_csi_16t_response};
use metis_tui_widgets::{
    ResumeScope, ResumeSessionItem, SearchDaemonClient, ServeIpcClient, ServiceOutcome,
    WakeCallback, shared_search_daemon_endpoint, shared_serve_ipc_endpoint,
};
use tokio::sync::{Notify, mpsc};

use crate::appearance_config::{
    AppearanceConfig, detect_color_capability, extract_cli_theme_name, load_theme, resolve_package_root,
};
use crate::backend::{BackendError, BackendLaunchConfig, BackendSupervisor, resolve_agent_dir_for_spawn};
use crate::cli::{ENV_METIS_RELEASE, PairedCommand, exit_dump_enabled};
use crate::input_bridge::extract_plain_char;
use crate::ipc::{IpcClient, IpcEndpoint, IpcEvent};
use crate::local_session::{
    IDX_BUILD_THRESHOLD_BYTES, LocalSessionBootstrap, LocalSessionPlan, LocalSessionReader,
    SYNC_RESUME_UNCACHED_THRESHOLD_BYTES, build_prewarm_resume_args,
    build_session_list_response_json, build_wake_passthrough_args, checkpoint_sqlite_session_truncate,
    default_index_threads, delete_session_file_local,
    direct_session_list_enabled, direct_tree_enabled, has_no_session_flag,
    hibernate_idle_duration, idx_cache_path_for, list_resume_items, local_resume_uncached_bytes,
    read_local_chrome_defaults, resolve_agent_dir_with_args, resolve_effective_custom_session_dir,
    resolve_session_file_by_id, resolve_session_plan, resolve_wake_leaf_restore,
    should_auto_wake_backend, should_start_dormant, try_direct_tree_children, zero_node_mode,
};
use crate::modals::{BootDecisionModal, FocusTarget};
use crate::store::{ConnectionState, WorkingState};

use super::{
    AppCommand, AppState, clamp_animation_deadline, copy_to_clipboard, detect_kitty_graphics,
};

const SERVICE_FALLBACK_TIMEOUT: Duration = Duration::from_secs(2);
const EXIT_DUMP_MAX_LINES: usize = 500;
const PREWARM_RESUME_TITLE: &str = "__metis_prewarm_resume__";

struct StdinPauseGate {
    paused: AtomicBool,
    in_read: Mutex<bool>,
    cv: Condvar,
    #[cfg(unix)]
    wake_pipe: Option<Arc<WakePipe>>,
}

impl StdinPauseGate {
    fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            in_read: Mutex::new(false),
            cv: Condvar::new(),
            #[cfg(unix)]
            wake_pipe: WakePipe::new().ok().map(Arc::new),
        }
    }

    fn wake(&self) {
        #[cfg(unix)]
        if let Some(pipe) = &self.wake_pipe {
            pipe.wake();
        }
    }

    fn drain_wake(&self) {
        #[cfg(unix)]
        if let Some(pipe) = &self.wake_pipe {
            pipe.drain();
        }
    }

    fn pause_and_wait(&self) {
        self.paused.store(true, Ordering::Release);
        self.wake();
        if let Ok(mut guard) = self.in_read.lock() {
            while *guard {
                guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    fn resume(&self) {
        self.drain_wake();
        self.paused.store(false, Ordering::Release);
        self.cv.notify_all();
    }
}

enum StdinMsg {
    Bytes(Vec<u8>),
    Resize,
}

struct NativeServicesRuntime {
    serve: Option<ServeIpcClient>,
    search: Option<SearchDaemonClient>,
    notify: Arc<Notify>,
    git_pending: bool,
    search_pending: bool,
    git_deadline: Option<Instant>,
    search_deadline: Option<Instant>,
}

impl NativeServicesRuntime {
    fn from_env(env: &impl EnvLookup) -> Self {
        let notify = Arc::new(Notify::new());
        let wake_cb: WakeCallback = {
            let n = Arc::clone(&notify);
            Arc::new(move || n.notify_one())
        };
        Self {
            serve: resolve_serve_ipc_endpoint(env).map(|ep| ServeIpcClient::new(ep).with_wake_cb(Arc::clone(&wake_cb))),
            search: resolve_search_daemon_endpoint(env).map(|ep| SearchDaemonClient::new(ep).with_wake_cb(wake_cb)),
            notify,
            git_pending: false,
            search_pending: false,
            git_deadline: None,
            search_deadline: None,
        }
    }

    fn has_search(&self) -> bool {
        self.search.is_some()
    }

    fn has_pending_poll(&self) -> bool {
        self.git_pending || self.search_pending
    }

    fn fallback_deadline(&self) -> Option<Instant> {
        [
            self.git_pending.then_some(self.git_deadline).flatten(),
            self.search_pending.then_some(self.search_deadline).flatten(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn request_git(&mut self, cwd: PathBuf) {
        if let Some(client) = &self.serve {
            client.request_git_changes(cwd);
            self.git_pending = true;
            self.git_deadline = Some(Instant::now() + SERVICE_FALLBACK_TIMEOUT);
        }
    }

    fn request_search(&mut self, state: &mut AppState, query: String, limit: u32) -> Option<AppCommand> {
        if let Some(client) = &self.search {
            let daemon_gen = client.request_file_search(state.cwd_path.clone(), query, limit);
            state.set_pending_search_daemon_gen(daemon_gen);
            self.search_pending = true;
            self.search_deadline = Some(Instant::now() + SERVICE_FALLBACK_TIMEOUT);
            None
        } else {
            state.apply_search_daemon_result(ServiceOutcome::Unavailable("disabled".into()))
        }
    }

    fn poll(&mut self, state: &mut AppState) -> (bool, Vec<AppCommand>) {
        let mut dirty = false;
        let mut cmds = Vec::new();
        if self.git_pending
            && let Some(client) = &self.serve
            && let Some(outcome) = client.poll_git_changes()
        {
            self.git_pending = false;
            self.git_deadline = None;
            if matches!(outcome, ServiceOutcome::Ready(_)) {
                dirty = true;
            }
            state.apply_git_changes(outcome);
        }
        while self.search_pending
            && let Some(client) = &self.search
            && let Some(outcome) = client.poll_file_search()
        {
            if let Some(cmd) = state.apply_search_daemon_result(outcome) {
                cmds.push(cmd);
            }
            self.search_pending = state.has_pending_search();
            if !self.search_pending {
                self.search_deadline = None;
                dirty = true;
            }
        }
        (dirty, cmds)
    }
}

fn native_pkg_name() -> &'static str {
    if cfg!(windows) {
        "metis-native-win32-x64"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") { "metis-native-darwin-arm64" } else { "metis-native-darwin-x64" }
    } else {
        "metis-native-linux-x64"
    }
}

fn native_exe_name(stem: &str) -> String {
    if cfg!(windows) { format!("{stem}.exe") } else { stem.to_string() }
}

fn find_in_native_root(root: &std::path::Path, exe_name: &str) -> Option<PathBuf> {
    let pkg = native_pkg_name();
    let nm = root.join("node_modules").join("@rycen7822").join(pkg).join("bin").join(exe_name);
    if nm.is_file() {
        return Some(nm);
    }
    let local = root.join("packages").join(pkg).join("bin").join(exe_name);
    if local.is_file() {
        return Some(local);
    }
    None
}

fn find_bundled_native_tool(stem: &str, env: &impl EnvLookup) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    find_bundled_native_tool_with(stem, env, exe.as_deref(), cwd.as_deref())
}

fn find_bundled_native_tool_with(
    stem: &str,
    env: &impl EnvLookup,
    exe: Option<&std::path::Path>,
    cwd: Option<&std::path::Path>,
) -> Option<PathBuf> {
    let exe_name = native_exe_name(stem);
    if let Some(bin_dir) = env.get("METIS_NATIVE_BIN_DIR").filter(|s| !s.trim().is_empty()) {
        let candidate = PathBuf::from(bin_dir.trim()).join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(pkg_root) = env.get("METIS_PACKAGE_ROOT").filter(|s| !s.trim().is_empty()) {
        let root = PathBuf::from(pkg_root.trim());
        for ancestor in root.ancestors().take(4) {
            if let Some(found) = find_in_native_root(ancestor, &exe_name) {
                return Some(found);
            }
        }
    }
    if let Some(exe_path) = exe {
        if let Some(bin_dir) = exe_path.parent() {
            let sibling = bin_dir.join(&exe_name);
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Ok(raw_root) = std::fs::read_to_string(bin_dir.join("metis-package-root.txt")) {
                let trimmed = raw_root.trim();
                if !trimmed.is_empty() {
                    let root = PathBuf::from(trimmed);
                    for ancestor in root.ancestors().take(4) {
                        if let Some(found) = find_in_native_root(ancestor, &exe_name) {
                            return Some(found);
                        }
                    }
                }
            }
        }
        for ancestor in exe_path.ancestors().take(7) {
            if let Some(found) = find_in_native_root(ancestor, &exe_name) {
                return Some(found);
            }
        }
    }
    if let Some(cwd_path) = cwd {
        for ancestor in cwd_path.ancestors().take(6) {
            if let Some(found) = find_in_native_root(ancestor, &exe_name) {
                return Some(found);
            }
        }
    }
    None
}

fn resolve_serve_ipc_endpoint(env: &impl EnvLookup) -> Option<String> {
    if let Some(ep) = env.get("METIS_SERVE_IPC_ENDPOINT").filter(|s| !s.trim().is_empty()) {
        return Some(ep);
    }
    if let Some(bin) = env.get("METIS_SERVE_IPC_BIN").filter(|s| !s.trim().is_empty()) {
        return shared_serve_ipc_endpoint(&bin);
    }
    let bin = find_bundled_native_tool("metis_serve_ipc", env)?;
    shared_serve_ipc_endpoint(&bin.to_string_lossy())
}

fn resolve_search_daemon_endpoint(env: &impl EnvLookup) -> Option<String> {
    if env.get("METIS_SEARCH_NO_DAEMON").as_deref() == Some("1")
        || env.get("METIS_SEARCH_DAEMON_BIN").is_some()
    {
        return None;
    }
    if let Some(ep) = env
        .get("METIS_SEARCH_DAEMON_ENDPOINT")
        .filter(|s| !s.trim().is_empty())
    {
        return Some(ep);
    }
    let bin = find_bundled_native_tool("metis_search_daemon", env)?;
    Some(shared_search_daemon_endpoint(&bin.to_string_lossy()))
}

type WakeJoinHandle = tokio::task::JoinHandle<Result<(BackendSupervisor, IpcClient), BackendError>>;

struct PrewarmBootReq {
    request_id: String,
    boot_id: String,
    canonical_cwd: String,
}

enum LocalCatalogReply {
    BootLocal(Vec<ResumeSessionItem>),
    BootAll(Vec<ResumeSessionItem>),
    SelectorList {
        req_id: String,
        scope: ResumeScope,
        items: Vec<ResumeSessionItem>,
    },
}

struct TuiRuntime<'a, E: EnvLookup> {
    state: AppState,
    supervisor: Option<BackendSupervisor>,
    ipc: Option<IpcClient>,
    host_cmd: PairedCommand,
    passthrough_args: Vec<OsString>,
    release: String,
    launch_cwd: PathBuf,
    agent_dir: Option<PathBuf>,
    custom_session_dir: Option<PathBuf>,
    local_reader: Option<LocalSessionReader>,
    known_session_id: Option<String>,
    known_session_path: Option<PathBuf>,
    known_idx_path: Option<PathBuf>,
    known_leaf_id: Option<String>,
    restore_leaf_on_wake: bool,
    session_persisted: bool,
    auto_wake_backend: bool,
    pending_auto_wake_after_idx: bool,
    direct_tree: bool,
    direct_session_list: bool,
    boot_all_inflight: bool,
    idx_build_rx: Option<tokio::sync::oneshot::Receiver<(PathBuf, PathBuf)>>,
    catalog_tx: mpsc::UnboundedSender<LocalCatalogReply>,
    wake_task: Option<WakeJoinHandle>,
    prewarm_active: bool,
    prewarm_boot_req: Option<PrewarmBootReq>,
    prewarm_selected_session: Option<PathBuf>,
    pending_wake_envelopes: VecDeque<WireEnvelope>,
    awaiting_post_wake_history: bool,
    awaiting_leaf_restore_req: Option<String>,
    hibernate_idle_after: Option<Duration>,
    last_activity_at: Instant,
    hibernate_requested: bool,
    tty: TtySession<NativeTty>,
    clipboard: ClipboardSession,
    services: NativeServicesRuntime,
    env: &'a E,
    pause_gate: Arc<StdinPauseGate>,
    image_tx: mpsc::UnboundedSender<(String, Vec<crate::history::EntryImage>)>,
    size: TerminalSize,
}

fn is_bootstrap_control_envelope(msg: &Message) -> bool {
    matches!(
        msg,
        Message::Hello(_)
            | Message::BootReply(_)
            | Message::HistoryOpen(_)
            | Message::SettingsGet(_)
            | Message::Ack(_)
            | Message::Credit(_)
            | Message::OpCancel(_)
            | Message::SessionNavigateTree(_)
    )
}

fn is_ignorable_while_dormant(msg: &Message) -> bool {
    matches!(
        msg,
        Message::CompletionQuery(_) | Message::OpCancel(_) | Message::Credit(_) | Message::Ack(_)
    )
}

fn decide_post_envelope_wake_flush(
    is_ready: bool,
    has_pending_wake: bool,
    awaiting_post_wake_history: bool,
    awaiting_leaf_restore: bool,
    awaiting_initial_open: bool,
    is_history_page: bool,
    resolved_leaf_restore: bool,
) -> (bool, bool) {
    if !is_ready || awaiting_leaf_restore || awaiting_initial_open {
        return (false, false);
    }
    if (is_history_page || resolved_leaf_restore) && awaiting_post_wake_history {
        return (true, true);
    }
    if has_pending_wake && !awaiting_post_wake_history {
        return (true, false);
    }
    (false, false)
}

fn apply_local_bootstrap_to_state(state: &mut AppState, boot: &LocalSessionBootstrap) {
    if let Some(session_cwd) = &boot.cwd {
        state.cwd_path = PathBuf::from(session_cwd);
        state.cwd_display = session_cwd.clone();
        state.store.set_cwd(session_cwd, None);
    }
    state
        .store
        .set_model_info(boot.provider.clone(), boot.model_id.clone(), None, false);
    state.store.set_thinking_level(boot.thinking_level.clone());
    state.store.set_session_name(boot.session_name.clone());
    if let Some(win) = boot.context_window {
        let pct = boot
            .context_tokens
            .map(|tok| ((tok as f64) / (win.max(1) as f64)) * 100.0);
        state.store.set_context_usage(boot.context_tokens, win, pct);
    }
    let _ = state
        .store
        .doc
        .apply_history_page(None, boot.initial_page.clone());
    state.store.connection = ConnectionState::Dormant { hibernated: false };
}

fn spawn_boot_catalog_task(
    tx: mpsc::UnboundedSender<LocalCatalogReply>,
    agent_dir: PathBuf,
    cwd: PathBuf,
    custom_dir: Option<PathBuf>,
    fetch_local: bool,
    fetch_all: bool,
) {
    let threads = default_index_threads();
    tokio::task::spawn_blocking(move || {
        if fetch_local {
            let items = list_resume_items(
                &agent_dir,
                &cwd,
                custom_dir.as_deref(),
                ResumeScope::Local,
                threads,
                true,
            );
            let _ = tx.send(LocalCatalogReply::BootLocal(items));
        }
        if fetch_all {
            let items = list_resume_items(
                &agent_dir,
                &cwd,
                custom_dir.as_deref(),
                ResumeScope::Global,
                threads,
                true,
            );
            let _ = tx.send(LocalCatalogReply::BootAll(items));
        }
    });
}

impl<E: EnvLookup> TuiRuntime<'_, E> {
    fn with_tty_lease<T>(&mut self, run: impl FnOnce(&mut AppState, &mut TtySession<NativeTty>, &E) -> T) -> T {
        self.pause_gate.pause_and_wait();
        let res = run(&mut self.state, &mut self.tty, self.env);
        self.pause_gate.resume();
        self.state.invalidate_frame_cache();
        let _ = self.tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());
        res
    }

    fn note_activity(&mut self) {
        self.last_activity_at = Instant::now();
    }

    fn hibernation_blocker(&self) -> Option<&'static str> {
        if self.ipc.is_none() || self.supervisor.is_none() {
            return Some("host is not running");
        }
        if !self.state.store.connection.is_ready() {
            return Some("host is not ready");
        }
        if !self.session_persisted || self.known_session_path.is_none() {
            return Some("in-memory session has no persisted file on disk");
        }
        if self.state.store.active_run_id.is_some() || self.state.store.stopping_run {
            return Some("active turn in progress");
        }
        if self.state.has_pending_prompts() || !self.state.pending_ops.is_empty() {
            return Some("pending host requests in flight");
        }
        if self.state.active_bash_entry_id.is_some() {
            return Some("foreground bash command running");
        }
        if !self.state.store.pending_steering.is_empty() || !self.state.store.pending_follow_up.is_empty() {
            return Some("queued steering/follow-up prompts");
        }
        if self.state.store.working.visible || self.state.store.working_indicator.snapshot.active {
            return Some("host working activity active");
        }
        if self.state.modals.has_blocking_modal()
            || self.state.modals.selector.is_some()
            || !self.state.modals.overlays.is_empty()
        {
            return Some("interactive modal or overlay open");
        }
        if !self.state.store.subagent_widget.agents.is_empty() {
            return Some("subagent widget active");
        }
        if !self.state.store.bg_shell.sessions.is_empty() {
            return Some("background shell session running");
        }
        if self.state.store.condense_progress.active {
            return Some("condense operation in progress");
        }
        None
    }

    fn hibernate_deadline(&self) -> Option<Instant> {
        let idle_after = self.hibernate_idle_after?;
        if self.hibernation_blocker().is_some() {
            return None;
        }
        Some(self.last_activity_at + idle_after)
    }

    fn spawn_wake_task(&mut self, wake_args: Vec<OsString>) -> bool {
        if self.ipc.is_some() || self.wake_task.is_some() {
            return false;
        }
        let endpoint = match IpcEndpoint::for_invocation() {
            Ok(ep) => ep,
            Err(err) => {
                if !self.prewarm_active {
                    self.state
                        .store
                        .push_notification(NotifyLevel::Error, format!("Failed to create host endpoint: {err}"));
                }
                return false;
            }
        };
        let mut launch_cfg = BackendLaunchConfig::new(
            self.host_cmd.clone(),
            endpoint,
            self.release.clone(),
            self.launch_cwd.clone(),
            wake_args,
        );
        launch_cfg.apply_runtime_tuning(self.env);
        self.wake_task = Some(tokio::spawn(async move {
            BackendSupervisor::spawn_and_connect(launch_cfg).await
        }));
        true
    }

    fn begin_prewarm_resume(&mut self) {
        let args = build_prewarm_resume_args(&self.passthrough_args);
        self.prewarm_active = true;
        if !self.spawn_wake_task(args) {
            self.prewarm_active = false;
        }
    }

    fn clear_prewarm_state(&mut self) {
        self.prewarm_active = false;
        self.prewarm_boot_req = None;
        self.prewarm_selected_session = None;
    }

    fn handle_prewarm_or_host_failure(&mut self, reason: String, diag: String, reset_dormant: bool) {
        let silent = self.prewarm_active && self.state.modals.boot.is_some();
        self.clear_prewarm_state();
        if silent {
            if reset_dormant {
                self.state.store.connection = ConnectionState::Dormant { hibernated: false };
            }
        } else {
            self.state.handle_host_disconnected(reason, diag);
        }
    }

    fn send_prewarm_session_reply(&mut self, req: PrewarmBootReq, session_path: &std::path::Path) {
        self.prewarm_active = false;
        if let Some(ipc) = &self.ipc {
            let reply = WireEnvelope::control(
                None,
                None,
                Message::BootReply(BootReplyPayload {
                    request_id: req.request_id,
                    boot_id: req.boot_id,
                    canonical_cwd: req.canonical_cwd,
                    choice_id: Some(format!("__session__:{}", session_path.display())),
                    cancelled: false,
                    reason: None,
                }),
            );
            let _ = ipc.try_send_envelope(reply);
            self.note_activity();
        }
    }

    fn begin_wake(&mut self, show_working_spinner: bool) {
        self.pending_auto_wake_after_idx = false;
        if show_working_spinner && self.ipc.is_none() && !self.state.store.working.visible {
            self.state.store.working = WorkingState {
                visible: true,
                message: Some("Waking Pi backend…".to_string()),
            };
            self.state.mark_full_dirty();
            self.tty.pacer_mut().request_immediate(Instant::now());
        }
        let wake_args = build_wake_passthrough_args(&self.passthrough_args, self.known_session_path.as_deref());
        if !self.spawn_wake_task(wake_args) {
            return;
        }
        self.state.store.connection = ConnectionState::Connecting;
        self.state.mark_full_dirty();
        self.tty.pacer_mut().request_immediate(Instant::now());
    }

    async fn perform_hibernate(&mut self, explicit: bool) {
        if self.session_persisted && self.known_session_path.is_none() {
            let sid = self
                .known_session_id
                .clone()
                .or_else(|| self.state.store.doc.snapshot().map(|s| s.session_id.clone()));
            if let Some(id) = sid
                && let Some(resolved) =
                    resolve_session_file_by_id(&id, &self.passthrough_args, &self.launch_cwd, self.env)
            {
                self.known_idx_path = idx_cache_path_for(&resolved, &self.passthrough_args, self.env);
                self.known_session_path = Some(resolved);
            }
        }
        if let Some(reason) = self.hibernation_blocker() {
            if explicit {
                self.state
                    .store
                    .push_notification(NotifyLevel::Warning, format!("Cannot hibernate: {reason}"));
                self.state.mark_full_dirty();
                self.tty.pacer_mut().request_immediate(Instant::now());
            } else {
                self.note_activity();
            }
            return;
        }
        if self.known_leaf_id.is_none()
            && let Some(snap) = self.state.store.doc.snapshot()
            && snap.snapshot_leaf_id.is_some()
        {
            self.known_leaf_id = snap.snapshot_leaf_id.clone();
        }
        let session_id = self
            .state
            .store
            .doc
            .snapshot()
            .map(|s| s.session_id.clone())
            .or_else(|| self.known_session_id.clone())
            .unwrap_or_else(|| "hibernated-session".to_string());
        let ipc = self.ipc.take();
        if let Some(mut sup) = self.supervisor.take() {
            let _ = sup.graceful_shutdown(ipc.as_ref(), "idle_hibernate").await;
        }
        drop(ipc);
        if let Some(ref p) = self.known_session_path {
            checkpoint_sqlite_session_truncate(p);
        }
        self.pending_auto_wake_after_idx = false;
        self.awaiting_post_wake_history = false;
        self.awaiting_leaf_restore_req = None;
        self.restore_leaf_on_wake = self.known_leaf_id.is_some();
        self.local_reader = self.known_session_path.clone().map(|p| {
            LocalSessionReader::open_for_pagination(
                p,
                self.known_idx_path.clone(),
                session_id,
                self.known_leaf_id.clone(),
            )
        });
        self.state.store.connection = ConnectionState::Dormant { hibernated: true };
        self.state.store.push_notification(
            NotifyLevel::Info,
            "Host hibernated (0 MiB Node RAM) — submit a prompt to wake seamlessly",
        );
        self.state.mark_full_dirty();
        self.tty.pacer_mut().request_immediate(Instant::now());
    }

    fn flush_pending_wake_envelopes(&mut self) {
        if matches!(
            self.state.store.connection,
            ConnectionState::Ready { needs_login: true, .. }
        ) || self.state.modals.login.is_some()
        {
            return;
        }
        let Some(ipc) = &self.ipc else {
            return;
        };
        while let Some(env_msg) = self.pending_wake_envelopes.pop_front() {
            let _ = ipc.try_send_envelope(env_msg);
        }
        self.note_activity();
    }

    fn handle_host_envelope_with_lifecycle(&mut self, env_msg: WireEnvelope) -> io::Result<()> {
        if self.prewarm_active
            && let Message::BootDecision(p) = &env_msg.message
            && p.title == PREWARM_RESUME_TITLE
        {
            let req = PrewarmBootReq {
                request_id: p.request_id.clone(),
                boot_id: p.boot_id.clone(),
                canonical_cwd: p.canonical_cwd.clone(),
            };
            if let Some(selected) = self.prewarm_selected_session.take() {
                self.send_prewarm_session_reply(req, &selected);
            } else {
                self.prewarm_boot_req = Some(req);
            }
            return Ok(());
        }

        let mut trigger_leaf_restore: Option<String> = None;
        let mut is_history_page = false;
        let mut resolved_leaf_restore = false;

        match &env_msg.message {
            Message::HostReady(p) => {
                self.state.store.working = WorkingState::default();
                let new_sid = p.snapshot.session_id.clone();
                if self.known_session_id.as_deref() != Some(new_sid.as_str()) {
                    self.local_reader = None;
                    let prev = self.known_session_id.replace(new_sid.clone());
                    if prev.is_some() {
                        let resolved = resolve_session_file_by_id(
                            &new_sid,
                            &self.passthrough_args,
                            &self.launch_cwd,
                            self.env,
                        );
                        self.known_idx_path = resolved
                            .as_ref()
                            .and_then(|rp| idx_cache_path_for(rp, &self.passthrough_args, self.env));
                        self.known_session_path = resolved;
                    }
                }
                if self.local_reader.is_none()
                    && let (Some(sp), Some(ip)) =
                        (self.known_session_path.clone(), self.known_idx_path.clone())
                    && ip.is_file()
                {
                    self.local_reader = Some(LocalSessionReader::open_for_pagination(
                        sp,
                        Some(ip),
                        new_sid.clone(),
                        p.snapshot.snapshot_leaf_id.clone(),
                    ));
                }
                let restore_requested = std::mem::take(&mut self.restore_leaf_on_wake);
                let host_leaf = p.snapshot.snapshot_leaf_id.clone();
                trigger_leaf_restore = resolve_wake_leaf_restore(
                    restore_requested,
                    self.known_session_path.as_deref(),
                    self.known_leaf_id.as_deref(),
                    host_leaf.as_deref(),
                );
                if trigger_leaf_restore.is_none() && host_leaf.is_some() {
                    self.known_leaf_id = host_leaf;
                }
                if !self.pending_wake_envelopes.is_empty() || trigger_leaf_restore.is_some() {
                    self.awaiting_post_wake_history = true;
                }
            }
            Message::HistoryPage(page) => {
                if page.snapshot.snapshot_leaf_id.is_some() {
                    self.known_leaf_id = page.snapshot.snapshot_leaf_id.clone();
                }
                is_history_page = true;
            }
            Message::EntryLink(link) => {
                if link.snapshot_leaf_id.is_some() {
                    self.known_leaf_id = link.snapshot_leaf_id.clone();
                }
            }
            Message::SessionReplaced(rep) => {
                let new_sid = rep.snapshot.session_id.clone();
                if self.known_session_id.as_deref() != Some(new_sid.as_str()) {
                    self.local_reader = None;
                    self.known_session_id = Some(new_sid.clone());
                    let lookup_cwd = rep
                        .cwd
                        .as_deref()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| self.launch_cwd.clone());
                    let resolved = resolve_session_file_by_id(
                        &new_sid,
                        &self.passthrough_args,
                        &lookup_cwd,
                        self.env,
                    )
                    .or_else(|| {
                        resolve_session_file_by_id(
                            &new_sid,
                            &self.passthrough_args,
                            &self.launch_cwd,
                            self.env,
                        )
                    });
                    self.known_idx_path = resolved
                        .as_ref()
                        .and_then(|rp| idx_cache_path_for(rp, &self.passthrough_args, self.env));
                    self.known_session_path = resolved;
                    if let (Some(sp), Some(ip)) =
                        (self.known_session_path.clone(), self.known_idx_path.clone())
                        && ip.is_file()
                    {
                        self.local_reader = Some(LocalSessionReader::open_for_pagination(
                            sp,
                            Some(ip),
                            new_sid.clone(),
                            rep.snapshot.snapshot_leaf_id.clone(),
                        ));
                    }
                }
                self.known_leaf_id = rep.snapshot.snapshot_leaf_id.clone();
                self.restore_leaf_on_wake = false;
            }
            Message::Response(resp) => {
                if self.awaiting_leaf_restore_req.as_deref() == Some(resp.request_id.as_str()) {
                    self.awaiting_leaf_restore_req = None;
                    resolved_leaf_restore = true;
                }
            }
            _ => {}
        }

        let cmds = self.state.handle_host_envelope(env_msg);
        self.execute_commands(cmds)?;

        if let Some(target_leaf) = trigger_leaf_restore
            && let Some(ipc) = &self.ipc
        {
            let req_id = self.state.next_req_id("wakeleaf");
            self.awaiting_leaf_restore_req = Some(req_id.clone());
            let nav_env = WireEnvelope::control(
                Some(req_id),
                None,
                Message::SessionNavigateTree(SessionOpPayload {
                    params: serde_json::json!({ "targetId": target_leaf }),
                }),
            );
            let _ = ipc.try_send_envelope(nav_env);
        }

        let (should_flush, clear_awaiting_history) = decide_post_envelope_wake_flush(
            self.state.store.connection.is_ready(),
            !self.pending_wake_envelopes.is_empty(),
            self.awaiting_post_wake_history,
            self.awaiting_leaf_restore_req.is_some(),
            self.state.store.doc.awaiting_initial_open(),
            is_history_page,
            resolved_leaf_restore,
        );
        if clear_awaiting_history {
            self.awaiting_post_wake_history = false;
        }
        if should_flush {
            self.flush_pending_wake_envelopes();
        }
        self.note_activity();
        Ok(())
    }

    fn apply_local_session_bootstrap(&mut self, boot: LocalSessionBootstrap) -> bool {
        let defer_auto_wake = boot.defer_auto_wake_for_idx;
        apply_local_bootstrap_to_state(&mut self.state, &boot);
        if boot.needs_background_idx_build
            && let Some(ip) = boot.idx_path.clone()
        {
            self.spawn_background_idx_build(boot.session_path.clone(), ip);
        }
        self.known_session_id = Some(boot.session_id);
        self.known_session_path = Some(boot.session_path);
        self.known_idx_path = boot.idx_path;
        self.known_leaf_id = boot.leaf_id;
        self.restore_leaf_on_wake = false;
        self.local_reader = Some(boot.reader);
        self.session_persisted = true;
        self.state.mark_full_dirty();
        self.tty.pacer_mut().request_immediate(Instant::now());
        defer_auto_wake
    }

    fn spawn_background_idx_build(&mut self, jsonl_p: PathBuf, idx_p: PathBuf) {
        let (tx, rx) = tokio::sync::oneshot::channel::<(PathBuf, PathBuf)>();
        let threads = default_index_threads();
        tokio::task::spawn_blocking(move || {
            if metis_session_idx::build_index(&jsonl_p, &idx_p, threads).is_ok() {
                let _ = tx.send((jsonl_p, idx_p));
            }
        });
        self.idx_build_rx = Some(rx);
    }

    fn spawn_direct_session_list(&self, req_id: String, scope: ResumeScope) -> bool {
        if !self.direct_session_list {
            return false;
        }
        let Some(agent_dir) = self.agent_dir.clone() else {
            return false;
        };
        let cwd = self.state.cwd_path.clone();
        let custom_dir = self.custom_session_dir.clone();
        let tx = self.catalog_tx.clone();
        let threads = default_index_threads();
        tokio::task::spawn_blocking(move || {
            let items = list_resume_items(&agent_dir, &cwd, custom_dir.as_deref(), scope, threads, false);
            let _ = tx.send(LocalCatalogReply::SelectorList {
                req_id,
                scope,
                items,
            });
        });
        true
    }

    fn try_handle_local_envelope(&mut self, env_msg: &WireEnvelope) -> Option<WireEnvelope> {
        match &env_msg.message {
            Message::HistoryBefore(req) => {
                let page = self.local_reader.as_mut()?.read_before(req).ok()?;
                Some(WireEnvelope::data(env_msg.id.clone(), None, Message::HistoryPage(page)))
            }
            Message::BodyPart(req) => {
                let part = self.local_reader.as_ref()?.read_body_part(req)?;
                Some(WireEnvelope::data(env_msg.id.clone(), None, Message::BodyPartResult(part)))
            }
            Message::TreeChildren(req) => {
                let res = self.local_reader.as_mut()?.read_tree_children(req).ok()?;
                Some(WireEnvelope::control(env_msg.id.clone(), None, Message::TreeChildrenResult(res)))
            }
            Message::SessionStats(_) => {
                let req_id = env_msg.id.clone()?;
                let stats_val = self.local_reader.as_ref()?.read_session_stats_json()?;
                Some(WireEnvelope::control(
                    Some(req_id.clone()),
                    None,
                    Message::Response(ResponsePayload {
                        request_id: req_id,
                        ok: true,
                        result: Some(stats_val),
                        error: None,
                    }),
                ))
            }
            Message::SessionSwitch(req) if self.wake_task.is_none() => {
                let path_str = req
                    .params
                    .get("sessionPath")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())?;
                let target_path = PathBuf::from(path_str);
                if !target_path.is_file() {
                    return None;
                }
                let boot = LocalSessionReader::open(target_path, &self.passthrough_args, self.env).ok()?;
                let cwd_ok = boot
                    .cwd
                    .as_deref()
                    .is_none_or(|c| c.is_empty() || std::path::Path::new(c).is_dir());
                if !cwd_ok {
                    return None;
                }
                self.apply_local_session_bootstrap(boot);
                let req_id = env_msg.id.clone().unwrap_or_default();
                Some(WireEnvelope::control(
                    env_msg.id.clone(),
                    None,
                    Message::Response(ResponsePayload {
                        request_id: req_id,
                        ok: true,
                        result: Some(serde_json::json!({ "ok": true })),
                        error: None,
                    }),
                ))
            }
            _ => None,
        }
    }

    fn execute_commands(&mut self, cmds: Vec<AppCommand>) -> io::Result<()> {
        let mut queue: VecDeque<AppCommand> = cmds.into();
        while let Some(cmd) = queue.pop_front() {
            match cmd {
                AppCommand::SendEnvelope(env_msg) => {
                    if let Message::SessionList(req) = &env_msg.message
                        && let Some(req_id) = env_msg.id.clone()
                    {
                        let scope = match req.params.get("scope").and_then(|v| v.as_str()) {
                            Some("global" | "all") => ResumeScope::Global,
                            _ => ResumeScope::Local,
                        };
                        if self.spawn_direct_session_list(req_id, scope) {
                            continue;
                        }
                    }
                    if let Some(ipc) = &self.ipc {
                        if let Message::BodyPart(req) = &env_msg.message
                            && let Some(part) = self.local_reader.as_ref().and_then(|r| r.read_body_part(req))
                        {
                            let resp = WireEnvelope::data(env_msg.id.clone(), None, Message::BodyPartResult(part));
                            queue.extend(self.state.handle_host_envelope(resp));
                            continue;
                        }
                        if let Message::HistoryBefore(req) = &env_msg.message
                            && (req.cursor.starts_with("idx:") || req.cursor.starts_with("local:"))
                            && let Some(Ok(page)) = self.local_reader.as_mut().map(|r| r.read_before(req))
                        {
                            let resp = WireEnvelope::data(env_msg.id.clone(), None, Message::HistoryPage(page));
                            queue.extend(self.state.handle_host_envelope(resp));
                            continue;
                        }
                        if self.direct_tree
                            && let Message::TreeChildren(req) = &env_msg.message
                            && req.window == Some(true)
                            && let (Some(sp), Some(ip)) =
                                (self.known_session_path.as_deref(), self.known_idx_path.as_deref())
                            && let Some(res) = try_direct_tree_children(sp, ip, req)
                        {
                            let resp = WireEnvelope::control(
                                env_msg.id.clone(),
                                None,
                                Message::TreeChildrenResult(res),
                            );
                            queue.extend(self.state.handle_host_envelope(resp));
                            continue;
                        }
                        let ready_to_send = self.state.store.connection.is_ready()
                            && !self.awaiting_post_wake_history
                            && self.awaiting_leaf_restore_req.is_none();
                        if ready_to_send || is_bootstrap_control_envelope(&env_msg.message) {
                            let _ = ipc.try_send_envelope(*env_msg);
                            self.note_activity();
                        } else {
                            self.pending_wake_envelopes.push_back(*env_msg);
                        }
                    } else {
                        if let Some(resp) = self.try_handle_local_envelope(&env_msg) {
                            if !matches!(&resp.message, Message::Response(r) if r.request_id.is_empty()) {
                                queue.extend(self.state.handle_host_envelope(resp));
                            }
                            continue;
                        }
                        if is_ignorable_while_dormant(&env_msg.message) {
                            continue;
                        }
                        self.pending_wake_envelopes.push_back(*env_msg);
                        self.begin_wake(true);
                    }
                }
                AppCommand::LocalBootResumeSelect {
                    session_path,
                    session_cwd,
                } => {
                    let cwd_missing = session_cwd
                        .as_deref()
                        .is_some_and(|c| !c.is_empty() && !std::path::Path::new(c).is_dir());
                    let local_open = if cwd_missing {
                        None
                    } else {
                        LocalSessionReader::open(session_path.clone(), &self.passthrough_args, self.env)
                            .ok()
                            .map(|boot| self.apply_local_session_bootstrap(boot))
                    };
                    let local_opened = local_open.is_some();
                    let defer_for_idx = local_open.unwrap_or(false);
                    if self.prewarm_active && (self.ipc.is_some() || self.wake_task.is_some()) {
                        self.known_session_path = Some(session_path.clone());
                        self.state.store.connection = ConnectionState::Connecting;
                        if !local_opened {
                            self.state.store.working = WorkingState {
                                visible: true,
                                message: Some("Waking Pi backend…".to_string()),
                            };
                        }
                        if let Some(req) = self.prewarm_boot_req.take()
                            && self.ipc.is_some()
                        {
                            self.send_prewarm_session_reply(req, &session_path);
                        } else {
                            self.prewarm_selected_session = Some(session_path);
                        }
                        self.state.mark_full_dirty();
                        self.tty.pacer_mut().request_immediate(Instant::now());
                        continue;
                    }
                    self.clear_prewarm_state();
                    if local_opened {
                        if self.auto_wake_backend {
                            if defer_for_idx && self.idx_build_rx.is_some() {
                                self.pending_auto_wake_after_idx = true;
                            } else {
                                self.begin_wake(false);
                            }
                        }
                        continue;
                    }
                    self.known_session_path = Some(session_path);
                    self.begin_wake(true);
                }
                AppCommand::LocalBootResumeScope { scope } => {
                    if let Some(agent_dir) = self.agent_dir.clone() {
                        match scope {
                            ResumeScope::Global if !self.boot_all_inflight => {
                                self.boot_all_inflight = true;
                                spawn_boot_catalog_task(
                                    self.catalog_tx.clone(),
                                    agent_dir,
                                    self.launch_cwd.clone(),
                                    self.custom_session_dir.clone(),
                                    false,
                                    true,
                                );
                            }
                            ResumeScope::Local => {
                                spawn_boot_catalog_task(
                                    self.catalog_tx.clone(),
                                    agent_dir,
                                    self.launch_cwd.clone(),
                                    self.custom_session_dir.clone(),
                                    true,
                                    false,
                                );
                            }
                            ResumeScope::Global => {}
                        }
                    }
                }
                AppCommand::LocalBootResumeDelete { session_path } => {
                    let agent_dir = self.agent_dir.clone();
                    if let Err(err) = delete_session_file_local(&session_path, agent_dir.as_deref()) {
                        self.state
                            .store
                            .push_notification(NotifyLevel::Error, format!("Failed to delete session: {err}"));
                    }
                    self.state.mark_full_dirty();
                    self.tty.pacer_mut().request_immediate(Instant::now());
                }
                AppCommand::Hibernate => {
                    self.hibernate_requested = true;
                }
                AppCommand::SetTitle(title) => {
                    let _ = self.tty.set_title(&title);
                }
                AppCommand::OpenUrl(url) => {
                    open_url_in_browser(&url);
                }
                AppCommand::WriteTerminalRaw(raw) => {
                    let _ = self.tty.write_raw(raw.as_bytes());
                }
                AppCommand::RefreshGitChanges => {
                    self.services.request_git(self.state.cwd_path.clone());
                }
                AppCommand::QuerySearchDaemon { query, limit } => {
                    if let Some(fallback) = self.services.request_search(&mut self.state, query, limit) {
                        queue.push_back(fallback);
                    }
                }
                AppCommand::LoadTurnImages { local_entry_id, images } => {
                    let tx = self.image_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let loaded: Vec<crate::history::EntryImage> = images
                            .into_iter()
                            .map(|(id, path)| {
                                let raw = fs::read(&path).ok();
                                crate::history::EntryImage::from_raw(
                                    id,
                                    "image/png".to_string(),
                                    Some(path.display().to_string()),
                                    raw.as_deref(),
                                )
                            })
                            .collect();
                        let _ = tx.send((local_entry_id, loaded));
                    });
                }
                AppCommand::CopyToClipboard(text) => {
                    if let Err(err) = self.clipboard.copy_text(&text) {
                        let mut write_raw = |bytes: &[u8]| self.tty.write_raw(bytes);
                        if let Err(fb_err) = copy_to_clipboard(&text, self.env, &mut write_raw) {
                            self.state.store.push_notification(
                                NotifyLevel::Warning,
                                format!("Clipboard failed ({err}); OSC 52 fallback skipped: {fb_err}"),
                            );
                        }
                    }
                }
                AppCommand::PasteFromClipboard => match self.clipboard.paste_image() {
                    Ok(pasted) => self.state.attach_pasted_image(pasted),
                    Err(_) => match self.clipboard.paste_text() {
                        Ok(text) if !text.is_empty() => {
                            if let Some(pasted) = try_load_clipboard_image_path(&text) {
                                self.state.attach_pasted_image(pasted);
                            } else {
                                queue.extend(self.state.handle_paste(&text));
                            }
                        }
                        Ok(_) | Err(ClipboardError::NoContent) => {
                            self.state.store.push_notification(NotifyLevel::Info, "Clipboard is empty");
                        }
                        Err(err) => {
                            self.state.store.push_notification(
                                NotifyLevel::Warning,
                                format!("Clipboard paste unavailable: {err}"),
                            );
                        }
                    },
                },
                AppCommand::OpenExternalEditor => {
                    if let Ok(new_size) = self.with_tty_lease(run_external_editor_lease) {
                        self.size = new_size;
                    }
                }
                AppCommand::OpenExternalEditorForQuestionnaire {
                    target,
                    initial_value,
                } => {
                    let res = self.with_tty_lease(|st, tty, env| {
                        run_external_editor_for_text(st, tty, env, &initial_value)
                    });
                    if let Ok((edited, new_size)) = res {
                        self.size = new_size;
                        if let Some(q) = &mut self.state.modals.questionnaire {
                            q.apply_external_editor_result(target, edited);
                        }
                    }
                }
                AppCommand::Suspend => {
                    let outcome = self.with_tty_lease(|_, tty, env| tty.suspend_and_resume(env));
                    match outcome {
                        Ok(resumed) => self.size = resumed.size,
                        Err(err) => self.state.store.push_notification(
                            NotifyLevel::Warning,
                            format!("Suspend unavailable: {err}"),
                        ),
                    }
                }
                AppCommand::Quit { exit_dump } => {
                    self.state.exit_dump = exit_dump;
                    self.state.should_quit = true;
                }
            }
        }
        Ok(())
    }
}

pub async fn run_tui(
    host_cmd: PairedCommand,
    passthrough_args: Vec<OsString>,
) -> Result<i32, Box<dyn std::error::Error>> {
    let env = ProcessEnv;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let release = env
        .get(ENV_METIS_RELEASE)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    let zn_mode = zero_node_mode(&env);
    let auto_wake_backend = should_auto_wake_backend(zn_mode);
    let direct_tree = direct_tree_enabled(&env);
    let direct_session_list = direct_session_list_enabled(&env);
    let hibernate_idle_after = hibernate_idle_duration(&env);
    let session_plan = resolve_session_plan(&passthrough_args, &cwd, &env);
    let resolved_agent_dir = resolve_agent_dir_with_args(&passthrough_args, &env);
    let custom_session_dir = resolve_effective_custom_session_dir(&passthrough_args, &env);

    let mut known_session_id: Option<String> = None;
    let mut known_session_path: Option<PathBuf> = match &session_plan {
        LocalSessionPlan::ExistingFile(p) => Some(p.clone()),
        _ => None,
    };
    let mut known_idx_path: Option<PathBuf> = known_session_path
        .as_ref()
        .and_then(|p| idx_cache_path_for(p, &passthrough_args, &env));
    let mut session_persisted = !has_no_session_flag(&passthrough_args)
        && !matches!(session_plan, LocalSessionPlan::Empty { persisted: false });
    let mut known_leaf_id: Option<String> = None;
    let mut local_reader: Option<LocalSessionReader> = None;
    let mut bg_idx_build_target: Option<(PathBuf, PathBuf)> = None;
    let mut defer_auto_wake_for_idx = false;

    let mut supervisor: Option<BackendSupervisor> = None;
    let mut ipc: Option<IpcClient> = None;

    let start_dormant = should_start_dormant(zn_mode, &session_plan);
    if !start_dormant {
        if let (Some(sp), Some(ip)) = (&known_session_path, &known_idx_path)
            && fs::metadata(sp).map_or(0, |m| m.len()) >= IDX_BUILD_THRESHOLD_BYTES
            && metis_session_idx::SessionIndex::open(sp, ip)
                .map_or(true, |idx| idx.tail_unindexed_bytes > 0)
        {
            bg_idx_build_target = Some((sp.clone(), ip.clone()));
        }
        let endpoint = IpcEndpoint::for_invocation()?;
        let mut launch_cfg = BackendLaunchConfig::new(
            host_cmd.clone(),
            endpoint,
            release.clone(),
            cwd.clone(),
            passthrough_args.clone(),
        );
        launch_cfg.apply_runtime_tuning(&env);
        let (sup, client) = BackendSupervisor::spawn_and_connect(launch_cfg)
            .await
            .map_err(|e: BackendError| Box::new(e) as Box<dyn std::error::Error>)?;
        supervisor = Some(sup);
        ipc = Some(client);
    }

    #[cfg(unix)]
    let native_tty = NativeTty::stdio();
    #[cfg(windows)]
    let native_tty = NativeTty::stdio()?;

    let mut tty = TtySession::new(native_tty, &env, SessionOptions::default()).with_global_panic_restore();
    tty.start(&env)?;
    let _ = tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());

    let mut services = NativeServicesRuntime::from_env(&env);
    let mut state = AppState::new(cwd.display().to_string(), exit_dump_enabled(&env));
    let agent_dir = resolve_agent_dir_for_spawn(&passthrough_args, &env);
    let appearance_cfg = AppearanceConfig::load_from_agent_dir(agent_dir.as_deref());
    let color_cap = detect_color_capability(&env);
    let cli_theme = extract_cli_theme_name(&passthrough_args);
    let exe_path = std::env::current_exe().ok();
    let pkg_root = resolve_package_root(exe_path.as_deref(), &env);
    let theme = load_theme(cli_theme.as_deref(), agent_dir.as_deref(), pkg_root.as_deref());
    let glyph_presenter = appearance_cfg.glyph_presenter();
    state.apply_appearance(appearance_cfg, theme, color_cap);
    state.store.doc.set_kitty_graphics(detect_kitty_graphics(&env));
    state.search_daemon_enabled = services.has_search();
    let (catalog_tx, mut catalog_rx) = mpsc::unbounded_channel::<LocalCatalogReply>();
    let mut boot_all_inflight = false;
    let is_local_boot_resume = start_dormant && matches!(session_plan, LocalSessionPlan::ResumePicker { .. });
    if !is_local_boot_resume
        && passthrough_args.iter().any(|a| {
            let s = a.to_string_lossy();
            s == "-r" || s == "--resume"
        })
    {
        state.store.boot_resume_loading = true;
    }
    services.request_git(cwd.clone());

    if start_dormant {
        match &session_plan {
            LocalSessionPlan::ResumePicker {
                custom_session_dir: picker_dir,
            } => {
                let defaults = read_local_chrome_defaults(&passthrough_args, &env);
                state
                    .store
                    .set_model_info(defaults.provider, defaults.model_id, None, false);
                state.store.set_thinking_level(defaults.thinking_level);
                state.store.connection = ConnectionState::Dormant { hibernated: false };
                if let Some(ad) = resolved_agent_dir.clone() {
                    let threads = default_index_threads();
                    let uncached = local_resume_uncached_bytes(&ad, &cwd, picker_dir.as_deref());
                    let sync_local = uncached <= SYNC_RESUME_UNCACHED_THRESHOLD_BYTES;
                    let initial_items = if sync_local {
                        list_resume_items(&ad, &cwd, picker_dir.as_deref(), ResumeScope::Local, threads, true)
                    } else {
                        Vec::new()
                    };
                    state.modals.boot = Some(BootDecisionModal::local_resume(
                        cwd.display().to_string(),
                        initial_items,
                        !sync_local,
                    ));
                    boot_all_inflight = true;
                    spawn_boot_catalog_task(
                        catalog_tx.clone(),
                        ad,
                        cwd.clone(),
                        picker_dir.clone(),
                        !sync_local,
                        true,
                    );
                }
            }
            LocalSessionPlan::ExistingFile(path) => {
                match LocalSessionReader::open(path.clone(), &passthrough_args, &env) {
                    Ok(boot) => {
                        apply_local_bootstrap_to_state(&mut state, &boot);
                        if boot.needs_background_idx_build
                            && let Some(ip) = boot.idx_path.clone()
                        {
                            bg_idx_build_target = Some((boot.session_path.clone(), ip));
                        }
                        defer_auto_wake_for_idx = boot.defer_auto_wake_for_idx;
                        known_session_id = Some(boot.session_id);
                        known_session_path = Some(boot.session_path);
                        known_idx_path = boot.idx_path;
                        known_leaf_id = boot.leaf_id;
                        local_reader = Some(boot.reader);
                        session_persisted = true;
                    }
                    Err(_) => {
                        let defaults = read_local_chrome_defaults(&passthrough_args, &env);
                        state
                            .store
                            .set_model_info(defaults.provider, defaults.model_id, None, false);
                        state.store.set_thinking_level(defaults.thinking_level);
                        state.store.connection = ConnectionState::Dormant { hibernated: false };
                    }
                }
            }
            LocalSessionPlan::Empty { persisted } => {
                let defaults = read_local_chrome_defaults(&passthrough_args, &env);
                state
                    .store
                    .set_model_info(defaults.provider, defaults.model_id, None, false);
                state.store.set_thinking_level(defaults.thinking_level);
                state.store.connection = ConnectionState::Dormant { hibernated: false };
                session_persisted = *persisted;
            }
            LocalSessionPlan::EagerHost => {}
        }
    } else if let Some(client) = &ipc {
        let hello = state.build_hello_envelope(release.clone());
        client.send_control(hello.id.clone(), hello.message).await?;
    }

    let emitter = DiffEmitter::new(DiffOptions {
        color_cap,
        glyph_presenter,
        ..DiffOptions::default()
    });
    let mut wheel = WheelScrollAccelerator::from_env(WheelScrollLines::Auto, &env);
    let mut paste_burst = PasteBurst::new();

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<StdinMsg>(64);
    let stop_reader = Arc::new(AtomicBool::new(false));
    let pause_gate = Arc::new(StdinPauseGate::new());
    let reader_handle = spawn_stdin_reader_thread(stdin_tx, Arc::clone(&stop_reader), Arc::clone(&pause_gate));

    let defer_immediate_wake = start_dormant && auto_wake_backend && !is_local_boot_resume;
    let wait_for_idx_before_auto_wake =
        defer_immediate_wake && defer_auto_wake_for_idx && bg_idx_build_target.is_some();
    if defer_immediate_wake && !wait_for_idx_before_auto_wake {
        state.store.connection = ConnectionState::Connecting;
    }
    if start_dormant {
        metis_tui_render::set_defer_highlight_until_warm(true);
    }
    let size = tty.size().unwrap_or_default();
    let initial_ansi = state.render_ansi_reused(size.cols, size.rows, &emitter);
    tty.write_frame(initial_ansi)?;
    tty.pacer_mut().mark_emitted(Instant::now());
    let (highlight_tx, highlight_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::task::spawn_blocking(move || {
        metis_tui_render::warm_highlighter();
        let _ = highlight_tx.send(());
    });

    let idx_build_rx = bg_idx_build_target.map(|(jsonl_p, idx_p)| {
        let (tx, rx) = tokio::sync::oneshot::channel::<(PathBuf, PathBuf)>();
        let threads = default_index_threads();
        tokio::task::spawn_blocking(move || {
            if metis_session_idx::build_index(&jsonl_p, &idx_p, threads).is_ok() {
                let _ = tx.send((jsonl_p, idx_p));
            }
        });
        rx
    });

    let (image_tx, mut image_rx) = mpsc::unbounded_channel::<(String, Vec<crate::history::EntryImage>)>();
    let mut rt = TuiRuntime {
        state,
        supervisor,
        ipc,
        host_cmd,
        passthrough_args,
        release,
        launch_cwd: cwd,
        agent_dir: resolved_agent_dir,
        custom_session_dir,
        local_reader,
        known_session_id,
        known_session_path,
        known_idx_path,
        known_leaf_id,
        restore_leaf_on_wake: false,
        session_persisted,
        auto_wake_backend,
        pending_auto_wake_after_idx: wait_for_idx_before_auto_wake,
        direct_tree,
        direct_session_list,
        boot_all_inflight,
        idx_build_rx,
        catalog_tx,
        wake_task: None,
        prewarm_active: false,
        prewarm_boot_req: None,
        prewarm_selected_session: None,
        pending_wake_envelopes: VecDeque::new(),
        awaiting_post_wake_history: false,
        awaiting_leaf_restore_req: None,
        hibernate_idle_after,
        last_activity_at: Instant::now(),
        hibernate_requested: false,
        tty,
        clipboard: ClipboardSession::new(ClipboardEnv::detect()),
        services,
        env: &env,
        pause_gate,
        image_tx,
        size,
    };

    if defer_immediate_wake && !wait_for_idx_before_auto_wake {
        rt.begin_wake(false);
    } else if is_local_boot_resume && auto_wake_backend {
        rt.begin_prewarm_resume();
    }

    let mut highlight_rx = Some(highlight_rx);
    let mut next_anim_at: Option<Instant> = None;
    let mut last_progress_busy = false;
    let _ = rt.tty.set_title(&rt.state.store.formatted_window_title());

    while !rt.state.should_quit {
        let progress_busy = rt.state.store.active_run_id.is_some()
            || rt.state.store.compacting_active
            || rt.state.store.retrying_active
            || rt.state.store.working_indicator.snapshot.active;
        if progress_busy != last_progress_busy {
            let progress_state = if progress_busy {
                metis_tui_tty::writer::ProgressState::Indeterminate
            } else {
                metis_tui_tty::writer::ProgressState::Clear
            };
            let _ = rt.tty.set_progress(progress_state);
            last_progress_busy = progress_busy;
        }
        let now = Instant::now();
        next_anim_at = clamp_animation_deadline(next_anim_at, now, rt.state.next_animation_interval());
        let service_deadline = rt.services.fallback_deadline();
        let hibernate_deadline = rt.hibernate_deadline();
        let wait_until = [
            rt.tty.next_deadline(),
            paste_burst.handoff_deadline(),
            next_anim_at,
            service_deadline,
            hibernate_deadline,
        ]
        .into_iter()
        .flatten()
        .min();

        let timer_fut = async {
            match wait_until {
                Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let service_notify = Arc::clone(&rt.services.notify);

        tokio::select! {
            Some(msg) = stdin_rx.recv() => match msg {
                StdinMsg::Bytes(bytes) => {
                    rt.note_activity();
                    let ts = Instant::now();
                    let events = rt.tty.feed_bytes(&bytes, ts)?;
                    let ctx = rt.tty.key_context();
                    let cmds = process_stdin_events(&mut rt.state, events, ctx, &mut wheel, &mut paste_burst, ts);
                    rt.execute_commands(cmds)?;
                    rt.tty.pacer_mut().request_immediate(Instant::now());
                }
                StdinMsg::Resize => {
                    rt.note_activity();
                    if let Ok(new_size) = rt.tty.size()
                        && new_size != rt.size
                    {
                        rt.size = new_size;
                        rt.state.invalidate_frame_cache();
                        let _ = rt.tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());
                        let cmds = rt.state.handle_resize_to(new_size.cols, new_size.rows);
                        rt.execute_commands(cmds)?;
                        rt.tty.pacer_mut().request_immediate(Instant::now());
                    }
                }
            },
            Some(ev) = async {
                match &mut rt.ipc {
                    Some(client) => client.recv().await,
                    None => std::future::pending().await,
                }
            } => match ev {
                IpcEvent::Envelope(env_msg) => {
                    rt.handle_host_envelope_with_lifecycle(*env_msg)?;
                    rt.tty.pacer_mut().schedule(Instant::now());
                }
                IpcEvent::Binary(bin) => {
                    if bin.kind == BinaryBlobKind::Image
                        && let Some(last_id) = rt.state.store.doc.entries().last().map(|e| e.id.clone())
                    {
                        let _ = rt.state.store.doc.attach_image_to_entry(
                            &last_id,
                            "image/png".into(),
                            None,
                            Some(&bin.payload),
                        );
                        rt.state.mark_full_dirty();
                        rt.tty.pacer_mut().schedule(Instant::now());
                    }
                }
                IpcEvent::ProtocolError(msg) => {
                    rt.state.store.push_notification(NotifyLevel::Error, format!("Protocol error: {msg}"));
                    rt.state.mark_full_dirty();
                    rt.tty.pacer_mut().schedule(Instant::now());
                }
                IpcEvent::Disconnected { reason } => {
                    let diag = match rt.supervisor.as_mut() {
                        Some(sup) => sup.flush_diagnostics_snapshot(Duration::from_millis(80)).await,
                        None => String::new(),
                    };
                    rt.ipc = None;
                    rt.supervisor = None;
                    rt.pending_wake_envelopes.clear();
                    rt.awaiting_post_wake_history = false;
                    rt.awaiting_leaf_restore_req = None;
                    if !rt.prewarm_active && rt.known_leaf_id.is_some() {
                        rt.restore_leaf_on_wake = true;
                    }
                    rt.handle_prewarm_or_host_failure(reason, diag, true);
                    rt.tty.pacer_mut().request_immediate(Instant::now());
                }
            },
            wake_res = async {
                match &mut rt.wake_task {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            } => {
                rt.wake_task = None;
                match wake_res {
                    Ok(Ok((sup, client))) => {
                        let hello = rt.state.build_hello_envelope(rt.release.clone());
                        if let Err(err) = client.send_control(hello.id.clone(), hello.message).await {
                            let diag = sup.diagnostics_snapshot();
                            rt.pending_wake_envelopes.clear();
                            rt.handle_prewarm_or_host_failure(format!("hello failed: {err}"), diag, false);
                        } else {
                            rt.supervisor = Some(sup);
                            rt.ipc = Some(client);
                            rt.note_activity();
                        }
                    }
                    Ok(Err(err)) => {
                        rt.pending_wake_envelopes.clear();
                        rt.handle_prewarm_or_host_failure(format!("lazy wake failed: {err}"), String::new(), false);
                    }
                    Err(join_err) => {
                        rt.pending_wake_envelopes.clear();
                        rt.handle_prewarm_or_host_failure(
                            format!("lazy wake task panicked: {join_err}"),
                            String::new(),
                            false,
                        );
                    }
                }
                rt.state.mark_full_dirty();
                rt.tty.pacer_mut().request_immediate(Instant::now());
            },
            Some((local_entry_id, loaded_images)) = image_rx.recv() => {
                rt.state.apply_loaded_turn_images(&local_entry_id, loaded_images);
                rt.tty.pacer_mut().schedule(Instant::now());
            },
            _ = async {
                match &mut highlight_rx {
                    Some(rx) => { let _ = rx.await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                highlight_rx = None;
                if !rt.state.store.doc.is_empty() {
                    rt.state.store.doc.invalidate_all_renders();
                    rt.state.mark_full_dirty();
                    rt.tty.pacer_mut().schedule(Instant::now());
                }
            },
            Some(reply) = catalog_rx.recv() => {
                match reply {
                    LocalCatalogReply::BootLocal(items) => {
                        if let Some(modal) = &mut rt.state.modals.boot
                            && modal.local_native
                            && let Some(resume) = &mut modal.resume
                        {
                            resume.append_sessions(items);
                            resume.local_loaded = true;
                            if resume.scope == ResumeScope::Local {
                                resume.loading = false;
                            }
                            rt.state.mark_full_dirty();
                            rt.tty.pacer_mut().request_immediate(Instant::now());
                        }
                    }
                    LocalCatalogReply::BootAll(items) => {
                        rt.boot_all_inflight = false;
                        if let Some(modal) = &mut rt.state.modals.boot
                            && modal.local_native
                            && let Some(resume) = &mut modal.resume
                        {
                            resume.append_sessions(items);
                            resume.global_loaded = true;
                            if resume.scope == ResumeScope::Global {
                                resume.loading = false;
                            }
                            rt.state.mark_full_dirty();
                            rt.tty.pacer_mut().request_immediate(Instant::now());
                        }
                    }
                    LocalCatalogReply::SelectorList { req_id, scope, items } => {
                        let scope_str = match scope {
                            ResumeScope::Local => "local",
                            ResumeScope::Global => "global",
                        };
                        let payload = build_session_list_response_json(
                            scope_str,
                            &items,
                            rt.known_session_path.as_deref(),
                        );
                        let resp = WireEnvelope::control(
                            Some(req_id.clone()),
                            None,
                            Message::Response(ResponsePayload {
                                request_id: req_id,
                                ok: true,
                                result: Some(payload),
                                error: None,
                            }),
                        );
                        let cmds = rt.state.handle_host_envelope(resp);
                        rt.execute_commands(cmds)?;
                        rt.state.mark_full_dirty();
                        rt.tty.pacer_mut().request_immediate(Instant::now());
                    }
                }
            },
            idx_res = async {
                match &mut rt.idx_build_rx {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                rt.idx_build_rx = None;
                if let Some((built_jsonl, built_path)) = idx_res
                    && rt.known_session_path.as_deref() == Some(built_jsonl.as_path())
                {
                    rt.known_idx_path = Some(built_path.clone());
                    if let Some(reader) = &mut rt.local_reader {
                        reader.attach_built_index(built_path);
                    }
                }
                if rt.pending_auto_wake_after_idx {
                    rt.pending_auto_wake_after_idx = false;
                    if rt.ipc.is_none()
                        && rt.wake_task.is_none()
                        && !rt.hibernate_requested
                        && !rt.state.should_quit
                    {
                        rt.begin_wake(false);
                    }
                }
            },
            _ = service_notify.notified(), if rt.services.has_pending_poll() => {},
            _ = timer_fut => {}
        }

        let ts = Instant::now();
        let timed_events = rt.tty.tick_timeouts(ts)?;
        if !timed_events.is_empty() {
            let ctx = rt.tty.key_context();
            let cmds = process_stdin_events(&mut rt.state, timed_events, ctx, &mut wheel, &mut paste_burst, ts);
            rt.execute_commands(cmds)?;
            rt.tty.pacer_mut().request_immediate(Instant::now());
        }
        match paste_burst.flush_if_due(ts) {
            FlushResult::Paste(text) => {
                let cmds = rt.state.handle_paste(&text);
                rt.execute_commands(cmds)?;
                rt.tty.pacer_mut().request_immediate(Instant::now());
            }
            FlushResult::Typed(ch) => {
                let s = ch.to_string();
                let ctx = rt.tty.key_context();
                let cmds = rt.state.handle_key_sequence(&s, ctx, ts);
                rt.execute_commands(cmds)?;
                rt.tty.pacer_mut().request_immediate(Instant::now());
            }
            FlushResult::None => {}
        }

        if rt.hibernate_requested {
            rt.hibernate_requested = false;
            rt.perform_hibernate(true).await;
        } else if let Some(due) = rt.hibernate_deadline()
            && Instant::now() >= due
        {
            rt.perform_hibernate(false).await;
        }

        if let Some(due) = next_anim_at
            && ts >= due
        {
            next_anim_at = rt.state.next_animation_interval().map(|d| ts + d);
            let (anim_dirty, anim_cmds) = rt.state.tick_animations(ts);
            if !anim_cmds.is_empty() {
                rt.execute_commands(anim_cmds)?;
            }
            if anim_dirty {
                rt.tty.pacer_mut().schedule(ts);
            }
        }

        let (svc_dirty, svc_cmds) = rt.services.poll(&mut rt.state);
        if !svc_cmds.is_empty() {
            rt.execute_commands(svc_cmds)?;
        }
        if svc_dirty {
            rt.tty.pacer_mut().schedule(Instant::now());
        }

        if rt.tty.pacer_mut().take_due(Instant::now()).is_some() {
            let ansi = rt.state.render_ansi_reused(rt.size.cols, rt.size.rows, &emitter);
            if !ansi.is_empty() {
                rt.tty.write_frame(ansi)?;
            }
        }
    }

    stop_reader.store(true, Ordering::Release);
    rt.pause_gate.resume();
    rt.pause_gate.wake();
    // Drop receiver before joining so a full channel cannot deadlock `tx.blocking_send`.
    drop(stdin_rx);
    let _ = reader_handle.join();

    let dump_text = rt
        .state
        .exit_dump
        .then(|| rt.state.store.doc.plain_transcript_dump(EXIT_DUMP_MAX_LINES));

    if !rt.state.kitty_cache.is_empty() {
        let _ = rt.tty.write_raw(rt.state.kitty_cache.clear_all().as_bytes());
    }
    rt.clipboard.pasted_images().cleanup();

    let _ = rt.tty.stop();
    if let Some(handle) = rt.wake_task.take() {
        handle.abort();
    }
    let ipc = rt.ipc.take();
    if let Some(mut sup) = rt.supervisor.take() {
        let _ = sup.graceful_shutdown(ipc.as_ref(), "user_quit").await;
    }
    if let Some(ref p) = rt.known_session_path {
        checkpoint_sqlite_session_truncate(p);
    }

    if let Some(msg) = rt.state.boot_exit_message.take() {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "\x1b[2m{msg}\x1b[0m");
        return Ok(0);
    }

    let resume_session_id = (!has_no_session_flag(&rt.passthrough_args))
        .then(|| {
            rt.known_session_id
                .clone()
                .or_else(|| rt.state.store.doc.snapshot().map(|s| s.session_id.clone()))
        })
        .flatten()
        .filter(|id| !id.is_empty() && !id.starts_with("hibernated-") && !id.starts_with("local-"));

    if let Some(text) = dump_text
        && !text.trim().is_empty()
    {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{text}");
    } else if let Some(sid) = resume_session_id {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "To resume this session: metis --session {sid}");
    }

    Ok(0)
}

pub fn process_stdin_events(
    state: &mut AppState,
    events: Vec<StdinEvent>,
    ctx: KeyContext,
    wheel: &mut WheelScrollAccelerator,
    paste_burst: &mut PasteBurst,
    now: Instant,
) -> Vec<AppCommand> {
    let mut cmds = Vec::new();
    for event in events {
        match event {
            StdinEvent::Paste(text) => {
                paste_burst.clear_after_explicit_paste();
                cmds.extend(state.handle_paste(&text));
            }
            StdinEvent::Data(seq) => {
                if seq == "\x1b[I" {
                    cmds.push(AppCommand::RefreshGitChanges);
                    continue;
                }
                if seq == "\x1b[O" {
                    state.handle_focus_out();
                    continue;
                }
                if let Some(cell_dims) = parse_csi_16t_response(&seq) {
                    state.update_cell_dimensions(cell_dims);
                    continue;
                }
                if let Some(mouse) = parse_mouse_event(&seq) {
                    cmds.extend(state.handle_mouse(mouse, wheel, now));
                    continue;
                }
                let seq = metis_tui_tty::keys::normalize_native_shift_enter(
                    &seq,
                    false,
                    false,
                );
                if matches!(state.focus_target(), FocusTarget::Composer | FocusTarget::Autocomplete) {
                    if matches_key(seq, "enter", ctx) {
                        if paste_burst.append_control_char_if_active('\n', now) {
                            continue;
                        }
                        if paste_burst.newline_should_insert_instead_of_submit(now)
                            || paste_burst.recent_plain_char_count(now)
                                >= metis_tui_tty::paste_burst::PASTE_BURST_MIN_CHARS
                        {
                            paste_burst.extend_window(now);
                            state.composer.insert_newline();
                            state.mark_full_dirty();
                            continue;
                        }
                    } else if seq == "\t" && paste_burst.append_control_char_if_active('\t', now) {
                        continue;
                    }

                    if let Some(ch) = extract_plain_char(seq) {
                        match paste_burst.on_plain_char_no_hold(now) {
                            Some(CharDecision::BufferAppend) => {
                                paste_burst.append_char_to_buffer(ch, now);
                                continue;
                            }
                            Some(CharDecision::BeginBuffer { retro_chars }) => {
                                let before = &state.composer.text()[..state.composer.cursor()];
                                if let Some(grab) =
                                    paste_burst.decide_begin_buffer(now, before, usize::from(retro_chars))
                                {
                                    state.composer.remove_before_cursor(grab.start_byte);
                                    state.mark_full_dirty();
                                    paste_burst.append_char_to_buffer(ch, now);
                                    continue;
                                }
                            }
                            Some(CharDecision::RetainFirstChar)
                            | Some(CharDecision::BeginBufferFromPending)
                            | None => {}
                        }
                        cmds.extend(state.handle_key_sequence(seq, ctx, now));
                        continue;
                    }
                }
                if let Some(flushed) = paste_burst.flush_before_modified_input() {
                    cmds.extend(state.handle_paste(&flushed));
                }
                paste_burst.clear_window_after_non_char();
                cmds.extend(state.handle_key_sequence(seq, ctx, now));
            }
        }
    }
    cmds
}

fn run_external_editor_lease(
    state: &mut AppState,
    tty: &mut TtySession<NativeTty>,
    env: &impl EnvLookup,
) -> io::Result<TerminalSize> {
    let initial = state.composer.expand_text();
    let (edited, new_size) = run_external_editor_for_text(state, tty, env, &initial)?;
    if let Some(updated) = edited {
        state.composer.set_text(updated);
    }
    Ok(new_size)
}

fn run_external_editor_for_text(
    state: &mut AppState,
    tty: &mut TtySession<NativeTty>,
    env: &impl EnvLookup,
    initial_text: &str,
) -> io::Result<(Option<String>, TerminalSize)> {
    let editor_str = state
        .external_editor
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env.get("VISUAL").filter(|s| !s.trim().is_empty()))
        .or_else(|| env.get("EDITOR").filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| if cfg!(windows) { "notepad.exe".into() } else { "vi".into() });
    let Some((program, mut args)) = parse_editor_argv(&editor_str) else {
        state
            .store
            .push_notification(NotifyLevel::Error, format!("Invalid $EDITOR command: {editor_str}"));
        return Ok((None, tty.size()?));
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = std::env::temp_dir().join(format!("metis-draft-{}-{nanos:x}.md", std::process::id()));
    write_private_temp(&tmp_path, initial_text.as_bytes())?;
    args.push(tmp_path.clone().into_os_string());

    match tty.run_editor_command(env, &program, &args) {
        Ok((status, resumed)) => {
            let edited = if status.success()
                && let Ok(updated) = fs::read_to_string(&tmp_path)
            {
                Some(updated.trim_end_matches('\n').to_string())
            } else {
                None
            };
            let _ = fs::remove_file(&tmp_path);
            let _ = tty.set_title("metis");
            Ok((edited, resumed.size))
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            state
                .store
                .push_notification(NotifyLevel::Error, format!("External editor failed: {err}"));
            Ok((None, tty.size()?))
        }
    }
}

fn try_load_clipboard_image_path(raw: &str) -> Option<metis_tui_visual::PastedImageFile> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| trimmed.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(trimmed);
    let cleaned = unquoted.strip_prefix("file://").unwrap_or(unquoted);
    let path = PathBuf::from(cleaned);
    if !path.is_file() {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        return None;
    }
    let meta = fs::metadata(&path).ok()?;
    if meta.len() == 0 || meta.len() > 24 * 1024 * 1024 {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let (_, dimensions) = metis_tui_visual::parse_image_dimensions(&bytes, None)?;
    Some(metis_tui_visual::PastedImageFile {
        path,
        dimensions,
        byte_len: bytes.len(),
    })
}

fn write_private_temp(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        f.write_all(bytes)
    }
}

fn spawn_stdin_reader_thread(
    tx: mpsc::Sender<StdinMsg>,
    stop: Arc<AtomicBool>,
    gate: Arc<StdinPauseGate>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("metis-stdin-rx".into())
        .spawn(move || {
            #[cfg(unix)]
            let mut reader = NativeTty::stdio();
            #[cfg(windows)]
            let Ok(mut reader) = NativeTty::stdio() else {
                return;
            };
            #[cfg(windows)]
            let mut last_win_size = reader.size().ok();
            #[cfg(unix)]
            let wake_fd = gate.wake_pipe.as_ref().map(|p| p.read_fd());
            let mut buf = [0u8; 4096];
            while !stop.load(Ordering::Acquire) {
                if gate.paused.load(Ordering::Acquire) {
                    if let Ok(mut guard) = gate.in_read.lock() {
                        while gate.paused.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
                            guard = gate.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    continue;
                }
                #[cfg(unix)]
                if metis_tui_tty::platform::unix::take_resize_pending()
                    && tx.blocking_send(StdinMsg::Resize).is_err()
                {
                    break;
                }
                #[cfg(windows)]
                if let Ok(cur_sz) = reader.size()
                    && last_win_size != Some(cur_sz)
                {
                    last_win_size = Some(cur_sz);
                    if tx.blocking_send(StdinMsg::Resize).is_err() {
                        break;
                    }
                }
                let entered = if let Ok(mut guard) = gate.in_read.lock() {
                    if stop.load(Ordering::Acquire) || gate.paused.load(Ordering::Acquire) {
                        false
                    } else {
                        *guard = true;
                        true
                    }
                } else {
                    false
                };
                if !entered {
                    continue;
                }
                #[cfg(unix)]
                let read_res = {
                    let timeout = if wake_fd.is_some() {
                        None
                    } else {
                        Some(Duration::from_millis(12))
                    };
                    reader.read_bytes_interruptible(&mut buf, wake_fd, timeout)
                };
                #[cfg(windows)]
                let read_res = reader.read_bytes(&mut buf, Duration::from_millis(12));
                if let Ok(mut guard) = gate.in_read.lock() {
                    *guard = false;
                    gate.cv.notify_all();
                }
                match read_res {
                    Ok(0) => {}
                    Ok(n) => {
                        if tx.blocking_send(StdinMsg::Bytes(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .expect("spawn stdin reader thread")
}

fn open_url_in_browser(url: &str) {
    let clean = url.trim();
    if !(clean.starts_with("https://") || clean.starts_with("http://") || clean.starts_with("mailto:")) {
        return;
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(clean).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", clean])
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(clean).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MapEnv(HashMap<String, String>);
    impl EnvLookup for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    #[test]
    fn resolves_native_tools_from_env_or_sibling_package_root_outside_checkout() {
        let base = std::env::temp_dir().join(format!("metis-svc-res-{}", std::process::id()));
        let pkg = base.join("installed-metis");
        let release_bin = base.join("managed").join("releases").join("1.8.0").join("node_modules").join(".bin");
        let project_cwd = base.join("unrelated-project");
        let exe_name = native_exe_name("metis_serve_ipc");
        let tool = pkg.join("packages").join(native_pkg_name()).join("bin").join(&exe_name);
        std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&release_bin).unwrap();
        std::fs::create_dir_all(&project_cwd).unwrap();
        std::fs::write(&tool, b"bin").unwrap();
        let exe = release_bin.join("metis");

        let empty_env = MapEnv(HashMap::new());
        assert_eq!(find_bundled_native_tool_with("metis_serve_ipc", &empty_env, Some(&exe), Some(&project_cwd)), None);

        let mut map = HashMap::new();
        map.insert("METIS_PACKAGE_ROOT".to_string(), pkg.display().to_string());
        let env_with_root = MapEnv(map);
        assert_eq!(
            find_bundled_native_tool_with("metis_serve_ipc", &env_with_root, Some(&exe), Some(&project_cwd)),
            Some(tool.clone())
        );

        std::fs::write(release_bin.join("metis-package-root.txt"), format!("{}\n", pkg.display())).unwrap();
        assert_eq!(
            find_bundled_native_tool_with("metis_serve_ipc", &empty_env, Some(&exe), Some(&project_cwd)),
            Some(tool)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn post_hibernate_hello_ack_never_flushes_pending_prompt_before_host_ready() {
        assert_eq!(
            decide_post_envelope_wake_flush(false, true, false, false, false, false, false),
            (false, false),
            "Negotiated (HelloAck) must not flush queued prompts before HostReady even when doc is populated"
        );
        assert_eq!(
            decide_post_envelope_wake_flush(true, true, true, false, true, false, false),
            (false, false),
            "HostReady must wait for initial HistoryPage before flushing queued prompts"
        );
        assert_eq!(
            decide_post_envelope_wake_flush(true, true, true, false, false, true, false),
            (true, true),
            "Initial HistoryPage after HostReady must clear wait flag and flush queued prompts"
        );
        assert_eq!(
            decide_post_envelope_wake_flush(true, true, true, true, false, true, false),
            (false, false),
            "Pending leaf restore must block prompt flush until navigate_tree finishes"
        );
        assert_eq!(
            decide_post_envelope_wake_flush(true, true, true, false, false, false, true),
            (true, true),
            "Leaf restore completion after initial HistoryPage must flush queued prompts"
        );
    }
}
