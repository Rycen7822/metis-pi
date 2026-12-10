use std::path::PathBuf;
use std::time::{Duration, Instant};

use metis_tui_protocol::{
    AuthLoginCancelPayload, AuthLoginReplyPayload, CycleDirection, DecisionKind, Message,
    NotifyLevel, SessionOpPayload, SettingsUpdatePayload, ShortcutInvokePayload, TurnAbortPayload,
    TurnPromptPayload, WireEnvelope,
};
use metis_tui_tty::keys::{KeyContext, is_key_release, matches_key};
use metis_tui_widgets::{
    ActivityPhase, KeyCode, KeyEvent, ResumeScope, ResumeSelectorAction, SelectorOutcome,
};

use crate::app::AppCommand;
use crate::commands::{self, PendingControlOp};
use crate::composer::EnterOutcome;
use crate::input_bridge::{extract_plain_char, tty_seq_to_widget_key};
use crate::modals::{ActiveSelector, FocusTarget};
use crate::panels;

use super::{AppState, boot_resume_confirm_cmd};

const DOUBLE_CTRL_C_WINDOW: Duration = Duration::from_millis(500);
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(500);

impl AppState {
    pub fn handle_paste(&mut self, text: &str) -> Vec<AppCommand> {
        self.mark_full_dirty();
        match self.focus_target() {
            FocusTarget::LoginModal => {
                if let Some(login) = &mut self.modals.login {
                    login.push_str(text);
                }
                Vec::new()
            }
            FocusTarget::DecisionModal => {
                if let Some(q) = &mut self.modals.questionnaire
                    && !q.collapsed
                {
                    let req_id = q.request_id.clone();
                    let outcome = q.handle_paste(text);
                    return panels::apply_questionnaire_outcome(self, req_id, outcome);
                }
                if let Some(modal) = self.modals.active_decision_mut() {
                    modal.push_str(text);
                }
                Vec::new()
            }
            FocusTarget::SelectorModal => {
                if let Some(sel) = &mut self.modals.selector {
                    match sel {
                        ActiveSelector::Model(m) => { let _ = m.handle_paste(text); }
                        ActiveSelector::ScopedModels(s) => { let _ = s.handle_paste(text); }
                        ActiveSelector::Tree(t) => { let _ = t.handle_paste(text); }
                        ActiveSelector::Resume(r) => { let _ = r.handle_paste(text); }
                        ActiveSelector::Settings(s) => { let _ = s.handle_paste(text); }
                        ActiveSelector::AuthLogin(a) => { let _ = a.handle_paste(text); }
                        ActiveSelector::Hotkeys(h) => { let _ = h.handle_paste(text); }
                        _ => {}
                    }
                }
                Vec::new()
            }
            FocusTarget::SearchOverlay => {
                commands::handle_search_paste(self, text);
                Vec::new()
            }
            FocusTarget::OverlayView => panels::handle_metis_overlay_paste(self, text),
            FocusTarget::BootModal => {
                if let Some(boot) = &mut self.modals.boot
                    && let Some(resume) = &mut boot.resume
                {
                    let _ = resume.handle_paste(text);
                }
                Vec::new()
            }
            FocusTarget::Autocomplete | FocusTarget::Composer => {
                self.composer.insert_paste(text);
                Vec::new()
            }
        }
    }

    pub fn handle_key_sequence(&mut self, seq: &str, ctx: KeyContext, now: Instant) -> Vec<AppCommand> {
        if seq.is_empty() || is_key_release(seq) {
            return Vec::new();
        }
        self.mark_full_dirty();

        if self.modals.boot.is_some() {
            return self.handle_boot_modal_key(seq, ctx);
        }
        if self.store.boot_resume_loading
            && (matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx))
        {
            self.quit_boot_resume_cancelled("No session selected".to_string());
            return vec![AppCommand::Quit { exit_dump: false }];
        }
        if self.modals.login.is_some() {
            return self.handle_login_modal_key(seq, ctx);
        }
        if let Some(collapsed) = self.modals.questionnaire.as_ref().map(|q| q.collapsed) {
            let wk = tty_seq_to_widget_key(seq, ctx);
            let higher_modal_open = !self.modals.decisions.is_empty()
                || self.modals.selector.is_some()
                || self.modals.has_visible_overlay()
                || self.modals.search.is_some()
                || self.composer.autocomplete.is_some();
            let handle = !collapsed
                || wk.is_some_and(|k| {
                    k.is_ctrl(']') || (k.code == KeyCode::Esc && k.modifiers.is_empty() && !higher_modal_open)
                });
            if handle {
                return wk.map_or_else(Vec::new, |k| {
                    let (req_id, outcome) = {
                        let q = self.modals.questionnaire.as_mut().unwrap();
                        (q.request_id.clone(), q.handle_key(k))
                    };
                    panels::apply_questionnaire_outcome(self, req_id, outcome)
                });
            }
        }
        if !self.modals.decisions.is_empty() {
            return self.handle_decision_modal_key(seq, ctx);
        }
        if self.modals.selector.is_some() {
            return commands::handle_selector_key_seq(self, seq, ctx);
        }
        if self.modals.has_visible_overlay() {
            return tty_seq_to_widget_key(seq, ctx)
                .map_or_else(Vec::new, |wk| panels::handle_metis_overlay_key(self, wk));
        }

        if self.matches_action("tui.input.copy", seq, ctx)
            && (self.selection.has_selection() || self.composer.has_selection())
            && self.appearance.selection_copy_enabled
            && self.appearance.selection_copy_ctrl_c
        {
            let copied = if self.composer.has_selection() {
                let text = self.composer.selected_text();
                self.composer.clear_selection();
                text
            } else {
                let text = self.extract_transcript_selection();
                self.selection.clear();
                text
            };
            return copied.map_or_else(Vec::new, |text| self.copy_with_toast(text));
        }

        if self.modals.search.is_some() {
            return self.handle_search_key_seq(seq, ctx);
        }

        if let Some(forward) = self.pending_char_jump.take() {
            if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
                return Vec::new();
            }
            if let Some(ch) = extract_plain_char(seq) {
                if forward {
                    self.composer.jump_char_forward(ch);
                } else {
                    self.composer.jump_char_backward(ch);
                }
                return Vec::new();
            }
        }

        if !self.store.connection.is_disconnected()
            && (!self.store.pending_steering.is_empty() || !self.store.pending_follow_up.is_empty())
            && self.matches_action("app.message.dequeue", seq, ctx)
            && !(!ctx.kitty_active && seq == "\x1bp" && self.matches_action("app.model.cycleBackward", seq, ctx))
        {
            return vec![self.clear_queue_cmd()];
        }

        if !self.store.connection.is_disconnected() {
            for (ext_key, _) in &self.extension_shortcuts {
                if matches_key(seq, ext_key, ctx) {
                    return vec![AppCommand::control(
                        None,
                        Message::ShortcutInvoke(ShortcutInvokePayload {
                            key: ext_key.clone(),
                            session_epoch: self.store.host_session_epoch,
                        }),
                    )];
                }
            }
        }

        if let Some(cmds) = self.try_handle_autocomplete_key(seq, ctx) {
            return cmds;
        }

        if self.matches_action("app.clear", seq, ctx) {
            self.last_esc_at = None;
            return self.handle_ctrl_c(now);
        }
        self.last_ctrl_c_at = None;

        if self.matches_action("app.exit", seq, ctx) {
            self.last_esc_at = None;
            if self.composer.is_empty() {
                self.should_quit = true;
                return vec![AppCommand::Quit {
                    exit_dump: self.exit_dump,
                }];
            }
            return self.handle_composer_key(seq, ctx);
        }

        if self.matches_action("app.interrupt", seq, ctx) {
            return self.handle_interrupt_key(now);
        }
        self.last_esc_at = None;

        if let Some(cmds) = self.try_handle_global_shortcut(seq, ctx, now) {
            return cmds;
        }

        self.handle_composer_key(seq, ctx)
    }

    fn handle_search_key_seq(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        if self.matches_action("tui.altScreen.search", seq, ctx)
            || self.matches_action("tui.altScreen.searchClose", seq, ctx)
            || matches_key(seq, "ctrl+f", ctx)
        {
            self.modals.search = None;
            return Vec::new();
        }
        let key = if self.matches_action("tui.altScreen.searchPrevious", seq, ctx) {
            Some(KeyEvent::named(KeyCode::BackTab))
        } else if self.matches_action("tui.altScreen.searchNext", seq, ctx) {
            Some(KeyEvent::named(KeyCode::Enter))
        } else {
            tty_seq_to_widget_key(seq, ctx)
        };
        if let Some(wk) = key {
            commands::handle_search_key(self, wk);
            let view_h = self.transcript_view_h();
            return self.maybe_rehydrate_visible_cmds(view_h);
        }
        Vec::new()
    }

    fn try_handle_autocomplete_key(&mut self, seq: &str, ctx: KeyContext) -> Option<Vec<AppCommand>> {
        self.composer.autocomplete.as_ref()?;
        let page_size = self.layout_cfg.autocomplete_max_visible.clamp(3, 20);
        if self.matches_action("tui.select.up", seq, ctx) {
            if let Some(m) = &mut self.composer.autocomplete { m.move_up(); }
            return Some(Vec::new());
        }
        if self.matches_action("tui.select.down", seq, ctx) {
            if let Some(m) = &mut self.composer.autocomplete { m.move_down(); }
            return Some(Vec::new());
        }
        if self.matches_action("tui.select.pageUp", seq, ctx) {
            if let Some(m) = &mut self.composer.autocomplete { m.page_up(page_size); }
            return Some(Vec::new());
        }
        if self.matches_action("tui.select.pageDown", seq, ctx) {
            if let Some(m) = &mut self.composer.autocomplete { m.page_down(page_size); }
            return Some(Vec::new());
        }
        if self.matches_action("tui.select.cancel", seq, ctx) {
            self.composer.autocomplete = None;
            return Some(Vec::new());
        }
        if self.matches_action("tui.input.tab", seq, ctx) {
            let was_slash_name = self.composer.autocomplete.as_ref().is_some_and(|m| m.is_slash_command);
            self.composer.accept_completion();
            return Some(if was_slash_name {
                self.maybe_completion_query_cmd()
            } else {
                Vec::new()
            });
        }
        if self.matches_action("tui.select.confirm", seq, ctx)
            || self.matches_action("app.message.followUp", seq, ctx)
        {
            let is_follow_up = self.matches_action("app.message.followUp", seq, ctx);
            let submits_command = self.composer.autocomplete.as_ref().is_some_and(|m| {
                m.is_slash_command
                    && m.selected_item()
                        .is_some_and(|item| item.kind.as_deref() == Some("command"))
            });
            self.composer.accept_completion();
            if !submits_command {
                return Some(Vec::new());
            }
            let text = self.composer.expand_text();
            return Some(self.submit_composer_text(text, is_follow_up && self.store.active_run_id.is_some()));
        }
        None
    }

    fn handle_interrupt_key(&mut self, now: Instant) -> Vec<AppCommand> {
        if self.selection.has_selection() || self.composer.has_selection() {
            self.selection.clear();
            self.composer.clear_selection();
            self.last_esc_at = None;
            return Vec::new();
        }
        if self.composer.autocomplete.take().is_some() {
            self.last_esc_at = None;
            return Vec::new();
        }
        if self.store.retrying_active {
            self.last_esc_at = None;
            return vec![AppCommand::control(
                None,
                Message::TurnAbortRetry(SessionOpPayload {
                    params: serde_json::json!({}),
                }),
            )];
        }
        if self.store.compacting_active
            || self.store.condense_progress.active
            || (self.store.working_indicator.snapshot.active
                && self.store.working_indicator.snapshot.phase == ActivityPhase::Compacting)
        {
            self.last_esc_at = None;
            return vec![AppCommand::control(
                None,
                Message::TurnAbortCompaction(SessionOpPayload {
                    params: serde_json::json!({}),
                }),
            )];
        }
        if let Some(run_id) = self.store.active_run_id.clone() {
            self.last_esc_at = None;
            self.store.stopping_run = true;
            let mut cmds = vec![AppCommand::control(
                Some(self.next_req_id("abort")),
                Message::TurnAbort(TurnAbortPayload {
                    target_run_id: Some(run_id),
                }),
            )];
            if !self.store.pending_steering.is_empty()
                || !self.store.pending_follow_up.is_empty()
                || !self.pending_prompts.is_empty()
            {
                cmds.push(self.clear_queue_cmd());
            }
            return cmds;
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
        if self.composer.text().trim_start().starts_with('!') {
            self.last_esc_at = None;
            self.composer.clear();
            return Vec::new();
        }
        if self.composer.text().trim().is_empty() && self.composer.attached_images().is_empty() {
            if self
                .last_esc_at
                .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_ESC_WINDOW)
            {
                self.last_esc_at = None;
                return match self.double_escape_action.as_str() {
                    "none" => Vec::new(),
                    "fork" => commands::dispatch_composer_command(self, "/fork").unwrap_or_default(),
                    _ => commands::open_tree_selector(self),
                };
            }
            self.last_esc_at = Some(now);
        } else {
            self.last_esc_at = None;
        }
        Vec::new()
    }

    fn try_handle_global_shortcut(&mut self, seq: &str, ctx: KeyContext, now: Instant) -> Option<Vec<AppCommand>> {
        if self.matches_action("tui.editor.historyPrevious", seq, ctx) {
            self.composer.history_prev();
            return Some(Vec::new());
        }
        if self.matches_action("tui.editor.historyNext", seq, ctx) {
            self.composer.history_next();
            return Some(Vec::new());
        }
        if self.matches_action("app.model.select", seq, ctx) {
            return Some(commands::open_model_selector(self));
        }
        if self.matches_action("app.model.cycleBackward", seq, ctx) {
            return Some(commands::cycle_model(self, CycleDirection::Backward));
        }
        if self.matches_action("app.model.cycleForward", seq, ctx) {
            return Some(commands::cycle_model(self, CycleDirection::Forward));
        }
        if self.matches_action("app.message.dequeue", seq, ctx)
            && (matches_key(seq, "alt+up", ctx) || self.store.bg_shell.sessions.is_empty())
        {
            self.store
                .push_notification(NotifyLevel::Info, "No queued messages to restore");
            return Some(Vec::new());
        }
        if self.matches_action("app.thinking.cycle", seq, ctx) {
            return Some(commands::cycle_thinking_level(self));
        }
        if self.matches_action("app.message.copy", seq, ctx) {
            return Some(commands::copy_selection_or_latest_assistant(self));
        }
        if self.matches_action("app.session.new", seq, ctx) {
            return Some(commands::dispatch_composer_command(self, "/new").unwrap_or_default());
        }
        if self.matches_action("app.session.tree", seq, ctx) {
            return Some(commands::open_tree_selector(self));
        }
        if self.matches_action("app.session.fork", seq, ctx) {
            return Some(commands::dispatch_composer_command(self, "/fork").unwrap_or_default());
        }
        if self.matches_action("app.session.resume", seq, ctx) {
            return Some(commands::dispatch_composer_command(self, "/resume").unwrap_or_default());
        }
        if self.matches_action("tui.altScreen.search", seq, ctx) {
            commands::open_search_overlay(self);
            return Some(Vec::new());
        }
        if self.matches_action("tui.altScreen.previousPrompt", seq, ctx) {
            let view_h = self.transcript_view_h();
            self.store.doc.jump_to_prompt(-1, view_h);
            return Some(self.sync_viewport_history_cmds(view_h));
        }
        if self.matches_action("tui.altScreen.nextPrompt", seq, ctx) {
            let view_h = self.transcript_view_h();
            self.store.doc.jump_to_prompt(1, view_h);
            return Some(self.sync_viewport_history_cmds(view_h));
        }
        if self.matches_action("tui.altScreen.top", seq, ctx) {
            let view_h = self.transcript_view_h();
            self.store.doc.jump_to_ratio(0.0, view_h);
            return Some(self.sync_viewport_history_cmds(view_h));
        }
        if self.matches_action("app.tools.expand", seq, ctx) {
            let expanded = !self.store.tools_expanded;
            let cmds = self.set_tools_expanded(expanded);
            self.store.push_notification(
                NotifyLevel::Info,
                if expanded { "Tool output: expanded" } else { "Tool output: collapsed" },
            );
            return Some(cmds);
        }
        if self.matches_action("app.thinking.toggle", seq, ctx) {
            let expanded = !matches!(
                self.store.thinking_mode,
                metis_tui_widgets::ThinkingDisplayMode::Expanded
            );
            let next_mode = if expanded {
                metis_tui_widgets::ThinkingDisplayMode::Expanded
            } else {
                metis_tui_widgets::ThinkingDisplayMode::Hidden
            };
            self.set_thinking_mode(next_mode);
            self.store.push_notification(
                NotifyLevel::Info,
                if expanded { "Thinking blocks: visible" } else { "Thinking blocks: hidden" },
            );
            let mut cmds = Vec::new();
            if self.store.connection.is_ready() {
                let req_id = self.next_req_id("setthink");
                let mode_str = if expanded { "expanded" } else { "hidden" };
                cmds.push(AppCommand::control(
                    Some(req_id),
                    Message::SettingsUpdate(SettingsUpdatePayload {
                        patch: serde_json::json!({
                            "hideThinkingBlock": !expanded,
                            "ui.thinkingMode": mode_str,
                        }),
                    }),
                ));
            }
            return Some(cmds);
        }
        if !self.store.connection.is_disconnected() {
            if self.matches_action("app.clipboard.pasteImage", seq, ctx) {
                return Some(vec![AppCommand::PasteFromClipboard]);
            }
            if self.matches_action("app.editor.external", seq, ctx) {
                return Some(vec![AppCommand::OpenExternalEditor]);
            }
        }
        if self.matches_action("app.suspend", seq, ctx) {
            return Some(vec![AppCommand::Suspend]);
        }
        if !self.store.connection.is_disconnected() {
            if !self.store.bg_shell.sessions.is_empty() {
                let act = if matches_key(seq, &self.appearance.bg_shell_toggle_shortcut, ctx) {
                    self.store.bg_shell.trigger_toggle()
                } else if matches_key(seq, &self.appearance.bg_shell_prev_shortcut, ctx) {
                    self.store.bg_shell.trigger_step(-1)
                } else if matches_key(seq, &self.appearance.bg_shell_next_shortcut, ctx) {
                    self.store.bg_shell.trigger_step(1)
                } else if matches_key(seq, &self.appearance.bg_shell_close_shortcut, ctx) {
                    self.store.bg_shell.trigger_close()
                } else {
                    None
                };
                if let Some(act) = act {
                    return Some(panels::handle_bg_shell_action(self, act));
                }
            }
            if self.extension_shortcuts.is_empty() {
                for ext_key in ["ctrl+shift+s", "ctrl+shift+w", "ctrl+shift+g", "ctrl+shift+b"] {
                    if matches_key(seq, ext_key, ctx) {
                        return Some(vec![AppCommand::control(
                            None,
                            Message::ShortcutInvoke(ShortcutInvokePayload {
                                key: ext_key.to_string(),
                                session_epoch: self.store.host_session_epoch,
                            }),
                        )]);
                    }
                }
            }
        }

        let view_h = self.transcript_view_h();
        let scroll_op = if self.matches_action("tui.altScreen.pageUp", seq, ctx) {
            Some((-(view_h.saturating_sub(4).max(1) as i32), true))
        } else if self.matches_action("tui.altScreen.pageDown", seq, ctx) {
            Some((view_h.saturating_sub(4).max(1) as i32, true))
        } else if self.matches_action("tui.altScreen.halfPageUp", seq, ctx) {
            Some((-((view_h / 2).max(1) as i32), false))
        } else if self.matches_action("tui.altScreen.halfPageDown", seq, ctx) {
            Some(((view_h / 2).max(1) as i32, false))
        } else if self.matches_action("tui.altScreen.lineUp", seq, ctx) {
            Some((-1, false))
        } else if self.matches_action("tui.altScreen.lineDown", seq, ctx) {
            Some((1, false))
        } else {
            None
        };
        if let Some((delta, reveal)) = scroll_op {
            if reveal {
                self.selection.reveal_scrollbar(now);
            }
            self.store.doc.scroll_by(delta, view_h);
            return Some(self.history_cmds_after_scroll(delta < 0, view_h));
        }
        if self.matches_action("tui.altScreen.bottom", seq, ctx) {
            self.selection.clear();
            self.store.doc.jump_to_bottom();
            return Some(self.maybe_rehydrate_visible_cmds(view_h));
        }
        None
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
            self.last_ctrl_c_at = Some(now);
            return Vec::new();
        }
        self.last_ctrl_c_at = Some(now);
        self.store
            .push_notification(NotifyLevel::Info, "Press Ctrl+C again to exit");
        Vec::new()
    }

    fn handle_boot_modal_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        if self.modals.boot.as_ref().is_some_and(|m| m.resume.is_some()) {
            let Some(key) = tty_seq_to_widget_key(seq, ctx) else {
                return Vec::new();
            };
            let local_native = self.modals.boot.as_ref().is_some_and(|m| m.local_native);
            let outcome = self
                .modals
                .boot
                .as_mut()
                .and_then(|m| m.resume.as_mut())
                .map(|r| r.handle_key(key));
            match outcome {
                Some(SelectorOutcome::Closed) => {
                    if let Some(modal) = self.modals.boot.take() {
                        if modal.local_native {
                            self.quit_boot_resume_cancelled("No session selected".to_string());
                            return Vec::new();
                        }
                        self.boot_resume_cancelling = true;
                        let reply = modal.cancel("user_cancelled");
                        return vec![AppCommand::control(None, Message::BootReply(reply))];
                    }
                }
                Some(SelectorOutcome::Action(action)) => match action {
                    ResumeSelectorAction::Resume { session_id } => {
                        if let Some(modal) = self.modals.boot.take() {
                            return vec![boot_resume_confirm_cmd(modal, session_id)];
                        }
                    }
                    ResumeSelectorAction::ScopeChanged(scope) => {
                        if local_native {
                            if let Some(resume) = self.modals.boot.as_mut().and_then(|m| m.resume.as_mut()) {
                                let loaded = match scope {
                                    ResumeScope::Local => resume.local_loaded,
                                    ResumeScope::Global => resume.global_loaded,
                                };
                                if loaded {
                                    resume.loading = false;
                                    return Vec::new();
                                }
                                resume.loading = true;
                                return vec![AppCommand::LocalBootResumeScope { scope }];
                            }
                            return Vec::new();
                        }
                        if let Some(modal) = self.modals.boot.take() {
                            self.store.boot_resume_loading = true;
                            let tag = match scope {
                                ResumeScope::Local => "__scope__:local",
                                ResumeScope::Global => "__scope__:all",
                            };
                            let reply = modal.confirm_choice_id(tag.to_string());
                            return vec![AppCommand::control(None, Message::BootReply(reply))];
                        }
                    }
                    ResumeSelectorAction::Delete { session_id } => {
                        if local_native {
                            if let Some(resume) = self.modals.boot.as_mut().and_then(|m| m.resume.as_mut())
                                && let Some(idx) = resume
                                    .sessions
                                    .iter()
                                    .position(|s| s.session_id == session_id || s.path == session_id)
                            {
                                let removed = resume.sessions.remove(idx);
                                return vec![AppCommand::LocalBootResumeDelete {
                                    session_path: PathBuf::from(removed.path),
                                }];
                            }
                            return Vec::new();
                        }
                        if !session_id.starts_with("__")
                            && let Some(modal) = self.modals.boot.take()
                        {
                            let reply = modal.confirm_choice_id(format!("__delete__:{session_id}"));
                            return vec![AppCommand::control(None, Message::BootReply(reply))];
                        }
                    }
                    ResumeSelectorAction::Rename { .. } => {}
                },
                _ => {}
            }
            return Vec::new();
        }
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
        if seq.len() == 1 && (b'1'..=b'9').contains(&seq.as_bytes()[0]) {
            modal.select_index((seq.as_bytes()[0] - b'1') as usize);
            return Vec::new();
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
                self.pending_ops.insert(
                    req_id.clone(),
                    PendingControlOp::AuthLoginReply {
                        provider,
                        login_id: Some(lid.clone()),
                    },
                );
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

    fn clear_queue_cmd(&mut self) -> AppCommand {
        let req_id = self.next_req_id("clearq");
        self.pending_ops.insert(req_id.clone(), PendingControlOp::ClearQueue);
        AppCommand::control(
            Some(req_id),
            Message::TurnClearQueue(SessionOpPayload {
                params: serde_json::json!({}),
            }),
        )
    }

    fn try_submit_decision_modal(&mut self) -> Vec<AppCommand> {
        if let Some(modal) = self.modals.active_decision_mut()
            && let Ok(reply) = modal.submit()
        {
            self.modals.decisions.pop();
            return vec![panels::bounded_decision_reply_cmd(self, reply)];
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
        let is_text_modal = !modal.is_form_like()
            && matches!(modal.payload.kind, DecisionKind::Input | DecisionKind::Editor);
        if is_text_modal {
            if matches_key(seq, "left", ctx) || matches_key(seq, "ctrl+b", ctx) {
                modal.move_cursor_left();
            } else if matches_key(seq, "right", ctx) || matches_key(seq, "ctrl+f", ctx) {
                modal.move_cursor_right();
            } else if matches_key(seq, "home", ctx) || matches_key(seq, "ctrl+a", ctx) {
                modal.move_cursor_home();
            } else if matches_key(seq, "end", ctx) || matches_key(seq, "ctrl+e", ctx) {
                modal.move_cursor_end();
            } else if matches_key(seq, "delete", ctx) || matches_key(seq, "ctrl+d", ctx) {
                modal.delete_forward();
            } else if matches_key(seq, "ctrl+w", ctx) || matches_key(seq, "alt+backspace", ctx) {
                modal.delete_word_backward();
            } else if matches_key(seq, "ctrl+u", ctx) {
                modal.delete_to_start();
            } else if matches_key(seq, "ctrl+k", ctx) {
                modal.delete_to_end();
            } else if matches_key(seq, "backspace", ctx) {
                modal.backspace();
            } else if modal.payload.kind == DecisionKind::Editor && matches_key(seq, "up", ctx) {
                modal.move_cursor_vertical(-1);
            } else if modal.payload.kind == DecisionKind::Editor && matches_key(seq, "down", ctx) {
                modal.move_cursor_vertical(1);
            } else if modal.payload.kind == DecisionKind::Editor
                && (matches_key(seq, "shift+enter", ctx)
                    || matches_key(seq, "alt+enter", ctx)
                    || matches_key(seq, "ctrl+j", ctx)
                    || seq == "\x1b\r"
                    || seq == "\n")
            {
                modal.push_char('\n');
            } else if matches_key(seq, "enter", ctx) || matches_key(seq, "ctrl+s", ctx) {
                return self.try_submit_decision_modal();
            } else if let Some(ch) = extract_plain_char(seq) {
                modal.push_char(ch);
            }
            return Vec::new();
        }
        if matches_key(seq, "tab", ctx) || matches_key(seq, "right", ctx) {
            modal.next_field();
        } else if matches_key(seq, "shift+tab", ctx) || matches_key(seq, "left", ctx) {
            modal.prev_field();
        } else if matches_key(seq, "up", ctx) || matches_key(seq, "ctrl+p", ctx) {
            modal.move_up();
        } else if matches_key(seq, "down", ctx) || matches_key(seq, "ctrl+n", ctx) {
            modal.move_down();
        } else if matches_key(seq, "pageup", ctx) {
            modal.page_up(8);
        } else if matches_key(seq, "pagedown", ctx) {
            modal.page_down(8);
        } else if matches_key(seq, "home", ctx) {
            modal.jump_first();
        } else if matches_key(seq, "end", ctx) {
            modal.jump_last();
        } else if matches_key(seq, "backspace", ctx) {
            modal.backspace();
        } else if matches_key(seq, "enter", ctx) || matches_key(seq, "ctrl+s", ctx) {
            return self.try_submit_decision_modal();
        } else if matches!(modal.payload.kind, DecisionKind::Select) && seq == "k" {
            modal.move_up();
        } else if matches!(modal.payload.kind, DecisionKind::Select) && seq == "j" {
            modal.move_down();
        } else if let Some(ch) = extract_plain_char(seq) {
            modal.push_char(ch);
        }
        Vec::new()
    }

    fn handle_composer_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        let comp_inner_w = usize::from(self.last_geometry.composer_inner.width.max(1));
        let comp_inner_h = usize::from(self.last_geometry.composer_inner.height.max(1));
        if self.matches_action("tui.input.tab", seq, ctx) && self.composer.autocomplete.is_none() {
            self.tab_auto_apply_draft_rev = Some(self.composer.draft_rev());
            let cmds = self.maybe_completion_query_cmd();
            if !cmds.is_empty() || self.composer.autocomplete.is_some() {
                if self.composer.autocomplete.as_ref().is_some_and(|m| m.items.len() == 1) {
                    self.tab_auto_apply_draft_rev = None;
                    self.composer.accept_completion();
                }
                return cmds;
            }
            if let Some(q) = self.composer.detect_tab_path_completion_query(self.store.host_session_epoch)
                && self.store.connection.is_ready()
            {
                let req_id = self.next_req_id("comp");
                return vec![AppCommand::control(Some(req_id), Message::CompletionQuery(q))];
            }
            self.tab_auto_apply_draft_rev = None;
            return Vec::new();
        }
        if self.matches_action("app.message.followUp", seq, ctx) {
            let text = self.composer.expand_text();
            return self.submit_composer_text(text, self.store.active_run_id.is_some());
        }
        if self.matches_action("tui.input.newLine", seq, ctx)
            || seq == "\x1b\r"
            || seq == "\x1b[13;2~"
            || seq == "\n"
        {
            self.composer.insert_newline();
            return Vec::new();
        }
        if self.matches_action("tui.input.submit", seq, ctx) {
            self.selection.clear();
            return match self.composer.handle_enter() {
                EnterOutcome::InsertedNewline => Vec::new(),
                EnterOutcome::Submit(text) => self.submit_composer_text(text, false),
            };
        }
        if self.matches_action("tui.editor.jumpForward", seq, ctx) {
            self.pending_char_jump = Some(true);
            return Vec::new();
        }
        if self.matches_action("tui.editor.jumpBackward", seq, ctx) {
            self.pending_char_jump = Some(false);
            return Vec::new();
        }
        if self.matches_action("tui.editor.pageUp", seq, ctx) {
            self.composer.page_up_in_width(comp_inner_w, comp_inner_h);
            return Vec::new();
        }
        if self.matches_action("tui.editor.pageDown", seq, ctx) {
            self.composer.page_down_in_width(comp_inner_w, comp_inner_h);
            return Vec::new();
        }
        if self.matches_action("tui.editor.historyPrevious", seq, ctx) {
            self.composer.history_prev();
            return Vec::new();
        }
        if self.matches_action("tui.editor.historyNext", seq, ctx) {
            self.composer.history_next();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+shift+left", ctx) || matches_key(seq, "alt+shift+left", ctx) {
            self.composer.select_word_left();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+shift+right", ctx) || matches_key(seq, "alt+shift+right", ctx) {
            self.composer.select_word_right();
            return Vec::new();
        }
        if matches_key(seq, "shift+left", ctx) {
            self.composer.select_left();
            return Vec::new();
        }
        if matches_key(seq, "shift+right", ctx) {
            self.composer.select_right();
            return Vec::new();
        }
        if matches_key(seq, "shift+up", ctx) {
            self.composer.select_up_in_width(comp_inner_w);
            return Vec::new();
        }
        if matches_key(seq, "shift+down", ctx) {
            self.composer.select_down_in_width(comp_inner_w);
            return Vec::new();
        }
        if matches_key(seq, "shift+home", ctx) {
            self.composer.select_line_start();
            return Vec::new();
        }
        if matches_key(seq, "shift+end", ctx) {
            self.composer.select_line_end();
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorUp", seq, ctx) {
            self.composer.move_up_in_width(comp_inner_w);
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorDown", seq, ctx) {
            self.composer.move_down_in_width(comp_inner_w);
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorLineStart", seq, ctx) {
            self.composer.move_line_start();
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorLineEnd", seq, ctx) {
            self.composer.move_line_end();
            return Vec::new();
        }

        let had_ac = self.composer.autocomplete.is_some();
        let mut moved_horiz = false;
        if self.matches_action("tui.editor.cursorWordLeft", seq, ctx) {
            self.composer.move_word_left();
            moved_horiz = true;
        } else if self.matches_action("tui.editor.cursorWordRight", seq, ctx) {
            self.composer.move_word_right();
            moved_horiz = true;
        } else if self.matches_action("tui.editor.cursorLeft", seq, ctx) {
            self.composer.move_left();
            moved_horiz = true;
        } else if self.matches_action("tui.editor.cursorRight", seq, ctx) {
            self.composer.move_right();
            moved_horiz = true;
        }
        if moved_horiz {
            return if had_ac { self.maybe_completion_query_cmd() } else { Vec::new() };
        }

        let mut edited = true;
        if self.matches_action("tui.editor.deleteCharBackward", seq, ctx) {
            self.composer.backspace();
        } else if self.matches_action("tui.editor.deleteCharForward", seq, ctx) {
            self.composer.delete_forward();
        } else if self.matches_action("tui.editor.deleteToLineEnd", seq, ctx) {
            self.composer.kill_to_line_end();
        } else if self.matches_action("tui.editor.deleteToLineStart", seq, ctx) {
            self.composer.kill_to_line_start();
        } else if self.matches_action("tui.editor.deleteWordBackward", seq, ctx) {
            self.composer.kill_word_backward();
        } else if self.matches_action("tui.editor.deleteWordForward", seq, ctx) {
            self.composer.kill_word_forward();
        } else if self.matches_action("tui.editor.yank", seq, ctx) {
            self.composer.yank();
        } else if self.matches_action("tui.editor.yankPop", seq, ctx) {
            self.composer.yank_pop();
        } else if self.matches_action("tui.editor.undo", seq, ctx) {
            self.composer.undo();
        } else if self.matches_action("tui.editor.redo", seq, ctx) {
            self.composer.redo();
        } else if let Some(ch) = extract_plain_char(seq) {
            self.composer.insert_char(ch);
        } else {
            edited = false;
        }
        if edited { self.maybe_completion_query_cmd() } else { Vec::new() }
    }

    fn submit_composer_text(&mut self, text: String, follow_up: bool) -> Vec<AppCommand> {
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
        let is_streaming = self.store.active_run_id.is_some();
        let req_id = self.next_req_id(if follow_up && is_streaming {
            "followup"
        } else if is_streaming {
            "steer"
        } else {
            "turn"
        });
        let payload = TurnPromptPayload {
            text: text.clone(),
            images: attached_refs,
            expand_templates: None,
        };
        let msg = if follow_up && is_streaming {
            Message::TurnFollowUp(payload)
        } else if is_streaming {
            Message::TurnSteer(payload)
        } else {
            Message::TurnPrompt(payload)
        };
        let prompt_env = WireEnvelope::control(Some(req_id.clone()), None, msg);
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
        self.pending_prompts.push_back((req_id, text, attached_files));
        vec![AppCommand::SendEnvelope(Box::new(prompt_env))]
    }
}
