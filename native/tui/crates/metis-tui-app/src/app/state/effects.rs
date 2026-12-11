use std::path::PathBuf;
use std::time::Instant;

use metis_tui_protocol::{
    AckPayload, ActionPayload, CreditPayload, DecisionKind, EditorReadTextReplyPayload,
    HistoryViewKind, Lane, Message, NativeViewKind, NotifyLevel, OpCancelPayload, TurnDisposition,
    WireEnvelope,
};
use metis_tui_render::{Style, ThemeToken};
use metis_tui_widgets::{GitChangeSummary, find_git_root_and_branch};

use crate::app::AppCommand;
use crate::commands;
use crate::history::{EntryImage, EntryKind};
use crate::modals::{BootDecisionModal, DecisionModal};
use crate::panels::{self, ActiveMetisPanel, MetisOverlayEntry};
use crate::store::StoreEffect;

use super::AppState;

impl AppState {
    pub fn handle_host_envelope(&mut self, env: WireEnvelope) -> Vec<AppCommand> {
        self.mark_full_dirty();
        let was_idle = self.next_animation_interval().is_none();
        let seed_history_page = matches!(&env.message, Message::HistoryPage(_));
        let session_replaced = matches!(&env.message, Message::SessionReplaced(_));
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
        let prev_history_head = if seed_history_page && self.selection.has_selection() {
            Some((
                self.store.doc.entries().first().map(|e| e.id.clone()),
                self.store.doc.entries().iter().map(|e| e.row_count()).sum::<usize>(),
            ))
        } else {
            None
        };
        let effects = self.store.reduce_envelope(env);
        if let Some((prev_first_id, prev_total_rows)) = prev_history_head {
            let cur_first_id = self.store.doc.entries().first().map(|e| e.id.clone());
            let cur_total_rows: usize = self.store.doc.entries().iter().map(|e| e.row_count()).sum();
            if cur_first_id != prev_first_id && cur_total_rows > prev_total_rows {
                self.selection.shift_rows(cur_total_rows - prev_total_rows);
            }
        }
        if session_replaced {
            self.pending_prompts.clear();
        }
        let mut cmds = Vec::new();
        for effect in effects {
            self.apply_store_effect(effect, &mut cmds);
        }
        if let Some((entry_id, block_id)) = body_part_target
            && let Some(byte_offset) = self.store.doc.pending_body_chunk_offset(&entry_id)
            && !self.store.connection.is_disconnected()
            && let Some(snapshot) = self.store.doc.snapshot().cloned()
        {
            cmds.push(self.build_body_part_cmd(snapshot, entry_id, block_id, byte_offset));
        }
        if seed_history_page && self.history_seeded_for_epoch != self.store.session_epoch {
            let prompts = self.store.doc.user_prompt_texts();
            if !prompts.is_empty() {
                self.composer.seed_history_from_messages(&prompts, false);
                self.history_seeded_for_epoch = self.store.session_epoch;
            }
        }
        if continue_rehydration {
            let view_h = self.transcript_view_h();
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

    fn apply_store_effect(&mut self, effect: StoreEffect, cmds: &mut Vec<AppCommand>) {
        match effect {
            StoreEffect::OpenBootDecision(payload) => {
                self.modals.boot = Some(BootDecisionModal::new(payload));
            }
            StoreEffect::OpenRestrictedLogin => {
                if self.modals.selector.is_none() {
                    cmds.extend(commands::open_login_flow(self, ""));
                }
            }
            StoreEffect::RequestHistoryOpen { view_kind } => {
                cmds.extend(self.build_ext_viewport_cmd());
                cmds.push(self.build_history_open_cmd(view_kind));
            }
            StoreEffect::SyncHostSettings => {
                cmds.extend(self.build_ext_viewport_cmd());
                cmds.extend(self.request_ext_render_entries_cmds(true));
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
                    self.modals.open_questionnaire(modal);
                    self.last_anim_tick = Some(Instant::now());
                } else if payload.kind == DecisionKind::Form && panels::is_pruner_form_decision(&payload) {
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
                        && (patch.patch.get("busy").and_then(|v| v.as_bool()) == Some(false)
                            || patch.patch.get("rows").is_some()
                            || patch.patch.get("lines").is_some()
                            || patch.patch.get("messages").is_some()
                            || patch.patch.get("thread").is_some()
                            || patch.patch.get("pendingQuestion").is_some())
                    {
                        self.btw_stream_tail.clear();
                        self.btw_stream_row_count = 0;
                    }
                    if patch.view_id == "context_view"
                        && let Some(copy) = patch.patch.get("copyText").and_then(|v| v.as_str())
                        && !copy.is_empty()
                    {
                        cmds.push(AppCommand::CopyToClipboard(copy.to_string()));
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
                        self.btw_stream_tail.clear();
                        self.btw_stream_row_count = 0;
                    }
                    self.modals.close_overlay(&close.view_id);
                }
            }
            StoreEffect::ReadEditorText(req) => {
                let mut reply = EditorReadTextReplyPayload {
                    request_id: req.request_id,
                    draft_rev: self.composer.draft_rev(),
                    text: self.composer.expand_text(),
                    cancelled: false,
                };
                let fits = |r: &EditorReadTextReplyPayload| {
                    panels::fits_control_ipc_frame(None, Message::EditorReadTextReply(r.clone()))
                };
                if !fits(&reply) {
                    let mut lo = 0usize;
                    let mut hi = reply.text.len();
                    let full = std::mem::take(&mut reply.text);
                    while lo < hi {
                        let mid = (lo + hi).div_ceil(2);
                        let mut b = mid;
                        while b > lo && !full.is_char_boundary(b) {
                            b -= 1;
                        }
                        if b == lo {
                            break;
                        }
                        reply.text.clear();
                        reply.text.push_str(&full[..b]);
                        if fits(&reply) {
                            lo = b;
                        } else {
                            hi = b.saturating_sub(1);
                        }
                    }
                    reply.text.clear();
                    reply.text.push_str(&full[..lo]);
                    self.store.push_notification(
                        NotifyLevel::Warning,
                        "Editor text exceeded the 1 MiB IPC frame limit and was truncated",
                    );
                }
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
                let single_match = res.items.len() == 1;
                let rev = res.draft_rev;
                if self.composer.apply_completion_result(res)
                    && single_match
                    && self.tab_auto_apply_draft_rev == Some(rev)
                {
                    self.tab_auto_apply_draft_rev = None;
                    self.composer.accept_completion();
                }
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
                        TurnDisposition::Started | TurnDisposition::Queued => {
                            let entry_id = format!("local-{req_id}");
                            let mut entry_images = Vec::with_capacity(attached.len());
                            let mut to_load = Vec::new();
                            for img in attached {
                                let id = self.store.doc.allocate_image_id();
                                entry_images.push(EntryImage {
                                    image_id: id,
                                    generation: 1,
                                    mime_type: "image/png".to_string(),
                                    path: Some(img.path.display().to_string()),
                                    png_bytes: None,
                                    dims: Some(img.dimensions),
                                    accounted_bytes: 128,
                                });
                                to_load.push((id, img.path));
                            }
                            if ack.disposition == TurnDisposition::Started {
                                self.store.doc.push_local_entry_with_images(
                                    entry_id.clone(),
                                    EntryKind::User,
                                    submitted,
                                    entry_images,
                                    false,
                                );
                                self.store.doc.jump_to_bottom();
                            } else {
                                self.store.doc.queue_pending_user_prompt(
                                    entry_id.clone(),
                                    submitted,
                                    entry_images,
                                );
                            }
                            if !to_load.is_empty() {
                                cmds.push(AppCommand::LoadTurnImages {
                                    local_entry_id: entry_id,
                                    images: to_load,
                                });
                            }
                        }
                        TurnDisposition::Handled => {}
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
            StoreEffect::BtwStreamUpdate {
                delta,
                is_thinking,
                tool_line,
                status,
                clear,
            } => {
                self.apply_btw_stream_update(delta, is_thinking, tool_line, status, clear);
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
                cmds.push(AppCommand::SetTitle(self.store.formatted_window_title()));
                cmds.push(AppCommand::RefreshGitChanges);
            }
            StoreEffect::SetTerminalTitle(title) => {
                cmds.push(AppCommand::SetTitle(title));
            }
            StoreEffect::BashOutputChunk(chunk) => {
                if let Some(id) = self.active_bash_entry_id.clone() {
                    self.store.doc.append_bash_chunk(&id, &chunk);
                }
            }
            StoreEffect::SyncExtRender => {
                cmds.extend(self.request_ext_render_entries_cmds(true));
            }
            StoreEffect::BootCancelledExit(msg) => {
                self.quit_boot_resume_cancelled(msg);
            }
        }
    }

    pub fn handle_host_disconnected(&mut self, reason: String, diagnostics: String) {
        self.mark_full_dirty();
        self.store.boot_resume_loading = false;
        if self.boot_resume_cancelling {
            self.boot_exit_message
                .get_or_insert_with(|| "No session selected".to_string());
            self.should_quit = true;
            return;
        }
        self.pending_prompts.clear();
        self.pending_ops.clear();
        self.active_bash_entry_id = None;
        self.btw_stream_tail.clear();
        self.btw_stream_row_count = 0;
        self.btw_stream_is_thinking = false;
        self.modals.clear_on_disconnect();
        self.store.mark_disconnected(reason, diagnostics);
    }

    fn push_btw_stream_rows(
        btw: &mut metis_tui_widgets::BtwPanel,
        text: &str,
        style: Style,
        kind: metis_tui_widgets::BtwRowKind,
    ) -> usize {
        let mut count = 0usize;
        for line in text.split('\n') {
            btw.push_tagged_row(panels::parse::styled_row(line, style), kind);
            count += 1;
        }
        count
    }

    pub(super) fn apply_btw_stream_update(
        &mut self,
        delta: Option<String>,
        is_thinking: bool,
        tool_line: Option<(String, Option<String>)>,
        status: Option<String>,
        clear: bool,
    ) {
        if clear {
            self.btw_stream_tail.clear();
            self.btw_stream_row_count = 0;
            self.btw_stream_is_thinking = false;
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
        if let Some((summary, preview)) = tool_line {
            if self.btw_stream_row_count == 0 && btw.rows.last().is_some_and(|r| r.plain_text() == "…") {
                btw.pop_row();
            }
            self.btw_stream_tail.clear();
            self.btw_stream_row_count = 0;
            self.btw_stream_is_thinking = false;
            panels::parse::push_btw_tool_rows(
                &mut |row, kind| btw.push_tagged_row(row, kind),
                &summary,
                preview.as_deref(),
                &self.theme,
            );
        }
        if let Some(chunk) = delta {
            let (style, kind) = if is_thinking {
                (self.theme.fg(ThemeToken::ThinkingText), metis_tui_widgets::BtwRowKind::Thinking)
            } else {
                (self.theme.fg(ThemeToken::Text), metis_tui_widgets::BtwRowKind::Normal)
            };
            if self.btw_stream_row_count == 0 && btw.rows.last().is_some_and(|r| r.plain_text() == "…") {
                btw.pop_row();
            }
            if self.btw_stream_row_count > 0 && self.btw_stream_is_thinking != is_thinking {
                self.btw_stream_tail.clear();
                self.btw_stream_row_count = 0;
            }
            self.btw_stream_is_thinking = is_thinking;
            if self.btw_stream_row_count > 0
                && btw.rows.last().is_some_and(|r| r.plain_text() == self.btw_stream_tail)
            {
                btw.pop_row();
                self.btw_stream_row_count -= 1;
                self.btw_stream_tail.push_str(&chunk);
                self.btw_stream_row_count += Self::push_btw_stream_rows(btw, &self.btw_stream_tail, style, kind);
            } else {
                if self.btw_stream_row_count > 0 {
                    let keep = btw.rows.len().saturating_sub(self.btw_stream_row_count);
                    btw.truncate_rows(keep);
                    self.btw_stream_row_count = 0;
                }
                self.btw_stream_tail.clear();
                self.btw_stream_tail.push_str(&chunk);
                self.btw_stream_row_count = Self::push_btw_stream_rows(btw, &self.btw_stream_tail, style, kind);
            }
            if let Some(pos) = self.btw_stream_tail.rfind('\n') {
                self.btw_stream_tail.drain(..=pos);
            }
        }
    }

    fn content_width_for_cols(&self, cols: u16) -> u16 {
        let cfg = &self.layout_cfg;
        let margin = if cfg.margin_x > 0
            && cols >= cfg.min_margin_width.max(cfg.margin_x.saturating_mul(2).saturating_add(20))
        {
            cfg.margin_x
        } else {
            0
        };
        let avail_w = cols.saturating_sub(margin.saturating_mul(2)).max(16);
        cfg.max_content_width
            .map_or(avail_w, |max_w| avail_w.min(max_w.max(20)))
    }

    pub fn handle_resize_to(&mut self, cols: u16, rows: u16) -> Vec<AppCommand> {
        self.mark_full_dirty();
        self.selection.clear();
        if cols > 0 && rows > 0 {
            self.last_geometry.screen.width = cols;
            self.last_geometry.screen.height = rows;
            self.last_geometry.transcript.width = self.content_width_for_cols(cols);
        }
        let mut cmds: Vec<AppCommand> = self
            .store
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
            .collect();
        if self.store.doc.awaiting_initial_open() && self.store.connection.is_ready() {
            cmds.push(self.build_history_open_cmd(HistoryViewKind::Chat));
        }
        cmds.extend(self.build_ext_viewport_cmd());
        cmds.extend(self.request_ext_render_entries_cmds(false));
        cmds
    }

    fn effective_ext_render_width(&self) -> u16 {
        let w = if self.last_geometry.transcript.width >= 20 {
            self.last_geometry.transcript.width
        } else if self.last_geometry.screen.width >= 20 {
            self.content_width_for_cols(self.last_geometry.screen.width)
        } else {
            120
        };
        w.max(20)
    }

    pub(crate) fn build_ext_viewport_cmd(&mut self) -> Vec<AppCommand> {
        if !self.store.connection.is_ready() {
            return Vec::new();
        }
        let width = self.effective_ext_render_width();
        let height = self.last_geometry.screen.height.max(8);
        let req_id = self.next_req_id("extvp");
        vec![AppCommand::control(
            Some(req_id),
            Message::Action(ActionPayload {
                target: "ext_render".into(),
                generation: 0,
                kind: "set_viewport".into(),
                payload: serde_json::json!({
                    "width": width,
                    "widgetWidth": width,
                    "height": height,
                    "toolsExpanded": self.store.tools_expanded,
                }),
            }),
        )]
    }

    pub(crate) fn request_ext_render_entries_cmds(&mut self, include_unrendered: bool) -> Vec<AppCommand> {
        if !self.store.connection.is_ready() {
            return Vec::new();
        }
        let ids = self.store.doc.custom_renderable_entry_ids(include_unrendered);
        if ids.is_empty() {
            return Vec::new();
        }
        let width = self.effective_ext_render_width();
        let items: Vec<serde_json::Value> = ids
            .into_iter()
            .take(64)
            .map(|id| {
                let item_expanded = self
                    .store
                    .doc
                    .effective_entry_expanded(&id, self.store.tools_expanded);
                serde_json::json!({ "id": id, "entryId": id, "expanded": item_expanded })
            })
            .collect();
        let req_id = self.next_req_id("extren");
        self.pending_ops
            .insert(req_id.clone(), commands::PendingControlOp::ExtRender);
        vec![AppCommand::control(
            Some(req_id),
            Message::Action(ActionPayload {
                target: "ext_render".into(),
                generation: 0,
                kind: "render_entries".into(),
                payload: serde_json::json!({
                    "width": width,
                    "expanded": self.store.tools_expanded,
                    "items": items,
                }),
            }),
        )]
    }
}
