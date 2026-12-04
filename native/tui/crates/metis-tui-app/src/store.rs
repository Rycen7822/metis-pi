//! Top-level application state reducer connecting wire protocol envelopes to `DocStore`,
//! session lifecycle epochs, chrome indicators, and modal/overlay side effects.

use std::collections::VecDeque;
use std::time::Instant;

use metis_tui_protocol::{
    BootDecisionPayload, CompletionResultPayload, DecisionClosePayload, DecisionOpenPayload,
    EditorReadTextPayload, EditorSetTextPayload, HistoryViewKind, Lane, Message, NotifyLevel,
    ResponsePayload, TreeChildrenResultPayload, TurnAckPayload, ViewClosePayload, ViewOpenPayload,
    ViewStatePatchPayload, WidgetPlacement, WireEnvelope, WireLimits,
};
use metis_tui_widgets::{
    ActivityPhase, BackgroundShellWidget, CodexFooter, CodexHeader, CondenseProgressWidget,
    ContextUsageDisplay, ContextUsageSource, ExtensionStatus, FooterSnapshot, GitChangeSummary,
    OutputSpeedSample, OutputSpeedTracker, SubagentWidget, ThinkingDisplayMode, WorkingIndicator,
    WorkingSnapshot,
};

use crate::history::{DocStore, EntryKind, PageApplyOutcome};
use crate::panels::{
    parse_bg_shell_lines, parse_condense_progress, parse_subagent_widget_lines,
};

const MAX_NOTIFICATIONS: usize = 8;

/// Backend lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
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

/// Toast notification shown above footer / dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastNotification {
    pub level: NotifyLevel,
    pub message: String,
}

/// Working indicator state (animated by UI ticks).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkingState {
    pub visible: bool,
    pub message: Option<String>,
    pub hidden_thinking_label: Option<String>,
    pub frame: usize,
}

/// Side effects emitted by `AppStore::reduce_envelope` for the app shell to execute.
#[derive(Debug, Clone)]
pub enum StoreEffect {
    OpenBootDecision(BootDecisionPayload),
    OpenRestrictedLogin,
    RequestHistoryOpen { view_kind: HistoryViewKind },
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
    RefreshGitChanges,
    SetTerminalTitle(String),
}

/// Pure application reducer state (independent of TTY/socket I/O).
#[derive(Debug)]
pub struct AppStore {
    pub doc: DocStore,
    pub connection: ConnectionState,
    pub limits: WireLimits,
    pub session_epoch: u64,
    pub active_run_id: Option<String>,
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
    pub active_tools: Vec<String>,
    pub streamed_output_chars: u64,
    pub statuses: Vec<(String, String)>,
    pub widgets_above: Vec<(String, Vec<String>)>,
    pub widgets_below: Vec<(String, Vec<String>)>,
    pub subagent_widget: SubagentWidget,
    pub bg_shell: BackgroundShellWidget,
    pub condense_progress: CondenseProgressWidget,
    pub notifications: VecDeque<ToastNotification>,
    pub title: Option<String>,
    pub tools_expanded: bool,
    pub thinking_visible: bool,
    pub thinking_mode: ThinkingDisplayMode,
    pub last_cache_notice: Option<String>,
    pub graceful_shutdown_seen: bool,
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
            title: None,
            tools_expanded: false,
            thinking_visible: false,
            thinking_mode: ThinkingDisplayMode::Hidden,
            last_cache_notice: None,
            graceful_shutdown_seen: false,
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

    pub fn set_context_usage(&mut self, tokens: Option<u64>, context_window: u64, percent: Option<f64>) {
        self.footer_snapshot.context_usage = Some(ContextUsageDisplay {
            tokens,
            context_window,
            percent,
            source: ContextUsageSource::Live,
        });
    }

    pub fn sync_working_elapsed(&mut self, now: Instant) {
        if let Some(started) = self.run_started_at {
            self.working_indicator.snapshot.elapsed_ms = now.saturating_duration_since(started).as_millis() as u64;
        }
        self.working_indicator.snapshot.active_tool_first = self.active_tools.first().cloned();
        self.working_indicator.snapshot.active_tool_count = self.active_tools.len();
        self.working_indicator.snapshot.tokens_per_sec = self.speed_tracker.sample().map(|s| s.tokens_per_sec);
    }

    fn sync_footer_statuses(&mut self) {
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
        self.notifications.push_back(ToastNotification {
            level,
            message: message.into(),
        });
    }

    pub fn toggle_tools_expanded(&mut self) -> bool {
        self.tools_expanded = !self.tools_expanded;
        self.tools_expanded
    }

    pub fn toggle_thinking_visible(&mut self) -> bool {
        self.thinking_visible = !self.thinking_visible;
        self.thinking_mode = if self.thinking_visible {
            ThinkingDisplayMode::Expanded
        } else {
            ThinkingDisplayMode::Hidden
        };
        self.thinking_visible
    }

    pub fn cycle_thinking_mode(&mut self) -> ThinkingDisplayMode {
        self.thinking_mode = self.thinking_mode.cycle();
        self.thinking_visible = self.thinking_mode == ThinkingDisplayMode::Expanded;
        self.thinking_mode
    }

    pub fn advance_working_animation(&mut self, now: Instant) -> bool {
        self.sync_working_elapsed(now);
        if self.active_run_id.is_some() || self.working.visible {
            self.working.frame = self.working.frame.wrapping_add(1);
        }
        self.working_indicator.tick()
    }

    /// Transition into disconnected read-only copyable mode on unexpected host EOF.
    pub fn mark_disconnected(&mut self, reason: String, diagnostics: String) {
        self.active_run_id = None;
        self.stopping_run = false;
        self.working.visible = false;
        self.working.message = None;
        self.run_started_at = None;
        self.active_tools.clear();
        self.working_indicator.set_snapshot(WorkingSnapshot::default());
        self.connection = ConnectionState::Disconnected { reason, diagnostics };
        self.push_notification(
            NotifyLevel::Error,
            "Backend disconnected — in-flight outcome unknown (read-only; transcript remains copyable)",
        );
    }

    /// Reduce an incoming host protocol envelope into state updates and emitted side effects.
    pub fn reduce_envelope(&mut self, env: WireEnvelope) -> Vec<StoreEffect> {
        let mut effects = Vec::new();
        let req_id = env.id.clone();

        // Buffer live tail data events while initial history.open is in flight so zero events drop.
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
                effects.push(StoreEffect::OpenBootDecision(p));
            }
            Message::HostReady(p) => {
                self.session_epoch = self.session_epoch.saturating_add(1);
                let conn_id = p.snapshot.connection_id.clone();
                for diag in p.diagnostics {
                    self.push_notification(diag.level, diag.message);
                }
                let cancelled = self.doc.reset_for_session(Some(p.snapshot));
                if !cancelled.is_empty() {
                    effects.push(StoreEffect::CancelOps(cancelled));
                }
                self.connection = ConnectionState::Ready {
                    connection_id: conn_id,
                    has_model: p.has_model,
                    needs_login: p.needs_login,
                    project_trusted: p.project_trusted,
                };
                effects.push(StoreEffect::RequestHistoryOpen {
                    view_kind: HistoryViewKind::Chat,
                });
                if p.needs_login {
                    effects.push(StoreEffect::OpenRestrictedLogin);
                }
            }
            Message::HistoryPage(page) => {
                match self.doc.apply_history_page(req_id.as_deref(), page) {
                    PageApplyOutcome::Applied { drained_live_events, .. } => {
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
                self.doc.apply_body_part(part);
            }
            Message::TreeChildrenResult(tree) => {
                effects.push(StoreEffect::HandleTreeChildren(tree));
            }
            Message::RunStarted(p) => {
                // Reject stale RunStarted from a previous session after SessionReplaced (#55.5).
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
                self.streamed_output_chars = 0;
                self.active_tools.clear();
                self.working_indicator.set_snapshot(WorkingSnapshot {
                    active: true,
                    phase: ActivityPhase::Working,
                    ..WorkingSnapshot::default()
                });
            }
            Message::BlockDelta(p) => {
                let delta_chars = p.delta.chars().count() as u64;
                let is_thinking = p.block_kind == "thinking";
                self.streamed_output_chars = self.streamed_output_chars.saturating_add(delta_chars);
                let est_tokens = self.streamed_output_chars / 4;
                if let Some(started) = self.run_started_at {
                    let elapsed_ms = Instant::now().saturating_duration_since(started).as_millis() as u64;
                    if est_tokens > 0 {
                        self.speed_tracker.record(elapsed_ms, est_tokens);
                    }
                    self.working_indicator.snapshot.elapsed_ms = elapsed_ms;
                }
                self.working_indicator.snapshot.phase = if is_thinking {
                    ActivityPhase::Working
                } else {
                    ActivityPhase::Writing
                };
                self.working_indicator.snapshot.thinking_open = is_thinking;
                self.working_indicator.snapshot.output_tokens = est_tokens;
                self.working_indicator.snapshot.tokens_per_sec =
                    self.speed_tracker.sample().map(|s| s.tokens_per_sec);
                self.footer_snapshot.speed = self.speed_tracker.sample();
                self.doc.apply_block_delta(p);
            }
            Message::ToolStarted(p) => {
                if !self.active_tools.iter().any(|t| t == &p.tool_name) {
                    self.active_tools.push(p.tool_name.clone());
                }
                self.working_indicator.snapshot.active_tool_first = self.active_tools.first().cloned();
                self.working_indicator.snapshot.active_tool_count = self.active_tools.len();
                self.doc.apply_tool_started(p);
            }
            Message::ToolPreview(p) => {
                self.doc.apply_tool_preview(p);
            }
            Message::ToolFinished(p) => {
                if let Some(pos) = self.active_tools.iter().position(|t| t == &p.tool_name) {
                    self.active_tools.remove(pos);
                }
                self.working_indicator.snapshot.active_tool_first = self.active_tools.first().cloned();
                self.working_indicator.snapshot.active_tool_count = self.active_tools.len();
                self.doc.apply_tool_finished(p);
                effects.push(StoreEffect::RefreshGitChanges);
            }
            Message::EntryLink(p) => {
                self.doc.apply_entry_link(p);
            }
            Message::RunSettled(p) => {
                if self.active_run_id.as_deref() == Some(p.run_id.as_str()) {
                    self.active_run_id = None;
                }
                self.stopping_run = false;
                self.working.visible = false;
                if let Some(started) = self.run_started_at.take() {
                    let elapsed_ms = Instant::now().saturating_duration_since(started).as_millis() as u64;
                    let est_tokens = self.streamed_output_chars / 4;
                    self.speed_tracker.record_completed(est_tokens, elapsed_ms);
                    self.footer_snapshot.speed = self.speed_tracker.sample();
                    self.footer_snapshot.session_output_tokens = self
                        .footer_snapshot
                        .session_output_tokens
                        .saturating_add(est_tokens);
                }
                self.active_tools.clear();
                self.working_indicator.set_snapshot(WorkingSnapshot::default());
                self.doc.mark_live_settled();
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
                self.last_cache_notice = Some(p.message.clone());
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
            }
            Message::SessionReplaced(p) => {
                self.session_epoch = self.session_epoch.saturating_add(1);
                self.active_run_id = None;
                self.stopping_run = false;
                self.pending_steering.clear();
                self.pending_follow_up.clear();
                let cancelled = self.doc.reset_for_session(Some(p.snapshot));
                if !cancelled.is_empty() {
                    effects.push(StoreEffect::CancelOps(cancelled));
                }
                effects.push(StoreEffect::RequestHistoryOpen {
                    view_kind: HistoryViewKind::Chat,
                });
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
            Message::DecisionDismiss(p) | Message::DecisionClosed(p) => {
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
                } else {
                    if p.key == "metis-condense" {
                        match p.text.as_deref() {
                            Some(txt)
                                if txt.trim_start().starts_with('{')
                                    || txt.to_ascii_lowercase().contains("condensing") =>
                            {
                                self.condense_progress = parse_condense_progress(txt);
                            }
                            None => self.condense_progress.active = false,
                            _ => {}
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
                } else if p.key == "metis-condense-progress" || p.key == "pruner-progress" {
                    match p.lines {
                        Some(lines) if !lines.is_empty() => {
                            self.condense_progress = parse_condense_progress(&lines.join("\n"));
                        }
                        _ => self.condense_progress.active = false,
                    }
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
                self.working.visible = p.visible;
                if p.message.is_some() {
                    self.working.message = p.message.clone();
                }
                if p.hidden_thinking_label.is_some() {
                    self.working.hidden_thinking_label = p.hidden_thinking_label;
                }
                let mut snap = self.working_indicator.snapshot.clone();
                snap.active = p.visible || self.active_run_id.is_some();
                if let Some(msg) = p.message.as_deref() {
                    let lower = msg.to_ascii_lowercase();
                    if lower.contains("waiting") || lower.contains("input") {
                        snap.phase = ActivityPhase::WaitingForInput;
                    } else if lower.contains("writing") {
                        snap.phase = ActivityPhase::Writing;
                    } else {
                        snap.phase = ActivityPhase::Working;
                    }
                }
                self.working_indicator.set_snapshot(snap);
            }
            Message::Title(p) => {
                self.title = Some(p.title.clone());
                effects.push(StoreEffect::SetTerminalTitle(p.title));
            }
            Message::HostShutdown(p) => {
                self.graceful_shutdown_seen = true;
                if let Some(reason) = p.reason {
                    self.push_notification(NotifyLevel::Info, format!("Host shutting down: {reason}"));
                }
            }
            Message::Response(resp) => {
                if !resp.ok
                    && let Some(err) = &resp.error
                {
                    self.push_notification(NotifyLevel::Error, format!("{}: {}", err.code, err.message));
                }
                effects.push(StoreEffect::HandleResponse { response: resp });
            }
            _ => {}
        }

        effects
    }

    /// Record a user-submitted prompt locally as a visible transcript entry once accepted.
    pub fn record_user_prompt(&mut self, id: String, text: String) {
        self.doc.push_local_entry(id, EntryKind::User, text, false);
        self.doc.jump_to_bottom();
    }

    /// Parse structured JSON emitted by `AppearanceMetricsBridge` (`status` key `"metis:telemetry"`)
    /// into `CodexHeader`, `CodexFooter`, `OutputSpeedTracker`, and `WorkingIndicator` without
    /// ever leaking raw JSON into footer extension status text.
    fn apply_appearance_telemetry(&mut self, raw: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
            return;
        };
        if let Some(ver) = v.get("appearanceVersion").and_then(serde_json::Value::as_str)
            && !ver.is_empty()
        {
            self.header.metis_version = ver.to_string();
        }
        if let Some(cwd) = v.get("cwd").and_then(serde_json::Value::as_str)
            && !cwd.is_empty()
            && self.header.cwd.is_empty()
        {
            self.header.cwd = cwd.to_string();
            self.footer_snapshot.cwd = cwd.to_string();
        }
        if let Some(model) = v.get("model").and_then(serde_json::Value::as_object) {
            let id = model
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string);
            let provider = model
                .get("provider")
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string);
            let routed = model
                .get("responseModel")
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string);
            let is_sub = model
                .get("isSubscription")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(self.footer_snapshot.is_subscription);
            if id.is_some() || provider.is_some() || routed.is_some() {
                self.set_model_info(
                    provider.or_else(|| self.footer_snapshot.provider.clone()),
                    id.or_else(|| self.footer_snapshot.model_id.clone()),
                    routed.or_else(|| self.footer_snapshot.routed_model_id.clone()),
                    is_sub,
                );
            }
            if let Some(lvl) = model.get("thinkingLevel").and_then(serde_json::Value::as_str) {
                self.set_thinking_level(Some(lvl.to_string()));
            }
        }
        if let Some(ctx) = v.get("contextUsage").and_then(serde_json::Value::as_object)
            && let Some(window) = ctx.get("contextWindow").and_then(serde_json::Value::as_u64)
        {
            let tokens = ctx.get("tokens").and_then(serde_json::Value::as_u64);
            let percent = ctx.get("percent").and_then(serde_json::Value::as_f64);
            let source = match ctx.get("source").and_then(serde_json::Value::as_str) {
                Some("condense-estimate") => ContextUsageSource::CondenseEstimate,
                Some("previous-request") => ContextUsageSource::PreviousRequest,
                _ => ContextUsageSource::Live,
            };
            self.footer_snapshot.context_usage = Some(ContextUsageDisplay {
                tokens,
                context_window: window,
                percent,
                source,
            });
        }
        if let Some(usage) = v.get("sessionUsage").and_then(serde_json::Value::as_object) {
            if let Some(inp) = usage.get("input").and_then(serde_json::Value::as_u64) {
                self.footer_snapshot.session_input_tokens = inp;
            }
            if let Some(out) = usage.get("output").and_then(serde_json::Value::as_u64) {
                self.footer_snapshot.session_output_tokens = out;
            }
            let cost = usage
                .get("costTotal")
                .and_then(serde_json::Value::as_f64)
                .or_else(|| usage.get("cost").and_then(serde_json::Value::as_f64))
                .or_else(|| {
                    usage
                        .get("cost")
                        .and_then(|c| c.get("total"))
                        .and_then(serde_json::Value::as_f64)
                });
            if let Some(c) = cost {
                self.footer_snapshot.cost_usd = Some(c);
            }
        }
        if let Some(cache_val) = v.get("cacheLastPct") {
            self.footer_snapshot.cache_hit_pct = cache_val.as_f64();
        }
        if let Some(tp) = v.get("throughput").and_then(serde_json::Value::as_object) {
            let out_tok = tp.get("outputTokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let dur_ms = tp.get("durationMs").and_then(serde_json::Value::as_u64).unwrap_or(0);
            if out_tok > 0 && dur_ms > 0 {
                self.speed_tracker.record_completed(out_tok, dur_ms);
            }
            if let Some(tps) = tp
                .get("tokensPerSecond")
                .and_then(serde_json::Value::as_f64)
                .filter(|x| x.is_finite() && *x > 0.0)
            {
                self.footer_snapshot.speed = Some(OutputSpeedSample {
                    tokens_per_sec: tps,
                    estimated: false,
                });
                self.working_indicator.snapshot.tokens_per_sec = Some(tps);
            }
        }
        if let Some(tools) = v.get("activeTools").and_then(serde_json::Value::as_array) {
            self.active_tools = tools
                .iter()
                .filter_map(|t| {
                    t.get("toolName")
                        .or_else(|| t.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string)
                })
                .collect();
            self.working_indicator.snapshot.active_tool_first = self.active_tools.first().cloned();
            self.working_indicator.snapshot.active_tool_count = self.active_tools.len();
        }
        if let Some(act) = v.get("activity").and_then(serde_json::Value::as_object) {
            if let Some(elapsed) = act.get("elapsedMs").and_then(serde_json::Value::as_u64) {
                self.working_indicator.snapshot.elapsed_ms = elapsed;
            }
            if let Some(phase_str) = act.get("phase").and_then(serde_json::Value::as_str) {
                let phase = match phase_str {
                    "waiting_for_input" | "waiting-for-input" | "waiting" => ActivityPhase::WaitingForInput,
                    "writing" => ActivityPhase::Writing,
                    _ => ActivityPhase::Working,
                };
                self.working_indicator.snapshot.phase = phase;
            }
        }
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

        // Session replacement bumps epoch and clears queues.
        store.pending_steering.push("steer".into());
        let rep_fx = store.reduce_envelope(WireEnvelope::control(
            None,
            Some(3),
            Message::SessionReplaced(SessionReplacedPayload {
                snapshot: snap("s2", 1),
                reason: "switch".into(),
                previous_session_id: Some("s1".into()),
            }),
        ));
        assert_eq!(store.session_epoch, 2);
        assert!(store.pending_steering.is_empty());
        assert!(rep_fx.iter().any(|e| matches!(e, StoreEffect::RequestHistoryOpen { .. })));

        // Regression test (#55.5): stale RunStarted and Before page for old session s1 are rejected!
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
}
