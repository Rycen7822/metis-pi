use std::collections::VecDeque;
use std::time::Instant;

use metis_tui_protocol::{
    BootDecisionPayload, CompletionResultPayload, DecisionClosePayload, DecisionOpenPayload,
    EditorReadTextPayload, EditorSetTextPayload, HistoryViewKind, Lane, Message, NotifyLevel,
    ResponsePayload, StreamKind, TreeChildrenResultPayload, TurnAckPayload, ViewClosePayload,
    ViewOpenPayload, ViewStatePatchPayload, WidgetPlacement, WireEnvelope, WireLimits,
};
use metis_tui_widgets::{
    ActivityPhase, BackgroundShellWidget, CodexFooter, CodexHeader, CondenseProgressWidget,
    ContextUsageDisplay, ContextUsageSource, ExtensionStatus, FooterSnapshot, GitChangeSummary,
    OutputSpeedKind, OutputSpeedSample, OutputSpeedTracker, SubagentWidget, ThinkingDisplayMode,
    WorkingIndicator, WorkingSnapshot,
};

use crate::history::{DocStore, EntryKind, PageApplyOutcome};
use crate::json_util::{bool_field, f64_field, str_field, u64_field};
use crate::panels::{
    parse_bg_shell_lines, parse_condense_progress, parse_subagent_widget_lines,
};

const MAX_NOTIFICATIONS: usize = 8;
const MAX_TRACKED_RUNS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Dormant {
        hibernated: bool,
    },
    Connecting,
    Negotiated {
        connection_id: String,
        mode: String,
        limits: WireLimits,
    },
    Ready {
        connection_id: String,
        has_model: bool,
        needs_login: bool,
        project_trusted: bool,
    },
    /// Entered on unexpected host EOF: read-only & copyable, never auto-replays prompts/approvals.
    Disconnected {
        reason: String,
        diagnostics: String,
    },
}

impl ConnectionState {
    pub fn is_disconnected(&self) -> bool {
        matches!(self, Self::Disconnected { .. })
    }

    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastNotification {
    pub level: NotifyLevel,
    pub message: String,
    pub expires_at: Instant,
}

fn toast_ttl(level: &NotifyLevel) -> std::time::Duration {
    match level {
        NotifyLevel::Error => std::time::Duration::from_secs(8),
        NotifyLevel::Warning => std::time::Duration::from_secs(6),
        NotifyLevel::Info | NotifyLevel::Unknown(_) => std::time::Duration::from_secs(4),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkingState {
    pub visible: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub enum StoreEffect {
    OpenBootDecision(BootDecisionPayload),
    OpenRestrictedLogin,
    RequestHistoryOpen { view_kind: HistoryViewKind },
    SyncHostSettings,
    CancelOps(Vec<String>),
    AckDataReset { through_seq: Option<u64> },
    ReplenishDataCredit(u32),
    OpenDecision(DecisionOpenPayload),
    CloseDecision(DecisionClosePayload),
    OpenView(ViewOpenPayload),
    PatchView(ViewStatePatchPayload),
    CloseView(ViewClosePayload),
    ReadEditorText(EditorReadTextPayload),
    SetEditorText(EditorSetTextPayload),
    ApplyCompletionResult(CompletionResultPayload),
    HandleTurnAck { request_id: Option<String>, ack: TurnAckPayload },
    HandleResponse { response: ResponsePayload },
    HandleTreeChildren(TreeChildrenResultPayload),
    BtwStreamUpdate {
        delta: Option<String>,
        status: Option<String>,
        clear: bool,
    },
    RefreshGitChanges,
    SessionCwdChanged(String),
    SetTerminalTitle(String),
    BashOutputChunk(String),
    SyncExtRender,
    BootCancelledExit(String),
}

#[derive(Debug)]
pub struct AppStore {
    pub doc: DocStore,
    pub connection: ConnectionState,
    pub limits: WireLimits,
    pub session_epoch: u64,
    pub active_run_id: Option<String>,
    settled_runs: VecDeque<String>,
    btw_runs: VecDeque<String>,
    pub stopping_run: bool,
    pub pending_steering: Vec<String>,
    pub pending_follow_up: Vec<String>,
    pub working: WorkingState,
    pub working_indicator: WorkingIndicator,
    pub header: CodexHeader,
    pub footer: CodexFooter,
    pub footer_snapshot: FooterSnapshot,
    pub speed_tracker: OutputSpeedTracker,
    pub run_started_at: Option<Instant>,
    working_started_at: Option<Instant>,
    thinking_started_at: Option<Instant>,
    accumulated_thinking_ms: u64,
    host_thinking_open: bool,
    has_calibrated_speed_for_run: bool,
    last_throughput_seq: Option<u64>,
    last_unsequenced_throughput: Option<(u64, u64, u64, OutputSpeedKind)>,
    host_live_speed: Option<f64>,
    last_delta_live_id: Option<String>,
    calibrated_live_id: Option<String>,
    pub active_tools: Vec<String>,
    pub streamed_output_chars: u64,
    pub statuses: Vec<(String, String)>,
    pub widgets_above: Vec<(String, Vec<String>)>,
    pub widgets_below: Vec<(String, Vec<String>)>,
    pub subagent_widget: SubagentWidget,
    pub bg_shell: BackgroundShellWidget,
    pub condense_progress: CondenseProgressWidget,
    pub notifications: VecDeque<ToastNotification>,
    pub transient_banner: Option<(String, Instant)>,
    transient_banner_shown: bool,
    pub compacting_active: bool,
    pub retrying_active: bool,
    last_turn_summary: Option<String>,
    pending_startup_diagnostics: Vec<(NotifyLevel, String)>,
    pub tools_expanded: bool,
    pub thinking_mode: ThinkingDisplayMode,
    pub boot_resume_loading: bool,
}

impl Default for AppStore {
    fn default() -> Self {
        Self::new(DocStore::default())
    }
}

impl AppStore {
    pub fn new(doc: DocStore) -> Self {
        Self {
            doc,
            connection: ConnectionState::Connecting,
            limits: WireLimits::default(),
            session_epoch: 0,
            active_run_id: None,
            settled_runs: VecDeque::new(),
            btw_runs: VecDeque::new(),
            stopping_run: false,
            pending_steering: Vec::new(),
            pending_follow_up: Vec::new(),
            working: WorkingState::default(),
            working_indicator: WorkingIndicator::new(),
            header: CodexHeader {
                pi_version: "1.8.0".to_string(),
                metis_version: env!("CARGO_PKG_VERSION").to_string(),
                ..CodexHeader::default()
            },
            footer: CodexFooter::default(),
            footer_snapshot: FooterSnapshot::default(),
            speed_tracker: OutputSpeedTracker::default(),
            run_started_at: None,
            working_started_at: None,
            thinking_started_at: None,
            accumulated_thinking_ms: 0,
            host_thinking_open: false,
            has_calibrated_speed_for_run: false,
            last_throughput_seq: None,
            last_unsequenced_throughput: None,
            host_live_speed: None,
            last_delta_live_id: None,
            calibrated_live_id: None,
            active_tools: Vec::new(),
            streamed_output_chars: 0,
            statuses: Vec::new(),
            widgets_above: Vec::new(),
            widgets_below: Vec::new(),
            subagent_widget: SubagentWidget::new(),
            bg_shell: BackgroundShellWidget::new(),
            condense_progress: CondenseProgressWidget {
                active: false,
                phase: String::new(),
                completed: 0,
                total: 0,
                saved_tokens: 0,
            },
            notifications: VecDeque::new(),
            transient_banner: None,
            transient_banner_shown: false,
            compacting_active: false,
            retrying_active: false,
            last_turn_summary: None,
            pending_startup_diagnostics: Vec::new(),
            tools_expanded: false,
            thinking_mode: ThinkingDisplayMode::Hidden,
            boot_resume_loading: false,
        }
    }

    pub fn set_cwd(&mut self, cwd: &str, git: Option<GitChangeSummary>) {
        self.header.cwd = cwd.to_string();
        self.footer_snapshot.cwd = cwd.to_string();
        if let Some(g) = git {
            self.header.git = Some(g.clone());
            self.footer_snapshot.git = Some(g);
        }
    }

    pub fn set_git_summary(&mut self, git: GitChangeSummary) {
        self.header.git = Some(git.clone());
        self.footer_snapshot.git = Some(git);
    }

    pub fn set_model_info(
        &mut self,
        provider: Option<String>,
        model_id: Option<String>,
        routed_model_id: Option<String>,
        is_subscription: bool,
    ) {
        self.header.model_id = model_id.clone();
        self.header.routed_model_id = routed_model_id.clone();
        self.header.is_subscription = is_subscription;
        self.footer_snapshot.provider = provider;
        self.footer_snapshot.model_id = model_id;
        self.footer_snapshot.routed_model_id = routed_model_id;
        self.footer_snapshot.is_subscription = is_subscription;
    }

    pub fn set_thinking_level(&mut self, level: Option<String>) {
        self.header.thinking_level = level.clone();
        self.footer_snapshot.thinking_level = level;
    }

    pub fn set_session_name(&mut self, name: Option<String>) {
        self.header.session_name = name.clone();
        self.footer_snapshot.session_name = name;
    }

    pub fn formatted_window_title(&self) -> String {
        let base = std::path::Path::new(&self.footer_snapshot.cwd)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.footer_snapshot.cwd.as_str());
        match self.footer_snapshot.session_name.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(name) if !base.is_empty() => format!("π - {name} - {base}"),
            Some(name) => format!("π - {name}"),
            None if !base.is_empty() => format!("π - {base}"),
            None => "π".to_string(),
        }
    }

    pub fn set_context_usage(&mut self, tokens: Option<u64>, context_window: u64, percent: Option<f64>) {
        self.footer_snapshot.context_usage = Some(ContextUsageDisplay {
            tokens,
            context_window,
            percent,
            source: ContextUsageSource::Live,
        });
    }

    fn sync_active_tools(&mut self) {
        self.working_indicator.snapshot.active_tool_first = self.active_tools.first().cloned();
        self.working_indicator.snapshot.active_tool_count = self.active_tools.len();
        if !matches!(
            self.working_indicator.snapshot.phase,
            ActivityPhase::WaitingForInput | ActivityPhase::Compacting
        ) {
            let writing_tool = self.active_tools.iter().any(|t| t.eq_ignore_ascii_case("write"));
            self.working_indicator.snapshot.phase = if writing_tool {
                ActivityPhase::Writing
            } else {
                ActivityPhase::Working
            };
        }
    }

    pub fn sync_working_elapsed(&mut self, now: Instant) {
        if let Some(started) = self.run_started_at.or(self.working_started_at) {
            self.working_indicator.snapshot.elapsed_ms = now.saturating_duration_since(started).as_millis() as u64;
        }
        if let Some(t_start) = self.thinking_started_at {
            let live_t = now.saturating_duration_since(t_start).as_millis() as u64;
            self.working_indicator.snapshot.thinking_ms = self.accumulated_thinking_ms.saturating_add(live_t);
        }
        self.sync_active_tools();
        self.working_indicator.snapshot.tokens_per_sec = self
            .speed_tracker
            .live_sample()
            .map(|s| s.tokens_per_sec)
            .or(self.host_live_speed)
            .or_else(|| self.speed_tracker.sample().map(|s| s.tokens_per_sec));
    }

    pub fn sync_footer_statuses(&mut self) {
        self.footer_snapshot.extension_statuses = self
            .statuses
            .iter()
            .map(|(k, v)| ExtensionStatus {
                key: k.clone(),
                text: v.clone(),
            })
            .collect();
    }

    pub fn push_notification(&mut self, level: NotifyLevel, message: impl Into<String>) {
        if self.notifications.len() >= MAX_NOTIFICATIONS {
            self.notifications.pop_front();
        }
        let expires_at = Instant::now() + toast_ttl(&level);
        self.notifications.push_back(ToastNotification {
            level,
            message: message.into(),
            expires_at,
        });
    }

    pub fn notification_remaining(&self, now: Instant) -> Option<std::time::Duration> {
        let toast = self.notifications.back()?;
        Some(
            toast
                .expires_at
                .saturating_duration_since(now)
                .max(std::time::Duration::from_millis(16)),
        )
    }

    pub fn expire_notifications(&mut self, now: Instant) -> bool {
        let before = self.notifications.len();
        self.notifications.retain(|n| now < n.expires_at);
        self.notifications.len() != before
    }

    fn flush_startup_diagnostics_into_doc(&mut self) {
        if self.pending_startup_diagnostics.is_empty() {
            return;
        }
        let diags = std::mem::take(&mut self.pending_startup_diagnostics);
        let epoch = self.session_epoch;
        for (idx, (level, raw_msg)) in diags.into_iter().enumerate() {
            let trimmed = raw_msg.trim();
            if trimmed.is_empty() {
                continue;
            }
            let text = match level {
                NotifyLevel::Error => {
                    if trimmed.starts_with("Error:") {
                        trimmed.to_string()
                    } else {
                        format!("Error: {trimmed}")
                    }
                }
                NotifyLevel::Warning => {
                    if trimmed.starts_with("Warning:") {
                        trimmed.to_string()
                    } else {
                        format!("Warning: {trimmed}")
                    }
                }
                NotifyLevel::Info | NotifyLevel::Unknown(_) => trimmed.to_string(),
            };
            self.doc.push_local_entry(
                format!("startup-diag-{epoch}-{idx}"),
                EntryKind::Notice,
                text,
                false,
            );
        }
    }

    pub fn toggle_tools_expanded(&mut self) -> bool {
        self.tools_expanded = !self.tools_expanded;
        self.doc.clear_local_expanded_overrides();
        self.tools_expanded
    }

    fn close_thinking_clock(&mut self, now: Instant) {
        if let Some(t_start) = self.thinking_started_at.take() {
            let chunk = now.saturating_duration_since(t_start).as_millis() as u64;
            self.accumulated_thinking_ms = self.accumulated_thinking_ms.saturating_add(chunk);
            self.working_indicator.snapshot.thinking_ms = self.accumulated_thinking_ms;
        }
        self.working_indicator.snapshot.thinking_open = false;
    }

    pub fn toggle_thinking_visible(&mut self) -> bool {
        let expanded = self.thinking_mode != ThinkingDisplayMode::Expanded;
        self.thinking_mode = if expanded {
            ThinkingDisplayMode::Expanded
        } else {
            ThinkingDisplayMode::Hidden
        };
        self.doc.set_thinking_explicitly_hidden(!expanded);
        self.doc.clear_thinking_overrides();
        expanded
    }

    pub fn advance_working_animation(&mut self, now: Instant) -> bool {
        self.sync_working_elapsed(now);
        self.working_indicator.tick()
    }

    pub fn transient_banner_remaining(&self, now: Instant) -> Option<std::time::Duration> {
        let (_, expires_at) = self.transient_banner.as_ref()?;
        Some(expires_at.saturating_duration_since(now).max(std::time::Duration::from_millis(16)))
    }

    pub fn expire_transient_banner(&mut self, now: Instant) -> bool {
        if let Some((_, expires_at)) = self.transient_banner
            && now >= expires_at
        {
            self.transient_banner = None;
            return true;
        }
        false
    }

    pub fn mark_disconnected(&mut self, reason: String, diagnostics: String) {
        self.active_run_id = None;
        self.stopping_run = false;
        self.working.visible = false;
        self.working.message = None;
        self.run_started_at = None;
        self.working_started_at = None;
        self.thinking_started_at = None;
        self.accumulated_thinking_ms = 0;
        self.host_thinking_open = false;
        self.doc.close_active_thinking(Instant::now());
        self.active_tools.clear();
        self.compacting_active = false;
        self.retrying_active = false;
        self.condense_progress.active = false;
        self.working_indicator.set_snapshot(WorkingSnapshot::default());
        let summary = summarize_disconnect_diagnostics(&diagnostics);
        self.connection = ConnectionState::Disconnected { reason, diagnostics };
        let base = "Backend disconnected — in-flight outcome unknown (read-only; transcript remains copyable)";
        let message = match summary {
            Some(detail) => format!("{base} · {detail}"),
            None => base.to_string(),
        };
        self.push_notification(NotifyLevel::Error, message);
    }

    pub fn reduce_envelope(&mut self, env: WireEnvelope) -> Vec<StoreEffect> {
        let mut effects = Vec::new();
        let req_id = env.id.clone();

        if self.doc.awaiting_initial_open()
            && env.lane == Lane::Data
            && matches!(
                env.message,
                Message::RunStarted(_)
                    | Message::BlockDelta(_)
                    | Message::ToolStarted(_)
                    | Message::ToolPreview(_)
                    | Message::ToolFinished(_)
                    | Message::EntryLink(_)
            )
        {
            self.doc.buffer_live_event(env);
            return effects;
        }

        match env.message {
            Message::Negotiated(p) => {
                self.limits = p.limits.clone();
                self.connection = ConnectionState::Negotiated {
                    connection_id: p.connection_id,
                    mode: p.mode,
                    limits: p.limits,
                };
            }
            Message::BootDecision(p) => {
                self.boot_resume_loading = false;
                effects.push(StoreEffect::OpenBootDecision(p));
            }
            Message::HostReady(p) => {
                self.boot_resume_loading = false;
                self.session_epoch = self.session_epoch.saturating_add(1);
                let conn_id = p.snapshot.connection_id.clone();
                self.pending_startup_diagnostics = p
                    .diagnostics
                    .into_iter()
                    .filter(|d| !d.message.trim().is_empty())
                    .map(|d| (d.level, d.message))
                    .collect();
                let same_local_session = self.doc.snapshot().is_some_and(|cur| {
                    cur.connection_id == crate::local_session::LOCAL_ZERO_NODE_CONNECTION_ID
                        && cur.session_id == p.snapshot.session_id
                });
                let cancelled = if same_local_session && !self.doc.is_empty() {
                    self.doc.prepare_seamless_reattach(p.snapshot)
                } else {
                    self.doc.reset_for_session(Some(p.snapshot))
                };
                if !cancelled.is_empty() {
                    effects.push(StoreEffect::CancelOps(cancelled));
                }
                self.connection = ConnectionState::Ready {
                    connection_id: conn_id,
                    has_model: p.has_model,
                    needs_login: p.needs_login,
                    project_trusted: p.project_trusted,
                };
                if let Some(cwd) = p.cwd {
                    self.set_cwd(&cwd, None);
                    effects.push(StoreEffect::SessionCwdChanged(cwd));
                }
                effects.push(StoreEffect::RequestHistoryOpen {
                    view_kind: HistoryViewKind::Chat,
                });
                effects.push(StoreEffect::SyncHostSettings);
                if p.needs_login {
                    effects.push(StoreEffect::OpenRestrictedLogin);
                }
            }
            Message::HistoryPage(page) => {
                match self.doc.apply_history_page(req_id.as_deref(), page) {
                    PageApplyOutcome::Applied { drained_live_events, .. } => {
                        if !self.doc.awaiting_initial_open() {
                            self.flush_startup_diagnostics_into_doc();
                        }
                        for queued in drained_live_events {
                            effects.extend(self.reduce_envelope(queued));
                        }
                    }
                    PageApplyOutcome::StaleNeedReopen => {
                        let cancelled = self.doc.bump_viewport_generation();
                        if !cancelled.is_empty() {
                            effects.push(StoreEffect::CancelOps(cancelled));
                        }
                        effects.push(StoreEffect::RequestHistoryOpen {
                            view_kind: HistoryViewKind::Chat,
                        });
                    }
                    PageApplyOutcome::IgnoredObsoleteGeneration => {}
                }
            }
            Message::BodyPartResult(part) => {
                self.doc.apply_body_part_for_req(req_id.as_deref(), part);
            }
            Message::TreeChildrenResult(tree) => {
                effects.push(StoreEffect::HandleTreeChildren(tree));
            }
            Message::RunStarted(p) => {
                if self.settled_runs.iter().any(|id| id == &p.run_id) {
                    return effects;
                }
                if p.stream_kind == StreamKind::Btw {
                    if !self.btw_runs.iter().any(|id| id == &p.run_id) {
                        if self.btw_runs.len() >= MAX_TRACKED_RUNS {
                            self.btw_runs.pop_front();
                        }
                        self.btw_runs.push_back(p.run_id);
                    }
                    effects.push(StoreEffect::BtwStreamUpdate {
                        delta: None,
                        status: None,
                        clear: true,
                    });
                    return effects;
                }
                if let Some(snap) = self.doc.snapshot()
                    && snap.session_id != p.session_id
                {
                    return effects;
                }
                let now = Instant::now();
                self.active_run_id = Some(p.run_id);
                self.stopping_run = false;
                self.working.visible = true;
                self.run_started_at = Some(now);
                self.thinking_started_at = None;
                self.accumulated_thinking_ms = 0;
                self.host_thinking_open = false;
                self.has_calibrated_speed_for_run = false;
                self.host_live_speed = None;
                self.last_delta_live_id = None;
                self.calibrated_live_id = None;
                self.streamed_output_chars = 0;
                self.speed_tracker.clear_samples();
                self.active_tools.clear();
                self.working_indicator.set_snapshot(WorkingSnapshot {
                    active: true,
                    phase: ActivityPhase::Working,
                    ..WorkingSnapshot::default()
                });
            }
            Message::BlockDelta(p) => {
                let is_settled = self.settled_runs.iter().any(|id| id == &p.run_id);
                if self.is_btw_run(&p.run_id) {
                    if !is_settled && p.block_kind != "thinking" && !p.delta.is_empty() {
                        effects.push(StoreEffect::BtwStreamUpdate {
                            delta: Some(p.delta),
                            status: None,
                            clear: false,
                        });
                    }
                    return effects;
                }
                if !is_settled {
                    let now = Instant::now();
                    if self.last_delta_live_id.as_deref() != Some(p.live_id.as_str()) {
                        self.last_delta_live_id = Some(p.live_id.clone());
                        if self.calibrated_live_id.as_deref() != Some(p.live_id.as_str()) {
                            self.has_calibrated_speed_for_run = false;
                            self.streamed_output_chars = 0;
                            self.speed_tracker.clear_samples();
                        }
                    }
                    let delta_chars = p.delta.chars().count() as u64;
                    let is_thinking = p.block_kind == "thinking";
                    self.streamed_output_chars = self.streamed_output_chars.saturating_add(delta_chars);
                    let est_tokens = self.streamed_output_chars / 4;
                    if let Some(started) = self.run_started_at {
                        let elapsed_ms = now.saturating_duration_since(started).as_millis() as u64;
                        if est_tokens > 0 {
                            self.speed_tracker.record(elapsed_ms, est_tokens);
                        }
                        self.working_indicator.snapshot.elapsed_ms = elapsed_ms;
                    }
                    if is_thinking {
                        let t_start = *self.thinking_started_at.get_or_insert(now);
                        let live_t = now.saturating_duration_since(t_start).as_millis() as u64;
                        self.working_indicator.snapshot.thinking_ms =
                            self.accumulated_thinking_ms.saturating_add(live_t);
                    } else if let Some(t_start) = self.thinking_started_at.take() {
                        let chunk = now.saturating_duration_since(t_start).as_millis() as u64;
                        self.accumulated_thinking_ms = self.accumulated_thinking_ms.saturating_add(chunk);
                        self.working_indicator.snapshot.thinking_ms = self.accumulated_thinking_ms;
                    }
                    self.working_indicator.snapshot.thinking_open = is_thinking;
                    self.working_indicator.snapshot.output_tokens = est_tokens;
                    if let Some(live) = self.speed_tracker.live_sample() {
                        self.host_live_speed = None;
                        self.working_indicator.snapshot.tokens_per_sec = Some(live.tokens_per_sec);
                        if !self.has_calibrated_speed_for_run {
                            self.footer_snapshot.speed = Some(live);
                        }
                    } else {
                        self.working_indicator.snapshot.tokens_per_sec = self
                            .host_live_speed
                            .or_else(|| self.speed_tracker.sample().map(|s| s.tokens_per_sec));
                        if !self.has_calibrated_speed_for_run && self.footer_snapshot.speed.is_none() {
                            self.footer_snapshot.speed = self.speed_tracker.sample();
                        }
                    }
                }
                self.doc.apply_block_delta_with_live(p, !is_settled);
            }
            Message::ToolStarted(p) => {
                let is_settled = self.settled_runs.iter().any(|id| id == &p.run_id);
                if self.is_btw_run(&p.run_id) {
                    if !is_settled {
                        effects.push(StoreEffect::BtwStreamUpdate {
                            delta: None,
                            status: Some(format!("Running tool: {}...", p.tool_name)),
                            clear: false,
                        });
                    }
                    return effects;
                }
                if !is_settled {
                    let now = Instant::now();
                    self.close_thinking_clock(now);
                    self.doc.close_active_thinking(now);
                    if !self.active_tools.iter().any(|t| t == &p.tool_name) {
                        self.active_tools.push(p.tool_name.clone());
                    }
                    self.sync_active_tools();
                }
                self.doc.apply_tool_started_with_live(p, !is_settled);
            }
            Message::ToolPreview(p) => {
                if self.is_btw_run(&p.run_id) {
                    return effects;
                }
                self.doc.apply_tool_preview(p);
            }
            Message::ToolFinished(p) => {
                if self.is_btw_run(&p.run_id) {
                    return effects;
                }
                if let Some(pos) = self.active_tools.iter().position(|t| t == &p.tool_name) {
                    self.active_tools.remove(pos);
                }
                self.sync_active_tools();
                self.doc.apply_tool_finished(p);
                effects.push(StoreEffect::RefreshGitChanges);
            }
            Message::EntryLink(p) => {
                let is_ext_custom = p
                    .live_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("external-custom:"));
                self.doc.apply_entry_link(p);
                if is_ext_custom {
                    effects.push(StoreEffect::SyncExtRender);
                }
            }
            Message::RunSettled(p) => {
                self.record_settled_run(&p.run_id);
                if self.is_btw_run(&p.run_id) {
                    self.btw_runs.retain(|id| id != &p.run_id);
                    effects.push(StoreEffect::BtwStreamUpdate {
                        delta: None,
                        status: None,
                        clear: true,
                    });
                    return effects;
                }
                if self.active_run_id.as_deref() == Some(p.run_id.as_str()) {
                    self.active_run_id = None;
                }
                self.stopping_run = false;
                self.working.visible = false;
                let final_thinking_ms = {
                    let mut total = self.accumulated_thinking_ms;
                    if let Some(t_start) = self.thinking_started_at.take() {
                        total = total.saturating_add(Instant::now().saturating_duration_since(t_start).as_millis() as u64);
                    }
                    (total > 0).then_some(total)
                };
                self.accumulated_thinking_ms = 0;
                self.host_thinking_open = false;
                self.host_live_speed = None;
                self.last_delta_live_id = None;
                self.calibrated_live_id = None;
                if let Some(mut speed) = self.footer_snapshot.speed
                    && speed.kind == OutputSpeedKind::Live
                {
                    speed.kind = OutputSpeedKind::Estimated;
                    speed.estimated = true;
                    self.footer_snapshot.speed = Some(speed);
                }
                if let Some(started) = self.run_started_at.take() {
                    let elapsed_ms = Instant::now().saturating_duration_since(started).as_millis() as u64;
                    let est_tokens = self.streamed_output_chars / 4;
                    if !self.has_calibrated_speed_for_run
                        && self
                            .footer_snapshot
                            .speed
                            .is_none_or(|s| s.kind != OutputSpeedKind::Calibrated && s.kind != OutputSpeedKind::Estimated)
                        && est_tokens > 0
                        && elapsed_ms >= 250
                    {
                        let tps = (est_tokens as f64) / ((elapsed_ms as f64) / 1000.0);
                        self.footer_snapshot.speed = Some(OutputSpeedSample {
                            tokens_per_sec: tps,
                            estimated: true,
                            kind: OutputSpeedKind::Estimated,
                            sample_count: 1,
                        });
                    }
                }
                self.active_tools.clear();
                self.working_indicator.set_snapshot(WorkingSnapshot::default());
                let settled_stop = p.stop_reason.clone().or_else(|| {
                    if p.error.is_some() {
                        Some("error".to_string())
                    } else if p.aborted {
                        Some("aborted".to_string())
                    } else {
                        None
                    }
                });
                self.doc
                    .mark_live_settled_with_outcome(settled_stop, p.error.clone(), final_thinking_ms);
                effects.push(StoreEffect::RefreshGitChanges);
                if let Some(err) = p.error {
                    self.push_notification(NotifyLevel::Error, err);
                } else if p.aborted {
                    self.push_notification(NotifyLevel::Warning, "Run aborted");
                }
            }
            Message::QueueUpdate(p) => {
                self.pending_steering = p.steering;
                self.pending_follow_up = p.follow_up;
            }
            Message::CacheNotice(p) => {
                self.push_notification(NotifyLevel::Info, p.message);
            }
            Message::ViewInvalidated(p) => {
                let cancelled = self.doc.bump_viewport_generation();
                if !cancelled.is_empty() {
                    effects.push(StoreEffect::CancelOps(cancelled));
                }
                self.doc.set_snapshot(p.snapshot);
                effects.push(StoreEffect::RequestHistoryOpen {
                    view_kind: HistoryViewKind::Chat,
                });
                effects.push(StoreEffect::SyncHostSettings);
            }
            Message::SessionReplaced(p) => {
                self.session_epoch = self.session_epoch.saturating_add(1);
                self.active_run_id = None;
                self.stopping_run = false;
                self.working.visible = false;
                self.working.message = None;
                self.run_started_at = None;
                self.working_started_at = None;
                self.thinking_started_at = None;
                self.accumulated_thinking_ms = 0;
                self.host_thinking_open = false;
                self.has_calibrated_speed_for_run = false;
                self.last_throughput_seq = None;
                self.last_unsequenced_throughput = None;
                self.host_live_speed = None;
                self.last_delta_live_id = None;
                self.calibrated_live_id = None;
                self.active_tools.clear();
                self.working_indicator.set_snapshot(WorkingSnapshot::default());
                self.pending_steering.clear();
                self.pending_follow_up.clear();
                self.set_session_name(None);
                self.footer_snapshot.session_input_tokens = 0;
                self.footer_snapshot.session_output_tokens = 0;
                self.footer_snapshot.cache_hit_pct = None;
                self.footer_snapshot.cost_usd = None;
                self.footer_snapshot.context_usage = None;
                self.footer_snapshot.speed = None;
                self.speed_tracker.reset();
                self.statuses.clear();
                self.widgets_above.clear();
                self.widgets_below.clear();
                self.condense_progress.active = false;
                self.transient_banner = None;
                self.transient_banner_shown = false;
                self.compacting_active = false;
                self.retrying_active = false;
                self.last_turn_summary = None;
                self.sync_footer_statuses();
                if let Some(trusted) = p.project_trusted
                    && let ConnectionState::Ready { project_trusted, .. } = &mut self.connection
                {
                    *project_trusted = trusted;
                }
                if let Some(cwd) = p.cwd {
                    self.set_cwd(&cwd, None);
                    effects.push(StoreEffect::SessionCwdChanged(cwd));
                }
                let cancelled = self.doc.reset_for_session(Some(p.snapshot));
                if !cancelled.is_empty() {
                    effects.push(StoreEffect::CancelOps(cancelled));
                }
                effects.push(StoreEffect::RequestHistoryOpen {
                    view_kind: HistoryViewKind::Chat,
                });
                effects.push(StoreEffect::SyncHostSettings);
            }
            Message::ResetRequired(p) => {
                let cancelled = self.doc.bump_viewport_generation();
                if !cancelled.is_empty() {
                    effects.push(StoreEffect::CancelOps(cancelled));
                }
                if let Some(snap) = p.latest_snapshot {
                    self.doc.set_snapshot(snap);
                }
                effects.push(StoreEffect::AckDataReset {
                    through_seq: p.dropped_through_seq,
                });
                effects.push(StoreEffect::ReplenishDataCredit(self.limits.data_credit_bytes));
                effects.push(StoreEffect::RequestHistoryOpen {
                    view_kind: HistoryViewKind::Chat,
                });
            }
            Message::DecisionOpen(p) => {
                effects.push(StoreEffect::OpenDecision(p));
            }
            Message::DecisionDismiss(p) => {
                effects.push(StoreEffect::CloseDecision(p));
            }
            Message::ViewOpen(p) => {
                effects.push(StoreEffect::OpenView(p));
            }
            Message::ViewStatePatch(p) => {
                effects.push(StoreEffect::PatchView(p));
            }
            Message::ViewClose(p) => {
                effects.push(StoreEffect::CloseView(p));
            }
            Message::EditorReadText(p) => {
                effects.push(StoreEffect::ReadEditorText(p));
            }
            Message::EditorSetText(p) => {
                effects.push(StoreEffect::SetEditorText(p));
            }
            Message::CompletionResult(p) => {
                effects.push(StoreEffect::ApplyCompletionResult(p));
            }
            Message::TurnAck(ack) => {
                effects.push(StoreEffect::HandleTurnAck {
                    request_id: req_id,
                    ack,
                });
            }
            Message::Notify(p) => {
                self.push_notification(p.level, p.message);
            }
            Message::Status(p) => {
                if p.key == "metis:telemetry" {
                    if let Some(raw) = p.text.as_deref() {
                        self.apply_appearance_telemetry(raw);
                    }
                } else if p.key == "metis:bash-chunk" {
                    if let Some(chunk) = p.text.as_deref() {
                        effects.push(StoreEffect::BashOutputChunk(chunk.to_string()));
                    }
                } else if p.key == "metis:tools-expanded" {
                    let expanded = p.text.as_deref() == Some("1") || p.text.as_deref() == Some("true");
                    if self.tools_expanded != expanded {
                        self.tools_expanded = expanded;
                        effects.push(StoreEffect::SyncExtRender);
                    }
                } else if p.key == "metis:compaction-active" {
                    self.compacting_active = p.text.as_deref().is_some_and(|s| !s.is_empty());
                    if !self.compacting_active
                        && self.working_indicator.snapshot.phase == ActivityPhase::Compacting
                    {
                        self.working_indicator.snapshot.custom_label = None;
                        if self.active_run_id.is_some() {
                            self.working_indicator.snapshot.phase = ActivityPhase::Working;
                        } else {
                            self.working_indicator.set_snapshot(WorkingSnapshot::default());
                        }
                    }
                } else if p.key == "metis:retry-active" {
                    self.retrying_active = p.text.as_deref().is_some_and(|s| !s.is_empty());
                    if !self.retrying_active
                        && self.working_indicator.snapshot.phase == ActivityPhase::Retrying
                    {
                        self.working_indicator.snapshot.custom_label = None;
                        if self.compacting_active {
                            self.working_indicator.snapshot.phase = ActivityPhase::Compacting;
                        } else if self.active_run_id.is_some() {
                            self.working_indicator.snapshot.phase = ActivityPhase::Working;
                        } else {
                            self.working_indicator.set_snapshot(WorkingSnapshot::default());
                        }
                    }
                } else if p.key == "codex-summary" {
                    if let Some(line) = p.text.as_deref().map(str::trim).filter(|s| !s.is_empty())
                        && self.last_turn_summary.as_deref() != Some(line)
                    {
                        self.last_turn_summary = Some(line.to_string());
                        let id = format!("turn-summary-{}", self.doc.len());
                        self.doc
                            .push_local_entry(id, EntryKind::Notice, line.to_string(), false);
                    }
                } else {
                    if matches!(p.key.as_str(), "context-prune" | "metis-condense") {
                        match p.text.as_deref() {
                            Some(txt)
                                if txt.trim_start().starts_with('{')
                                    || txt.to_ascii_lowercase().contains("condensing") =>
                            {
                                self.condense_progress = parse_condense_progress(txt);
                            }
                            _ => self.condense_progress.active = false,
                        }
                    }
                    upsert_keyed(&mut self.statuses, p.key, p.text);
                    self.sync_footer_statuses();
                }
            }
            Message::Widget(p) => {
                if p.key == "metis-subagents" {
                    self.subagent_widget.agents = p
                        .lines
                        .as_deref()
                        .map(parse_subagent_widget_lines)
                        .unwrap_or_default();
                } else if p.key == "codex-background-bashes" || p.key == "metis-background-shells" {
                    self.bg_shell.sessions = p
                        .lines
                        .as_deref()
                        .map(parse_bg_shell_lines)
                        .unwrap_or_default();
                } else if matches!(
                    p.key.as_str(),
                    "context-prune-progress" | "metis-condense-progress" | "pruner-progress"
                ) {
                    match p.lines {
                        Some(lines) if !lines.is_empty() => {
                            self.condense_progress = parse_condense_progress(&lines.join("\n"));
                        }
                        _ => self.condense_progress.active = false,
                    }
                } else if p.key == "pruner-boot" {
                    match p.lines.as_deref() {
                        Some(lines) if !lines.is_empty() && !self.transient_banner_shown => {
                            let text = lines.join(" · ");
                            if !text.trim().is_empty() {
                                self.transient_banner_shown = true;
                                self.transient_banner = Some((text, Instant::now() + std::time::Duration::from_secs(4)));
                            }
                        }
                        None => self.transient_banner = None,
                        _ => {}
                    }
                } else if p.lines.as_ref().is_none_or(Vec::is_empty) {
                    upsert_keyed(&mut self.widgets_above, p.key.clone(), None);
                    upsert_keyed(&mut self.widgets_below, p.key, None);
                } else {
                    let target = match p.placement {
                        WidgetPlacement::BelowEditor => &mut self.widgets_below,
                        WidgetPlacement::AboveEditor | WidgetPlacement::Unknown(_) => {
                            &mut self.widgets_above
                        }
                    };
                    upsert_keyed(target, p.key, p.lines);
                }
            }
            Message::Working(p) => {
                let was_visible = self.working.visible;
                self.working.visible = p.visible;
                if p.message.is_some() {
                    self.working.message = p.message.clone();
                } else if !p.visible {
                    self.working.message = None;
                }
                if !p.visible {
                    if self.compacting_active || self.retrying_active {
                        return effects;
                    }
                    self.working_started_at = None;
                    if self.active_run_id.is_none() {
                        self.working_indicator.set_snapshot(WorkingSnapshot::default());
                    } else {
                        let mut snap = self.working_indicator.snapshot.clone();
                        snap.active = true;
                        snap.custom_label = None;
                        if matches!(snap.phase, ActivityPhase::Compacting | ActivityPhase::Retrying) {
                            snap.phase = ActivityPhase::Working;
                        }
                        self.working_indicator.set_snapshot(snap);
                    }
                } else {
                    if !was_visible || self.working_started_at.is_none() {
                        self.working_started_at = Some(Instant::now());
                    }
                    let mut snap = if self.active_run_id.is_some() || self.compacting_active || self.retrying_active {
                        self.working_indicator.snapshot.clone()
                    } else {
                        WorkingSnapshot::default()
                    };
                    snap.active = true;
                    if let Some(msg) = p.message.as_deref() {
                        let trimmed = msg.trim();
                        let lower = trimmed.to_ascii_lowercase();
                        let is_retry = lower.contains("retrying");
                        let is_compact = lower.contains("compact") || lower.contains("summarizing branch");
                        if is_retry {
                            self.retrying_active = true;
                            snap.phase = ActivityPhase::Retrying;
                            snap.custom_label = Some(trimmed.to_string());
                        } else if is_compact {
                            self.compacting_active = true;
                            snap.phase = ActivityPhase::Compacting;
                            snap.custom_label = Some(trimmed.to_string());
                        } else if self.compacting_active || self.retrying_active {
                        } else if lower == "working"
                            || lower.starts_with("working ·")
                            || lower == "thinking"
                            || lower.starts_with("thinking ·")
                        {
                            snap.phase = ActivityPhase::Working;
                            snap.custom_label = None;
                        } else if lower == "waiting for input" || lower.starts_with("waiting for input ·") {
                            snap.phase = ActivityPhase::WaitingForInput;
                            snap.custom_label = None;
                        } else if lower == "writing" || lower.starts_with("writing ·") {
                            snap.phase = ActivityPhase::Writing;
                            snap.custom_label = None;
                        } else if !trimmed.is_empty() {
                            snap.phase = ActivityPhase::Working;
                            snap.custom_label = Some(trimmed.to_string());
                        }
                    }
                    self.working_indicator.set_snapshot(snap);
                }
            }
            Message::Title(p) => {
                effects.push(StoreEffect::SetTerminalTitle(p.title));
            }
            Message::HostShutdown(p) => {
                if let Some(reason) = p.reason {
                    if let Some(msg) = reason.strip_prefix("boot_cancelled:") {
                        let clean = if msg.is_empty() { "No session selected" } else { msg };
                        effects.push(StoreEffect::BootCancelledExit(clean.to_string()));
                    } else {
                        self.push_notification(NotifyLevel::Info, format!("Host shutting down: {reason}"));
                    }
                }
            }
            Message::Response(resp) => {
                if !resp.ok
                    && let Some(err) = &resp.error
                    && !err.code.eq_ignore_ascii_case("CANCELLED")
                {
                    self.push_notification(NotifyLevel::Error, format!("{}: {}", err.code, err.message));
                }
                effects.push(StoreEffect::HandleResponse { response: resp });
            }
            _ => {}
        }

        effects
    }

    pub fn record_user_prompt(&mut self, id: String, text: String) {
        self.doc.push_local_entry(id, EntryKind::User, text, false);
        self.doc.jump_to_bottom();
    }

    fn apply_appearance_telemetry(&mut self, raw: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
            return;
        };
        if let Some(ver) = str_field(&v, &["appearanceVersion"]).filter(|s| !s.is_empty()) {
            self.header.metis_version = ver;
        }
        if let Some(pi_ver) = str_field(&v, &["piVersion"]).filter(|s| !s.is_empty()) {
            self.header.pi_version = pi_ver;
        }
        if let Some(cwd) = str_field(&v, &["cwd"]).filter(|s| !s.is_empty())
            && self.header.cwd.is_empty()
        {
            self.header.cwd = cwd.clone();
            self.footer_snapshot.cwd = cwd;
        }
        if let Some(model) = v.get("model").filter(|m| m.is_object()) {
            let id = str_field(model, &["id"]);
            let provider = str_field(model, &["provider"]);
            let routed = str_field(model, &["responseModel"]);
            let is_sub = bool_field(model, &["isSubscription"]).unwrap_or(self.footer_snapshot.is_subscription);
            if id.is_some() || provider.is_some() || routed.is_some() {
                self.set_model_info(
                    provider.or_else(|| self.footer_snapshot.provider.clone()),
                    id.or_else(|| self.footer_snapshot.model_id.clone()),
                    routed.or_else(|| self.footer_snapshot.routed_model_id.clone()),
                    is_sub,
                );
            }
            if let Some(lvl) = str_field(model, &["thinkingLevel"]) {
                self.set_thinking_level(Some(lvl));
            }
            if let Some(win) = u64_field(model, &["contextWindow"]).filter(|&w| w > 0) {
                self.footer_snapshot.model_context_window = Some(win);
            }
        }
        if let Some(ctx) = v.get("contextUsage").filter(|c| c.is_object())
            && let Some(window) = u64_field(ctx, &["contextWindow"])
        {
            let source = match ctx.get("source").and_then(serde_json::Value::as_str) {
                Some("condense-estimate") => ContextUsageSource::CondenseEstimate,
                Some("previous-request") => ContextUsageSource::PreviousRequest,
                _ => ContextUsageSource::Live,
            };
            self.footer_snapshot.context_usage = Some(ContextUsageDisplay {
                tokens: u64_field(ctx, &["tokens"]),
                context_window: window,
                percent: f64_field(ctx, &["percent"]),
                source,
            });
        }
        if let Some(usage) = v.get("sessionUsage").filter(|u| u.is_object()) {
            self.footer_snapshot.has_session_usage = true;
            if let Some(inp) = u64_field(usage, &["input"]) {
                self.footer_snapshot.session_input_tokens = inp;
            }
            if let Some(out) = u64_field(usage, &["output"]) {
                self.footer_snapshot.session_output_tokens = out;
            }
            let cost = f64_field(usage, &["costTotal", "cost"]).or_else(|| {
                usage
                    .get("cost")
                    .and_then(|c| f64_field(c, &["total"]))
            });
            if let Some(c) = cost {
                self.footer_snapshot.cost_usd = Some(c);
            }
        }
        if let Some(cache_val) = v.get("cacheLastPct") {
            self.footer_snapshot.cache_hit_pct = cache_val.as_f64();
        }
        if let Some(tp) = v.get("throughput").filter(|t| t.is_object()) {
            let out_tok = u64_field(tp, &["outputTokens"]).unwrap_or(0);
            let dur_ms = u64_field(tp, &["durationMs"]).unwrap_or(0);
            let seq = u64_field(tp, &["seq"]);
            if let Some(tps) = f64_field(tp, &["tokensPerSecond"]).filter(|x| x.is_finite() && *x > 0.0) {
                let kind = match tp.get("kind").and_then(serde_json::Value::as_str) {
                    Some("live") => OutputSpeedKind::Live,
                    Some("estimated") => OutputSpeedKind::Estimated,
                    _ => OutputSpeedKind::Calibrated,
                };
                let sample_count = u64_field(tp, &["sampleCount"]).unwrap_or(1).clamp(1, 99) as u16;
                if kind == OutputSpeedKind::Live {
                    if self.active_run_id.is_some() {
                        self.has_calibrated_speed_for_run = false;
                        self.host_live_speed = Some(tps);
                        self.footer_snapshot.speed = Some(OutputSpeedSample {
                            tokens_per_sec: tps,
                            estimated: true,
                            kind: OutputSpeedKind::Live,
                            sample_count: 1,
                        });
                        self.working_indicator.snapshot.tokens_per_sec = Some(tps);
                    }
                } else {
                    let is_new_completed = match seq {
                        Some(s) => self.last_throughput_seq.is_none_or(|prev| s > prev),
                        None => {
                            let sig = (out_tok, dur_ms, tps.to_bits(), kind);
                            self.last_unsequenced_throughput != Some(sig)
                        }
                    };
                    if is_new_completed {
                        if let Some(s) = seq {
                            self.last_throughput_seq = Some(s);
                        } else {
                            self.last_unsequenced_throughput = Some((out_tok, dur_ms, tps.to_bits(), kind));
                        }
                        self.host_live_speed = None;
                        if out_tok > 0 && dur_ms > 0 {
                            self.speed_tracker.record_completed(out_tok, dur_ms);
                        } else {
                            self.speed_tracker.clear_samples();
                        }
                        self.has_calibrated_speed_for_run = true;
                        self.calibrated_live_id = self.last_delta_live_id.clone();
                        self.footer_snapshot.speed = Some(OutputSpeedSample {
                            tokens_per_sec: tps,
                            estimated: kind != OutputSpeedKind::Calibrated,
                            kind,
                            sample_count,
                        });
                        self.working_indicator.snapshot.tokens_per_sec = Some(tps);
                    }
                }
            }
        }
        if let Some(tools) = v.get("activeTools").and_then(serde_json::Value::as_array) {
            self.active_tools = tools
                .iter()
                .filter_map(|t| str_field(t, &["toolName", "name"]))
                .collect();
            self.sync_active_tools();
        }
        if let Some(act) = v.get("activity").filter(|a| a.is_object()) {
            if let Some(elapsed) = u64_field(act, &["elapsedMs"]) {
                self.working_indicator.snapshot.elapsed_ms = elapsed;
            }
            if let Some(t_ms) = u64_field(act, &["thinkingMs"]) {
                self.working_indicator.snapshot.thinking_ms = t_ms;
            }
            if let Some(t_open) = bool_field(act, &["thinkingOpen"]) {
                let was_open = self.host_thinking_open;
                self.host_thinking_open = t_open;
                self.working_indicator.snapshot.thinking_open = t_open;
                if was_open && !t_open {
                    let now = Instant::now();
                    self.close_thinking_clock(now);
                    self.doc.close_active_thinking(now);
                }
            }
            if let Some(usage) = act.get("usage").filter(|u| u.is_object()) {
                if let Some(inp) = u64_field(usage, &["input"]) {
                    self.working_indicator.snapshot.input_tokens = inp;
                }
                if let Some(out) = u64_field(usage, &["output"]) {
                    self.working_indicator.snapshot.output_tokens = out;
                }
            }
            if !self.compacting_active
                && !self.retrying_active
                && let Some(phase_str) = act.get("phase").and_then(serde_json::Value::as_str)
            {
                let phase = match phase_str {
                    "waiting_for_input" | "waiting-for-input" | "waiting" => ActivityPhase::WaitingForInput,
                    "writing" => ActivityPhase::Writing,
                    _ => ActivityPhase::Working,
                };
                self.working_indicator.snapshot.phase = phase;
            }
        }
    }

    fn is_btw_run(&self, run_id: &str) -> bool {
        self.btw_runs.iter().any(|id| id == run_id) || run_id.starts_with("btw-stream-")
    }

    fn record_settled_run(&mut self, run_id: &str) {
        if self.settled_runs.iter().any(|id| id == run_id) {
            return;
        }
        if self.settled_runs.len() >= MAX_TRACKED_RUNS {
            self.settled_runs.pop_front();
        }
        self.settled_runs.push_back(run_id.to_string());
    }
}

fn upsert_keyed<V>(list: &mut Vec<(String, V)>, key: String, value: Option<V>) {
    if let Some(pos) = list.iter().position(|(k, _)| k == &key) {
        match value {
            Some(v) => list[pos].1 = v,
            None => {
                list.remove(pos);
            }
        }
    } else if let Some(v) = value {
        list.push((key, v));
    }
}

fn summarize_disconnect_diagnostics(diagnostics: &str) -> Option<String> {
    let lines: Vec<&str> = diagnostics.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let picked = lines
        .iter()
        .copied()
        .find(|l| l.contains("FATAL ERROR:") || l.contains("Error:") || l.contains("panic"))
        .or_else(|| lines.last().copied())?;
    let mut chars = picked.chars();
    let truncated: String = chars.by_ref().take(160).collect();
    Some(if chars.next().is_some() { format!("{truncated}…") } else { truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_protocol::{
        HostReadyPayload, ResetReason, ResetRequiredPayload, SessionReplacedPayload, SnapshotKey,
    };

    fn snap(session: &str, epoch: u64) -> SnapshotKey {
        SnapshotKey {
            connection_id: "c1".into(),
            session_id: session.into(),
            store_generation: 1,
            branch_view_epoch: epoch,
            snapshot_leaf_id: None,
            view_kind: HistoryViewKind::Chat,
            projection_rev: 1,
        }
    }

    #[test]
    fn host_ready_and_reset_required_emit_resync_effects() {
        let mut store = AppStore::default();
        let fx = store.reduce_envelope(WireEnvelope::control(
            None,
            Some(1),
            Message::HostReady(HostReadyPayload {
                snapshot: snap("s1", 1),
                has_model: false,
                needs_login: true,
                project_trusted: true,
                cwd: None,
                diagnostics: Vec::new(),
            }),
        ));
        assert_eq!(store.session_epoch, 1);
        assert!(fx.iter().any(|e| matches!(e, StoreEffect::RequestHistoryOpen { .. })));
        assert!(fx.iter().any(|e| matches!(e, StoreEffect::OpenRestrictedLogin)));

        let reset_fx = store.reduce_envelope(WireEnvelope::control(
            None,
            Some(2),
            Message::ResetRequired(ResetRequiredPayload {
                lane: Lane::Data,
                reason: ResetReason::SlowConsumer,
                latest_snapshot: Some(snap("s1", 2)),
                dropped_through_seq: Some(42),
            }),
        ));
        assert!(reset_fx.iter().any(|e| matches!(e, StoreEffect::AckDataReset { through_seq: Some(42) })));
        assert!(reset_fx.iter().any(|e| matches!(e, StoreEffect::RequestHistoryOpen { .. })));

        store.pending_steering.push("steer".into());
        let rep_fx = store.reduce_envelope(WireEnvelope::control(
            None,
            Some(3),
            Message::SessionReplaced(SessionReplacedPayload {
                snapshot: snap("s2", 1),
                reason: "switch".into(),
                previous_session_id: Some("s1".into()),
                cwd: Some("/tmp/imported-proj".into()),
                project_trusted: Some(false),
            }),
        ));
        assert_eq!(store.session_epoch, 2);
        assert!(matches!(
            store.connection,
            ConnectionState::Ready { project_trusted: false, .. }
        ));
        assert!(rep_fx.iter().any(|e| matches!(e, StoreEffect::SessionCwdChanged(c) if c == "/tmp/imported-proj")));
        assert!(store.pending_steering.is_empty());
        assert!(rep_fx.iter().any(|e| matches!(e, StoreEffect::RequestHistoryOpen { .. })));

        let open_req = "hopen-s2".to_string();
        let _ = store.doc.register_page_request(open_req.clone(), crate::history::PageDirection::Initial);
        let _ = store.reduce_envelope(WireEnvelope::data(
            Some(open_req),
            Some(4),
            Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
                snapshot: snap("s2", 1),
                items: Vec::new(),
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 4,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: 0,
            }),
        ));
        let _ = store.reduce_envelope(WireEnvelope::data(
            None,
            Some(5),
            Message::RunStarted(metis_tui_protocol::RunStartedPayload {
                run_id: "stale-run".into(),
                session_id: "s1".into(),
                stream_kind: metis_tui_protocol::StreamKind::Main,
            }),
        ));
        assert_eq!(store.active_run_id, None, "stale session RunStarted must be rejected");

        let before_req = "before-stale".to_string();
        let _ = store.doc.register_page_request(before_req.clone(), crate::history::PageDirection::Before);
        let _ = store.reduce_envelope(WireEnvelope::data(
            Some(before_req),
            Some(6),
            Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
                snapshot: snap("s1", 1),
                items: vec![metis_tui_protocol::HistoryItem {
                    entry_id: "stale-entry".into(),
                    parent_id: None,
                    entry_type: "message".into(),
                    role: Some("user".into()),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    custom_type: None,
                    tool_call_id: None,
                    parent_tool_call_id: None,
                    group_key: None,
                    preview_text: Some("stale".into()),
                    truncated: false,
                    oversized: false,
                    raw_bytes: 5,
                    body_ref: None,
                    body: None,
                }],
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 6,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: 0,
            }),
        ));
        assert!(store.doc.get_entry("stale-entry").is_none(), "stale session Before page must be rejected");
    }

    #[test]
    fn appearance_telemetry_parses_waiting_for_input_variants_without_leaking_status() {
        let mut store = AppStore::default();
        assert_eq!(store.header.metis_version, "0.25.0");
        for (phase_str, expected) in [
            ("waiting-for-input", ActivityPhase::WaitingForInput),
            ("waiting_for_input", ActivityPhase::WaitingForInput),
            ("waiting", ActivityPhase::WaitingForInput),
            ("writing", ActivityPhase::Writing),
            ("working", ActivityPhase::Working),
        ] {
            let payload = format!(
                r#"{{"appearanceVersion":"0.25.1","activity":{{"phase":"{phase_str}","elapsedMs":420}}}}"#
            );
            store.reduce_envelope(WireEnvelope::control(
                None,
                None,
                Message::Status(metis_tui_protocol::StatusPayload {
                    key: "metis:telemetry".into(),
                    text: Some(payload),
                }),
            ));
            assert_eq!(store.header.metis_version, "0.25.1");
            assert_eq!(store.working_indicator.snapshot.phase, expected, "phase {phase_str}");
            assert_eq!(store.working_indicator.snapshot.elapsed_ms, 420);
        }
        assert!(store.statuses.iter().all(|(k, _)| k != "metis:telemetry"));
    }

    #[test]
    fn delayed_run_started_cannot_revive_already_settled_run() {
        let mut store = AppStore::default();
        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(1),
            Message::HostReady(metis_tui_protocol::HostReadyPayload {
                snapshot: snap("s1", 1),
                has_model: true,
                needs_login: false,
                project_trusted: true,
                cwd: None,
                diagnostics: Vec::new(),
            }),
        ));
        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(2),
            Message::RunSettled(metis_tui_protocol::RunSettledPayload {
                run_id: "r-late".into(),
                aborted: false,
                will_retry: false,
                error: None,
                turn_count: 1,
                message_count: 1,
                tool_result_count: 0,
                stop_reason: None,
            }),
        ));
        store.reduce_envelope(WireEnvelope::data(
            None,
            Some(3),
            Message::RunStarted(metis_tui_protocol::RunStartedPayload {
                run_id: "r-late".into(),
                session_id: "s1".into(),
                stream_kind: StreamKind::Main,
            }),
        ));
        assert_eq!(store.active_run_id, None);
        assert!(!store.working.visible);
        assert!(!store.working_indicator.snapshot.active);
    }

    #[test]
    fn btw_stream_events_route_to_panel_effect_and_never_pollute_main_doc() {
        let mut store = AppStore::default();
        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(1),
            Message::HostReady(metis_tui_protocol::HostReadyPayload {
                snapshot: snap("s1", 1),
                has_model: true,
                needs_login: false,
                project_trusted: true,
                cwd: None,
                diagnostics: Vec::new(),
            }),
        ));
        store.doc.apply_history_page(
            None,
            metis_tui_protocol::HistoryPagePayload {
                snapshot: snap("s1", 1),
                items: Vec::new(),
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 1,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: 0,
            },
        );

        let start_fx = store.reduce_envelope(WireEnvelope::control(
            None,
            Some(2),
            Message::RunStarted(metis_tui_protocol::RunStartedPayload {
                run_id: "side-run-1".into(),
                session_id: "btw".into(),
                stream_kind: StreamKind::Btw,
            }),
        ));
        assert!(start_fx.iter().any(|e| matches!(e, StoreEffect::BtwStreamUpdate { clear: true, .. })));
        assert_eq!(store.active_run_id, None);
        assert!(!store.working.visible);

        let delta_fx = store.reduce_envelope(WireEnvelope::data(
            None,
            Some(3),
            Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
                run_id: "side-run-1".into(),
                live_id: "side-run-1:msg".into(),
                part_id: "0".into(),
                block_kind: "text".into(),
                offset: 0,
                delta: "side answer".into(),
            }),
        ));
        assert!(delta_fx.iter().any(|e| matches!(
            e,
            StoreEffect::BtwStreamUpdate { delta: Some(t), .. } if t == "side answer"
        )));

        let tool_fx = store.reduce_envelope(WireEnvelope::data(
            None,
            Some(4),
            Message::ToolStarted(metis_tui_protocol::ToolStartedPayload {
                run_id: "side-run-1".into(),
                live_id: "side-run-1:tc1".into(),
                tool_call_id: "tc1".into(),
                parent_tool_call_id: None,
                tool_name: "read".into(),
                phase: metis_tui_protocol::ToolPhase::Executing,
                args_summary: None,
                rendered_lines: None,
                rendered_width: None,
            }),
        ));
        assert!(tool_fx.iter().any(|e| matches!(e, StoreEffect::BtwStreamUpdate { status: Some(_), .. })));
        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(5),
            Message::RunSettled(metis_tui_protocol::RunSettledPayload {
                run_id: "side-run-1".into(),
                aborted: false,
                will_retry: false,
                error: None,
                turn_count: 1,
                message_count: 1,
                tool_result_count: 1,
                stop_reason: None,
            }),
        ));

        assert_eq!(store.doc.len(), 0);
        assert!(store.active_tools.is_empty());
        assert_eq!(store.active_run_id, None);
    }

    #[test]
    fn mark_disconnected_surfaces_fatal_diagnostic_line() {
        let mut store = AppStore::default();
        let diag = "\n<--- Last few GCs --->\nFATAL ERROR: Reached heap limit Allocation failed\n 1: 0x123\n";
        store.mark_disconnected("eof".into(), diag.into());
        let last = store.notifications.back().expect("disconnect notification");
        assert!(last.message.contains("FATAL ERROR: Reached heap limit Allocation failed"));
    }

    #[test]
    fn host_ready_reattaches_local_zero_node_session_without_clearing_entries() {
        let mut store = AppStore::default();
        let make_page = |snapshot: SnapshotKey, text: &str, high_water_seq: u64, viewport_generation: u64| {
            metis_tui_protocol::HistoryPagePayload {
                snapshot,
                items: vec![metis_tui_protocol::HistoryItem {
                    entry_id: "e1".into(),
                    parent_id: None,
                    entry_type: "message".into(),
                    role: Some("user".into()),
                    timestamp: "2026-12-07T00:00:00Z".into(),
                    custom_type: None,
                    tool_call_id: None,
                    parent_tool_call_id: None,
                    group_key: None,
                    preview_text: Some(text.into()),
                    truncated: false,
                    oversized: false,
                    raw_bytes: text.len() as u64,
                    body_ref: None,
                    body: Some(serde_json::json!({ "text": text })),
                }],
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq,
                active_run_ids: Vec::new(),
                budget_exhausted: false,
                skipped_hidden: 0,
                stale: false,
                viewport_generation,
            }
        };
        let local_snap = SnapshotKey {
            connection_id: crate::local_session::LOCAL_ZERO_NODE_CONNECTION_ID.into(),
            ..snap("sess-1", 1)
        };
        let _ = store
            .doc
            .apply_history_page(None, make_page(local_snap, "hello from local", 0, 1));
        assert_eq!(store.doc.len(), 1);

        let host_snap = snap("sess-1", 1);
        let fx = store.reduce_envelope(WireEnvelope::control(
            None,
            Some(1),
            Message::HostReady(HostReadyPayload {
                snapshot: host_snap.clone(),
                has_model: true,
                needs_login: false,
                project_trusted: true,
                cwd: None,
                diagnostics: vec![metis_tui_protocol::DiagnosticItem {
                    level: NotifyLevel::Info,
                    message: "Pi ready".into(),
                }],
            }),
        ));
        assert_eq!(store.doc.len(), 1);
        assert!(store.doc.awaiting_initial_open());
        assert!(fx.iter().any(|e| matches!(e, StoreEffect::RequestHistoryOpen { .. })));

        let req_id = "open-1".to_string();
        let vp_gen = store
            .doc
            .register_page_request(req_id.clone(), crate::history::PageDirection::Initial);
        store.reduce_envelope(WireEnvelope::data(
            Some(req_id),
            Some(2),
            Message::HistoryPage(make_page(host_snap, "hello from host", 2, vp_gen)),
        ));
        assert!(!store.doc.awaiting_initial_open());
        assert_eq!(store.doc.len(), 2);
        assert!(store.doc.entries().iter().any(|e| {
            e.id.starts_with("startup-diag-")
                && e.kind == EntryKind::Notice
                && e.hydrated
                    .as_ref()
                    .is_some_and(|h| h.blocks.iter().any(|b| b.text.contains("Pi ready")))
        }));
    }

    #[test]
    fn stale_throughput_telemetry_never_blocks_gen_live_across_turns() {
        use metis_tui_protocol::{RunSettledPayload, RunStartedPayload, StatusPayload};
        use std::time::Duration;

        let mut store = AppStore::default();
        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(1),
            Message::RunStarted(RunStartedPayload {
                run_id: "r1".into(),
                session_id: "s1".into(),
                stream_kind: StreamKind::Main,
            }),
        ));

        let send_telemetry = |store: &mut AppStore, payload: serde_json::Value| {
            store.reduce_envelope(WireEnvelope::control(
                None,
                None,
                Message::Status(StatusPayload {
                    key: "metis:telemetry".into(),
                    text: Some(payload.to_string()),
                }),
            ));
        };

        send_telemetry(
            &mut store,
            serde_json::json!({
                "throughput": {
                    "seq": 1,
                    "outputTokens": 100,
                    "durationMs": 2000,
                    "tokensPerSecond": 50.0,
                    "kind": "calibrated",
                    "sampleCount": 1
                }
            }),
        );
        assert_eq!(store.footer_snapshot.speed.unwrap().kind, OutputSpeedKind::Calibrated);

        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(2),
            Message::RunSettled(RunSettledPayload {
                run_id: "r1".into(),
                aborted: false,
                will_retry: false,
                stop_reason: Some("stop".into()),
                error: None,
                turn_count: 1,
                message_count: 1,
                tool_result_count: 0,
            }),
        ));

        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(3),
            Message::RunStarted(RunStartedPayload {
                run_id: "r2".into(),
                session_id: "s1".into(),
                stream_kind: StreamKind::Main,
            }),
        ));

        send_telemetry(
            &mut store,
            serde_json::json!({
                "throughput": {
                    "seq": 1,
                    "outputTokens": 100,
                    "durationMs": 2000,
                    "tokensPerSecond": 50.0,
                    "kind": "calibrated",
                    "sampleCount": 1
                }
            }),
        );
        assert!(!store.has_calibrated_speed_for_run);

        store.run_started_at = Some(Instant::now() - Duration::from_millis(200));
        store.reduce_envelope(WireEnvelope::data(
            None,
            Some(4),
            Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
                run_id: "r2".into(),
                live_id: "r2:msg:1".into(),
                part_id: "0".into(),
                block_kind: "text".into(),
                offset: 0,
                delta: "x".repeat(80),
            }),
        ));
        store.run_started_at = Some(Instant::now() - Duration::from_millis(500));
        store.reduce_envelope(WireEnvelope::data(
            None,
            Some(5),
            Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
                run_id: "r2".into(),
                live_id: "r2:msg:1".into(),
                part_id: "0".into(),
                block_kind: "text".into(),
                offset: 80,
                delta: "y".repeat(80),
            }),
        ));
        assert_eq!(store.footer_snapshot.speed.unwrap().kind, OutputSpeedKind::Live);

        send_telemetry(
            &mut store,
            serde_json::json!({
                "throughput": {
                    "seq": 1,
                    "outputTokens": 100,
                    "durationMs": 2000,
                    "tokensPerSecond": 50.0,
                    "kind": "calibrated",
                    "sampleCount": 1
                }
            }),
        );
        assert_eq!(store.footer_snapshot.speed.unwrap().kind, OutputSpeedKind::Live);

        send_telemetry(
            &mut store,
            serde_json::json!({
                "throughput": {
                    "seq": 2,
                    "outputTokens": 120,
                    "durationMs": 1500,
                    "tokensPerSecond": 80.0,
                    "kind": "calibrated",
                    "sampleCount": 2
                }
            }),
        );
        assert_eq!(store.footer_snapshot.speed.unwrap().kind, OutputSpeedKind::Calibrated);
        assert_eq!(store.footer_snapshot.speed.unwrap().sample_count, 2);

        store.reduce_envelope(WireEnvelope::data(
            None,
            Some(6),
            Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
                run_id: "r2".into(),
                live_id: "r2:msg:1".into(),
                part_id: "0".into(),
                block_kind: "text".into(),
                offset: 160,
                delta: "z".repeat(80),
            }),
        ));
        assert_eq!(store.footer_snapshot.speed.unwrap().kind, OutputSpeedKind::Calibrated);

        send_telemetry(
            &mut store,
            serde_json::json!({
                "throughput": {
                    "seq": 2,
                    "outputTokens": 40,
                    "durationMs": 400,
                    "tokensPerSecond": 100.0,
                    "kind": "live",
                    "sampleCount": 1
                }
            }),
        );
        assert_eq!(store.footer_snapshot.speed.unwrap().kind, OutputSpeedKind::Live);
        store.sync_working_elapsed(Instant::now());
        assert_eq!(store.working_indicator.snapshot.tokens_per_sec, Some(100.0));

        store.reduce_envelope(WireEnvelope::control(
            None,
            Some(7),
            Message::RunSettled(RunSettledPayload {
                run_id: "r2".into(),
                aborted: true,
                will_retry: false,
                stop_reason: Some("aborted".into()),
                error: None,
                turn_count: 2,
                message_count: 2,
                tool_result_count: 1,
            }),
        ));
        assert_eq!(store.footer_snapshot.speed.unwrap().kind, OutputSpeedKind::Estimated);
    }
}
