//! Pi built-in slash commands, interactive selectors, `!`/`!!` Bash execution,
//! `Ctrl+Shift+F` transcript search, and host control-op response hydration.

use std::fs;
use std::path::PathBuf;

use metis_tui_protocol::{
    AuthLoginCancelPayload, AuthLoginReplyPayload, AuthProviderPayload, BashPayload,
    CycleDirection, Message, ModelCyclePayload, ModelSetPayload, NotifyLevel, ResponsePayload,
    ScopedModelsSetPayload, SessionOpPayload, SettingsUpdatePayload, ThinkingSetPayload,
    TreeChildrenRequestPayload, TreeChildrenResultPayload, TrustGetPayload, TrustSetPayload,
    TurnCompactPayload, WireEnvelope,
};
use metis_tui_widgets::{
    AuthLoginAction, AuthLoginModal, CacheWasteBreakdown, CredentialChoice, HotkeyEntry,
    HotkeysModal, KeyCode, KeyEvent, LogoutAction, LogoutSelector, ModelChoice, ModelSelector,
    ModelSelectorAction, MouseEvent, ResumeSelector, ResumeSelectorAction, ResumeSessionItem,
    ScopedModelEntry, ScopedModelsAction, ScopedModelsSelector, SearchOverlayAction,
    SelectorOutcome, SessionStatsData, SessionStatsModal, SettingItem, SettingKind,
    SettingsAction, SettingsSelector, ThinkingDisplayMode, ThinkingSelector,
    ThinkingSelectorAction, TreeNode, TreeSelector, TreeSelectorAction,
};
use serde_json::{Value, json};

use crate::app::{AppCommand, AppState};
use crate::history::EntryKind;
use crate::layout::ScrollbarMode;
use crate::modals::ActiveSelector;
use crate::panels;

/// Pending host control operation tracked by `request_id` for response hydration.
#[derive(Debug, Clone)]
pub enum PendingControlOp {
    ModelsList,
    ModelCycle,
    ModelSet,
    ThinkingCycle,
    ThinkingSet,
    ScopedModelsGet,
    ScopedModelsSet,
    TreeChildren,
    SessionList,
    SettingsGet,
    AuthListProviders,
    AuthListCredentials,
    AuthLoginBegin { provider: String },
    TrustGet,
    TrustSet,
    SessionStats,
    SessionContextUsage,
    SessionCacheWaste,
    Bash { entry_id: String },
    Notice(&'static str),
}

/// Dispatch a built-in Pi slash command or `!`/`!!` bash command if recognized.
/// Returns `Some(commands)` when handled locally/via control op, or `None` to send as a normal prompt.
pub fn dispatch_composer_command(app: &mut AppState, raw_text: &str) -> Option<Vec<AppCommand>> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return None;
    }

    // `!cmd` (included in context) or `!!cmd` (excluded from context).
    if let Some(rest) = trimmed.strip_prefix("!!") {
        let cmd = rest.trim();
        if !cmd.is_empty() {
            app.composer.reset_after_submit(raw_text);
            return Some(run_bash_command(app, cmd.to_string(), true));
        }
    } else if let Some(rest) = trimmed.strip_prefix('!') {
        let cmd = rest.trim();
        if !cmd.is_empty() {
            app.composer.reset_after_submit(raw_text);
            return Some(run_bash_command(app, cmd.to_string(), false));
        }
    }

    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next()?.to_ascii_lowercase();
    let arg = parts.next().map(str::trim).unwrap_or("");

    let cmds = match head.as_str() {
        "/quit" | "/exit" => {
            app.composer.reset_after_submit(raw_text);
            app.should_quit = true;
            vec![AppCommand::Quit {
                exit_dump: app.exit_dump,
            }]
        }
        "/model" => {
            app.composer.reset_after_submit(raw_text);
            open_model_selector(app)
        }
        "/thinking" => {
            app.composer.reset_after_submit(raw_text);
            if arg.is_empty() {
                open_thinking_selector(app);
                Vec::new()
            } else {
                send_thinking_set(app, arg.to_string(), false)
            }
        }
        "/scoped-models" => {
            app.composer.reset_after_submit(raw_text);
            open_scoped_models(app)
        }
        "/tree" => {
            app.composer.reset_after_submit(raw_text);
            open_tree_selector(app)
        }
        "/resume" => {
            app.composer.reset_after_submit(raw_text);
            open_resume_selector(app)
        }
        "/settings" => {
            app.composer.reset_after_submit(raw_text);
            open_settings_selector(app)
        }
        "/login" => {
            app.composer.reset_after_submit(raw_text);
            open_login_flow(app, arg)
        }
        "/logout" => {
            app.composer.reset_after_submit(raw_text);
            open_logout_flow(app, arg)
        }
        "/trust" => {
            app.composer.reset_after_submit(raw_text);
            dispatch_trust(app, arg)
        }
        "/reload" => {
            app.composer.reset_after_submit(raw_text);
            send_control_op(
                app,
                "reload",
                Message::SessionReload(SessionOpPayload { params: json!({}) }),
                PendingControlOp::Notice("Session reloaded"),
            )
        }
        "/hotkeys" => {
            app.composer.reset_after_submit(raw_text);
            app.modals.selector = Some(ActiveSelector::Hotkeys(HotkeysModal::new(default_hotkeys())));
            Vec::new()
        }
        "/session" => {
            app.composer.reset_after_submit(raw_text);
            open_session_stats(app)
        }
        "/changelog" => {
            app.composer.reset_after_submit(raw_text);
            open_changelog(app);
            Vec::new()
        }
        "/new" => {
            app.composer.reset_after_submit(raw_text);
            send_control_op(
                app,
                "snew",
                Message::SessionNew(SessionOpPayload { params: json!({}) }),
                PendingControlOp::Notice("Started new session"),
            )
        }
        "/fork" => {
            app.composer.reset_after_submit(raw_text);
            send_control_op(
                app,
                "sfork",
                Message::SessionFork(SessionOpPayload { params: json!({}) }),
                PendingControlOp::Notice("Forked session"),
            )
        }
        "/clone" => {
            app.composer.reset_after_submit(raw_text);
            send_control_op(
                app,
                "sclone",
                Message::SessionClone(SessionOpPayload { params: json!({}) }),
                PendingControlOp::Notice("Cloned session"),
            )
        }
        "/compact" => {
            app.composer.reset_after_submit(raw_text);
            let custom_instructions = (!arg.is_empty()).then(|| arg.to_string());
            send_control_op(
                app,
                "compact",
                Message::TurnCompact(TurnCompactPayload {
                    custom_instructions,
                }),
                PendingControlOp::Notice("Context compaction requested"),
            )
        }
        "/name" => {
            app.composer.reset_after_submit(raw_text);
            if arg.is_empty() {
                app.store
                    .push_notification(NotifyLevel::Warning, "Usage: /name <session name>");
                Vec::new()
            } else {
                app.store.set_session_name(Some(arg.to_string()));
                send_control_op(
                    app,
                    "sname",
                    Message::SessionSetName(SessionOpPayload {
                        params: json!({ "name": arg }),
                    }),
                    PendingControlOp::Notice("Session renamed"),
                )
            }
        }
        "/copy" => {
            app.composer.reset_after_submit(raw_text);
            copy_selection_or_latest_assistant(app)
        }
        "/export" => {
            app.composer.reset_after_submit(raw_text);
            let path = (!arg.is_empty()).then(|| arg.to_string());
            let is_jsonl = path.as_deref().is_some_and(|p| p.ends_with(".jsonl"));
            let params = path.map_or_else(|| json!({}), |p| json!({ "path": p }));
            let msg = if is_jsonl {
                Message::SessionExportJsonl(SessionOpPayload { params })
            } else {
                Message::SessionExportHtml(SessionOpPayload { params })
            };
            send_control_op(app, "export", msg, PendingControlOp::Notice("Session exported"))
        }
        "/import" => {
            app.composer.reset_after_submit(raw_text);
            if arg.is_empty() {
                app.store
                    .push_notification(NotifyLevel::Warning, "Usage: /import <path.jsonl>");
                Vec::new()
            } else {
                send_control_op(
                    app,
                    "import",
                    Message::SessionImportJsonl(SessionOpPayload {
                        params: json!({ "path": arg }),
                    }),
                    PendingControlOp::Notice("Session imported"),
                )
            }
        }
        _ => {
            if let Some(metis_cmds) = panels::dispatch_metis_slash_command(app, head.as_str(), arg) {
                app.composer.reset_after_submit(raw_text);
                return Some(metis_cmds);
            }
            return None;
        }
    };
    Some(cmds)
}

/// Open `/model` selector (`Ctrl+L`) and query host `models.list`.
pub fn open_model_selector(app: &mut AppState) -> Vec<AppCommand> {
    let mut initial = Vec::new();
    if let Some(model_id) = app.store.footer_snapshot.model_id.clone() {
        initial.push(ModelChoice {
            provider: app
                .store
                .footer_snapshot
                .provider
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            display_name: model_id.clone(),
            model_id,
            context_window: app
                .store
                .footer_snapshot
                .context_usage
                .as_ref()
                .map(|c| c.context_window),
            input_cost_per_m: None,
            output_cost_per_m: None,
            is_subscription: app.store.footer_snapshot.is_subscription,
            is_current: true,
        });
    }
    app.modals.selector = Some(ActiveSelector::Model(ModelSelector::new(initial)));
    send_control_op(
        app,
        "models",
        Message::ModelsList(SessionOpPayload { params: json!({}) }),
        PendingControlOp::ModelsList,
    )
}

/// Send `model.cycle` (`Ctrl+P` / `Shift+Ctrl+P`).
pub fn cycle_model(app: &mut AppState, direction: CycleDirection) -> Vec<AppCommand> {
    send_control_op(
        app,
        "mcycle",
        Message::ModelCycle(ModelCyclePayload { direction }),
        PendingControlOp::ModelCycle,
    )
}

/// Send `thinking.cycle` (`Shift+Tab`).
pub fn cycle_thinking_level(app: &mut AppState) -> Vec<AppCommand> {
    send_control_op(
        app,
        "tcycle",
        Message::ThinkingCycle(SessionOpPayload { params: json!({}) }),
        PendingControlOp::ThinkingCycle,
    )
}

/// Open `/thinking` selector modal.
pub fn open_thinking_selector(app: &mut AppState) {
    let current = app
        .store
        .footer_snapshot
        .thinking_level
        .as_deref()
        .unwrap_or("off");
    app.modals.selector = Some(ActiveSelector::Thinking(ThinkingSelector::default_levels(
        current,
    )));
}

/// Open `/scoped-models` selector and request host `scoped_models.get`.
pub fn open_scoped_models(app: &mut AppState) -> Vec<AppCommand> {
    app.modals.selector = Some(ActiveSelector::ScopedModels(ScopedModelsSelector::new(
        Vec::new(),
    )));
    send_control_op(
        app,
        "scoped",
        Message::ScopedModelsGet(SessionOpPayload { params: json!({}) }),
        PendingControlOp::ScopedModelsGet,
    )
}

/// Open `/tree` (also triggered by double-Esc) with local fallback nodes + host `tree.children`.
pub fn open_tree_selector(app: &mut AppState) -> Vec<AppCommand> {
    let fallback_nodes = build_local_tree_nodes(app);
    app.modals.selector = Some(ActiveSelector::Tree(TreeSelector::new(fallback_nodes)));
    let Some(snapshot) = app.store.doc.snapshot().cloned() else {
        return Vec::new();
    };
    send_control_op(
        app,
        "tree",
        Message::TreeChildren(TreeChildrenRequestPayload {
            snapshot,
            parent_id: None,
            max_items: 200,
            cursor: None,
        }),
        PendingControlOp::TreeChildren,
    )
}

/// Open `/resume` session selector and request host `session.list`.
pub fn open_resume_selector(app: &mut AppState) -> Vec<AppCommand> {
    app.modals.selector = Some(ActiveSelector::Resume(ResumeSelector::new(Vec::new())));
    send_control_op(
        app,
        "slist",
        Message::SessionList(SessionOpPayload { params: json!({}) }),
        PendingControlOp::SessionList,
    )
}

/// Open `/settings` with local UI controls and query host `settings.get`.
pub fn open_settings_selector(app: &mut AppState) -> Vec<AppCommand> {
    let items = build_local_settings(app);
    app.modals.selector = Some(ActiveSelector::Settings(SettingsSelector::new(items)));
    send_control_op(
        app,
        "settings",
        Message::SettingsGet(SessionOpPayload { params: json!({}) }),
        PendingControlOp::SettingsGet,
    )
}

/// Open `/login` auth flow (`AuthLoginBegin` or `AuthListProviders`).
pub fn open_login_flow(app: &mut AppState, provider_arg: &str) -> Vec<AppCommand> {
    if !provider_arg.is_empty() {
        let provider = provider_arg.to_string();
        app.modals.selector = Some(ActiveSelector::AuthLogin(AuthLoginModal::api_key(
            provider.clone(),
            format!("Enter API key for {provider} (or wait for host OAuth flow):"),
        )));
        return send_control_op(
            app,
            "login",
            Message::AuthLoginBegin(AuthProviderPayload {
                provider: provider.clone(),
            }),
            PendingControlOp::AuthLoginBegin { provider },
        );
    }
    app.modals.selector = Some(ActiveSelector::AuthLogin(AuthLoginModal::api_key(
        "default",
        "Enter provider API key (or specify `/login <provider>`):",
    )));
    send_control_op(
        app,
        "providers",
        Message::AuthListProviders(SessionOpPayload { params: json!({}) }),
        PendingControlOp::AuthListProviders,
    )
}

/// Open `/logout` selector (`AuthLogout` or `AuthListCredentials`).
pub fn open_logout_flow(app: &mut AppState, provider_arg: &str) -> Vec<AppCommand> {
    if !provider_arg.is_empty() {
        return send_control_op(
            app,
            "logout",
            Message::AuthLogout(AuthProviderPayload {
                provider: provider_arg.to_string(),
            }),
            PendingControlOp::Notice("Logged out provider"),
        );
    }
    app.modals.selector = Some(ActiveSelector::Logout(LogoutSelector::new(Vec::new())));
    send_control_op(
        app,
        "creds",
        Message::AuthListCredentials(SessionOpPayload { params: json!({}) }),
        PendingControlOp::AuthListCredentials,
    )
}

/// Dispatch `/trust [on|off]`.
pub fn dispatch_trust(app: &mut AppState, arg: &str) -> Vec<AppCommand> {
    let lower = arg.to_ascii_lowercase();
    if matches!(lower.as_str(), "on" | "true" | "trust" | "yes") {
        return send_control_op(
            app,
            "trust",
            Message::TrustSet(TrustSetPayload {
                cwd: app.cwd_display.clone(),
                trusted: true,
                remember: true,
            }),
            PendingControlOp::TrustSet,
        );
    }
    if matches!(lower.as_str(), "off" | "false" | "deny" | "no" | "revoke") {
        return send_control_op(
            app,
            "trust",
            Message::TrustSet(TrustSetPayload {
                cwd: app.cwd_display.clone(),
                trusted: false,
                remember: true,
            }),
            PendingControlOp::TrustSet,
        );
    }
    send_control_op(
        app,
        "trustget",
        Message::TrustGet(TrustGetPayload {
            cwd: Some(app.cwd_display.clone()),
        }),
        PendingControlOp::TrustGet,
    )
}

/// Open `/session` stats modal and fetch live stats + context usage + cache waste from host.
pub fn open_session_stats(app: &mut AppState) -> Vec<AppCommand> {
    let snap = &app.store.footer_snapshot;
    let initial = SessionStatsData {
        session_name: snap.session_name.clone(),
        model_id: snap.model_id.clone(),
        turns: 0,
        messages: app.store.doc.entries().len() as u32,
        tool_calls: app
            .store
            .doc
            .entries()
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::ToolCall | EntryKind::ToolResult))
            .count() as u32,
        input_tokens: snap.session_input_tokens,
        output_tokens: snap.session_output_tokens,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_hit_pct: snap.cache_hit_pct,
        total_cost_usd: snap.cost_usd.unwrap_or(0.0),
        cache_waste: Vec::new(),
    };
    app.modals.selector = Some(ActiveSelector::SessionStats(SessionStatsModal::new(initial)));
    let mut cmds = Vec::new();
    cmds.extend(send_control_op(
        app,
        "stats",
        Message::SessionStats(SessionOpPayload { params: json!({}) }),
        PendingControlOp::SessionStats,
    ));
    cmds.extend(send_control_op(
        app,
        "ctx",
        Message::SessionContextUsage(SessionOpPayload { params: json!({}) }),
        PendingControlOp::SessionContextUsage,
    ));
    cmds.extend(send_control_op(
        app,
        "cwaste",
        Message::SessionCacheWaste(SessionOpPayload { params: json!({}) }),
        PendingControlOp::SessionCacheWaste,
    ));
    cmds
}

/// Open `/changelog` scrollable modal from `CHANGELOG.md` near cwd or executable.
pub fn open_changelog(app: &mut AppState) {
    let lines = find_changelog_lines(&app.cwd_path).unwrap_or_else(|| {
        vec![
            "No CHANGELOG.md found near workspace.".to_string(),
            format!("metis-tui v{}", env!("CARGO_PKG_VERSION")),
        ]
    });
    app.modals.selector = Some(ActiveSelector::Changelog {
        title: "Changelog".to_string(),
        lines,
        scroll: 0,
    });
}

/// Copy active transcript selection or latest assistant message (`Ctrl+X` / `/copy`).
pub fn copy_selection_or_latest_assistant(app: &mut AppState) -> Vec<AppCommand> {
    if app.selection.has_selection()
        && let Some(text) = app.selection.extract_text(&app.last_transcript_rows)
    {
        app.selection.clear();
        let chars = text.chars().count();
        app.store
            .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
        return vec![AppCommand::CopyToClipboard(text)];
    }
    if let Some(text) = app.store.doc.latest_assistant_text() {
        let chars = text.chars().count();
        app.store.push_notification(
            NotifyLevel::Info,
            format!("Copied latest assistant message ({chars} chars)"),
        );
        return vec![AppCommand::CopyToClipboard(text)];
    }
    app.store
        .push_notification(NotifyLevel::Warning, "No assistant message to copy");
    Vec::new()
}

/// Open or re-focus `Ctrl+Shift+F` whitespace-normalized transcript search bar.
pub fn open_search_overlay(app: &mut AppState) {
    let rows = current_searchable_rows(app);
    let mut overlay = app.modals.search.take().unwrap_or_default();
    overlay.update_matches(&rows);
    app.modals.search = Some(overlay);
}

/// Run `!cmd` or `!!cmd` via host `bash` message and mount a live `BashExecutionCard` in `DocStore`.
pub fn run_bash_command(
    app: &mut AppState,
    command: String,
    exclude_from_context: bool,
) -> Vec<AppCommand> {
    if app.store.connection.is_disconnected() {
        app.store.push_notification(
            NotifyLevel::Error,
            "Backend disconnected — cannot run bash commands",
        );
        return Vec::new();
    }
    let req_id = app.next_req_id("bash");
    let entry_id = format!("bash-{req_id}");
    app.store
        .doc
        .push_bash_entry(entry_id.clone(), command.clone(), exclude_from_context);
    app.store.doc.jump_to_bottom();
    app.active_bash_entry_id = Some(entry_id.clone());
    app.pending_ops
        .insert(req_id.clone(), PendingControlOp::Bash { entry_id });
    vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
        Some(req_id),
        None,
        Message::Bash(BashPayload {
            command,
            exclude_from_context,
        }),
    )))]
}

/// Handle a key event while `modals.selector` is open.
pub fn handle_selector_key(app: &mut AppState, key: KeyEvent) -> Vec<AppCommand> {
    let Some(mut selector) = app.modals.selector.take() else {
        return Vec::new();
    };
    let mut keep = true;
    let mut cmds = Vec::new();

    match &mut selector {
        ActiveSelector::Model(m) => match m.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(ModelSelectorAction::Select {
                provider,
                model_id,
                persist,
            }) => {
                keep = false;
                app.store
                    .set_model_info(Some(provider.clone()), Some(model_id.clone()), None, false);
                cmds.extend(send_control_op(
                    app,
                    "mset",
                    Message::ModelSet(ModelSetPayload {
                        provider,
                        model_id,
                        persist,
                    }),
                    PendingControlOp::ModelSet,
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Thinking(t) => match t.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(ThinkingSelectorAction::Select { level, persist }) => {
                keep = false;
                cmds.extend(send_thinking_set(app, level, persist));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::ScopedModels(s) => match s.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(ScopedModelsAction::Save { models }) => {
                keep = false;
                cmds.extend(send_control_op(
                    app,
                    "scopedset",
                    Message::ScopedModelsSet(ScopedModelsSetPayload { models }),
                    PendingControlOp::ScopedModelsSet,
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Tree(t) => match t.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(TreeSelectorAction::Navigate {
                entry_id,
                summarize,
            }) => {
                keep = false;
                cmds.extend(send_control_op(
                    app,
                    "tnav",
                    Message::SessionNavigateTree(SessionOpPayload {
                        params: json!({ "targetId": entry_id, "summarize": summarize }),
                    }),
                    PendingControlOp::Notice("Navigated session tree"),
                ));
            }
            SelectorOutcome::Action(TreeSelectorAction::SetLabel { entry_id, label }) => {
                cmds.extend(send_control_op(
                    app,
                    "tlabel",
                    Message::SessionSetLabel(SessionOpPayload {
                        params: json!({ "entryId": entry_id, "label": label }),
                    }),
                    PendingControlOp::Notice("Updated tree label"),
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Resume(r) => match r.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(ResumeSelectorAction::Resume { session_id }) => {
                keep = false;
                cmds.extend(send_control_op(
                    app,
                    "sswitch",
                    Message::SessionSwitch(SessionOpPayload {
                        params: json!({ "sessionId": session_id }),
                    }),
                    PendingControlOp::Notice("Switched session"),
                ));
            }
            SelectorOutcome::Action(ResumeSelectorAction::Rename { session_id, name }) => {
                cmds.extend(send_control_op(
                    app,
                    "srename",
                    Message::SessionRename(SessionOpPayload {
                        params: json!({ "sessionId": session_id, "name": name }),
                    }),
                    PendingControlOp::Notice("Renamed session"),
                ));
            }
            SelectorOutcome::Action(ResumeSelectorAction::Delete { session_id }) => {
                cmds.extend(send_control_op(
                    app,
                    "sdel",
                    Message::SessionDelete(SessionOpPayload {
                        params: json!({ "sessionId": session_id }),
                    }),
                    PendingControlOp::Notice("Deleted session"),
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Settings(s) => match s.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(SettingsAction::Update { id, value }) => {
                apply_local_setting(app, &id, &value);
                cmds.extend(send_control_op(
                    app,
                    "setupdate",
                    Message::SettingsUpdate(SettingsUpdatePayload {
                        patch: json!({ id: value }),
                    }),
                    PendingControlOp::Notice("Setting updated"),
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::AuthLogin(a) => match a.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(AuthLoginAction::Cancel { login_id }) => {
                keep = false;
                if let Some(lid) = login_id {
                    cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                        None,
                        None,
                        Message::AuthLoginCancel(AuthLoginCancelPayload { login_id: lid }),
                    ))));
                }
            }
            SelectorOutcome::Action(AuthLoginAction::SubmitApiKey { provider, api_key }) => {
                keep = false;
                cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    None,
                    None,
                    Message::AuthLoginReply(AuthLoginReplyPayload {
                        login_id: provider,
                        value: Some(api_key),
                        cancelled: false,
                    }),
                ))));
                app.store
                    .push_notification(NotifyLevel::Info, "API key submitted");
            }
            SelectorOutcome::Action(AuthLoginAction::SubmitOAuthCode { login_id, code }) => {
                keep = false;
                cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                    None,
                    None,
                    Message::AuthLoginReply(AuthLoginReplyPayload {
                        login_id,
                        value: Some(code),
                        cancelled: false,
                    }),
                ))));
                app.store
                    .push_notification(NotifyLevel::Info, "OAuth verification code submitted");
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Logout(l) => match l.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(LogoutAction::Logout { provider }) => {
                keep = false;
                cmds.extend(send_control_op(
                    app,
                    "logout",
                    Message::AuthLogout(AuthProviderPayload { provider }),
                    PendingControlOp::Notice("Logged out provider"),
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Hotkeys(h) => {
            if matches!(h.handle_key(key), SelectorOutcome::Closed) {
                keep = false;
            }
        }
        ActiveSelector::SessionStats(s) => {
            if matches!(s.handle_key(key), SelectorOutcome::Closed) {
                keep = false;
            }
        }
        ActiveSelector::Changelog { lines, scroll, .. } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => keep = false,
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                *scroll = (*scroll + 1).min(lines.len().saturating_sub(1));
            }
            KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
            KeyCode::PageDown => {
                *scroll = (*scroll + 10).min(lines.len().saturating_sub(1));
            }
            _ => {}
        },
    }

    if keep {
        app.modals.selector = Some(selector);
    }
    cmds
}

/// Handle a mouse event while `modals.selector` is open.
pub fn handle_selector_mouse(app: &mut AppState, event: MouseEvent) -> Vec<AppCommand> {
    let Some(mut selector) = app.modals.selector.take() else {
        return Vec::new();
    };
    let mut keep = true;
    let mut cmds = Vec::new();

    match &mut selector {
        ActiveSelector::Model(m) => match m.handle_mouse(event) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(ModelSelectorAction::Select {
                provider,
                model_id,
                persist,
            }) => {
                keep = false;
                app.store
                    .set_model_info(Some(provider.clone()), Some(model_id.clone()), None, false);
                cmds.extend(send_control_op(
                    app,
                    "mset",
                    Message::ModelSet(ModelSetPayload {
                        provider,
                        model_id,
                        persist,
                    }),
                    PendingControlOp::ModelSet,
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Thinking(t) => match t.handle_mouse(event) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(ThinkingSelectorAction::Select { level, persist }) => {
                keep = false;
                cmds.extend(send_thinking_set(app, level, persist));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        _ => {}
    }

    if keep {
        app.modals.selector = Some(selector);
    }
    cmds
}

/// Handle a key event while `SearchOverlay` is open.
pub fn handle_search_key(app: &mut AppState, key: KeyEvent) {
    let rows = current_searchable_rows(app);
    let Some(mut overlay) = app.modals.search.take() else {
        return;
    };
    let view_h = usize::from(app.last_geometry.transcript.height.max(1));
    match overlay.handle_key(key, &rows) {
        SelectorOutcome::Closed => {}
        SelectorOutcome::Action(SearchOverlayAction::JumpToRow { row, .. }) => {
            app.store.doc.jump_to_viewport_row(row, view_h);
            app.modals.search = Some(overlay);
        }
        SelectorOutcome::Handled | SelectorOutcome::Ignored => {
            app.modals.search = Some(overlay);
        }
    }
}

/// Handle a mouse click on the `SearchOverlay` `[↑] [↓] [×]` buttons.
pub fn handle_search_mouse(app: &mut AppState, event: MouseEvent) -> bool {
    let Some(mut overlay) = app.modals.search.take() else {
        return false;
    };
    let view_h = usize::from(app.last_geometry.transcript.height.max(1));
    match overlay.handle_mouse(event) {
        SelectorOutcome::Closed => true,
        SelectorOutcome::Action(SearchOverlayAction::JumpToRow { row, .. }) => {
            app.store.doc.jump_to_viewport_row(row, view_h);
            app.modals.search = Some(overlay);
            true
        }
        SelectorOutcome::Handled => {
            app.modals.search = Some(overlay);
            true
        }
        SelectorOutcome::Ignored => {
            app.modals.search = Some(overlay);
            false
        }
    }
}

/// Hydrate selectors, footer metadata, or Bash cards from a host `Message::Response`.
pub fn handle_control_response(app: &mut AppState, response: ResponsePayload) {
    let op = app.pending_ops.remove(&response.request_id);
    if !response.ok {
        let msg = response
            .error
            .map(|e| e.message)
            .unwrap_or_else(|| "Control operation failed".to_string());
        if let Some(PendingControlOp::Bash { entry_id }) = op {
            app.store.doc.finish_bash_entry(&entry_id, msg.clone(), Some(1), None);
            if app.active_bash_entry_id.as_deref() == Some(entry_id.as_str()) {
                app.active_bash_entry_id = None;
            }
        }
        app.store.push_notification(NotifyLevel::Error, msg);
        return;
    }

    let Some(op) = op else {
        return;
    };
    let result = response.result.unwrap_or(Value::Null);

    match op {
        PendingControlOp::ModelsList => {
            let choices = parse_model_choices(&result, app.store.footer_snapshot.model_id.as_deref());
            if !choices.is_empty() {
                app.modals.selector = Some(ActiveSelector::Model(ModelSelector::new(choices)));
            }
        }
        PendingControlOp::ModelCycle | PendingControlOp::ModelSet => {
            apply_model_response(app, &result);
        }
        PendingControlOp::ThinkingCycle | PendingControlOp::ThinkingSet => {
            if let Some(lvl) = extract_str(&result, &["level", "thinkingLevel", "thinking_level"]) {
                app.store.set_thinking_level(Some(lvl.clone()));
                app.store
                    .push_notification(NotifyLevel::Info, format!("Thinking level: {lvl}"));
            }
        }
        PendingControlOp::ScopedModelsGet => {
            let entries = parse_scoped_models(&result);
            app.modals.selector = Some(ActiveSelector::ScopedModels(ScopedModelsSelector::new(
                entries,
            )));
        }
        PendingControlOp::ScopedModelsSet => {
            app.store
                .push_notification(NotifyLevel::Info, "Scoped models saved");
        }
        PendingControlOp::TreeChildren => {}
        PendingControlOp::SessionList => {
            let sessions = parse_resume_sessions(&result, &app.cwd_display);
            app.modals.selector = Some(ActiveSelector::Resume(ResumeSelector::new(sessions)));
        }
        PendingControlOp::SettingsGet => {
            let mut items = build_local_settings(app);
            items.extend(parse_host_settings(&result));
            app.modals.selector = Some(ActiveSelector::Settings(SettingsSelector::new(items)));
        }
        PendingControlOp::AuthListProviders => {
            let providers = parse_string_list(&result, &["providers", "items"]);
            if let Some(first) = providers.first() {
                let prompt = format!("Providers: {} — enter API key:", providers.join(", "));
                app.modals.selector = Some(ActiveSelector::AuthLogin(AuthLoginModal::api_key(
                    first.clone(),
                    prompt,
                )));
            }
        }
        PendingControlOp::AuthListCredentials => {
            let creds = parse_credentials(&result);
            app.modals.selector = Some(ActiveSelector::Logout(LogoutSelector::new(creds)));
        }
        PendingControlOp::AuthLoginBegin { provider } => {
            if let Some(modal) = parse_auth_login_modal(&provider, &result) {
                app.modals.selector = Some(ActiveSelector::AuthLogin(modal));
            }
        }
        PendingControlOp::TrustGet | PendingControlOp::TrustSet => {
            let trusted = result
                .get("trusted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let crate::store::ConnectionState::Ready {
                project_trusted, ..
            } = &mut app.store.connection
            {
                *project_trusted = trusted;
            }
            app.store.push_notification(
                NotifyLevel::Info,
                if trusted {
                    "Project workspace trusted"
                } else {
                    "Project workspace untrusted"
                },
            );
        }
        PendingControlOp::SessionStats => {
            apply_session_stats_response(app, &result);
        }
        PendingControlOp::SessionContextUsage => {
            let tokens = extract_u64(&result, &["tokens", "usedTokens", "used"]);
            let window = extract_u64(&result, &["contextWindow", "context_window", "limit"])
                .unwrap_or(200_000);
            let pct = result
                .get("percent")
                .and_then(Value::as_f64)
                .or_else(|| tokens.map(|t| (t as f64) * 100.0 / (window.max(1) as f64)));
            app.store.set_context_usage(tokens, window, pct);
        }
        PendingControlOp::SessionCacheWaste => {
            apply_cache_waste_response(app, &result);
        }
        PendingControlOp::Bash { entry_id } => {
            let output = extract_str(&result, &["output", "stdout", "text"]).unwrap_or_default();
            let exit_code = result
                .get("exitCode")
                .or_else(|| result.get("exit_code"))
                .and_then(Value::as_i64)
                .map(|c| c as i32);
            let duration_ms = extract_u64(&result, &["durationMs", "duration_ms"]);
            app.store
                .doc
                .finish_bash_entry(&entry_id, output, exit_code, duration_ms);
            if app.active_bash_entry_id.as_deref() == Some(entry_id.as_str()) {
                app.active_bash_entry_id = None;
            }
        }
        PendingControlOp::Notice(msg) => {
            app.store.push_notification(NotifyLevel::Info, msg);
        }
    }
}

/// Hydrate an open `/tree` `TreeSelector` when `Message::TreeChildrenResult` arrives.
pub fn handle_tree_children(app: &mut AppState, result: TreeChildrenResultPayload) {
    let mut depth_by_id = std::collections::HashMap::<String, usize>::new();
    let mut nodes = Vec::with_capacity(result.items.len());
    for item in result.items {
        let depth = item
            .parent_id
            .as_ref()
            .and_then(|pid| depth_by_id.get(pid).map(|d| d + 1))
            .unwrap_or(0);
        depth_by_id.insert(item.entry_id.clone(), depth);
        nodes.push(TreeNode {
            entry_id: item.entry_id,
            parent_id: item.parent_id,
            depth,
            entry_type: item.entry_type,
            role: item.role,
            timestamp: item.timestamp,
            label: item.label,
            preview: item.preview.unwrap_or_default(),
            is_active_branch: true,
            has_children: item.child_count > 0,
        });
    }
    if !nodes.is_empty() {
        app.modals.selector = Some(ActiveSelector::Tree(TreeSelector::new(nodes)));
    }
}

fn send_thinking_set(app: &mut AppState, level: String, persist: bool) -> Vec<AppCommand> {
    app.store.set_thinking_level(Some(level.clone()));
    send_control_op(
        app,
        "tset",
        Message::ThinkingSet(ThinkingSetPayload { level, persist }),
        PendingControlOp::ThinkingSet,
    )
}

fn send_control_op(
    app: &mut AppState,
    prefix: &str,
    message: Message,
    op: PendingControlOp,
) -> Vec<AppCommand> {
    if app.store.connection.is_disconnected() {
        app.store.push_notification(
            NotifyLevel::Error,
            "Backend disconnected — control commands unavailable in read-only mode",
        );
        return Vec::new();
    }
    let req_id = app.next_req_id(prefix);
    app.pending_ops.insert(req_id.clone(), op);
    vec![AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
        Some(req_id),
        None,
        message,
    )))]
}

fn current_searchable_rows(app: &mut AppState) -> Vec<metis_tui_render::StyledRow> {
    let mut pairs = app.store.doc.all_rendered_rows();
    if pairs.is_empty() && !app.store.doc.entries().is_empty() {
        let width = app.last_geometry.transcript.width.max(40);
        let pinned = std::collections::HashSet::new();
        let _ = app.store.doc.build_viewport(
            width,
            40,
            &app.theme,
            app.store.tools_expanded,
            app.store.thinking_mode,
            &pinned,
        );
        pairs = app.store.doc.all_rendered_rows();
    }
    let Some(max_abs) = pairs.iter().map(|(r, _)| *r).max() else {
        return Vec::new();
    };
    let mut rows = vec![
        metis_tui_render::StyledRow::decoration(Vec::new(), metis_tui_render::RowBreakKind::HardNewline);
        max_abs + 1
    ];
    for (abs_row, row) in pairs {
        if abs_row < rows.len() {
            rows[abs_row] = row;
        }
    }
    rows
}

fn build_local_tree_nodes(app: &AppState) -> Vec<TreeNode> {
    app.store
        .doc
        .entries()
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let (entry_type, role) = match &e.kind {
                EntryKind::User => ("message".to_string(), Some("user".to_string())),
                EntryKind::Assistant => ("message".to_string(), Some("assistant".to_string())),
                EntryKind::ToolCall => ("toolCall".to_string(), Some("assistant".to_string())),
                EntryKind::ToolResult => ("toolResult".to_string(), Some("toolResult".to_string())),
                EntryKind::Compaction => ("compaction".to_string(), None),
                EntryKind::BranchSummary => ("branch_summary".to_string(), None),
                EntryKind::Bash => ("bash".to_string(), Some("user".to_string())),
                EntryKind::Custom(name) => (name.clone(), None),
                EntryKind::Notice => ("notice".to_string(), None),
            };
            let body_preview = e
                .hydrated
                .as_ref()
                .and_then(|h| {
                    h.blocks
                        .iter()
                        .find(|b| !b.text.trim().is_empty())
                        .map(|b| b.text.as_str())
                        .or_else(|| h.tool_card.as_ref().map(|t| t.tool_name.as_str()))
                        .or_else(|| h.bash_card.as_ref().map(|b| b.command.as_str()))
                })
                .unwrap_or(&e.id);
            let preview = body_preview
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(80)
                .collect();
            TreeNode {
                entry_id: e.id.clone(),
                parent_id: e.parent_id.clone(),
                depth: i.min(1),
                entry_type,
                role,
                timestamp: e.timestamp.clone(),
                label: None,
                preview,
                is_active_branch: true,
                has_children: i + 1 < app.store.doc.entries().len(),
            }
        })
        .collect()
}

fn build_local_settings(app: &AppState) -> Vec<SettingItem> {
    let show = app.store.footer.show;
    let thinking_idx = match app.store.thinking_mode {
        ThinkingDisplayMode::Hidden => 0,
        ThinkingDisplayMode::Peek => 1,
        ThinkingDisplayMode::Expanded => 2,
    };
    let scroll_idx = match app.layout_cfg.scrollbar {
        ScrollbarMode::Auto => 0,
        ScrollbarMode::Always => 1,
        ScrollbarMode::Never => 2,
    };
    vec![
        SettingItem {
            id: "ui.toolsExpanded".into(),
            label: "Expand tool outputs".into(),
            description: "Show full tool previews & diffs inline (Ctrl+O)".into(),
            kind: SettingKind::Bool(app.store.tools_expanded),
        },
        SettingItem {
            id: "ui.thinkingMode".into(),
            label: "Thinking display".into(),
            description: "Hidden, Peek (tail lines), or Expanded reasoning blocks (Ctrl+T)".into(),
            kind: SettingKind::Choice {
                options: vec!["hidden".into(), "peek".into(), "expanded".into()],
                index: thinking_idx,
            },
        },
        SettingItem {
            id: "ui.scrollbar".into(),
            label: "Scrollbar mode".into(),
            description: "Transcript scrollbar visibility (auto / always / never)".into(),
            kind: SettingKind::Choice {
                options: vec!["auto".into(), "always".into(), "never".into()],
                index: scroll_idx,
            },
        },
        SettingItem {
            id: "ui.reducedMotion".into(),
            label: "Reduced motion".into(),
            description: "Disable 32ms comet shimmer animation in WorkingIndicator".into(),
            kind: SettingKind::Bool(app.store.working_indicator.reduced_motion),
        },
        SettingItem {
            id: "footer".into(),
            label: "Footer metrics".into(),
            description: "Toggle CodexFooter details, cache, git changes, speed, and cost".into(),
            kind: SettingKind::Submenu(vec![
                SettingItem {
                    id: "footer.details".into(),
                    label: "Show footer details".into(),
                    description: "Display second metrics row in CodexFooter".into(),
                    kind: SettingKind::Bool(show.details),
                },
                SettingItem {
                    id: "footer.showCache".into(),
                    label: "Show cache hit rate".into(),
                    description: "Display prompt cache hit percentage".into(),
                    kind: SettingKind::Bool(show.show_cache),
                },
                SettingItem {
                    id: "footer.showChanges".into(),
                    label: "Show git diff stats".into(),
                    description: "Display +add -del ~files from metis_serve_ipc".into(),
                    kind: SettingKind::Bool(show.show_changes),
                },
                SettingItem {
                    id: "footer.showSpeed".into(),
                    label: "Show output speed".into(),
                    description: "Display live tok/s output velocity".into(),
                    kind: SettingKind::Bool(show.show_speed),
                },
                SettingItem {
                    id: "footer.showCost".into(),
                    label: "Show estimated cost".into(),
                    description: "Display session USD cost estimate".into(),
                    kind: SettingKind::Bool(show.show_cost),
                },
            ]),
        },
    ]
}

fn apply_local_setting(app: &mut AppState, id: &str, value: &Value) {
    match id {
        "ui.toolsExpanded" => {
            if let Some(b) = value.as_bool() {
                app.store.tools_expanded = b;
            }
        }
        "ui.thinkingMode" => {
            if let Some(s) = value.as_str() {
                app.store.thinking_mode = match s {
                    "peek" => ThinkingDisplayMode::Peek,
                    "expanded" => ThinkingDisplayMode::Expanded,
                    _ => ThinkingDisplayMode::Hidden,
                };
                app.store.thinking_visible = app.store.thinking_mode != ThinkingDisplayMode::Hidden;
            }
        }
        "ui.scrollbar" => {
            if let Some(s) = value.as_str() {
                app.layout_cfg.scrollbar = match s {
                    "always" => ScrollbarMode::Always,
                    "never" => ScrollbarMode::Never,
                    _ => ScrollbarMode::Auto,
                };
            }
        }
        "ui.reducedMotion" => {
            if let Some(b) = value.as_bool() {
                app.store.working_indicator.reduced_motion = b;
                app.store.subagent_widget.reduced_motion = b;
            }
        }
        "footer.details" => {
            if let Some(b) = value.as_bool() {
                app.store.footer.show.details = b;
            }
        }
        "footer.showCache" => {
            if let Some(b) = value.as_bool() {
                app.store.footer.show.show_cache = b;
            }
        }
        "footer.showChanges" => {
            if let Some(b) = value.as_bool() {
                app.store.footer.show.show_changes = b;
            }
        }
        "footer.showSpeed" => {
            if let Some(b) = value.as_bool() {
                app.store.footer.show.show_speed = b;
            }
        }
        "footer.showCost" => {
            if let Some(b) = value.as_bool() {
                app.store.footer.show.show_cost = b;
            }
        }
        _ => {}
    }
}

fn default_hotkeys() -> Vec<HotkeyEntry> {
    let entries = [
        ("Navigation", "Ctrl+Up / Ctrl+Down", "Jump to previous / next user prompt (OSC 133)"),
        ("Navigation", "PageUp / PageDown", "Scroll transcript one page"),
        ("Navigation", "Ctrl+Shift+F", "Search transcript (whitespace-normalized)"),
        ("Navigation", "Esc Esc", "Open session branch tree (/tree)"),
        ("Model", "Ctrl+L", "Open model selector (/model)"),
        ("Model", "Ctrl+P / Shift+Ctrl+P", "Cycle scoped model forward / backward"),
        ("Model", "Shift+Tab", "Cycle thinking level (/thinking)"),
        ("Display", "Ctrl+O", "Toggle expanded tool outputs & diffs"),
        ("Display", "Ctrl+T", "Cycle thinking display (hidden / peek / expanded)"),
        ("Composer", "Shift+Enter / Ctrl+J", "Insert newline in composer"),
        ("Composer", "Ctrl+G", "Edit draft in external $EDITOR"),
        ("Composer", "Ctrl+V / Alt+V", "Paste clipboard image or text"),
        ("Composer", "Ctrl+X", "Copy active selection or latest assistant message"),
        ("Composer", "Ctrl+W / Ctrl+K / Ctrl+U", "Kill word / to line end / to line start"),
        ("Composer", "Ctrl+Y / Alt+Y / Ctrl+_", "Yank / yank-pop / fish-style undo"),
        ("Metis", "Ctrl+]", "Hide or reopen active Questionnaire modal"),
        ("Metis", "Alt+W / Alt+Q / Alt+E / Alt+R", "Background shells: fold / prev / next / close"),
        ("Session", "Esc", "Cancel modal, selection, autocomplete, or active run"),
        ("Session", "Ctrl+C Ctrl+C", "Clear draft (first) / exit Metis (second)"),
        ("Session", "Ctrl+Z", "Suspend TUI to background shell"),
    ];
    entries
        .into_iter()
        .map(|(cat, key, desc)| HotkeyEntry {
            category: cat.to_string(),
            shortcut: key.to_string(),
            description: desc.to_string(),
        })
        .collect()
}

fn find_changelog_lines(cwd: &std::path::Path) -> Option<Vec<String>> {
    let mut candidates: Vec<PathBuf> = cwd.ancestors().take(5).map(|p| p.join("CHANGELOG.md")).collect();
    if let Ok(exe) = std::env::current_exe() {
        candidates.extend(exe.ancestors().take(6).map(|p| p.join("CHANGELOG.md")));
    }
    for path in candidates {
        if let Ok(raw) = fs::read_to_string(&path) {
            return Some(raw.lines().take(400).map(ToString::to_string).collect());
        }
    }
    None
}

fn extract_str(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = v.get(k).and_then(Value::as_str) {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for &k in keys {
        if let Some(n) = v.get(k).and_then(Value::as_u64) {
            return Some(n);
        }
    }
    None
}

fn parse_string_list(v: &Value, keys: &[&str]) -> Vec<String> {
    let arr = v
        .as_array()
        .or_else(|| keys.iter().find_map(|k| v.get(*k).and_then(Value::as_array)));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.as_str()
                .map(ToString::to_string)
                .or_else(|| extract_str(item, &["id", "provider", "name"]))
        })
        .collect()
}

fn parse_model_choices(v: &Value, current_model: Option<&str>) -> Vec<ModelChoice> {
    let arr = v
        .as_array()
        .or_else(|| v.get("models").and_then(Value::as_array))
        .or_else(|| v.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let model_id = extract_str(item, &["modelId", "model_id", "id"])?;
            let provider = extract_str(item, &["provider"]).unwrap_or_else(|| "default".into());
            let display_name = extract_str(item, &["displayName", "display_name", "name"])
                .unwrap_or_else(|| model_id.clone());
            let is_current = item
                .get("isCurrent")
                .or_else(|| item.get("current"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| current_model.is_some_and(|c| c == model_id));
            Some(ModelChoice {
                provider,
                model_id,
                display_name,
                context_window: extract_u64(item, &["contextWindow", "context_window"]),
                input_cost_per_m: item
                    .get("inputCostPerM")
                    .or_else(|| item.get("input_cost_per_m"))
                    .and_then(Value::as_f64),
                output_cost_per_m: item
                    .get("outputCostPerM")
                    .or_else(|| item.get("output_cost_per_m"))
                    .and_then(Value::as_f64),
                is_subscription: item
                    .get("isSubscription")
                    .or_else(|| item.get("is_subscription"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                is_current,
            })
        })
        .collect()
}

fn apply_model_response(app: &mut AppState, v: &Value) {
    let obj = v.get("model").unwrap_or(v);
    let model_id = extract_str(obj, &["modelId", "model_id", "id"]);
    let provider = extract_str(obj, &["provider"]);
    let routed = extract_str(obj, &["routedModelId", "routed_model_id"]);
    let is_sub = obj
        .get("isSubscription")
        .or_else(|| obj.get("is_subscription"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(ref mid) = model_id {
        app.store
            .set_model_info(provider, Some(mid.clone()), routed, is_sub);
        app.store
            .push_notification(NotifyLevel::Info, format!("Model: {mid}"));
    }
}

fn parse_scoped_models(v: &Value) -> Vec<ScopedModelEntry> {
    let arr = v
        .as_array()
        .or_else(|| v.get("models").and_then(Value::as_array))
        .or_else(|| v.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(s) = item.as_str() {
                let (prov, mid) = s.split_once('/').unwrap_or(("default", s));
                return Some(ScopedModelEntry {
                    provider: prov.to_string(),
                    model_id: mid.to_string(),
                    enabled: true,
                });
            }
            let model_id = extract_str(item, &["modelId", "model_id", "id"])?;
            let provider = extract_str(item, &["provider"]).unwrap_or_else(|| "default".into());
            let enabled = item
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Some(ScopedModelEntry {
                provider,
                model_id,
                enabled,
            })
        })
        .collect()
}

fn parse_resume_sessions(v: &Value, current_cwd: &str) -> Vec<ResumeSessionItem> {
    let arr = v
        .as_array()
        .or_else(|| v.get("sessions").and_then(Value::as_array))
        .or_else(|| v.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let session_id = extract_str(item, &["sessionId", "session_id", "id"])?;
            let cwd = extract_str(item, &["cwd"]).unwrap_or_default();
            let is_local = item
                .get("isLocal")
                .or_else(|| item.get("is_local"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| cwd.is_empty() || cwd == current_cwd);
            Some(ResumeSessionItem {
                session_id: session_id.clone(),
                name: extract_str(item, &["name", "title"]),
                cwd,
                path: extract_str(item, &["path", "filePath"]).unwrap_or_default(),
                updated_at_ms: extract_u64(item, &["updatedAtMs", "updated_at_ms", "updatedAt"])
                    .unwrap_or(0),
                message_count: extract_u64(item, &["messageCount", "message_count", "messages"])
                    .unwrap_or(0) as u32,
                preview: extract_str(item, &["preview", "firstMessage"]).unwrap_or(session_id),
                is_local,
            })
        })
        .collect()
}

fn parse_host_settings(v: &Value) -> Vec<SettingItem> {
    let Some(obj) = v.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, val) in obj {
        let kind = if let Some(b) = val.as_bool() {
            SettingKind::Bool(b)
        } else if let Some(i) = val.as_i64() {
            SettingKind::Int {
                value: i,
                min: 0,
                max: i.max(1000),
                step: 1,
            }
        } else {
            continue;
        };
        out.push(SettingItem {
            id: k.clone(),
            label: k.clone(),
            description: "Host setting".to_string(),
            kind,
        });
    }
    out
}

fn parse_credentials(v: &Value) -> Vec<CredentialChoice> {
    let arr = v
        .as_array()
        .or_else(|| v.get("credentials").and_then(Value::as_array))
        .or_else(|| v.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let provider = extract_str(item, &["provider", "id"])?;
            let kind = extract_str(item, &["kind", "type"]).unwrap_or_else(|| "api_key".into());
            let label = extract_str(item, &["label", "account"]).unwrap_or_else(|| "configured".into());
            Some(CredentialChoice {
                provider,
                kind,
                label,
            })
        })
        .collect()
}

fn parse_auth_login_modal(provider: &str, v: &Value) -> Option<AuthLoginModal> {
    let login_id = extract_str(v, &["loginId", "login_id"]).unwrap_or_else(|| provider.to_string());
    let mode = extract_str(v, &["mode", "kind", "flow"]).unwrap_or_default();
    if mode.eq_ignore_ascii_case("oauth") || v.get("authUrl").is_some() || v.get("auth_url").is_some() {
        let auth_url = extract_str(v, &["authUrl", "auth_url", "url"]).unwrap_or_default();
        let instructions = extract_str(v, &["instructions", "message"])
            .unwrap_or_else(|| "Open the URL and paste the authorization code:".into());
        return Some(AuthLoginModal::oauth(provider, login_id, auth_url, instructions));
    }
    if mode.eq_ignore_ascii_case("device_code")
        || v.get("userCode").is_some()
        || v.get("user_code").is_some()
    {
        let user_code = extract_str(v, &["userCode", "user_code"]).unwrap_or_default();
        let verification_url =
            extract_str(v, &["verificationUrl", "verification_url", "url"]).unwrap_or_default();
        let status = extract_str(v, &["status", "message"])
            .unwrap_or_else(|| "Waiting for authorization...".into());
        return Some(AuthLoginModal::device_code(
            provider,
            login_id,
            user_code,
            verification_url,
            status,
        ));
    }
    if mode.eq_ignore_ascii_case("progress") {
        let msg = extract_str(v, &["message", "status"]).unwrap_or_else(|| "Authenticating...".into());
        return Some(AuthLoginModal::progress(provider, login_id, msg));
    }
    let prompt = extract_str(v, &["prompt", "message"])
        .unwrap_or_else(|| format!("Enter API key for {provider}:"));
    Some(AuthLoginModal::api_key(provider, prompt))
}

fn apply_session_stats_response(app: &mut AppState, v: &Value) {
    let input = extract_u64(v, &["inputTokens", "input_tokens"]).unwrap_or(0);
    let output = extract_u64(v, &["outputTokens", "output_tokens"]).unwrap_or(0);
    let cache_read = extract_u64(v, &["cacheReadTokens", "cache_read_tokens"]).unwrap_or(0);
    let cache_write = extract_u64(v, &["cacheWriteTokens", "cache_write_tokens"]).unwrap_or(0);
    let hit_pct = v
        .get("cacheHitPct")
        .or_else(|| v.get("cache_hit_pct"))
        .and_then(Value::as_f64);
    let cost = v
        .get("totalCostUsd")
        .or_else(|| v.get("costUsd"))
        .or_else(|| v.get("total_cost_usd"))
        .and_then(Value::as_f64);

    app.store.footer_snapshot.session_input_tokens = input;
    app.store.footer_snapshot.session_output_tokens = output;
    if let Some(pct) = hit_pct {
        app.store.footer_snapshot.cache_hit_pct = Some(pct);
    }
    if let Some(c) = cost {
        app.store.footer_snapshot.cost_usd = Some(c);
    }

    if let Some(ActiveSelector::SessionStats(modal)) = &mut app.modals.selector {
        modal.data.turns = extract_u64(v, &["turns", "turnCount"]).unwrap_or(modal.data.turns as u64) as u32;
        modal.data.messages = extract_u64(v, &["messages", "messageCount"]).unwrap_or(modal.data.messages as u64) as u32;
        modal.data.tool_calls = extract_u64(v, &["toolCalls", "tool_calls"]).unwrap_or(modal.data.tool_calls as u64) as u32;
        modal.data.input_tokens = input;
        modal.data.output_tokens = output;
        modal.data.cache_read_tokens = cache_read;
        modal.data.cache_write_tokens = cache_write;
        modal.data.cache_hit_pct = hit_pct;
        if let Some(c) = cost {
            modal.data.total_cost_usd = c;
        }
    }
}

fn apply_cache_waste_response(app: &mut AppState, v: &Value) {
    let arr = v
        .as_array()
        .or_else(|| v.get("breakdown").and_then(Value::as_array))
        .or_else(|| v.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return;
    };
    let waste: Vec<CacheWasteBreakdown> = items
        .iter()
        .filter_map(|item| {
            let reason = extract_str(item, &["reason", "kind", "label"])?;
            let wasted_tokens = extract_u64(item, &["wastedTokens", "wasted_tokens", "tokens"])?;
            let occurrences = extract_u64(item, &["occurrences", "count"]).unwrap_or(1) as u32;
            Some(CacheWasteBreakdown {
                reason,
                wasted_tokens,
                occurrences,
            })
        })
        .collect();
    if let Some(ActiveSelector::SessionStats(modal)) = &mut app.modals.selector {
        modal.data.cache_waste = waste;
    }
}
