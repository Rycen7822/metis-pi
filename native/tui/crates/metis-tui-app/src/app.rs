//! Fullscreen TUI state machine (`AppState`) and asynchronous terminal + backend event loop (`run_tui`).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metis_tui_protocol::{
    AckPayload, ActionPayload, AuthLoginCancelPayload, AuthLoginReplyPayload, CompletionItem,
    CompletionResultPayload, CompletionTrigger, CoordUnit, CreditPayload, CycleDirection,
    DEFAULT_MAX_PAGE_BYTES, DEFAULT_MAX_PAGE_ITEMS, DecisionKind, EditorReadTextReplyPayload,
    HistoryOpenPayload, HistoryPageRequestPayload, HistoryViewKind, HelloPayload, Lane, Message,
    NativeViewKind, NotifyLevel, OpCancelPayload, PROTOCOL_MAJOR, PROTOCOL_MINOR, SessionOpPayload,
    TurnAbortPayload, TurnDisposition, TurnPromptPayload, WireEnvelope, WireLimits,
};
use metis_tui_render::{CellBuffer, DiffEmitter, DiffOptions, Theme};
use metis_tui_tty::keys::{KeyContext, decode_printable_key, is_key_release, matches_key};
use metis_tui_tty::mouse::{MouseAction, MouseButton, MouseEvent, WheelScrollAccelerator, WheelScrollLines, parse_mouse_event};
use metis_tui_tty::paste_burst::{CharDecision, FlushResult, PasteBurst};
use metis_tui_tty::platform::{NativeTty, TtyBackend, parse_editor_argv};
use metis_tui_tty::protocol::CELL_PIXEL_SIZE_QUERY;
use metis_tui_tty::stdin_buffer::StdinEvent;
use metis_tui_tty::writer::{EnvLookup, ProcessEnv};
use metis_tui_tty::{SessionOptions, TtySession};
use metis_tui_visual::{
    CLIPBOARD_SINK_ENV, CellDimensions, ClipboardEnv, ClipboardError, ClipboardSession,
    KittyImageCache, OSC52_MAX_RAW_BYTES, Osc52Target, PastedImageFile, format_osc52,
    parse_csi_16t_response, write_atomic_sink,
};
use metis_tui_widgets::{
    ExternalEditTarget, FileAutocompleteResult, FooterAction, GitChangeSummary,
    MouseButton as WidgetMouseButton, MouseEvent as WidgetMouseEvent, MouseKind as WidgetMouseKind,
    QuestionnaireOutcome, SearchDaemonClient, ServeIpcClient, ServiceOutcome,
    SubagentWidgetAction, ThinkingDisplayMode, find_git_root_and_branch,
    shared_search_daemon_endpoint, shared_serve_ipc_endpoint,
};
use tokio::sync::mpsc;

use crate::backend::{BackendError, BackendLaunchConfig, BackendSupervisor};
use crate::cli::{ENV_METIS_RELEASE, PairedCommand, exit_dump_enabled};
use crate::commands::{self, PendingControlOp};
use crate::composer::{Composer, EnterOutcome};
use crate::history::{ClickableTranscriptCard, DocStore, EntryImage, EntryKind, PageDirection};
use crate::input_bridge::{tty_mouse_to_widget_mouse, tty_seq_to_widget_key};
use crate::ipc::{IpcClient, IpcEndpoint, IpcEvent};
use crate::layout::{FrameGeometry, LayoutConfig, MouseSelectionState, RenderedFrame, render_fullscreen_frame};
use crate::modals::{ActiveSelector, BootDecisionModal, DecisionModal, FocusTarget, LoginModal, ModalStack};
use crate::panels::{self, ActiveMetisPanel, MetisOverlayEntry};
use crate::store::{AppStore, StoreEffect};

pub const ENV_METIS_CLIPBOARD_SINK: &str = CLIPBOARD_SINK_ENV;
/// Hard raw payload cap for OSC 52 clipboard writes to prevent flooding terminals.
pub const MAX_OSC52_RAW_BYTES: usize = OSC52_MAX_RAW_BYTES;
const DOUBLE_CTRL_C_WINDOW: Duration = Duration::from_millis(1500);
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(500);
const SERVICE_POLL_INTERVAL: Duration = Duration::from_millis(30);
const EXIT_DUMP_MAX_LINES: usize = 500;

/// Side-effect commands produced by pure `AppState` transitions.
#[derive(Debug, Clone, PartialEq)]
pub enum AppCommand {
    SendEnvelope(Box<WireEnvelope>),
    OpenExternalEditor,
    OpenExternalEditorForQuestionnaire {
        target: ExternalEditTarget,
        initial_value: String,
    },
    Suspend,
    CopyToClipboard(String),
    PasteFromClipboard,
    WriteTerminalRaw(String),
    SetTitle(String),
    RefreshGitChanges,
    QuerySearchDaemon { query: String, limit: u32 },
    Quit { exit_dump: bool },
}

#[derive(Debug, Clone)]
struct PendingSearchQuery {
    daemon_gen: Option<u64>,
    draft_rev: u64,
    replace_start: u32,
    replace_end: u32,
    fallback_envelope: WireEnvelope,
}

/// Compute the next animation wakeup deadline, shortening any longer pending deadline
/// (e.g. a 1s questionnaire timer) whenever a faster animation (`32ms`/`100ms`) starts,
/// and clearing to `None` when completely idle (zero idle timers).
pub fn clamp_animation_deadline(
    existing: Option<Instant>,
    now: Instant,
    interval: Option<Duration>,
) -> Option<Instant> {
    let candidate = now + interval?;
    Some(existing.map_or(candidate, |prev| prev.min(candidate)))
}

/// Detect whether the active terminal supports Kitty graphics protocol.
pub fn detect_kitty_graphics(env: &impl EnvLookup) -> bool {
    if let Some(val) = env.get("METIS_KITTY_GRAPHICS") {
        return matches!(val.as_str(), "1" | "true" | "on");
    }
    if env.get("KITTY_WINDOW_ID").is_some()
        || env.get("GHOSTTY_RESOURCES_DIR").is_some()
        || env.get("WEZTERM_PANE").is_some()
    {
        return true;
    }
    let term_prog = env.get("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
    if matches!(term_prog.as_str(), "kitty" | "ghostty" | "wezterm") {
        return true;
    }
    let term = env.get("TERM").unwrap_or_default().to_ascii_lowercase();
    term.contains("kitty") || term.contains("ghostty")
}

/// Complete, testable TUI state machine decoupled from OS TTY and socket handles.
pub struct AppState {
    pub store: AppStore,
    pub composer: Composer,
    pub modals: ModalStack,
    pub selection: MouseSelectionState,
    pub kitty_cache: KittyImageCache,
    pub theme: Theme,
    pub layout_cfg: LayoutConfig,
    pub cwd_display: String,
    pub cwd_path: PathBuf,
    pub exit_dump: bool,
    pub should_quit: bool,
    pub search_daemon_enabled: bool,

    pub last_geometry: FrameGeometry,
    pub last_transcript_rows: Vec<metis_tui_render::StyledRow>,
    pub last_clickable_cards: Vec<ClickableTranscriptCard>,
    pub last_total_rows: usize,
    pub pending_ops: HashMap<String, PendingControlOp>,
    pub active_bash_entry_id: Option<String>,
    last_left_press: Option<(u16, u16)>,
    last_ctrl_c_at: Option<Instant>,
    last_esc_at: Option<Instant>,
    last_anim_tick: Option<Instant>,
    started_at: Instant,
    pending_prompt: Option<(String, String, Vec<PastedImageFile>)>,
    pending_search: Option<PendingSearchQuery>,
    req_seq: u64,
}

impl AppState {
    pub fn new(cwd_display: String, exit_dump: bool) -> Self {
        let cwd_path = PathBuf::from(&cwd_display);
        let initial_git = find_git_root_and_branch(&cwd_path).map(|(_, branch)| GitChangeSummary {
            branch,
            ..GitChangeSummary::default()
        });
        let mut store = AppStore::new(DocStore::default());
        store.set_cwd(&cwd_display, initial_git);
        Self {
            store,
            composer: Composer::new(),
            modals: ModalStack::default(),
            selection: MouseSelectionState::default(),
            kitty_cache: KittyImageCache::default(),
            theme: Theme::metis_default(),
            layout_cfg: LayoutConfig::default(),
            cwd_display,
            cwd_path,
            exit_dump,
            should_quit: false,
            search_daemon_enabled: false,
            last_geometry: FrameGeometry::default(),
            last_transcript_rows: Vec::new(),
            last_clickable_cards: Vec::new(),
            last_total_rows: 0,
            pending_ops: HashMap::new(),
            active_bash_entry_id: None,
            last_left_press: None,
            last_ctrl_c_at: None,
            last_esc_at: None,
            last_anim_tick: None,
            started_at: Instant::now(),
            pending_prompt: None,
            pending_search: None,
            req_seq: 1,
        }
    }

    /// Next animation timer interval (`32ms` shimmer / `100ms` subagent / `1s` skip timer ONLY while active;
    /// strictly `None` when completely idle = zero idle timers).
    pub fn next_animation_interval(&self) -> Option<Duration> {
        let q_tick = self
            .modals
            .questionnaire
            .as_ref()
            .and_then(|q| q.remaining_skip_ms().map(|_| Duration::from_secs(1)));
        [
            self.store.working_indicator.next_tick_interval(),
            self.store.subagent_widget.next_tick_interval(),
            q_tick,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Reset animation tick baseline when transitioning idle→active (or on questionnaire open)
    /// so elapsed idle time is never charged to a newly opened `skip` timer.
    pub fn reset_animation_clock(&mut self, now: Instant) {
        self.last_anim_tick = Some(now);
    }

    /// Advance active UI animations & timers; returns `(dirty, side_effect_commands)`.
    pub fn tick_animations(&mut self, now: Instant) -> (bool, Vec<AppCommand>) {
        if self.next_animation_interval().is_none() {
            self.last_anim_tick = None;
            return (false, Vec::new());
        }
        let delta = self
            .last_anim_tick
            .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
        self.last_anim_tick = Some(now);
        let mut dirty = self.store.advance_working_animation(now);
        if self.store.subagent_widget.tick(delta) {
            dirty = true;
        }
        let mut cmds = Vec::new();
        if let Some(q) = &mut self.modals.questionnaire {
            let req_id = q.request_id.clone();
            let outcome = q.tick(delta);
            if !matches!(outcome, QuestionnaireOutcome::Ignored) {
                dirty = true;
                cmds.extend(panels::apply_questionnaire_outcome(self, req_id, outcome));
            }
        }
        if self.next_animation_interval().is_none() {
            self.last_anim_tick = None;
        }
        (dirty, cmds)
    }

    /// Apply a non-blocking `metis_serve_ipc` git change summary update to header & footer.
    pub fn apply_git_changes(&mut self, outcome: ServiceOutcome<GitChangeSummary>) {
        if let ServiceOutcome::Ready(summary) = outcome {
            self.store.set_git_summary(summary);
        }
    }

    /// Record the monotonic generation assigned by `SearchDaemonClient::request_file_search`.
    pub fn set_pending_search_daemon_gen(&mut self, daemon_gen: u64) {
        if let Some(pending) = &mut self.pending_search {
            pending.daemon_gen = Some(daemon_gen);
        }
    }

    /// Apply a non-blocking `metis_search_daemon` file autocomplete result, or seamlessly fall back
    /// to the host `completion.query` envelope when the daemon is unavailable or returns empty.
    pub fn apply_search_daemon_result(
        &mut self,
        outcome: ServiceOutcome<FileAutocompleteResult>,
    ) -> Option<AppCommand> {
        let pending = self.pending_search.take()?;
        if pending.draft_rev != self.composer.draft_rev() {
            return None;
        }
        match outcome {
            ServiceOutcome::Ready(res) => {
                if let Some(expected_gen) = pending.daemon_gen
                    && res.generation < expected_gen
                {
                    self.pending_search = Some(pending);
                    return None;
                }
                if !res.items.is_empty() {
                    let items = res
                        .items
                        .into_iter()
                        .map(|c| {
                            let detail = if c.git_status.is_empty() {
                                None
                            } else {
                                Some(c.git_status)
                            };
                            CompletionItem {
                                value: format!("@{} ", c.relative_path),
                                label: c.relative_path,
                                description: detail,
                                kind: Some("file".to_string()),
                            }
                        })
                        .collect();
                    self.composer.apply_completion_result(CompletionResultPayload {
                        draft_rev: pending.draft_rev,
                        replace_start: pending.replace_start,
                        replace_end: pending.replace_end,
                        coord_unit: CoordUnit::Utf16CodeUnit,
                        items,
                    });
                    return None;
                }
                Some(AppCommand::SendEnvelope(Box::new(pending.fallback_envelope)))
            }
            ServiceOutcome::Unavailable(_) => {
                Some(AppCommand::SendEnvelope(Box::new(pending.fallback_envelope)))
            }
        }
    }

    /// Update terminal cell pixel dimensions from a `CSI 16 t` response.
    pub fn update_cell_dimensions(&mut self, dims: CellDimensions) {
        self.store.doc.set_cell_dims(dims);
    }

    /// Attach a clipboard-pasted PNG image file to the active Composer draft.
    pub fn attach_pasted_image(&mut self, file: PastedImageFile) {
        let msg = format!(
            "Attached image ({}x{}, {} bytes)",
            file.dimensions.width_px, file.dimensions.height_px, file.byte_len
        );
        self.composer.attach_image(file);
        self.store.push_notification(NotifyLevel::Info, msg);
    }

    pub fn next_req_id(&mut self, prefix: &str) -> String {
        let n = self.req_seq;
        self.req_seq = self.req_seq.saturating_add(1);
        format!("{prefix}-{n}")
    }

    /// Build the initial `hello` handshake envelope.
    pub fn build_hello_envelope(&mut self, release: String) -> WireEnvelope {
        let id = self.next_req_id("hello");
        WireEnvelope::control(
            Some(id),
            None,
            Message::Hello(HelloPayload {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                release,
                client_name: "metis".to_string(),
                capabilities: vec![
                    "dialogs".into(),
                    "forms".into(),
                    "actions".into(),
                    "completions".into(),
                    "views".into(),
                ],
                limits: WireLimits::default(),
            }),
        )
    }

    pub fn focus_target(&self) -> FocusTarget {
        self.modals.active_focus(self.composer.autocomplete.is_some())
    }

    /// Render the current state into a `CellBuffer` and cache layout geometry + transcript rows.
    pub fn render_frame(&mut self, cols: u16, rows: u16) -> RenderedFrame {
        let rendered = render_fullscreen_frame(
            cols,
            rows,
            &mut self.store,
            &self.composer,
            &mut self.modals,
            &self.selection,
            &mut self.kitty_cache,
            &self.theme,
            &self.layout_cfg,
            &self.cwd_display,
        );
        self.last_geometry = rendered.geometry;
        self.last_transcript_rows = rendered.transcript_rows.clone();
        self.last_clickable_cards = rendered.clickable_cards.clone();
        self.last_total_rows = rendered.total_transcript_rows;
        rendered
    }

    /// Render a frame and emit minimal ANSI diff bytes + cursor placement via `DiffEmitter`.
    pub fn render_ansi(
        &mut self,
        prev: Option<&CellBuffer>,
        cols: u16,
        rows: u16,
        emitter: &DiffEmitter,
    ) -> (CellBuffer, String) {
        let rendered = self.render_frame(cols, rows);
        let mut ansi = String::new();
        if !rendered.kitty_deletions.is_empty() {
            ansi.push_str(&rendered.kitty_deletions);
        }
        ansi.push_str(&emitter.emit(prev, &rendered.buffer));
        if let Some((cx, cy)) = rendered.geometry.hardware_cursor {
            use std::fmt::Write as _;
            let _ = write!(ansi, "\x1b[{};{}H\x1b[?25h", cy + 1, cx + 1);
        } else {
            ansi.push_str("\x1b[?25l");
        }
        (rendered.buffer, ansi)
    }

    /// Handle an incoming decoded protocol envelope from the Node headless host.
    pub fn handle_host_envelope(&mut self, env: WireEnvelope) -> Vec<AppCommand> {
        let was_idle = self.next_animation_interval().is_none();
        let effects = self.store.reduce_envelope(env);
        let mut cmds = Vec::new();
        for effect in effects {
            match effect {
                StoreEffect::OpenBootDecision(payload) => {
                    self.modals.boot = Some(BootDecisionModal::new(payload));
                }
                StoreEffect::OpenRestrictedLogin => {
                    if self.modals.login.is_none() {
                        self.modals.login = Some(LoginModal::restricted_default());
                    }
                }
                StoreEffect::RequestHistoryOpen { view_kind } => {
                    cmds.push(self.build_history_open_cmd(view_kind));
                }
                StoreEffect::CancelOps(req_ids) => {
                    for target_request_id in req_ids {
                        cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                            None,
                            None,
                            Message::OpCancel(OpCancelPayload {
                                target_request_id,
                                reason: Some("viewport_superseded".into()),
                            }),
                        ))));
                    }
                }
                StoreEffect::AckDataReset { through_seq } => {
                    if let Some(seq) = through_seq {
                        cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                            None,
                            None,
                            Message::Ack(AckPayload {
                                lane: Lane::Data,
                                through_seq: seq,
                            }),
                        ))));
                    }
                }
                StoreEffect::ReplenishDataCredit(bytes) => {
                    cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                        None,
                        None,
                        Message::Credit(CreditPayload {
                            lane: Lane::Data,
                            bytes,
                        }),
                    ))));
                }
                StoreEffect::OpenDecision(payload) => {
                    if payload.kind == DecisionKind::Questionnaire
                        && let Some(mut modal) = panels::try_build_questionnaire(&payload)
                    {
                        if modal.take_bell_flag() {
                            cmds.push(AppCommand::WriteTerminalRaw("\x07".to_string()));
                        }
                        self.modals.questionnaire = Some(modal);
                        self.last_anim_tick = Some(Instant::now());
                    } else if payload.kind == DecisionKind::Form
                        && panels::is_pruner_form_decision(&payload)
                    {
                        let form = panels::build_condense_form_from_decision(&payload);
                        let req_id = payload.request_id.clone();
                        self.modals.open_metis_overlay(MetisOverlayEntry {
                            view_id: format!("pruner-{req_id}"),
                            generation: 1,
                            kind: NativeViewKind::Unknown("pruner".into()),
                            panel: ActiveMetisPanel::CondenseForm {
                                form,
                                decision_request_id: Some(req_id),
                            },
                        });
                    } else {
                        self.modals.decisions.push(DecisionModal::new(payload));
                    }
                }
                StoreEffect::CloseDecision(close) => {
                    self.modals.close_decision(&close.request_id);
                }
                StoreEffect::OpenView(payload) => {
                    if payload.kind == NativeViewKind::BgShell || payload.view_id == "bg_shell" {
                        panels::apply_bg_shell_state(&mut self.store.bg_shell, &payload.state);
                    } else {
                        self.modals.open_overlay(payload, &self.theme);
                    }
                }
                StoreEffect::PatchView(patch) => {
                    if patch.view_id == "bg_shell" {
                        panels::apply_bg_shell_state(&mut self.store.bg_shell, &patch.patch);
                    } else if self.modals.overlays.iter().any(|v| v.view_id == patch.view_id) {
                        self.modals.patch_overlay(patch, &self.theme);
                    } else if patch.patch.get("sessions").is_some() {
                        panels::apply_bg_shell_state(&mut self.store.bg_shell, &patch.patch);
                    }
                }
                StoreEffect::CloseView(close) => {
                    if close.view_id == "bg_shell" {
                        self.store.bg_shell.sessions.clear();
                        self.store.bg_shell.active_session_id = None;
                        self.store.bg_shell.folded = true;
                    } else {
                        self.modals.close_overlay(&close.view_id);
                    }
                }
                StoreEffect::ReadEditorText(req) => {
                    let reply = EditorReadTextReplyPayload {
                        request_id: req.request_id,
                        draft_rev: self.composer.draft_rev(),
                        text: self.composer.expand_text(),
                        cancelled: false,
                    };
                    cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                        None,
                        None,
                        Message::EditorReadTextReply(reply),
                    ))));
                }
                StoreEffect::SetEditorText(set) => {
                    if set.paste {
                        self.composer.insert_paste(&set.text);
                    } else {
                        self.composer.set_text(set.text);
                    }
                }
                StoreEffect::ApplyCompletionResult(res) => {
                    self.composer.apply_completion_result(res);
                }
                StoreEffect::HandleTurnAck { request_id, ack } => {
                    let matched = match (&self.pending_prompt, request_id.as_deref()) {
                        (Some((pending_id, _, _)), Some(rid)) => pending_id == rid,
                        (Some(_), None) => true,
                        (None, _) => false,
                    };
                    if matched {
                        let (req_id, submitted, attached) = self.pending_prompt.take().unwrap();
                        match ack.disposition {
                            TurnDisposition::Started | TurnDisposition::Queued | TurnDisposition::Handled => {
                                self.composer.reset_after_submit(&submitted);
                                if ack.disposition == TurnDisposition::Started {
                                    let entry_id = format!("local-{req_id}");
                                    let entry_images: Vec<EntryImage> = attached
                                        .into_iter()
                                        .map(|img| {
                                            let raw = fs::read(&img.path).ok();
                                            let id = self.store.doc.allocate_image_id();
                                            EntryImage::from_raw(
                                                id,
                                                "image/png".to_string(),
                                                Some(img.path.display().to_string()),
                                                raw.as_deref(),
                                            )
                                        })
                                        .collect();
                                    self.store.doc.push_local_entry_with_images(
                                        entry_id,
                                        EntryKind::User,
                                        submitted,
                                        entry_images,
                                        false,
                                    );
                                    self.store.doc.jump_to_bottom();
                                }
                            }
                            TurnDisposition::Error | TurnDisposition::Unknown(_) => {
                                if let Some(err) = ack.error {
                                    self.store.push_notification(NotifyLevel::Error, err);
                                }
                            }
                        }
                    } else if let Some(err) = ack.error {
                        self.store.push_notification(NotifyLevel::Error, err);
                    }
                }
                StoreEffect::HandleResponse { response } => {
                    commands::handle_control_response(self, response);
                }
                StoreEffect::HandleTreeChildren(res) => {
                    commands::handle_tree_children(self, res);
                }
                StoreEffect::RefreshGitChanges => {
                    cmds.push(AppCommand::RefreshGitChanges);
                }
                StoreEffect::SetTerminalTitle(title) => {
                    cmds.push(AppCommand::SetTitle(title));
                }
            }
        }
        let now_active = self.next_animation_interval().is_some();
        if was_idle && now_active {
            self.last_anim_tick = Some(Instant::now());
        } else if !now_active {
            self.last_anim_tick = None;
        }
        cmds
    }

    /// Handle unexpected host EOF: enter read-only copyable disconnected state, wipe secrets,
    /// cancel pending modals, and NEVER auto-replay prompts or approvals.
    pub fn handle_host_disconnected(&mut self, reason: String, diagnostics: String) {
        self.pending_prompt = None;
        self.pending_ops.clear();
        self.active_bash_entry_id = None;
        self.modals.clear_on_disconnect();
        self.store.mark_disconnected(reason, diagnostics);
    }

    /// Handle terminal resize: bump `viewport_generation` and cancel obsolete in-flight page fetches.
    pub fn handle_resize(&mut self) -> Vec<AppCommand> {
        self.selection.clear();
        let cancelled = self.store.doc.bump_viewport_generation();
        cancelled
            .into_iter()
            .map(|target_request_id| {
                AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    None,
                    None,
                    Message::OpCancel(OpCancelPayload {
                        target_request_id,
                        reason: Some("resize".into()),
                    }),
                )))
            })
            .collect()
    }

    /// Handle an explicit paste event (bracketed paste or PasteBurst flush).
    pub fn handle_paste(&mut self, text: &str) -> Vec<AppCommand> {
        match self.focus_target() {
            FocusTarget::LoginModal => {
                if let Some(login) = &mut self.modals.login {
                    for ch in text.chars() {
                        login.push_char(ch);
                    }
                }
                Vec::new()
            }
            FocusTarget::DecisionModal => {
                if let Some(q) = &mut self.modals.questionnaire
                    && !q.collapsed
                {
                    let req_id = q.request_id.clone();
                    let mut cmds = Vec::new();
                    for ch in text.chars().filter(|c| !c.is_control()) {
                        let out = if let Some(q) = &mut self.modals.questionnaire {
                            q.handle_key(metis_tui_widgets::KeyEvent::char(ch))
                        } else {
                            break;
                        };
                        cmds.extend(panels::apply_questionnaire_outcome(self, req_id.clone(), out));
                    }
                    return cmds;
                }
                if let Some(modal) = self.modals.active_decision_mut() {
                    for ch in text.chars() {
                        modal.push_char(ch);
                    }
                }
                Vec::new()
            }
            FocusTarget::SelectorModal => {
                if let Some(sel) = &mut self.modals.selector {
                    for ch in text.chars().filter(|c| !c.is_control()) {
                        match sel {
                            ActiveSelector::Model(m) => {
                                let _ = m.handle_key(metis_tui_widgets::KeyEvent::char(ch));
                            }
                            ActiveSelector::ScopedModels(s) => {
                                let _ = s.handle_key(metis_tui_widgets::KeyEvent::char(ch));
                            }
                            ActiveSelector::Resume(r) => {
                                let _ = r.handle_key(metis_tui_widgets::KeyEvent::char(ch));
                            }
                            ActiveSelector::Settings(s) => {
                                let _ = s.handle_key(metis_tui_widgets::KeyEvent::char(ch));
                            }
                            ActiveSelector::AuthLogin(a) => {
                                let _ = a.handle_key(metis_tui_widgets::KeyEvent::char(ch));
                            }
                            ActiveSelector::Hotkeys(h) => {
                                let _ = h.handle_key(metis_tui_widgets::KeyEvent::char(ch));
                            }
                            _ => {}
                        }
                    }
                }
                Vec::new()
            }
            FocusTarget::SearchOverlay => {
                for ch in text.chars().filter(|c| !c.is_control()) {
                    commands::handle_search_key(self, metis_tui_widgets::KeyEvent::char(ch));
                }
                Vec::new()
            }
            FocusTarget::OverlayView => {
                let mut cmds = Vec::new();
                for ch in text.chars().filter(|c| !c.is_control()) {
                    cmds.extend(panels::handle_metis_overlay_key(
                        self,
                        metis_tui_widgets::KeyEvent::char(ch),
                    ));
                }
                cmds
            }
            FocusTarget::BootModal => Vec::new(),
            FocusTarget::Autocomplete | FocusTarget::Composer => {
                self.composer.insert_paste(text);
                self.maybe_completion_query_cmd()
            }
        }
    }

    /// Handle a single decoded key sequence according to strict focus priority:
    /// `modal/secret > overlay > active-selection Ctrl+C > composer/autocomplete > shortcuts`.
    pub fn handle_key_sequence(&mut self, seq: &str, ctx: KeyContext, now: Instant) -> Vec<AppCommand> {
        if seq.is_empty() || is_key_release(seq) {
            return Vec::new();
        }

        // 1. Highest priority: BootDecision modal.
        if self.modals.boot.is_some() {
            return self.handle_boot_modal_key(seq, ctx);
        }

        // 2. Restricted Login secret modal (never echoes, logs, or enters composer history).
        if self.modals.login.is_some() {
            return self.handle_login_modal_key(seq, ctx);
        }

        // 2.5. Native `ask_user_question` QuestionnaireModal (Ctrl+] works even while collapsed!).
        if self.modals.questionnaire.is_some()
            && let Some(wk) = tty_seq_to_widget_key(seq, ctx)
        {
            let collapsed = self.modals.questionnaire.as_ref().is_some_and(|q| q.collapsed);
            if !collapsed || wk.is_ctrl(']') {
                let (req_id, outcome) = {
                    let q = self.modals.questionnaire.as_mut().unwrap();
                    (q.request_id.clone(), q.handle_key(wk))
                };
                return panels::apply_questionnaire_outcome(self, req_id, outcome);
            }
        }

        // 3. Runtime extension/permission Decision modal.
        if !self.modals.decisions.is_empty() {
            return self.handle_decision_modal_key(seq, ctx);
        }

        // 3.5. Active Pi interactive selector modal (`/model`, `/tree`, `/resume`, `/settings`, etc.).
        if self.modals.selector.is_some() {
            if let Some(wk) = tty_seq_to_widget_key(seq, ctx) {
                return commands::handle_selector_key(self, wk);
            }
            return Vec::new();
        }

        // 4. Native floating Metis overlay panel (`btw`, `agents`, `goal`, `pruner`, `mcp`).
        if !self.modals.overlays.is_empty() {
            if let Some(wk) = tty_seq_to_widget_key(seq, ctx) {
                return panels::handle_metis_overlay_key(self, wk);
            }
            return Vec::new();
        }

        // 5. Active selection Ctrl+C: copy semantic text & preserve Composer draft!
        if matches_key(seq, "ctrl+c", ctx) && self.selection.has_selection() {
            let copied = self.selection.extract_text(&self.last_transcript_rows);
            self.selection.clear();
            if let Some(text) = copied {
                let chars = text.chars().count();
                self.store
                    .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
                return vec![AppCommand::CopyToClipboard(text)];
            }
            return Vec::new();
        }

        // 5.5. Transcript SearchOverlay (`Ctrl+Shift+F`).
        if self.modals.search.is_some() {
            if matches_key(seq, "ctrl+shift+f", ctx) {
                commands::open_search_overlay(self);
                return Vec::new();
            }
            if let Some(wk) = tty_seq_to_widget_key(seq, ctx) {
                commands::handle_search_key(self, wk);
            }
            return Vec::new();
        }

        // 6. Double Ctrl+C exit (or clear non-empty draft on first Ctrl+C).
        if matches_key(seq, "ctrl+c", ctx) {
            self.last_esc_at = None;
            return self.handle_ctrl_c(now);
        }

        // Any other key resets the double Ctrl+C arm timer.
        self.last_ctrl_c_at = None;

        // 7. Focus-aware Escape routing: selection -> autocomplete -> abort run/bash -> double-Esc `/tree`.
        if matches_key(seq, "escape", ctx) {
            if self.selection.has_selection() {
                self.selection.clear();
                self.last_esc_at = None;
                return Vec::new();
            }
            if self.composer.autocomplete.take().is_some() {
                self.last_esc_at = None;
                return Vec::new();
            }
            if let Some(run_id) = self.store.active_run_id.clone() {
                self.last_esc_at = None;
                self.store.stopping_run = true;
                let id = self.next_req_id("abort");
                return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    Some(id),
                    None,
                    Message::TurnAbort(TurnAbortPayload {
                        target_run_id: Some(run_id),
                    }),
                )))];
            }
            if self.active_bash_entry_id.is_some() {
                self.last_esc_at = None;
                let id = self.next_req_id("abortbash");
                return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    Some(id),
                    None,
                    Message::AbortBash(SessionOpPayload {
                        params: serde_json::json!({}),
                    }),
                )))];
            }
            if self.composer.is_empty() {
                if self
                    .last_esc_at
                    .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_ESC_WINDOW)
                {
                    self.last_esc_at = None;
                    return commands::open_tree_selector(self);
                }
                self.last_esc_at = Some(now);
            } else {
                self.last_esc_at = None;
            }
            return Vec::new();
        }
        self.last_esc_at = None;

        // 8. Global shortcuts.
        if matches_key(seq, "ctrl+l", ctx) {
            return commands::open_model_selector(self);
        }
        if matches_key(seq, "ctrl+shift+p", ctx) || matches_key(seq, "shift+ctrl+p", ctx) {
            return commands::cycle_model(self, CycleDirection::Backward);
        }
        if matches_key(seq, "ctrl+p", ctx) {
            return commands::cycle_model(self, CycleDirection::Forward);
        }
        if matches_key(seq, "shift+tab", ctx) {
            return commands::cycle_thinking_level(self);
        }
        if matches_key(seq, "ctrl+x", ctx) {
            return commands::copy_selection_or_latest_assistant(self);
        }
        if matches_key(seq, "ctrl+shift+f", ctx) {
            commands::open_search_overlay(self);
            return Vec::new();
        }
        if matches_key(seq, "ctrl+up", ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.jump_to_prompt(-1, view_h);
            return Vec::new();
        }
        if matches_key(seq, "ctrl+down", ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.jump_to_prompt(1, view_h);
            return Vec::new();
        }
        if matches_key(seq, "ctrl+o", ctx) {
            let expanded = self.store.toggle_tools_expanded();
            self.store.push_notification(
                NotifyLevel::Info,
                if expanded { "Tool outputs expanded" } else { "Tool outputs collapsed" },
            );
            return Vec::new();
        }
        if matches_key(seq, "ctrl+t", ctx) {
            let mode = self.store.cycle_thinking_mode();
            let label = match mode {
                ThinkingDisplayMode::Hidden => "Thinking hidden",
                ThinkingDisplayMode::Peek => "Thinking peek (last lines)",
                ThinkingDisplayMode::Expanded => "Thinking expanded",
            };
            self.store.push_notification(NotifyLevel::Info, label);
            return Vec::new();
        }
        if matches_key(seq, "ctrl+v", ctx) || matches_key(seq, "alt+v", ctx) {
            return vec![AppCommand::PasteFromClipboard];
        }
        if matches_key(seq, "ctrl+g", ctx) {
            return vec![AppCommand::OpenExternalEditor];
        }
        if matches_key(seq, "ctrl+z", ctx) {
            return vec![AppCommand::Suspend];
        }
        // Background shell shortcuts (`alt+w`, `alt+q`, `alt+e`, `alt+r`).
        if !self.store.bg_shell.sessions.is_empty()
            && let Some(wk) = tty_seq_to_widget_key(seq, ctx)
            && let Some(act) = self.store.bg_shell.handle_key(wk)
        {
            return panels::handle_bg_shell_action(self, act);
        }
        if matches_key(seq, "pageUp", ctx) {
            let step = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.scroll_by(-(step as i32), step);
            return self.maybe_prefetch_older_cmd(step);
        }
        if matches_key(seq, "pageDown", ctx) {
            let step = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.scroll_by(step as i32, step);
            return Vec::new();
        }

        // 9. Autocomplete navigation & acceptance.
        if self.composer.autocomplete.is_some() {
            if matches_key(seq, "up", ctx) {
                if let Some(m) = &mut self.composer.autocomplete {
                    m.move_up();
                }
                return Vec::new();
            }
            if matches_key(seq, "down", ctx) {
                if let Some(m) = &mut self.composer.autocomplete {
                    m.move_down();
                }
                return Vec::new();
            }
            if matches_key(seq, "tab", ctx) || matches_key(seq, "enter", ctx) {
                self.composer.accept_completion();
                return Vec::new();
            }
        }

        // 10. Composer editing & submission.
        self.handle_composer_key(seq, ctx)
    }

    /// Handle parsed mouse event (wheel acceleration, scrollbar drag, transcript semantic selection).
    pub fn handle_mouse(
        &mut self,
        event: MouseEvent,
        wheel: &mut WheelScrollAccelerator,
        now: Instant,
    ) -> Vec<AppCommand> {
        if self.modals.boot.is_some()
            || self.modals.login.is_some()
            || !self.modals.decisions.is_empty()
        {
            return Vec::new();
        }
        if let Some(q) = &self.modals.questionnaire {
            let expanded = !q.collapsed;
            let collapsed_bar_y = self.last_geometry.dock.y.saturating_sub(1);
            let hits_collapsed_bar = q.collapsed && event.y == collapsed_bar_y;
            if expanded || hits_collapsed_bar {
                let mut w_ev = tty_mouse_to_widget_mouse(event, None);
                if event.action == MouseAction::Press && event.button == MouseButton::Left {
                    self.last_left_press = Some((event.x, event.y));
                } else if event.action == MouseAction::Release
                    && self.last_left_press.take() == Some((event.x, event.y))
                {
                    w_ev.button = WidgetMouseButton::Left;
                    w_ev.kind = WidgetMouseKind::Click;
                }
                let (req_id, outcome) = {
                    let q_mut = self.modals.questionnaire.as_mut().unwrap();
                    (q_mut.request_id.clone(), q_mut.handle_mouse(w_ev))
                };
                return panels::apply_questionnaire_outcome(self, req_id, outcome);
            }
        }
        if self.modals.selector.is_some() {
            let mut w_ev = tty_mouse_to_widget_mouse(event, None);
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = Some((event.x, event.y));
            } else if event.action == MouseAction::Release
                && self.last_left_press.take() == Some((event.x, event.y))
            {
                w_ev.button = WidgetMouseButton::Left;
                w_ev.kind = WidgetMouseKind::Click;
            }
            return commands::handle_selector_mouse(self, w_ev);
        }
        if !self.modals.overlays.is_empty() {
            let mut w_ev = tty_mouse_to_widget_mouse(event, None);
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = Some((event.x, event.y));
            } else if event.action == MouseAction::Release
                && self.last_left_press.take() == Some((event.x, event.y))
            {
                w_ev.button = WidgetMouseButton::Left;
                w_ev.kind = WidgetMouseKind::Click;
            }
            return panels::handle_metis_overlay_mouse(self, w_ev);
        }

        let transcript = self.last_geometry.transcript;
        if self.modals.search.is_some()
            && !transcript.is_empty()
            && event.y == transcript.y
            && event.x >= transcript.x
            && event.x < transcript.right()
        {
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = Some((event.x, event.y));
                return Vec::new();
            }
            if event.action == MouseAction::Release
                && self.last_left_press.take() == Some((event.x, event.y))
            {
                let click = tty_mouse_to_widget_mouse(event, Some(WidgetMouseKind::Click));
                let _ = commands::handle_search_mouse(self, WidgetMouseEvent {
                    button: WidgetMouseButton::Left,
                    ..click
                });
                return Vec::new();
            }
        }
        let scrollbar = self.last_geometry.scrollbar;
        let footer = self.last_geometry.footer;
        let view_h = usize::from(transcript.height.max(1));

        // Interactive CodexFooter click/disclosure handling (`CodexFooter` tracks Press/Release natively).
        if !footer.is_empty() && footer.contains(event.x, event.y) {
            let w_ev = tty_mouse_to_widget_mouse(event, None);
            let mut cmds = Vec::new();
            if let Some(FooterAction::OpenGoal) = self.store.footer.handle_mouse(w_ev) {
                let req_id = self.next_req_id("act");
                cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    Some(req_id),
                    None,
                    Message::Action(ActionPayload {
                        target: "goal".to_string(),
                        generation: 0,
                        kind: "open".to_string(),
                        payload: serde_json::json!({}),
                    }),
                ))));
            }
            if !cmds.is_empty() || matches!(event.action, MouseAction::Press | MouseAction::Release) {
                return cmds;
            }
        }

        // Wheel scrolling.
        let now_ms = now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0;
        if let Some(delta) = wheel.signed_delta(&event, now_ms) {
            self.selection.clear();
            self.store.doc.scroll_by(delta, view_h);
            return if delta < 0 {
                self.maybe_prefetch_older_cmd(view_h)
            } else {
                Vec::new()
            };
        }

        match event.action {
            MouseAction::Press if event.button == MouseButton::Left => {
                self.last_left_press = Some((event.x, event.y));
                if !scrollbar.is_empty() && scrollbar.contains(event.x, event.y) {
                    self.selection.clear();
                    self.selection.dragging_scrollbar = true;
                    let ratio = f64::from(event.y.saturating_sub(scrollbar.y))
                        / f64::from(scrollbar.height.saturating_sub(1).max(1));
                    self.store.doc.jump_to_ratio(ratio, view_h);
                    return self.maybe_prefetch_older_cmd(view_h);
                }
                if transcript.contains(event.x, event.y) {
                    let col = usize::from(event.x - transcript.x);
                    let row = usize::from(event.y - transcript.y);
                    self.selection
                        .on_transcript_press(col, row, &self.last_transcript_rows, now);
                } else {
                    self.selection.clear();
                }
            }
            MouseAction::Drag if event.button == MouseButton::Left => {
                if self.selection.dragging_scrollbar && !scrollbar.is_empty() {
                    let clamped_y = event.y.clamp(scrollbar.y, scrollbar.bottom().saturating_sub(1));
                    let ratio = f64::from(clamped_y - scrollbar.y)
                        / f64::from(scrollbar.height.saturating_sub(1).max(1));
                    self.store.doc.jump_to_ratio(ratio, view_h);
                    return self.maybe_prefetch_older_cmd(view_h);
                }
                if self.selection.dragging && !transcript.is_empty() {
                    let cx = event.x.clamp(transcript.x, transcript.right().saturating_sub(1));
                    let cy = event.y.clamp(transcript.y, transcript.bottom().saturating_sub(1));
                    self.selection
                        .on_transcript_drag(usize::from(cx - transcript.x), usize::from(cy - transcript.y));
                }
            }
            MouseAction::Release => {
                let clicked_pos = self.last_left_press.take();
                self.selection.on_release();
                if clicked_pos == Some((event.x, event.y)) {
                    let click_ev = WidgetMouseEvent {
                        x: event.x,
                        y: event.y,
                        button: WidgetMouseButton::Left,
                        kind: WidgetMouseKind::Click,
                        modifiers: tty_mouse_to_widget_mouse(event, None).modifiers,
                    };
                    if let Some(SubagentWidgetAction::OpenAgent(agent_id)) =
                        self.store.subagent_widget.handle_mouse(click_ev)
                    {
                        return panels::open_subagent_viewer_for(self, agent_id);
                    }
                    if let Some(act) = self.store.bg_shell.handle_mouse(click_ev) {
                        return panels::handle_bg_shell_action(self, act);
                    }
                    if transcript.contains(event.x, event.y) {
                        let local_row = usize::from(event.y - transcript.y);
                        if let Some(card) = self
                            .last_clickable_cards
                            .iter()
                            .find(|c| {
                                local_row >= c.start_row_in_viewport
                                    && local_row < c.end_row_in_viewport
                            })
                            .cloned()
                            && card.custom_type == "goal-judge-summary"
                        {
                            self.selection.clear();
                            return panels::open_goal_judge_from_entry(self, &card.entry_id);
                        }
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_ctrl_c(&mut self, now: Instant) -> Vec<AppCommand> {
        let double_pressed = self
            .last_ctrl_c_at
            .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_CTRL_C_WINDOW);
        if double_pressed {
            self.should_quit = true;
            return vec![AppCommand::Quit {
                exit_dump: self.exit_dump,
            }];
        }
        if !self.composer.is_empty() {
            self.composer.clear();
        }
        self.last_ctrl_c_at = Some(now);
        self.store
            .push_notification(NotifyLevel::Info, "Press Ctrl+C again to exit");
        Vec::new()
    }

    fn handle_boot_modal_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        let Some(modal) = &mut self.modals.boot else {
            return Vec::new();
        };
        if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
            let reply = modal.cancel("user_cancelled");
            self.modals.boot = None;
            return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                None,
                None,
                Message::BootReply(reply),
            )))];
        }
        if matches_key(seq, "up", ctx) || seq == "k" {
            modal.move_up();
            return Vec::new();
        }
        if matches_key(seq, "down", ctx) || seq == "j" {
            modal.move_down();
            return Vec::new();
        }
        if seq.len() == 1 {
            let b = seq.as_bytes()[0];
            if (b'1'..=b'9').contains(&b) {
                modal.select_index((b - b'1') as usize);
                return Vec::new();
            }
        }
        if matches_key(seq, "enter", ctx)
            && let Some(reply) = modal.confirm_selected()
        {
            self.modals.boot = None;
            return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                None,
                None,
                Message::BootReply(reply),
            )))];
        }
        Vec::new()
    }

    fn handle_login_modal_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        let Some(login) = &mut self.modals.login else {
            return Vec::new();
        };
        if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
            let login_id = login.login_id.clone();
            login.wipe_secret();
            self.modals.login = None;
            if let Some(lid) = login_id {
                return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    None,
                    None,
                    Message::AuthLoginCancel(AuthLoginCancelPayload { login_id: lid }),
                )))];
            }
            return Vec::new();
        }
        if matches_key(seq, "backspace", ctx) {
            login.backspace();
            return Vec::new();
        }
        if matches_key(seq, "enter", ctx) {
            let login_id = login.login_id.clone();
            let secret = login.take_secret();
            if secret.is_empty() {
                return Vec::new();
            }
            self.modals.login = None;
            if let Some(lid) = login_id {
                return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    None,
                    None,
                    Message::AuthLoginReply(AuthLoginReplyPayload {
                        login_id: lid,
                        value: Some(secret),
                        cancelled: false,
                    }),
                )))];
            }
            self.store
                .push_notification(NotifyLevel::Info, "Credential submitted to backend login flow");
            return Vec::new();
        }
        if let Some(ch) = extract_plain_char(seq) {
            login.push_char(ch);
        }
        Vec::new()
    }

    fn handle_decision_modal_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        let Some(modal) = self.modals.active_decision_mut() else {
            return Vec::new();
        };
        if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
            let reply = modal.cancel();
            self.modals.decisions.pop();
            return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                None,
                None,
                Message::DecisionReply(reply),
            )))];
        }
        if matches_key(seq, "tab", ctx) {
            modal.next_field();
            return Vec::new();
        }
        if matches_key(seq, "shift+tab", ctx) {
            modal.prev_field();
            return Vec::new();
        }
        if matches_key(seq, "up", ctx) {
            modal.move_up();
            return Vec::new();
        }
        if matches_key(seq, "down", ctx) {
            modal.move_down();
            return Vec::new();
        }
        if matches_key(seq, "left", ctx) || matches_key(seq, "right", ctx) {
            modal.next_field();
            return Vec::new();
        }
        if matches_key(seq, "backspace", ctx) {
            modal.backspace();
            return Vec::new();
        }
        if modal.payload.kind == DecisionKind::Editor {
            if matches_key(seq, "ctrl+s", ctx) || matches_key(seq, "ctrl+d", ctx) {
                if let Ok(reply) = modal.submit() {
                    self.modals.decisions.pop();
                    return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                        None,
                        None,
                        Message::DecisionReply(reply),
                    )))];
                }
                return Vec::new();
            }
            if matches_key(seq, "enter", ctx) {
                modal.push_char('\n');
                return Vec::new();
            }
        } else if matches_key(seq, "enter", ctx) || matches_key(seq, "ctrl+s", ctx) {
            if let Ok(reply) = modal.submit() {
                self.modals.decisions.pop();
                return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    None,
                    None,
                    Message::DecisionReply(reply),
                )))];
            }
            return Vec::new();
        }
        if let Some(ch) = extract_plain_char(seq) {
            modal.push_char(ch);
        }
        Vec::new()
    }

    fn handle_composer_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        if matches_key(seq, "shift+enter", ctx)
            || matches_key(seq, "alt+enter", ctx)
            || matches_key(seq, "ctrl+j", ctx)
        {
            self.composer.insert_newline();
            return Vec::new();
        }
        if matches_key(seq, "enter", ctx) {
            match self.composer.handle_enter() {
                EnterOutcome::InsertedNewline => return Vec::new(),
                EnterOutcome::Submit(text) => {
                    let trimmed = text.trim();
                    let attached_refs = self.composer.build_attachment_refs();
                    if trimmed.is_empty() && attached_refs.is_empty() {
                        return Vec::new();
                    }
                    if attached_refs.is_empty()
                        && let Some(cmd_results) = commands::dispatch_composer_command(self, &text)
                    {
                        return cmd_results;
                    }
                    if self.store.connection.is_disconnected() {
                        self.store.push_notification(
                            NotifyLevel::Error,
                            "Backend disconnected — cannot submit prompts in read-only mode",
                        );
                        return Vec::new();
                    }
                    let req_id = self.next_req_id("turn");
                    let attached_files = self.composer.attached_images().to_vec();
                    self.pending_prompt = Some((req_id.clone(), text.clone(), attached_files));
                    return vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                        Some(req_id),
                        None,
                        Message::TurnPrompt(TurnPromptPayload {
                            text,
                            images: attached_refs,
                            expand_templates: None,
                        }),
                    )))];
                }
            }
        }

        if matches_key(seq, "backspace", ctx) {
            self.composer.backspace();
            return self.maybe_completion_query_cmd();
        }
        if matches_key(seq, "delete", ctx) {
            self.composer.delete_forward();
            return self.maybe_completion_query_cmd();
        }
        if matches_key(seq, "alt+left", ctx) || matches_key(seq, "ctrl+left", ctx) || matches_key(seq, "alt+b", ctx) {
            self.composer.move_word_left();
            return Vec::new();
        }
        if matches_key(seq, "alt+right", ctx) || matches_key(seq, "ctrl+right", ctx) || matches_key(seq, "alt+f", ctx) {
            self.composer.move_word_right();
            return Vec::new();
        }
        if matches_key(seq, "left", ctx) {
            self.composer.move_left();
            return Vec::new();
        }
        if matches_key(seq, "right", ctx) {
            self.composer.move_right();
            return Vec::new();
        }
        if matches_key(seq, "up", ctx) {
            self.composer.move_up();
            return Vec::new();
        }
        if matches_key(seq, "down", ctx) {
            self.composer.move_down();
            return Vec::new();
        }
        if matches_key(seq, "home", ctx) || matches_key(seq, "ctrl+a", ctx) {
            self.composer.move_line_start();
            return Vec::new();
        }
        if matches_key(seq, "end", ctx) || matches_key(seq, "ctrl+e", ctx) {
            self.composer.move_line_end();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+k", ctx) {
            self.composer.kill_to_line_end();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+u", ctx) {
            self.composer.kill_to_line_start();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+w", ctx) || matches_key(seq, "alt+backspace", ctx) {
            self.composer.kill_word_backward();
            return Vec::new();
        }
        if matches_key(seq, "alt+d", ctx) {
            self.composer.kill_word_forward();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+y", ctx) {
            self.composer.yank();
            return Vec::new();
        }
        if matches_key(seq, "alt+y", ctx) {
            self.composer.yank_pop();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+-", ctx) || matches_key(seq, "ctrl+_", ctx) {
            self.composer.undo();
            return Vec::new();
        }

        if let Some(ch) = extract_plain_char(seq) {
            self.composer.insert_char(ch);
            return self.maybe_completion_query_cmd();
        }
        Vec::new()
    }

    fn build_history_open_cmd(&mut self, view_kind: HistoryViewKind) -> AppCommand {
        let req_id = self.next_req_id("hopen");
        let viewport_generation = self.store.doc.register_page_request(req_id.clone(), PageDirection::Initial);
        AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
            Some(req_id),
            None,
            Message::HistoryOpen(HistoryOpenPayload {
                view_kind,
                anchor_entry_id: None,
                max_items: self.store.limits.max_page_items.min(DEFAULT_MAX_PAGE_ITEMS),
                max_bytes: self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES),
                viewport_generation,
            }),
        )))
    }

    fn maybe_prefetch_older_cmd(&mut self, viewport_height: usize) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() || !self.store.doc.should_prefetch_older(viewport_height) {
            return Vec::new();
        }
        let (Some(snapshot), Some(cursor)) = (
            self.store.doc.snapshot().cloned(),
            self.store.doc.older_cursor().map(ToString::to_string),
        ) else {
            return Vec::new();
        };
        let req_id = self.next_req_id("hbefore");
        let viewport_generation = self.store.doc.register_page_request(req_id.clone(), PageDirection::Before);
        vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
            Some(req_id),
            None,
            Message::HistoryBefore(HistoryPageRequestPayload {
                snapshot,
                cursor,
                max_items: self.store.limits.max_page_items.min(DEFAULT_MAX_PAGE_ITEMS),
                max_bytes: self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES),
                viewport_generation,
            }),
        )))]
    }

    fn maybe_completion_query_cmd(&mut self) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() || !self.store.connection.is_ready() {
            self.composer.autocomplete = None;
            self.pending_search = None;
            return Vec::new();
        }
        let Some(query) = self.composer.detect_completion_query(self.store.session_epoch) else {
            self.composer.autocomplete = None;
            self.pending_search = None;
            return Vec::new();
        };
        let req_id = self.next_req_id("comp");
        let trigger = query.trigger.clone();
        let prefix = query.prefix.clone();
        let draft_rev = query.draft_rev;
        let cursor = query.cursor;
        let limit = query.limit;
        let host_env = WireEnvelope::control(Some(req_id), None, Message::CompletionQuery(query));

        if trigger == CompletionTrigger::Mention && self.search_daemon_enabled {
            let token_utf16_len = 1u32.saturating_add(prefix.encode_utf16().count() as u32);
            let replace_start = cursor.saturating_sub(token_utf16_len);
            self.pending_search = Some(PendingSearchQuery {
                daemon_gen: None,
                draft_rev,
                replace_start,
                replace_end: cursor,
                fallback_envelope: host_env,
            });
            return vec![AppCommand::QuerySearchDaemon {
                query: prefix,
                limit,
            }];
        }

        self.pending_search = None;
        vec![AppCommand::SendEnvelope(Box::new(host_env))]
    }
}

fn extract_plain_char(seq: &str) -> Option<char> {
    if let Some(ch) = decode_printable_key(seq) {
        return Some(ch);
    }
    let mut chars = seq.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return None;
    };
    if ch.is_control() { None } else { Some(ch) }
}

/// Write copied text atomically to `METIS_CLIPBOARD_SINK` (if set) or bounded OSC 52 (`<= 100 KiB`)
/// via `metis_tui_visual::clipboard`.
pub fn copy_to_clipboard(
    text: &str,
    env: &impl EnvLookup,
    write_raw: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(sink_path) = env.get(ENV_METIS_CLIPBOARD_SINK)
        && !sink_path.trim().is_empty()
    {
        return write_atomic_sink(std::path::Path::new(&sink_path), text).map_err(clipboard_err_to_io);
    }
    let target = if env.get("TMUX").is_some() {
        Osc52Target::TmuxPassthrough
    } else if env.get("STY").is_some() {
        Osc52Target::ScreenPassthrough
    } else {
        Osc52Target::Direct
    };
    let seq = format_osc52(text, target).map_err(clipboard_err_to_io)?;
    write_raw(seq.as_bytes())
}

fn clipboard_err_to_io(err: ClipboardError) -> io::Error {
    let kind = match err {
        ClipboardError::PayloadTooLarge { .. } => io::ErrorKind::InvalidInput,
        ClipboardError::Unavailable(_) => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, err.to_string())
}

/// Pause gate ensuring the blocking stdin reader thread is NOT reading when the TTY is lent to `$EDITOR` or `Ctrl+Z`.
struct StdinPauseGate {
    paused: AtomicBool,
    in_read: Mutex<bool>,
    cv: Condvar,
}

impl StdinPauseGate {
    fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            in_read: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn pause_and_wait(&self) {
        self.paused.store(true, Ordering::Release);
        if let Ok(mut guard) = self.in_read.lock() {
            while *guard {
                guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::Release);
        self.cv.notify_all();
    }
}

enum StdinMsg {
    Bytes(Vec<u8>),
    Resize,
}

/// Optional non-blocking native daemon clients (`metis_serve_ipc` & `metis_search_daemon`).
struct NativeServicesRuntime {
    serve: Option<ServeIpcClient>,
    search: Option<SearchDaemonClient>,
    git_pending: bool,
    search_pending: bool,
}

impl NativeServicesRuntime {
    fn from_env(env: &impl EnvLookup) -> Self {
        let serve = resolve_serve_ipc_endpoint(env).map(ServeIpcClient::new);
        let search = resolve_search_daemon_endpoint(env).map(SearchDaemonClient::new);
        Self {
            serve,
            search,
            git_pending: false,
            search_pending: false,
        }
    }

    fn has_search(&self) -> bool {
        self.search.is_some()
    }

    fn has_pending_poll(&self) -> bool {
        self.git_pending || self.search_pending
    }

    fn request_git(&mut self, cwd: PathBuf) {
        if let Some(client) = &self.serve {
            client.request_git_changes(cwd);
            self.git_pending = true;
        }
    }

    fn request_search(&mut self, state: &mut AppState, query: String, limit: u32) -> Option<AppCommand> {
        if let Some(client) = &self.search {
            let daemon_gen = client.request_file_search(state.cwd_path.clone(), query, limit);
            state.set_pending_search_daemon_gen(daemon_gen);
            self.search_pending = true;
            None
        } else {
            state.apply_search_daemon_result(ServiceOutcome::Unavailable("disabled".into()))
        }
    }

    /// Drain any ready non-blocking outcomes from native daemons.
    fn poll(&mut self, state: &mut AppState) -> (bool, Vec<AppCommand>) {
        let mut dirty = false;
        let mut cmds = Vec::new();
        if self.git_pending
            && let Some(client) = &self.serve
            && let Some(outcome) = client.poll_git_changes()
        {
            self.git_pending = false;
            if matches!(outcome, ServiceOutcome::Ready(_)) {
                dirty = true;
            }
            state.apply_git_changes(outcome);
        }
        if self.search_pending
            && let Some(client) = &self.search
            && let Some(outcome) = client.poll_file_search()
        {
            self.search_pending = false;
            dirty = true;
            if let Some(cmd) = state.apply_search_daemon_result(outcome) {
                cmds.push(cmd);
            }
        }
        (dirty, cmds)
    }
}

fn find_bundled_native_tool(subpath: &str) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(7) {
            let candidate = ancestor.join("assets").join("native-tools").join(subpath);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(6) {
            let candidate = ancestor.join("assets").join("native-tools").join(subpath);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_serve_ipc_endpoint(env: &impl EnvLookup) -> Option<String> {
    if let Some(ep) = env.get("METIS_SERVE_IPC_ENDPOINT").filter(|s| !s.trim().is_empty()) {
        return Some(ep);
    }
    let rel = if cfg!(windows) {
        "helper/win32-x64/metis_serve_ipc.exe"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "helper/darwin-arm64/metis_serve_ipc"
        } else {
            "helper/darwin-x64/metis_serve_ipc"
        }
    } else {
        "helper/linux-x64/metis_serve_ipc"
    };
    let bin = find_bundled_native_tool(rel)?;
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
    let rel = if cfg!(windows) {
        "search/win32-x64/metis_search_daemon.exe"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "search/darwin-arm64/metis_search_daemon"
        } else {
            "search/darwin-x64/metis_search_daemon"
        }
    } else {
        "search/linux-x64/metis_search_daemon"
    };
    let bin = find_bundled_native_tool(rel)?;
    Some(shared_search_daemon_endpoint(&bin.to_string_lossy()))
}

/// Launch interactive Fullscreen Rust TUI with an isolated paired Node headless host.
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
    let endpoint = IpcEndpoint::for_invocation()?;
    let launch_cfg = BackendLaunchConfig::new(host_cmd, endpoint, release.clone(), cwd.clone(), passthrough_args);

    let (mut supervisor, mut ipc) = BackendSupervisor::spawn_and_connect(launch_cfg)
        .await
        .map_err(|e: BackendError| Box::new(e) as Box<dyn std::error::Error>)?;

    #[cfg(unix)]
    let native_tty = NativeTty::stdio();
    #[cfg(windows)]
    let native_tty = NativeTty::stdio()?;

    let mut tty = TtySession::new(native_tty, &env, SessionOptions::default()).with_global_panic_restore();
    tty.start(&env)?;
    let _ = tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());

    let mut services = NativeServicesRuntime::from_env(&env);
    let mut state = AppState::new(cwd.display().to_string(), exit_dump_enabled(&env));
    state.store.doc.set_kitty_graphics(detect_kitty_graphics(&env));
    state.search_daemon_enabled = services.has_search();
    services.request_git(cwd.clone());

    let mut clipboard = ClipboardSession::new(ClipboardEnv::detect());
    let hello = state.build_hello_envelope(release);
    ipc.send_control(hello.id.clone(), hello.message).await?;

    let emitter = DiffEmitter::new(DiffOptions::default());
    let mut wheel = WheelScrollAccelerator::from_env(WheelScrollLines::Auto, &env);
    let mut paste_burst = PasteBurst::new();

    // Dedicated stdin reader thread with pause gate so $EDITOR / Ctrl+Z never race stdin.
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<StdinMsg>(64);
    let stop_reader = Arc::new(AtomicBool::new(false));
    let pause_gate = Arc::new(StdinPauseGate::new());
    let reader_handle = spawn_stdin_reader_thread(stdin_tx, Arc::clone(&stop_reader), Arc::clone(&pause_gate));

    let mut size = tty.size().unwrap_or_default();
    let (buf, ansi) = state.render_ansi(None, size.cols, size.rows, &emitter);
    tty.write_frame(ansi.as_bytes())?;
    let mut prev_frame: Option<CellBuffer> = Some(buf);
    tty.pacer_mut().mark_emitted(Instant::now());

    let mut next_anim_at: Option<Instant> = None;

    while !state.should_quit {
        let now = Instant::now();
        next_anim_at = clamp_animation_deadline(next_anim_at, now, state.next_animation_interval());
        let service_deadline = services.has_pending_poll().then_some(now + SERVICE_POLL_INTERVAL);
        let wait_until = [
            tty.next_deadline(),
            paste_burst.handoff_deadline(),
            next_anim_at,
            service_deadline,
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

        tokio::select! {
            Some(msg) = stdin_rx.recv() => {
                match msg {
                    StdinMsg::Bytes(bytes) => {
                        let ts = Instant::now();
                        let events = tty.feed_bytes(&bytes, ts)?;
                        let cmds = process_stdin_events(&mut state, events, tty.key_context(), &mut wheel, &mut paste_burst, ts);
                        execute_commands(
                            &mut state, cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                            &env, &pause_gate, &mut prev_frame, &mut size,
                        )?;
                        tty.pacer_mut().request_immediate(Instant::now());
                    }
                    StdinMsg::Resize => {
                        if let Ok(new_size) = tty.size()
                            && new_size != size
                        {
                            size = new_size;
                            prev_frame = None;
                            let _ = tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());
                            let cmds = state.handle_resize();
                            execute_commands(
                                &mut state, cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                                &env, &pause_gate, &mut prev_frame, &mut size,
                            )?;
                            tty.pacer_mut().request_immediate(Instant::now());
                        }
                    }
                }
            }
            Some(ev) = ipc.recv() => {
                match ev {
                    IpcEvent::Envelope(env_msg) => {
                        let cmds = state.handle_host_envelope(*env_msg);
                        execute_commands(
                            &mut state, cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                            &env, &pause_gate, &mut prev_frame, &mut size,
                        )?;
                        tty.pacer_mut().schedule(Instant::now());
                    }
                    IpcEvent::Binary(bin) => {
                        if bin.kind == metis_tui_protocol::BinaryBlobKind::Image
                            && let Some(last_id) = state.store.doc.entries().last().map(|e| e.id.clone())
                        {
                            let _ = state.store.doc.attach_image_to_entry(
                                &last_id,
                                "image/png".into(),
                                None,
                                Some(&bin.payload),
                            );
                            tty.pacer_mut().schedule(Instant::now());
                        }
                    }
                    IpcEvent::ProtocolError(msg) => {
                        state.store.push_notification(NotifyLevel::Error, format!("Protocol error: {msg}"));
                        tty.pacer_mut().schedule(Instant::now());
                    }
                    IpcEvent::Disconnected { reason } => {
                        let diag = supervisor.diagnostics_snapshot();
                        state.handle_host_disconnected(reason, diag);
                        tty.pacer_mut().request_immediate(Instant::now());
                    }
                }
            }
            _ = timer_fut => {}
        }

        // Flush StdinBuffer, keyboard negotiation, PasteBurst, animations, and native daemon polls.
        let ts = Instant::now();
        let timed_events = tty.tick_timeouts(ts)?;
        if !timed_events.is_empty() {
            let cmds = process_stdin_events(&mut state, timed_events, tty.key_context(), &mut wheel, &mut paste_burst, ts);
            execute_commands(
                &mut state, cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                &env, &pause_gate, &mut prev_frame, &mut size,
            )?;
            tty.pacer_mut().request_immediate(Instant::now());
        }
        match paste_burst.flush_if_due(ts) {
            FlushResult::Paste(text) => {
                let cmds = state.handle_paste(&text);
                execute_commands(
                    &mut state, cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                    &env, &pause_gate, &mut prev_frame, &mut size,
                )?;
                tty.pacer_mut().request_immediate(Instant::now());
            }
            FlushResult::Typed(ch) => {
                let s = ch.to_string();
                let cmds = state.handle_key_sequence(&s, tty.key_context(), ts);
                execute_commands(
                    &mut state, cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                    &env, &pause_gate, &mut prev_frame, &mut size,
                )?;
                tty.pacer_mut().request_immediate(Instant::now());
            }
            FlushResult::None => {}
        }

        if let Some(due) = next_anim_at
            && ts >= due
        {
            next_anim_at = state.next_animation_interval().map(|d| ts + d);
            let (anim_dirty, anim_cmds) = state.tick_animations(ts);
            if !anim_cmds.is_empty() {
                execute_commands(
                    &mut state, anim_cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                    &env, &pause_gate, &mut prev_frame, &mut size,
                )?;
            }
            if anim_dirty {
                tty.pacer_mut().schedule(ts);
            }
        }

        let (svc_dirty, svc_cmds) = services.poll(&mut state);
        if !svc_cmds.is_empty() {
            execute_commands(
                &mut state, svc_cmds, &ipc, &mut tty, &mut clipboard, &mut services,
                &env, &pause_gate, &mut prev_frame, &mut size,
            )?;
        }
        if svc_dirty {
            tty.pacer_mut().schedule(Instant::now());
        }

        if tty.pacer_mut().take_due(Instant::now()).is_some() {
            let (next_buf, ansi) = state.render_ansi(prev_frame.as_ref(), size.cols, size.rows, &emitter);
            if !ansi.is_empty() {
                tty.write_frame(ansi.as_bytes())?;
            }
            prev_frame = Some(next_buf);
        }
    }

    stop_reader.store(true, Ordering::Release);
    pause_gate.resume();
    // Drop receiver BEFORE joining so a full channel never deadlocks `tx.blocking_send`.
    drop(stdin_rx);
    let _ = reader_handle.join();

    let dump_text = if state.exit_dump {
        Some(state.store.doc.plain_transcript_dump(EXIT_DUMP_MAX_LINES))
    } else {
        None
    };

    // Clean up uploaded Kitty graphics and temporary pasted image files on exit.
    if !state.kitty_cache.is_empty() {
        let _ = tty.write_raw(state.kitty_cache.clear_all().as_bytes());
    }
    clipboard.pasted_images().cleanup();

    // Restore user's terminal immediately before waiting on bounded backend settle so user is never trapped.
    let _ = tty.stop();
    let _ = supervisor.graceful_shutdown(Some(&ipc), "user_quit").await;

    if let Some(text) = dump_text
        && !text.trim().is_empty()
    {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{text}");
    }

    Ok(0)
}

/// Route decoded `StdinEvent`s through mouse, zero-hold `PasteBurst` (no 8ms typing floor),
/// and `AppState` focus dispatch.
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
                if let Some(cell_dims) = parse_csi_16t_response(&seq) {
                    state.update_cell_dimensions(cell_dims);
                    continue;
                }
                if let Some(mouse) = parse_mouse_event(&seq) {
                    cmds.extend(state.handle_mouse(mouse, wheel, now));
                    continue;
                }
                if state.focus_target() == FocusTarget::Composer {
                    // Unbracketed multi-line paste: keep `\r`/`\n`/`\t` inside the active burst
                    // and suppress accidental Enter-submit during the burst suppression window.
                    if matches_key(&seq, "enter", ctx) {
                        if paste_burst.append_control_char_if_active('\n', now) {
                            continue;
                        }
                        if paste_burst.newline_should_insert_instead_of_submit(now)
                            || paste_burst.recent_plain_char_count(now)
                                >= metis_tui_tty::paste_burst::PASTE_BURST_MIN_CHARS
                        {
                            paste_burst.extend_window(now);
                            state.composer.insert_newline();
                            continue;
                        }
                    } else if seq == "\t" && paste_burst.append_control_char_if_active('\t', now) {
                        continue;
                    }

                    if let Some(ch) = extract_plain_char(&seq) {
                        // Use `on_plain_char_no_hold` so normal typing has zero 8ms latency floor
                        // while unbracketed bursts still trigger `BeginBuffer { retro_chars }`.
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
                                    paste_burst.append_char_to_buffer(ch, now);
                                    continue;
                                }
                            }
                            Some(CharDecision::RetainFirstChar)
                            | Some(CharDecision::BeginBufferFromPending)
                            | None => {}
                        }
                        cmds.extend(state.handle_key_sequence(&seq, ctx, now));
                        continue;
                    }
                }
                if let Some(flushed) = paste_burst.flush_before_modified_input() {
                    cmds.extend(state.handle_paste(&flushed));
                }
                paste_burst.clear_window_after_non_char();
                cmds.extend(state.handle_key_sequence(&seq, ctx, now));
            }
        }
    }
    cmds
}

#[allow(clippy::too_many_arguments)]
fn execute_commands(
    state: &mut AppState,
    cmds: Vec<AppCommand>,
    ipc: &IpcClient,
    tty: &mut TtySession<NativeTty>,
    clipboard: &mut ClipboardSession,
    services: &mut NativeServicesRuntime,
    env: &impl EnvLookup,
    pause_gate: &StdinPauseGate,
    prev_frame: &mut Option<CellBuffer>,
    size: &mut metis_tui_tty::platform::TerminalSize,
) -> io::Result<()> {
    let mut queue: VecDeque<AppCommand> = cmds.into();
    while let Some(cmd) = queue.pop_front() {
        match cmd {
            AppCommand::SendEnvelope(env_msg) => {
                let _ = ipc.try_send_envelope(*env_msg);
            }
            AppCommand::SetTitle(title) => {
                let _ = tty.set_title(&title);
            }
            AppCommand::WriteTerminalRaw(raw) => {
                let _ = tty.write_raw(raw.as_bytes());
            }
            AppCommand::RefreshGitChanges => {
                services.request_git(state.cwd_path.clone());
            }
            AppCommand::QuerySearchDaemon { query, limit } => {
                if let Some(fallback) = services.request_search(state, query, limit) {
                    queue.push_back(fallback);
                }
            }
            AppCommand::CopyToClipboard(text) => {
                if let Err(err) = clipboard.copy_text(&text) {
                    let mut write_raw = |bytes: &[u8]| tty.write_raw(bytes);
                    if let Err(fb_err) = copy_to_clipboard(&text, env, &mut write_raw) {
                        state.store.push_notification(
                            NotifyLevel::Warning,
                            format!("Clipboard failed ({err}); OSC 52 fallback skipped: {fb_err}"),
                        );
                    }
                }
            }
            AppCommand::PasteFromClipboard => match clipboard.paste_image() {
                Ok(pasted) => state.attach_pasted_image(pasted),
                Err(_) => match clipboard.paste_text() {
                    Ok(text) if !text.is_empty() => {
                        for next in state.handle_paste(&text) {
                            queue.push_back(next);
                        }
                    }
                    Ok(_) | Err(ClipboardError::NoContent) => {
                        state.store.push_notification(NotifyLevel::Info, "Clipboard is empty");
                    }
                    Err(err) => {
                        state.store.push_notification(
                            NotifyLevel::Warning,
                            format!("Clipboard paste unavailable: {err}"),
                        );
                    }
                },
            },
            AppCommand::OpenExternalEditor => {
                pause_gate.pause_and_wait();
                let res = run_external_editor_lease(state, tty, env);
                pause_gate.resume();
                *prev_frame = None;
                let _ = tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());
                if let Ok(new_size) = res {
                    *size = new_size;
                }
            }
            AppCommand::OpenExternalEditorForQuestionnaire {
                target,
                initial_value,
            } => {
                pause_gate.pause_and_wait();
                let res = run_external_editor_for_text(state, tty, env, &initial_value);
                pause_gate.resume();
                *prev_frame = None;
                let _ = tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());
                if let Ok((edited, new_size)) = res {
                    *size = new_size;
                    if let Some(q) = &mut state.modals.questionnaire {
                        q.apply_external_editor_result(target, edited);
                    }
                }
            }
            AppCommand::Suspend => {
                pause_gate.pause_and_wait();
                let outcome = tty.suspend_and_resume(env);
                pause_gate.resume();
                *prev_frame = None;
                let _ = tty.write_raw(CELL_PIXEL_SIZE_QUERY.as_bytes());
                match outcome {
                    Ok(resumed) => *size = resumed.size,
                    Err(err) => state
                        .store
                        .push_notification(NotifyLevel::Warning, format!("Suspend unavailable: {err}")),
                }
            }
            AppCommand::Quit { exit_dump } => {
                state.exit_dump = exit_dump;
                state.should_quit = true;
            }
        }
    }
    Ok(())
}

fn run_external_editor_lease(
    state: &mut AppState,
    tty: &mut TtySession<NativeTty>,
    env: &impl EnvLookup,
) -> io::Result<metis_tui_tty::platform::TerminalSize> {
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
) -> io::Result<(Option<String>, metis_tui_tty::platform::TerminalSize)> {
    let editor_str = env
        .get("VISUAL")
        .filter(|s| !s.trim().is_empty())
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

    let run_res = tty.run_editor_command(env, &program, &args);
    match run_res {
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
                if let Ok(mut guard) = gate.in_read.lock() {
                    if gate.paused.load(Ordering::Acquire) {
                        continue;
                    }
                    *guard = true;
                }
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
