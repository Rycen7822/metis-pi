use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use metis_tui_protocol::{
    AckPayload, AuthLoginCancelPayload, AuthLoginReplyPayload, BodyPartRequestPayload,
    CompletionItem, CompletionResultPayload, CompletionTrigger, CoordUnit, CreditPayload,
    CycleDirection, DEFAULT_MAX_PAGE_BYTES, DEFAULT_MAX_PAGE_ITEMS, DecisionKind,
    EditorReadTextReplyPayload, HelloPayload, HistoryOpenPayload, HistoryPageRequestPayload,
    HistoryViewKind, Lane, Message, NativeViewKind, NotifyLevel, OpCancelPayload, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, SessionOpPayload, TurnAbortPayload, TurnDisposition, TurnPromptPayload,
    WireEnvelope, WireLimits,
};
use metis_tui_render::{CellBuffer, DiffEmitter, StyledRow, Theme};
use metis_tui_tty::keys::{KeyContext, is_key_release, matches_key};
use metis_tui_tty::mouse::{MouseAction, MouseButton, MouseEvent, WheelScrollAccelerator};
use metis_tui_visual::{CellDimensions, KittyImageCache, PastedImageFile};
use metis_tui_widgets::{
    FileAutocompleteResult, FooterAction, GitChangeSummary, KeyEvent,
    MouseButton as WidgetMouseButton, MouseEvent as WidgetMouseEvent, MouseKind as WidgetMouseKind,
    QuestionnaireOutcome, ServiceOutcome, SubagentWidgetAction, ThinkingDisplayMode,
    find_git_root_and_branch,
};

use crate::commands::{self, PendingControlOp};
use crate::composer::{Composer, EnterOutcome};
use crate::history::{ClickableTranscriptCard, DocStore, EntryImage, EntryKind, PageDirection};
use crate::input_bridge::{extract_plain_char, tty_mouse_to_widget_mouse, tty_seq_to_widget_key};
use crate::layout::{
    FrameGeometry, FrameRenderCtx, LayoutConfig, MouseSelectionState, RenderedFrame,
    render_fullscreen_frame,
};
use crate::modals::{
    ActiveSelector, BootDecisionModal, DecisionModal, FocusTarget, ModalStack,
};
use crate::panels::{self, ActiveMetisPanel, MetisOverlayEntry};
use crate::store::{AppStore, StoreEffect};

use super::AppCommand;

const DOUBLE_CTRL_C_WINDOW: Duration = Duration::from_millis(1500);
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
struct PendingSearchQuery {
    daemon_gen: Option<u64>,
    draft_rev: u64,
    replace_start: u32,
    replace_end: u32,
    fallback_envelope: WireEnvelope,
}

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
    pub last_transcript_rows: Vec<StyledRow>,
    pub last_clickable_cards: Vec<ClickableTranscriptCard>,
    pub pending_ops: HashMap<String, PendingControlOp>,
    pub active_bash_entry_id: Option<String>,
    last_left_press: Option<(u16, u16)>,
    last_ctrl_c_at: Option<Instant>,
    last_esc_at: Option<Instant>,
    last_anim_tick: Option<Instant>,
    started_at: Instant,
    pending_prompts: VecDeque<(String, String, Vec<PastedImageFile>)>,
    pending_search: Option<PendingSearchQuery>,
    btw_stream_buf: String,
    btw_stream_row_count: usize,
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
            pending_ops: HashMap::new(),
            active_bash_entry_id: None,
            last_left_press: None,
            last_ctrl_c_at: None,
            last_esc_at: None,
            last_anim_tick: None,
            started_at: Instant::now(),
            pending_prompts: VecDeque::new(),
            pending_search: None,
            btw_stream_buf: String::new(),
            btw_stream_row_count: 0,
            req_seq: 1,
        }
    }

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

    pub fn reset_animation_clock(&mut self, now: Instant) {
        self.last_anim_tick = Some(now);
    }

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

    pub fn apply_git_changes(&mut self, outcome: ServiceOutcome<GitChangeSummary>) {
        if let ServiceOutcome::Ready(summary) = outcome {
            self.store.set_git_summary(summary);
        }
    }

    pub fn set_pending_search_daemon_gen(&mut self, daemon_gen: u64) {
        if let Some(pending) = &mut self.pending_search {
            pending.daemon_gen = Some(daemon_gen);
        }
    }

    pub fn has_pending_search(&self) -> bool {
        self.pending_search.is_some()
    }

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
                        .map(|c| CompletionItem {
                            value: format!("@{} ", c.relative_path),
                            label: c.relative_path,
                            description: (!c.git_status.is_empty()).then_some(c.git_status),
                            kind: Some("file".to_string()),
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

    pub(crate) fn restore_pending_prompt_on_error(&mut self, request_id: &str) {
        if let Some(idx) = self.pending_prompts.iter().position(|(id, _, _)| id == request_id)
            && let Some((_, submitted, attached)) = self.pending_prompts.remove(idx)
        {
            self.restore_submitted_prompt(submitted, attached);
        }
    }

    fn restore_submitted_prompt(&mut self, submitted: String, attached: Vec<PastedImageFile>) {
        if submitted.is_empty() && attached.is_empty() {
            return;
        }
        if self.composer.is_empty() {
            self.composer.restore_draft(submitted, attached);
        } else {
            self.composer.record_history_with_images(&submitted, attached);
        }
    }

    pub fn update_cell_dimensions(&mut self, dims: CellDimensions) {
        self.store.doc.set_cell_dims(dims);
    }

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

    fn render_frame_raw(&mut self, cols: u16, rows: u16) -> RenderedFrame {
        let mut ctx = FrameRenderCtx {
            store: &mut self.store,
            composer: &self.composer,
            modals: &mut self.modals,
            selection: &self.selection,
            kitty_cache: &mut self.kitty_cache,
            theme: &self.theme,
            cfg: &self.layout_cfg,
            cwd_display: &self.cwd_display,
        };
        render_fullscreen_frame(cols, rows, &mut ctx)
    }

    pub fn render_frame(&mut self, cols: u16, rows: u16) -> RenderedFrame {
        let rendered = self.render_frame_raw(cols, rows);
        self.last_geometry = rendered.geometry;
        self.last_transcript_rows = rendered.transcript_rows.clone();
        self.last_clickable_cards = rendered.clickable_cards.clone();
        rendered
    }

    pub fn render_ansi(
        &mut self,
        prev: Option<&CellBuffer>,
        cols: u16,
        rows: u16,
        emitter: &DiffEmitter,
    ) -> (CellBuffer, String) {
        let rendered = self.render_frame_raw(cols, rows);
        self.last_geometry = rendered.geometry;
        self.last_transcript_rows = rendered.transcript_rows;
        self.last_clickable_cards = rendered.clickable_cards;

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

    pub fn handle_host_envelope(&mut self, env: WireEnvelope) -> Vec<AppCommand> {
        let was_idle = self.next_animation_interval().is_none();
        let continue_rehydration = matches!(
            &env.message,
            Message::BodyPartResult(_) | Message::HistoryPage(_) | Message::EntryLink(_)
        ) || matches!(&env.message, Message::Response(r) if !r.ok);
        let body_part_target = match &env.message {
            Message::BodyPartResult(part) if !part.eof => {
                Some((part.entry_id.clone(), part.block_id.clone()))
            }
            _ => None,
        };
        let effects = self.store.reduce_envelope(env);
        let mut cmds = Vec::new();
        for effect in effects {
            match effect {
                StoreEffect::OpenBootDecision(payload) => {
                    self.modals.boot = Some(BootDecisionModal::new(payload));
                }
                StoreEffect::OpenRestrictedLogin => {
                    if self.modals.login.is_none() && self.modals.selector.is_none() {
                        cmds.extend(commands::open_login_flow(self, ""));
                    }
                }
                StoreEffect::RequestHistoryOpen { view_kind } => {
                    cmds.push(self.build_history_open_cmd(view_kind));
                }
                StoreEffect::SyncHostSettings => {
                    cmds.extend(commands::request_startup_settings_sync(self));
                }
                StoreEffect::CancelOps(req_ids) => {
                    for target_request_id in req_ids {
                        cmds.push(AppCommand::control(
                            None,
                            Message::OpCancel(OpCancelPayload {
                                target_request_id,
                                reason: Some("viewport_superseded".into()),
                            }),
                        ));
                    }
                }
                StoreEffect::AckDataReset { through_seq } => {
                    if let Some(seq) = through_seq {
                        cmds.push(AppCommand::control(
                            None,
                            Message::Ack(AckPayload {
                                lane: Lane::Data,
                                through_seq: seq,
                            }),
                        ));
                    }
                }
                StoreEffect::ReplenishDataCredit(bytes) => {
                    cmds.push(AppCommand::control(
                        None,
                        Message::Credit(CreditPayload {
                            lane: Lane::Data,
                            bytes,
                        }),
                    ));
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
                        if patch.view_id == "btw"
                            && patch.patch.get("busy").and_then(|v| v.as_bool()) == Some(false)
                        {
                            self.btw_stream_buf.clear();
                            self.btw_stream_row_count = 0;
                        }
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
                        if close.view_id == "btw" {
                            self.btw_stream_buf.clear();
                            self.btw_stream_row_count = 0;
                        }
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
                    cmds.push(AppCommand::control(None, Message::EditorReadTextReply(reply)));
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
                    let matched_entry = match request_id.as_deref() {
                        Some(rid) => self
                            .pending_prompts
                            .iter()
                            .position(|(pending_id, _, _)| pending_id == rid)
                            .and_then(|idx| self.pending_prompts.remove(idx)),
                        None => self.pending_prompts.pop_front(),
                    };
                    if let Some((req_id, submitted, attached)) = matched_entry {
                        match ack.disposition {
                            TurnDisposition::Started | TurnDisposition::Queued | TurnDisposition::Handled => {
                                if ack.disposition == TurnDisposition::Started
                                    || ack.disposition == TurnDisposition::Queued
                                {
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
                                    if ack.disposition == TurnDisposition::Started {
                                        let entry_id = format!("local-{req_id}");
                                        self.store.doc.push_local_entry_with_images(
                                            entry_id,
                                            EntryKind::User,
                                            submitted,
                                            entry_images,
                                            false,
                                        );
                                        self.store.doc.jump_to_bottom();
                                    } else {
                                        let entry_id = format!("local-{req_id}");
                                        self.store
                                            .doc
                                            .queue_pending_user_prompt(entry_id, submitted, entry_images);
                                    }
                                }
                            }
                            TurnDisposition::Error | TurnDisposition::Unknown(_) => {
                                self.restore_submitted_prompt(submitted, attached);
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
                    cmds.extend(commands::handle_control_response(self, response));
                }
                StoreEffect::HandleTreeChildren(res) => {
                    cmds.extend(commands::handle_tree_children(self, res));
                }
                StoreEffect::BtwStreamUpdate { delta, status, clear } => {
                    self.apply_btw_stream_update(delta, status, clear);
                }
                StoreEffect::RefreshGitChanges => {
                    cmds.push(AppCommand::RefreshGitChanges);
                }
                StoreEffect::SessionCwdChanged(cwd) => {
                    self.cwd_path = PathBuf::from(&cwd);
                    self.cwd_display = cwd;
                    let git = find_git_root_and_branch(&self.cwd_path).map(|(_, branch)| GitChangeSummary {
                        branch,
                        ..GitChangeSummary::default()
                    });
                    self.store.set_cwd(&self.cwd_display, git);
                    cmds.push(AppCommand::RefreshGitChanges);
                }
                StoreEffect::SetTerminalTitle(title) => {
                    cmds.push(AppCommand::SetTitle(title));
                }
            }
        }
        if let Some((entry_id, block_id)) = body_part_target
            && let Some(byte_offset) = self.store.doc.pending_body_chunk_offset(&entry_id)
            && !self.store.connection.is_disconnected()
            && let Some(snapshot) = self.store.doc.snapshot().cloned()
        {
            let max_bytes = self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES);
            let req_id = self.next_req_id("bpart");
            self.store
                .doc
                .register_body_request(req_id.clone(), entry_id.clone());
            cmds.push(AppCommand::control(
                Some(req_id),
                Message::BodyPart(BodyPartRequestPayload {
                    snapshot,
                    entry_id,
                    block_id,
                    byte_offset,
                    max_bytes,
                }),
            ));
        }
        if continue_rehydration {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            cmds.extend(self.maybe_rehydrate_visible_cmds(view_h));
        }
        let now_active = self.next_animation_interval().is_some();
        if was_idle && now_active {
            self.last_anim_tick = Some(Instant::now());
        } else if !now_active {
            self.last_anim_tick = None;
        }
        cmds
    }

    pub fn handle_host_disconnected(&mut self, reason: String, diagnostics: String) {
        self.pending_prompts.clear();
        self.pending_ops.clear();
        self.active_bash_entry_id = None;
        self.btw_stream_buf.clear();
        self.btw_stream_row_count = 0;
        self.modals.clear_on_disconnect();
        self.store.mark_disconnected(reason, diagnostics);
    }

    fn apply_btw_stream_update(&mut self, delta: Option<String>, status: Option<String>, clear: bool) {
        if clear {
            self.btw_stream_buf.clear();
            self.btw_stream_row_count = 0;
            return;
        }
        let Some(overlay) = self
            .modals
            .overlays
            .iter_mut()
            .rev()
            .find(|ov| matches!(ov.panel, ActiveMetisPanel::Btw(_)))
        else {
            return;
        };
        let ActiveMetisPanel::Btw(btw) = &mut overlay.panel else {
            return;
        };
        if let Some(st) = status {
            btw.status = st;
        }
        if let Some(chunk) = delta {
            self.btw_stream_buf.push_str(&chunk);
            if self.btw_stream_row_count == 0
                && btw.rows.last().is_some_and(|r| r.plain_text() == "…")
            {
                btw.rows.pop();
            } else if self.btw_stream_row_count > 0 {
                let keep = btw.rows.len().saturating_sub(self.btw_stream_row_count);
                btw.rows.truncate(keep);
            }
            let style = self.theme.fg(metis_tui_render::ThemeToken::Text);
            let mut count = 0usize;
            for line in self.btw_stream_buf.split('\n') {
                btw.rows.push(StyledRow::from_parts(
                    vec![(
                        metis_tui_render::StyledSpan::new(line, style),
                        metis_tui_render::CopySpanKind::Literal(line.to_string()),
                    )],
                    metis_tui_render::RowBreakKind::HardNewline,
                ));
                count += 1;
            }
            self.btw_stream_row_count = count;
        }
    }

    pub fn handle_resize(&mut self) -> Vec<AppCommand> {
        self.selection.clear();
        self.store
            .doc
            .bump_viewport_generation()
            .into_iter()
            .map(|target_request_id| {
                AppCommand::control(
                    None,
                    Message::OpCancel(OpCancelPayload {
                        target_request_id,
                        reason: Some("resize".into()),
                    }),
                )
            })
            .collect()
    }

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
                            q.handle_key(KeyEvent::char(ch))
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
                        let ev = KeyEvent::char(ch);
                        match sel {
                            ActiveSelector::Model(m) => {
                                let _ = m.handle_key(ev);
                            }
                            ActiveSelector::ScopedModels(s) => {
                                let _ = s.handle_key(ev);
                            }
                            ActiveSelector::Resume(r) => {
                                let _ = r.handle_key(ev);
                            }
                            ActiveSelector::Settings(s) => {
                                let _ = s.handle_key(ev);
                            }
                            ActiveSelector::AuthLogin(a) => {
                                let _ = a.handle_key(ev);
                            }
                            ActiveSelector::Hotkeys(h) => {
                                let _ = h.handle_key(ev);
                            }
                            _ => {}
                        }
                    }
                }
                Vec::new()
            }
            FocusTarget::SearchOverlay => {
                for ch in text.chars().filter(|c| !c.is_control()) {
                    commands::handle_search_key(self, KeyEvent::char(ch));
                }
                Vec::new()
            }
            FocusTarget::OverlayView => {
                let mut cmds = Vec::new();
                for ch in text.chars().filter(|c| !c.is_control()) {
                    cmds.extend(panels::handle_metis_overlay_key(self, KeyEvent::char(ch)));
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

    pub fn handle_key_sequence(&mut self, seq: &str, ctx: KeyContext, now: Instant) -> Vec<AppCommand> {
        if seq.is_empty() || is_key_release(seq) {
            return Vec::new();
        }

        if self.modals.boot.is_some() {
            return self.handle_boot_modal_key(seq, ctx);
        }
        if self.modals.login.is_some() {
            return self.handle_login_modal_key(seq, ctx);
        }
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
        if !self.modals.decisions.is_empty() {
            return self.handle_decision_modal_key(seq, ctx);
        }
        if self.modals.selector.is_some() {
            return tty_seq_to_widget_key(seq, ctx)
                .map_or_else(Vec::new, |wk| commands::handle_selector_key(self, wk));
        }
        if !self.modals.overlays.is_empty() {
            return tty_seq_to_widget_key(seq, ctx)
                .map_or_else(Vec::new, |wk| panels::handle_metis_overlay_key(self, wk));
        }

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

        if self.modals.search.is_some() {
            if matches_key(seq, "ctrl+shift+f", ctx) {
                commands::open_search_overlay(self);
                return Vec::new();
            }
            if let Some(wk) = tty_seq_to_widget_key(seq, ctx) {
                commands::handle_search_key(self, wk);
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
                return self.maybe_rehydrate_visible_cmds(view_h);
            }
            return Vec::new();
        }

        if matches_key(seq, "ctrl+c", ctx) {
            self.last_esc_at = None;
            return self.handle_ctrl_c(now);
        }
        self.last_ctrl_c_at = None;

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
                return vec![AppCommand::control(
                    Some(id),
                    Message::TurnAbort(TurnAbortPayload {
                        target_run_id: Some(run_id),
                    }),
                )];
            }
            if self.active_bash_entry_id.is_some() {
                self.last_esc_at = None;
                let id = self.next_req_id("abortbash");
                return vec![AppCommand::control(
                    Some(id),
                    Message::AbortBash(SessionOpPayload {
                        params: serde_json::json!({}),
                    }),
                )];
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
            return self.sync_viewport_history_cmds(view_h);
        }
        if matches_key(seq, "ctrl+down", ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.jump_to_prompt(1, view_h);
            return self.sync_viewport_history_cmds(view_h);
        }
        if matches_key(seq, "ctrl+o", ctx) {
            let expanded = self.store.toggle_tools_expanded();
            self.store.push_notification(
                NotifyLevel::Info,
                if expanded { "Tool outputs expanded" } else { "Tool outputs collapsed" },
            );
            return if expanded {
                self.maybe_expand_truncated_tools_cmds()
            } else {
                Vec::new()
            };
        }
        if matches_key(seq, "ctrl+t", ctx) {
            let label = match self.store.cycle_thinking_mode() {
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
        if !self.store.bg_shell.sessions.is_empty()
            && let Some(wk) = tty_seq_to_widget_key(seq, ctx)
            && let Some(act) = self.store.bg_shell.handle_key(wk)
        {
            return panels::handle_bg_shell_action(self, act);
        }
        if matches_key(seq, "pageUp", ctx) {
            let step = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.scroll_by(-(step as i32), step);
            return self.sync_viewport_history_cmds(step);
        }
        if matches_key(seq, "pageDown", ctx) {
            let step = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.scroll_by(step as i32, step);
            return self.maybe_rehydrate_visible_cmds(step);
        }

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
            if matches_key(seq, "tab", ctx) {
                self.composer.accept_completion();
                return Vec::new();
            }
            if matches_key(seq, "enter", ctx) {
                let submits_command = self
                    .composer
                    .autocomplete
                    .as_ref()
                    .and_then(|m| m.selected_item())
                    .is_some_and(|item| item.kind.as_deref() == Some("command"))
                    && self.composer.text().starts_with('/')
                    && !self.composer.text().contains(char::is_whitespace);
                self.composer.accept_completion();
                if !submits_command {
                    return Vec::new();
                }
            }
        }

        self.handle_composer_key(seq, ctx)
    }

    fn translate_widget_mouse(&mut self, event: MouseEvent) -> WidgetMouseEvent {
        let mut w_ev = tty_mouse_to_widget_mouse(event, None);
        if event.action == MouseAction::Press && event.button == MouseButton::Left {
            self.last_left_press = Some((event.x, event.y));
        } else if event.action == MouseAction::Release
            && self.last_left_press.take() == Some((event.x, event.y))
        {
            w_ev.button = WidgetMouseButton::Left;
            w_ev.kind = WidgetMouseKind::Click;
        }
        w_ev
    }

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
            let collapsed_bar_y = self.last_geometry.dock.y.saturating_sub(1);
            if !q.collapsed || event.y == collapsed_bar_y {
                let w_ev = self.translate_widget_mouse(event);
                let (req_id, outcome) = {
                    let q_mut = self.modals.questionnaire.as_mut().unwrap();
                    (q_mut.request_id.clone(), q_mut.handle_mouse(w_ev))
                };
                return panels::apply_questionnaire_outcome(self, req_id, outcome);
            }
        }
        if self.modals.selector.is_some() {
            let w_ev = self.translate_widget_mouse(event);
            return commands::handle_selector_mouse(self, w_ev);
        }
        if !self.modals.overlays.is_empty() {
            let w_ev = self.translate_widget_mouse(event);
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
                let _ = commands::handle_search_mouse(
                    self,
                    WidgetMouseEvent {
                        button: WidgetMouseButton::Left,
                        ..click
                    },
                );
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
                return self.maybe_rehydrate_visible_cmds(view_h);
            }
        }
        let scrollbar = self.last_geometry.scrollbar;
        let footer = self.last_geometry.footer;
        let view_h = usize::from(transcript.height.max(1));

        if !footer.is_empty() && footer.contains(event.x, event.y) {
            let w_ev = tty_mouse_to_widget_mouse(event, None);
            let mut cmds = Vec::new();
            if let Some(FooterAction::OpenGoal) = self.store.footer.handle_mouse(w_ev) {
                cmds.push(panels::build_action_cmd(
                    self,
                    "goal",
                    0,
                    "open",
                    serde_json::json!({}),
                ));
            }
            if !cmds.is_empty() || matches!(event.action, MouseAction::Press | MouseAction::Release) {
                return cmds;
            }
        }

        let now_ms = now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0;
        if let Some(delta) = wheel.signed_delta(&event, now_ms) {
            self.selection.clear();
            self.store.doc.scroll_by(delta, view_h);
            return if delta < 0 {
                self.sync_viewport_history_cmds(view_h)
            } else {
                self.maybe_rehydrate_visible_cmds(view_h)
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
                    return self.sync_viewport_history_cmds(view_h);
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
                    return self.sync_viewport_history_cmds(view_h);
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
        if self
            .last_ctrl_c_at
            .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_CTRL_C_WINDOW)
        {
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
            return vec![AppCommand::control(None, Message::BootReply(reply))];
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
            return vec![AppCommand::control(None, Message::BootReply(reply))];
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
            return login_id.map_or_else(Vec::new, |lid| {
                vec![AppCommand::control(
                    None,
                    Message::AuthLoginCancel(AuthLoginCancelPayload { login_id: lid }),
                )]
            });
        }
        if matches_key(seq, "backspace", ctx) {
            login.backspace();
            return Vec::new();
        }
        if matches_key(seq, "enter", ctx) {
            let login_id = login.login_id.clone();
            let provider = login.provider.clone();
            let secret = login.take_secret();
            if secret.is_empty() {
                return Vec::new();
            }
            self.modals.login = None;
            if let Some(lid) = login_id {
                let req_id = self.next_req_id("lreply");
                self.pending_ops
                    .insert(req_id.clone(), commands::PendingControlOp::AuthLoginReply { provider });
                return vec![AppCommand::control(
                    Some(req_id),
                    Message::AuthLoginReply(AuthLoginReplyPayload {
                        login_id: lid,
                        value: Some(secret),
                        cancelled: false,
                    }),
                )];
            }
            self.store.push_notification(
                NotifyLevel::Error,
                "No active backend login session — run /login <provider>",
            );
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
            return vec![AppCommand::control(None, Message::DecisionReply(reply))];
        }
        if matches_key(seq, "tab", ctx) || matches_key(seq, "left", ctx) || matches_key(seq, "right", ctx) {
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
        if matches_key(seq, "backspace", ctx) {
            modal.backspace();
            return Vec::new();
        }
        if modal.payload.kind == DecisionKind::Editor {
            if matches_key(seq, "ctrl+s", ctx) || matches_key(seq, "ctrl+d", ctx) {
                if let Ok(reply) = modal.submit() {
                    self.modals.decisions.pop();
                    return vec![AppCommand::control(None, Message::DecisionReply(reply))];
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
                return vec![AppCommand::control(None, Message::DecisionReply(reply))];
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
                    let attached_refs = self.composer.build_attachment_refs();
                    if text.trim().is_empty() && attached_refs.is_empty() {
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
                    let prompt_env = WireEnvelope::control(
                        Some(req_id.clone()),
                        None,
                        Message::TurnPrompt(TurnPromptPayload {
                            text: text.clone(),
                            images: attached_refs,
                            expand_templates: None,
                        }),
                    );
                    if let Err(err) = metis_tui_protocol::encode_json_line(
                        &prompt_env,
                        self.store.limits.max_json_line_bytes,
                    ) {
                        self.store.push_notification(
                            NotifyLevel::Error,
                            format!(
                                "Prompt exceeds {} KiB frame limit ({err}) — draft preserved",
                                self.store.limits.max_json_line_bytes / 1024
                            ),
                        );
                        return Vec::new();
                    }
                    let attached_files = self.composer.attached_images().to_vec();
                    self.composer
                        .reset_after_submit_with_images(&text, attached_files.clone());
                    self.pending_prompts
                        .push_back((req_id, text, attached_files));
                    return vec![AppCommand::SendEnvelope(Box::new(prompt_env))];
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
        AppCommand::control(
            Some(req_id),
            Message::HistoryOpen(HistoryOpenPayload {
                view_kind,
                anchor_entry_id: None,
                max_items: self.store.limits.max_page_items.min(DEFAULT_MAX_PAGE_ITEMS),
                max_bytes: self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES),
                viewport_generation,
            }),
        )
    }

    fn sync_viewport_history_cmds(&mut self, viewport_height: usize) -> Vec<AppCommand> {
        let mut cmds = self.maybe_prefetch_older_cmd(viewport_height);
        cmds.extend(self.maybe_rehydrate_visible_cmds(viewport_height));
        cmds
    }

    fn maybe_expand_truncated_tools_cmds(&mut self) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() {
            return Vec::new();
        }
        let max_bytes = self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES);
        self.store
            .doc
            .take_needed_tool_expansions(8)
            .into_iter()
            .map(|(snapshot, entry_id)| {
                let req_id = self.next_req_id("bpart");
                self.store
                    .doc
                    .register_body_request(req_id.clone(), entry_id.clone());
                AppCommand::control(
                    Some(req_id),
                    Message::BodyPart(BodyPartRequestPayload {
                        snapshot,
                        entry_id,
                        block_id: None,
                        byte_offset: 0,
                        max_bytes,
                    }),
                )
            })
            .collect()
    }

    fn maybe_rehydrate_visible_cmds(&mut self, viewport_height: usize) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() {
            return Vec::new();
        }
        let max_bytes = self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES);
        let (needed, cancelled) = self.store.doc.take_needed_rehydrations(viewport_height, 8);
        let mut cmds = Vec::with_capacity(cancelled.len() + needed.len());
        for target_request_id in cancelled {
            cmds.push(AppCommand::control(
                None,
                Message::OpCancel(OpCancelPayload {
                    target_request_id,
                    reason: Some("rehydration_offscreen".into()),
                }),
            ));
        }
        for (snapshot, entry_id) in needed {
            let req_id = self.next_req_id("bpart");
            self.store
                .doc
                .register_body_request(req_id.clone(), entry_id.clone());
            cmds.push(AppCommand::control(
                Some(req_id),
                Message::BodyPart(BodyPartRequestPayload {
                    snapshot,
                    entry_id,
                    block_id: None,
                    byte_offset: 0,
                    max_bytes,
                }),
            ));
        }
        cmds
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
        vec![AppCommand::control(
            Some(req_id),
            Message::HistoryBefore(HistoryPageRequestPayload {
                snapshot,
                cursor,
                max_items: self.store.limits.max_page_items.min(DEFAULT_MAX_PAGE_ITEMS),
                max_bytes: self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES),
                viewport_generation,
            }),
        )]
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
