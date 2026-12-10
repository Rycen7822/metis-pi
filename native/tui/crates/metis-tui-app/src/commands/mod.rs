mod hydrate;

use std::fs;
use std::path::PathBuf;

use metis_tui_protocol::{
    AuthLoginCancelPayload, AuthLoginReplyPayload, AuthProviderPayload, BashPayload,
    CycleDirection, Message, ModelCyclePayload, ModelSetPayload, NotifyLevel, OpCancelPayload,
    ScopedModelsSetPayload, SessionOpPayload, SettingsUpdatePayload, ThinkingSetPayload,
    TreeChildrenRequestPayload, TrustGetPayload, TrustSetPayload, TurnCompactPayload,
};
use metis_tui_widgets::{
    AuthLoginAction, AuthLoginModal, HotkeyEntry, KeyCode, KeyEvent, LogoutAction,
    LogoutSelector, ModelChoice, ModelSelector, ModelSelectorAction, MouseEvent, ResumeScope,
    ResumeSelector, ResumeSelectorAction, ScopedModelsAction, ScopedModelsSelector,
    SearchOverlayAction, SelectorOutcome, SessionStatsData, SettingItem, SettingKind,
    SettingsAction, SettingsSelector, ThinkingDisplayMode, ThinkingSelector,
    ThinkingSelectorAction, TreeNode, TreeSelector, TreeSelectorAction,
};
use serde_json::{Value, json};

use crate::app::{AppCommand, AppState};
use crate::history::EntryKind;
use crate::layout::ScrollbarMode;
use crate::modals::ActiveSelector;

pub use hydrate::{handle_control_response, handle_tree_children};

#[derive(Debug, Clone)]
pub enum PendingControlOp {
    ModelsList { sel_gen: u64, prefill: Option<String> },
    ModelCycle,
    ModelSet {
        prev_provider: Option<String>,
        prev_model_id: Option<String>,
    },
    ThinkingCycle,
    ThinkingSet {
        prev_level: Option<String>,
    },
    ScopedModelsGet(u64),
    ScopedModelsSet,
    SessionList { scope: ResumeScope, generation: u64 },
    StartupSettingsSync,
    SettingsGet(u64),
    AuthListProviders(u64),
    AuthListCredentials(u64),
    AuthLoginBegin { provider: String },
    AuthLoginReply { provider: String, login_id: Option<String> },
    TrustGet,
    TrustSet,
    SessionStats { entry_id: String },
    Bash { entry_id: String },
    Export,
    TreeNavigate,
    ClearQueue,
    ExtRender,
    SessionReload,
    Notice(&'static str),
}

/// Dispatch a built-in Pi slash command or `!`/`!!` bash command if recognized.
/// Returns `None` for unrecognized slash commands (e.g. lazy extension commands) so they forward
/// untouched to the host.
pub fn dispatch_composer_command(app: &mut AppState, raw_text: &str) -> Option<Vec<AppCommand>> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix("!!") {
        let cmd = rest.trim();
        return Some(if cmd.is_empty() {
            app.store.push_notification(NotifyLevel::Info, "Usage: !!<command>");
            Vec::new()
        } else {
            run_bash_command(app, raw_text, cmd.to_string(), true)
        });
    } else if let Some(rest) = trimmed.strip_prefix('!') {
        let cmd = rest.trim();
        return Some(if cmd.is_empty() {
            app.store.push_notification(NotifyLevel::Info, "Usage: !<command>");
            Vec::new()
        } else {
            run_bash_command(app, raw_text, cmd.to_string(), false)
        });
    }

    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next()?.to_ascii_lowercase();
    let arg = parts.next().map(str::trim).unwrap_or("");

    let cmds = match head.as_str() {
        "/quit" | "/exit" => {
            app.should_quit = true;
            vec![AppCommand::Quit {
                exit_dump: app.exit_dump,
            }]
        }
        "/hibernate" => vec![AppCommand::Hibernate],
        "/model" => {
            if let Some((provider, model_id)) = arg.split_once('/')
                && !provider.trim().is_empty()
                && !model_id.trim().is_empty()
            {
                apply_model_selection(app, provider.trim().to_string(), model_id.trim().to_string(), false)
            } else if !arg.is_empty() {
                open_model_selector_with_query(app, Some(arg.to_string()))
            } else {
                open_model_selector(app)
            }
        }
        "/thinking" => {
            if arg.is_empty() {
                open_thinking_selector(app);
                Vec::new()
            } else {
                send_thinking_set(app, arg.to_string(), false)
            }
        }
        "/scoped-models" => open_scoped_models(app),
        "/tree" => open_tree_selector(app),
        "/resume" => open_resume_selector(app),
        "/settings" => open_settings_selector(app),
        "/login" => open_login_flow(app, arg),
        "/logout" => open_logout_flow(app, arg),
        "/trust" => dispatch_trust(app, arg),
        "/reload" => {
            if app.store.active_run_id.is_some() || app.store.compacting_active {
                app.store.push_notification(
                    NotifyLevel::Warning,
                    "Cannot reload while streaming or compacting",
                );
                Vec::new()
            } else {
                send_control_op(
                    app,
                    "reload",
                    Message::SessionReload(SessionOpPayload { params: json!({}) }),
                    PendingControlOp::SessionReload,
                )
            }
        }
        "/hotkeys" => {
            let mut keys = default_hotkeys(&app.keybindings);
            for (shortcut, desc) in &app.extension_shortcuts {
                keys.push(HotkeyEntry {
                    category: "Extension".into(),
                    shortcut: crate::keybindings::format_key_display(shortcut),
                    description: desc.clone(),
                });
            }
            let entry_id = format!("local-{}", app.next_req_id("hotkeys"));
            app.store
                .record_local_info(entry_id, "Keyboard Shortcuts", format_hotkeys_markdown(&keys));
            Vec::new()
        }
        "/session" => open_session_stats(app),
        "/changelog" => {
            open_changelog(app);
            Vec::new()
        }
        "/new" => send_control_op(
            app,
            "snew",
            Message::SessionNew(SessionOpPayload { params: json!({}) }),
            PendingControlOp::Notice("Started new session"),
        ),
        "/fork" => {
            let params = if arg.is_empty() {
                json!({})
            } else {
                json!({ "entryId": arg })
            };
            send_control_op(
                app,
                "sfork",
                Message::SessionFork(SessionOpPayload { params }),
                PendingControlOp::Notice("Forked session"),
            )
        }
        "/clone" => send_control_op(
            app,
            "sclone",
            Message::SessionClone(SessionOpPayload { params: json!({}) }),
            PendingControlOp::Notice("Cloned session"),
        ),
        "/compact" => {
            let custom_instructions = (!arg.is_empty()).then(|| arg.to_string());
            send_control_op(
                app,
                "compact",
                Message::TurnCompact(TurnCompactPayload {
                    custom_instructions,
                }),
                PendingControlOp::Notice("Context compacted"),
            )
        }
        "/name" => {
            if arg.is_empty() {
                let msg = match app.store.footer_snapshot.session_name.as_deref().filter(|s| !s.is_empty()) {
                    Some(name) => format!("Session name: {name}"),
                    None => "Session has no name. Usage: /name <session name>".to_string(),
                };
                app.store.push_notification(NotifyLevel::Info, msg);
                Vec::new()
            } else {
                let cmds = send_control_op(
                    app,
                    "sname",
                    Message::SessionSetName(SessionOpPayload {
                        params: json!({ "name": arg }),
                    }),
                    PendingControlOp::Notice("Session renamed"),
                );
                if cmds.is_empty() {
                    return Some(cmds);
                }
                app.store.set_session_name(Some(arg.to_string()));
                let mut out = vec![AppCommand::SetTitle(app.store.formatted_window_title())];
                out.extend(cmds);
                out
            }
        }
        "/copy" => copy_latest_assistant(app),
        "/share" => {
            send_control_op(
                app,
                "share",
                Message::SessionExportHtml(SessionOpPayload { params: json!({}) }),
                PendingControlOp::Export,
            )
        }
        "/bug" => {
            let info = format!(
                "metis {} (pi {})\nReport issues: https://github.com/rycen7822/metis-pi/issues",
                env!("CARGO_PKG_VERSION"),
                app.store.header.pi_version
            );
            app.store.push_notification(NotifyLevel::Info, info.clone());
            vec![AppCommand::CopyToClipboard(info)]
        }
        "/debug" => {
            let sid = app
                .store
                .doc
                .snapshot()
                .map(|s| s.session_id.as_str())
                .unwrap_or("none");
            let model = app
                .store
                .footer_snapshot
                .model_id
                .as_deref()
                .unwrap_or("none");
            let thinking = app
                .store
                .footer_snapshot
                .thinking_level
                .as_deref()
                .unwrap_or("off");
            let summary = format!(
                "metis {} (pi {})\nconn: {:?} · session: {}\nmodel: {} · thinking: {}\nentries: {} · cache: {} KiB · viewport: {}x{}",
                env!("CARGO_PKG_VERSION"),
                app.store.header.pi_version,
                app.store.connection,
                sid,
                model,
                thinking,
                app.store.doc.len(),
                app.store.doc.cached_bytes() / 1024,
                app.last_geometry.screen.width,
                app.last_geometry.screen.height,
            );
            let dump_note = match write_debug_dump(app, &summary) {
                Ok(path) => format!("{summary}\nSaved debug dump: {}", path.display()),
                Err(_) => summary,
            };
            app.store.push_notification(NotifyLevel::Info, dump_note);
            Vec::new()
        }
        "/export" => {
            let clean = strip_quotes(arg);
            let path = (!clean.is_empty()).then(|| clean.to_string());
            let is_jsonl = path.as_deref().is_some_and(|p| p.ends_with(".jsonl"));
            let params = path.map_or_else(|| json!({}), |p| json!({ "path": p }));
            let msg = if is_jsonl {
                Message::SessionExportJsonl(SessionOpPayload { params })
            } else {
                Message::SessionExportHtml(SessionOpPayload { params })
            };
            send_control_op(app, "export", msg, PendingControlOp::Export)
        }
        "/import" => {
            let clean = strip_quotes(arg);
            if clean.is_empty() {
                app.store
                    .push_notification(NotifyLevel::Warning, "Usage: /import <path.jsonl>");
                Vec::new()
            } else {
                send_control_op(
                    app,
                    "import",
                    Message::SessionImportJsonl(SessionOpPayload {
                        params: json!({ "path": clean, "confirm": true }),
                    }),
                    PendingControlOp::Notice("Session imported"),
                )
            }
        }
        "/arminsayshi" => {
            app.store
                .push_notification(NotifyLevel::Info, "Armin says hi! 👋");
            Vec::new()
        }
        "/dementedelves" => {
            app.store.push_notification(
                NotifyLevel::Info,
                "The demented elves are hard at work in the terminal mines.",
            );
            Vec::new()
        }
        _ => return None,
    };
    app.composer.clear_after_command();
    Some(cmds)
}

pub fn open_model_selector(app: &mut AppState) -> Vec<AppCommand> {
    open_model_selector_with_query(app, None)
}

pub fn open_model_selector_with_query(app: &mut AppState, prefill: Option<String>) -> Vec<AppCommand> {
    if reject_if_disconnected(app) {
        return Vec::new();
    }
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
            label: None,
            rank: 0,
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
    let mut selector = ModelSelector::new(initial);
    if let Some(q) = prefill.as_deref() {
        selector.set_query(q);
    }
    let sel_gen = app.modals.open_selector(ActiveSelector::Model(selector));
    send_control_op(
        app,
        "models",
        Message::ModelsList(SessionOpPayload { params: json!({}) }),
        PendingControlOp::ModelsList { sel_gen, prefill },
    )
}

fn strip_quotes(raw: &str) -> &str {
    let t = raw.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].trim()
    } else {
        t
    }
}

pub fn cycle_model(app: &mut AppState, direction: CycleDirection) -> Vec<AppCommand> {
    send_control_op(
        app,
        "mcycle",
        Message::ModelCycle(ModelCyclePayload { direction }),
        PendingControlOp::ModelCycle,
    )
}

pub fn cycle_thinking_level(app: &mut AppState) -> Vec<AppCommand> {
    send_control_op(
        app,
        "tcycle",
        Message::ThinkingCycle(SessionOpPayload { params: json!({}) }),
        PendingControlOp::ThinkingCycle,
    )
}

pub fn open_thinking_selector(app: &mut AppState) {
    if reject_if_disconnected(app) {
        return;
    }
    let current = app
        .store
        .footer_snapshot
        .thinking_level
        .as_deref()
        .unwrap_or("off");
    let _ = app
        .modals
        .open_selector(ActiveSelector::Thinking(ThinkingSelector::for_levels(
            &app.available_thinking_levels,
            current,
        )));
}

pub fn open_scoped_models(app: &mut AppState) -> Vec<AppCommand> {
    if reject_if_disconnected(app) {
        return Vec::new();
    }
    let sel_gen = app
        .modals
        .open_selector(ActiveSelector::ScopedModels(ScopedModelsSelector::new(Vec::new())));
    send_control_op(
        app,
        "scoped",
        Message::ScopedModelsGet(SessionOpPayload { params: json!({}) }),
        PendingControlOp::ScopedModelsGet(sel_gen),
    )
}

pub fn open_tree_selector(app: &mut AppState) -> Vec<AppCommand> {
    let fallback_nodes = build_local_tree_nodes(app);
    let initial_selected = fallback_nodes.len().saturating_sub(1);
    let mut selector = TreeSelector::new(fallback_nodes);
    selector.selected = initial_selected;
    let _ = app.modals.open_selector(ActiveSelector::Tree(selector));
    let Some(snapshot) = app.store.doc.snapshot().cloned() else {
        return Vec::new();
    };
    if app.store.connection.is_disconnected() {
        return Vec::new();
    }
    let req_id = app.next_req_id("tree");
    vec![AppCommand::control(
        Some(req_id),
        Message::TreeChildren(TreeChildrenRequestPayload {
            snapshot,
            parent_id: None,
            max_items: 256,
            cursor: None,
            window: Some(true),
        }),
    )]
}

pub(super) fn resume_scope_str(scope: ResumeScope) -> &'static str {
    match scope {
        ResumeScope::Local => "local",
        ResumeScope::Global => "global",
    }
}

fn cancel_pending_session_list(app: &mut AppState, reason: &str) -> Vec<AppCommand> {
    let stale_ids: Vec<String> = app
        .pending_ops
        .iter()
        .filter(|(_, op)| matches!(op, PendingControlOp::SessionList { .. }))
        .map(|(id, _)| id.clone())
        .collect();
    let mut cmds = Vec::with_capacity(stale_ids.len());
    for target_request_id in stale_ids {
        app.pending_ops.remove(&target_request_id);
        cmds.push(AppCommand::control(
            None,
            Message::OpCancel(OpCancelPayload {
                target_request_id,
                reason: Some(reason.to_string()),
            }),
        ));
    }
    cmds
}

fn request_resume_scope(app: &mut AppState, scope: ResumeScope, generation: u64) -> Vec<AppCommand> {
    let mut cmds = cancel_pending_session_list(app, "resume_scope_changed");
    cmds.extend(send_control_op(
        app,
        "slist",
        Message::SessionList(SessionOpPayload {
            params: json!({ "scope": resume_scope_str(scope) }),
        }),
        PendingControlOp::SessionList { scope, generation },
    ));
    cmds
}

fn resume_session_params(
    sessions: &[metis_tui_widgets::ResumeSessionItem],
    session_id: &str,
) -> Value {
    let mut params = json!({ "sessionId": session_id });
    if let Some(path) = sessions
        .iter()
        .find(|s| s.session_id == session_id)
        .map(|s| s.path.as_str())
        .filter(|p| !p.is_empty())
    {
        params["sessionPath"] = json!(path);
    }
    params
}

fn dispatch_resume_switch(
    app: &mut AppState,
    sessions: &[metis_tui_widgets::ResumeSessionItem],
    session_id: &str,
) -> Vec<AppCommand> {
    let mut cmds = cancel_pending_session_list(app, "resume_selected");
    cmds.extend(send_control_op(
        app,
        "sswitch",
        Message::SessionSwitch(SessionOpPayload {
            params: resume_session_params(sessions, session_id),
        }),
        PendingControlOp::Notice("Switched session"),
    ));
    cmds
}

pub fn open_resume_selector(app: &mut AppState) -> Vec<AppCommand> {
    if reject_if_disconnected(app) {
        return Vec::new();
    }
    let mut selector = ResumeSelector::new(Vec::new()).with_capabilities(false, false);
    selector.loading = true;
    let generation = selector.list_gen;
    let _ = app.modals.open_selector(ActiveSelector::Resume(selector));
    request_resume_scope(app, ResumeScope::Local, generation)
}

pub fn open_settings_selector(app: &mut AppState) -> Vec<AppCommand> {
    let items = build_local_settings(app);
    let sel_gen = app.modals.open_selector(ActiveSelector::Settings(SettingsSelector::new(items)));
    if app.store.connection.is_disconnected() {
        return Vec::new();
    }
    send_control_op(
        app,
        "settings",
        Message::SettingsGet(SessionOpPayload { params: json!({}) }),
        PendingControlOp::SettingsGet(sel_gen),
    )
}

pub(crate) fn request_startup_settings_sync(app: &mut AppState) -> Vec<AppCommand> {
    send_control_op(
        app,
        "set",
        Message::SettingsGet(SessionOpPayload { params: json!({}) }),
        PendingControlOp::StartupSettingsSync,
    )
}

pub fn open_login_flow(app: &mut AppState, provider_arg: &str) -> Vec<AppCommand> {
    if reject_if_disconnected(app) {
        return Vec::new();
    }
    if !provider_arg.is_empty() {
        let provider = provider_arg.to_string();
        let _ = app
            .modals
            .open_selector(ActiveSelector::AuthLogin(AuthLoginModal::progress(
                provider.clone(),
                "",
                format!("Starting login for {provider}..."),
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
    let sel_gen = app.modals.open_selector(ActiveSelector::AuthLogin(AuthLoginModal::progress(
        "auth",
        "",
        "Loading login providers...",
    )));
    send_control_op(
        app,
        "providers",
        Message::AuthListProviders(SessionOpPayload { params: json!({}) }),
        PendingControlOp::AuthListProviders(sel_gen),
    )
}

pub fn open_logout_flow(app: &mut AppState, provider_arg: &str) -> Vec<AppCommand> {
    if reject_if_disconnected(app) {
        return Vec::new();
    }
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
    let sel_gen = app.modals.open_selector(ActiveSelector::Logout(LogoutSelector::new(Vec::new())));
    send_control_op(
        app,
        "creds",
        Message::AuthListCredentials(SessionOpPayload { params: json!({}) }),
        PendingControlOp::AuthListCredentials(sel_gen),
    )
}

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

pub(crate) fn format_session_stats_markdown(
    data: &SessionStatsData,
    session_file: Option<&str>,
    session_id: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    if let Some(name) = data.session_name.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("- **Name:** {name}"));
    }
    if let Some(file) = session_file.filter(|s| !s.is_empty()) {
        lines.push(format!("- **File:** `{file}`"));
    }
    if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
        lines.push(format!("- **ID:** `{sid}`"));
    }
    if let Some(model) = data.model_id.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("- **Model:** `{model}`"));
    }
    lines.push(format!(
        "- **Activity:** {} turns · {} messages · {} tool calls",
        data.turns, data.messages, data.tool_calls
    ));
    lines.push(format!(
        "- **Tokens:** ↑{} input · ↓{} output",
        metis_tui_widgets::format_tokens_compact(data.input_tokens),
        metis_tui_widgets::format_tokens_compact(data.output_tokens),
    ));
    lines.push(format!(
        "- **Cache:** {} read · {} write · hit {}",
        metis_tui_widgets::format_tokens_compact(data.cache_read_tokens),
        metis_tui_widgets::format_tokens_compact(data.cache_write_tokens),
        data.cache_hit_pct
            .and_then(metis_tui_widgets::format_pct)
            .unwrap_or_else(|| "—".to_string()),
    ));
    lines.push(format!("- **Cost:** ${:.4}", data.total_cost_usd));
    if !data.by_model.is_empty() {
        lines.push(String::new());
        lines.push("**Per-Model Usage**".to_string());
        for m in &data.by_model {
            lines.push(format!(
                "- `{}` — ↑{} ↓{} · ${:.4}",
                m.model,
                metis_tui_widgets::format_tokens_compact(m.input_tokens),
                metis_tui_widgets::format_tokens_compact(m.output_tokens),
                m.cost_usd,
            ));
        }
    }
    if !data.cache_waste.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "**Cache Re-billed** ({} tokens)",
            metis_tui_widgets::format_tokens_compact(data.total_wasted_tokens())
        ));
        for w in &data.cache_waste {
            lines.push(format!(
                "- {} — {} tokens ({}x)",
                w.reason,
                metis_tui_widgets::format_tokens_compact(w.wasted_tokens),
                w.occurrences,
            ));
        }
    }
    lines.join("\n")
}

fn format_hotkeys_markdown(entries: &[HotkeyEntry]) -> String {
    let mut categories: Vec<&str> = Vec::new();
    for entry in entries {
        if !categories.contains(&entry.category.as_str()) {
            categories.push(entry.category.as_str());
        }
    }
    let mut out = Vec::new();
    for cat in categories {
        if !out.is_empty() {
            out.push(String::new());
        }
        out.push(format!("**{cat}**"));
        out.push("| Key | Action |".to_string());
        out.push("|---|---|".to_string());
        for entry in entries.iter().filter(|e| e.category == cat) {
            out.push(format!("| `{}` | {} |", entry.shortcut, entry.description));
        }
    }
    out.join("\n")
}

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
        by_model: Vec::new(),
        cache_waste: Vec::new(),
    };
    let sid = app.store.doc.snapshot().map(|s| s.session_id.clone());
    let entry_id = format!("local-{}", app.next_req_id("sinfo"));
    app.store.record_local_info(
        entry_id.clone(),
        "Session Info",
        format_session_stats_markdown(&initial, None, sid.as_deref()),
    );
    if app.store.connection.is_disconnected() {
        return Vec::new();
    }
    send_control_op(
        app,
        "stats",
        Message::SessionStats(SessionOpPayload { params: json!({}) }),
        PendingControlOp::SessionStats { entry_id },
    )
}

pub fn open_changelog(app: &mut AppState) {
    let lines = find_changelog_lines(&app.cwd_path).unwrap_or_else(|| {
        vec![
            "No CHANGELOG.md found near workspace.".to_string(),
            format!("metis-tui v{}", env!("CARGO_PKG_VERSION")),
        ]
    });
    let entry_id = format!("local-{}", app.next_req_id("changelog"));
    app.store
        .record_local_info(entry_id, "Changelog", lines.join("\n"));
}

pub fn copy_latest_assistant(app: &mut AppState) -> Vec<AppCommand> {
    if let Some(text) = app.store.doc.latest_assistant_text() {
        let chars = text.chars().count();
        app.store.push_notification(
            NotifyLevel::Info,
            format!("Copied latest assistant message ({chars} chars)"),
        );
        return vec![AppCommand::CopyToClipboard(text)];
    }
    app.store
        .push_notification(NotifyLevel::Warning, "No agent messages to copy yet.");
    Vec::new()
}

pub fn copy_selection_or_latest_assistant(app: &mut AppState) -> Vec<AppCommand> {
    if !app.copy_on_select
        && app.selection.has_selection()
        && let Some(text) = app.extract_transcript_selection()
    {
        let chars = text.chars().count();
        app.store
            .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
        return vec![AppCommand::CopyToClipboard(text)];
    }
    copy_latest_assistant(app)
}

pub fn open_search_overlay(app: &mut AppState) {
    ensure_searchable_rows_rendered(app);
    let mut overlay = app.modals.search.take().unwrap_or_default();
    overlay.update_matches_iter(app.store.doc.iter_rendered_rows());
    app.modals.search = Some(overlay);
}

pub fn run_bash_command(
    app: &mut AppState,
    raw_text: &str,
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
    if app.active_bash_entry_id.is_some() {
        app.store.push_notification(
            NotifyLevel::Warning,
            "A bash command is already running (press Esc to abort)",
        );
        return Vec::new();
    }
    if !crate::panels::fits_control_ipc_frame(
        Some("bash-0".to_string()),
        Message::Bash(BashPayload {
            command: command.clone(),
            exclude_from_context,
        }),
    ) {
        app.store.push_notification(
            NotifyLevel::Error,
            "Bash command exceeds the 1 MiB IPC frame limit",
        );
        return Vec::new();
    }
    app.composer.reset_after_submit(raw_text);
    let req_id = app.next_req_id("bash");
    let entry_id = format!("bash-{req_id}");
    app.store
        .doc
        .push_bash_entry(entry_id.clone(), command.clone(), exclude_from_context);
    app.store.doc.jump_to_bottom();
    app.active_bash_entry_id = Some(entry_id.clone());
    app.pending_ops
        .insert(req_id.clone(), PendingControlOp::Bash { entry_id });
    vec![AppCommand::control(
        Some(req_id),
        Message::Bash(BashPayload {
            command,
            exclude_from_context,
        }),
    )]
}

pub fn handle_selector_key_seq(
    app: &mut AppState,
    seq: &str,
    ctx: metis_tui_tty::keys::KeyContext,
) -> Vec<AppCommand> {
    if let Some(mapped) = remap_selector_key(app, seq, ctx) {
        return handle_selector_key(app, mapped);
    }
    crate::input_bridge::tty_seq_to_widget_key(seq, ctx)
        .map_or_else(Vec::new, |wk| handle_selector_key(app, wk))
}

fn match_remapped_bindings(
    kb: &crate::keybindings::KeybindingsConfig,
    seq: &str,
    ctx: metis_tui_tty::keys::KeyContext,
    bindings: &[(&str, KeyEvent)],
) -> Option<KeyEvent> {
    bindings
        .iter()
        .find(|(action, _)| kb.is_overridden_or_non_default(action) && kb.matches(action, seq, ctx))
        .map(|(_, ev)| *ev)
}

fn remap_selector_key(
    app: &AppState,
    seq: &str,
    ctx: metis_tui_tty::keys::KeyContext,
) -> Option<KeyEvent> {
    use metis_tui_widgets::KeyModifiers;
    const SHIFT: KeyModifiers = KeyModifiers { ctrl: false, shift: true, alt: false };
    const CTRL_SHIFT: KeyModifiers = KeyModifiers { ctrl: true, shift: true, alt: false };

    let kb = &app.keybindings;
    if let Some(selector) = &app.modals.selector {
        let specific: &[(&str, KeyEvent)] = match selector {
            ActiveSelector::Thinking(_) => &[("app.thinking.save", KeyEvent::ctrl('s'))],
            ActiveSelector::ScopedModels(_) => &[
                ("app.models.save", KeyEvent::ctrl('s')),
                ("app.models.enableAll", KeyEvent::ctrl('a')),
                ("app.models.clearAll", KeyEvent::ctrl('x')),
                ("app.models.toggleProvider", KeyEvent::ctrl('p')),
                ("app.models.reorderUp", KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)),
                ("app.models.reorderDown", KeyEvent::new(KeyCode::Down, KeyModifiers::ALT)),
            ],
            ActiveSelector::Tree(_) => &[
                ("app.tree.foldOrUp", KeyEvent::new(KeyCode::Left, KeyModifiers::CTRL)),
                ("app.tree.unfoldOrDown", KeyEvent::new(KeyCode::Right, KeyModifiers::CTRL)),
                ("app.tree.filter.default", KeyEvent::ctrl('d')),
                ("app.tree.filter.noTools", KeyEvent::ctrl('t')),
                ("app.tree.filter.userOnly", KeyEvent::ctrl('u')),
                ("app.tree.filter.labeledOnly", KeyEvent::ctrl('l')),
                ("app.tree.filter.all", KeyEvent::ctrl('a')),
                ("app.tree.filter.cycleForward", KeyEvent::ctrl('o')),
                ("app.tree.editLabel", KeyEvent::new(KeyCode::Char('L'), SHIFT)),
                ("app.tree.toggleLabelTimestamp", KeyEvent::new(KeyCode::Char('T'), SHIFT)),
                ("app.message.copy", KeyEvent::ctrl('x')),
                ("app.tree.filter.cycleBackward", KeyEvent::new(KeyCode::Char('o'), CTRL_SHIFT)),
            ],
            ActiveSelector::Resume(_) => &[
                ("app.session.togglePath", KeyEvent::ctrl('p')),
                ("app.session.toggleSort", KeyEvent::ctrl('s')),
                ("app.session.toggleNamedFilter", KeyEvent::ctrl('n')),
                ("app.session.rename", KeyEvent::ctrl('r')),
                ("app.session.deleteNoninvasive", KeyEvent::new(KeyCode::Backspace, KeyModifiers::CTRL)),
                ("app.session.delete", KeyEvent::ctrl('d')),
            ],
            _ => &[],
        };
        if let Some(ev) = match_remapped_bindings(kb, seq, ctx, specific) {
            return Some(ev);
        }
    }
    match_remapped_bindings(
        kb,
        seq,
        ctx,
        &[
            ("tui.select.up", KeyEvent::named(KeyCode::Up)),
            ("tui.select.down", KeyEvent::named(KeyCode::Down)),
            ("tui.select.pageUp", KeyEvent::named(KeyCode::PageUp)),
            ("tui.select.pageDown", KeyEvent::named(KeyCode::PageDown)),
            ("tui.select.confirm", KeyEvent::named(KeyCode::Enter)),
            ("tui.select.cancel", KeyEvent::named(KeyCode::Esc)),
        ],
    )
}

fn apply_model_outcome(
    app: &mut AppState,
    outcome: SelectorOutcome<ModelSelectorAction>,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match outcome {
        SelectorOutcome::Closed => *keep = false,
        SelectorOutcome::Action(ModelSelectorAction::Select {
            provider,
            model_id,
            persist,
        }) => {
            *keep = false;
            cmds.extend(apply_model_selection(app, provider, model_id, persist));
        }
        SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
    }
}

fn apply_thinking_outcome(
    app: &mut AppState,
    outcome: SelectorOutcome<ThinkingSelectorAction>,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match outcome {
        SelectorOutcome::Closed => *keep = false,
        SelectorOutcome::Action(ThinkingSelectorAction::Select { level, persist }) => {
            *keep = false;
            cmds.extend(send_thinking_set(app, level, persist));
        }
        SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
    }
}

fn apply_scoped_models_outcome(
    app: &mut AppState,
    outcome: SelectorOutcome<ScopedModelsAction>,
    close_on_save: bool,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match outcome {
        SelectorOutcome::Closed => *keep = false,
        SelectorOutcome::Action(ScopedModelsAction::Save { models }) => {
            if close_on_save {
                *keep = false;
            }
            cmds.extend(send_control_op(
                app,
                "scopedset",
                Message::ScopedModelsSet(ScopedModelsSetPayload { models }),
                PendingControlOp::ScopedModelsSet,
            ));
        }
        SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
    }
}

fn submit_auth_login_reply(
    app: &mut AppState,
    modal: &mut AuthLoginModal,
    provider: String,
    login_id: String,
    value: String,
    progress_msg: impl Into<String>,
) -> Vec<AppCommand> {
    *modal = AuthLoginModal::progress(provider.clone(), login_id.clone(), progress_msg);
    send_control_op(
        app,
        "lreply",
        Message::AuthLoginReply(AuthLoginReplyPayload {
            login_id: login_id.clone(),
            value: Some(value),
            cancelled: false,
        }),
        PendingControlOp::AuthLoginReply {
            provider,
            login_id: Some(login_id),
        },
    )
}

pub fn handle_selector_key(app: &mut AppState, key: KeyEvent) -> Vec<AppCommand> {
    let Some(mut selector) = app.modals.selector.take() else {
        return Vec::new();
    };
    let mut keep = true;
    let mut cmds = Vec::new();

    match &mut selector {
        ActiveSelector::Model(m) => apply_model_outcome(app, m.handle_key(key), &mut keep, &mut cmds),
        ActiveSelector::Thinking(t) => apply_thinking_outcome(app, t.handle_key(key), &mut keep, &mut cmds),
        ActiveSelector::ScopedModels(s) => {
            apply_scoped_models_outcome(app, s.handle_key(key), false, &mut keep, &mut cmds);
        }
        ActiveSelector::Tree(t) => match t.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(TreeSelectorAction::Navigate {
                entry_id,
                summarize,
                custom_instructions,
            }) => {
                keep = false;
                let mut params = json!({ "targetId": entry_id, "summarize": summarize });
                if let Some(instr) = custom_instructions
                    && let Some(obj) = params.as_object_mut()
                {
                    obj.insert("customInstructions".into(), json!(instr));
                }
                cmds.extend(send_control_op(
                    app,
                    "tnav",
                    Message::SessionNavigateTree(SessionOpPayload { params }),
                    PendingControlOp::TreeNavigate,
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
            SelectorOutcome::Action(TreeSelectorAction::CopyText(text)) => {
                app.store
                    .push_notification(NotifyLevel::Info, format!("Copied {} chars", text.chars().count()));
                cmds.push(AppCommand::CopyToClipboard(text));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Resume(r) => match r.handle_key(key) {
            SelectorOutcome::Closed => {
                keep = false;
                cmds.extend(cancel_pending_session_list(app, "resume_closed"));
            }
            SelectorOutcome::Action(ResumeSelectorAction::ScopeChanged(scope)) => {
                r.list_gen = r.list_gen.saturating_add(1);
                let already_loaded = match scope {
                    ResumeScope::Local => r.local_loaded,
                    ResumeScope::Global => r.global_loaded,
                };
                if already_loaded {
                    r.loading = false;
                    cmds.extend(cancel_pending_session_list(app, "resume_scope_changed"));
                } else {
                    r.loading = true;
                    cmds.extend(request_resume_scope(app, scope, r.list_gen));
                }
            }
            SelectorOutcome::Action(ResumeSelectorAction::Resume { session_id }) => {
                keep = false;
                cmds.extend(dispatch_resume_switch(app, &r.sessions, &session_id));
            }
            SelectorOutcome::Action(ResumeSelectorAction::Rename { session_id, name }) => {
                if name.trim().is_empty() {
                    app.store
                        .push_notification(NotifyLevel::Warning, "Session name cannot be empty");
                } else {
                    let mut params = resume_session_params(&r.sessions, &session_id);
                    params["name"] = json!(name);
                    if let Some(item) = r.sessions.iter_mut().find(|s| s.session_id == session_id) {
                        item.name = Some(name.clone());
                    }
                    cmds.extend(send_control_op(
                        app,
                        "srename",
                        Message::SessionRename(SessionOpPayload { params }),
                        PendingControlOp::Notice("Renamed session"),
                    ));
                }
            }
            SelectorOutcome::Action(ResumeSelectorAction::Delete { session_id }) => {
                let params = resume_session_params(&r.sessions, &session_id);
                r.sessions.retain(|s| s.session_id != session_id);
                cmds.extend(send_control_op(
                    app,
                    "sdel",
                    Message::SessionDelete(SessionOpPayload { params }),
                    PendingControlOp::Notice("Deleted session"),
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::Settings(s) => match s.handle_key(key) {
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Action(SettingsAction::Update { id, value }) => {
                cmds.extend(apply_local_setting(app, &id, &value));
                if !app.store.connection.is_disconnected() {
                    cmds.extend(send_control_op(
                        app,
                        "setupdate",
                        Message::SettingsUpdate(SettingsUpdatePayload {
                            patch: json!({ id: value }),
                        }),
                        PendingControlOp::Notice("Setting updated"),
                    ));
                }
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveSelector::AuthLogin(a) => {
            let active_login_id = a.login_id().map(ToString::to_string);
            match a.handle_key(key) {
                SelectorOutcome::Closed => keep = false,
                SelectorOutcome::Action(AuthLoginAction::Cancel { login_id }) => {
                    keep = false;
                    if let Some(lid) = login_id {
                        app.pending_ops.remove(&format!("auth-done:{lid}"));
                        cmds.push(AppCommand::control(
                            None,
                            Message::AuthLoginCancel(AuthLoginCancelPayload { login_id: lid }),
                        ));
                    }
                }
                SelectorOutcome::Action(AuthLoginAction::SelectProvider { provider }) => {
                    *a = AuthLoginModal::progress(
                        provider.clone(),
                        "",
                        format!("Starting login for {provider}..."),
                    );
                    cmds.extend(send_control_op(
                        app,
                        "login",
                        Message::AuthLoginBegin(AuthProviderPayload {
                            provider: provider.clone(),
                        }),
                        PendingControlOp::AuthLoginBegin { provider },
                    ));
                }
                SelectorOutcome::Action(AuthLoginAction::SubmitApiKey { provider, api_key }) => {
                    if let Some(login_id) = active_login_id {
                        let msg = format!("Saving credentials for {provider}...");
                        cmds.extend(submit_auth_login_reply(app, a, provider, login_id, api_key, msg));
                    } else {
                        app.store.push_notification(
                            NotifyLevel::Error,
                            "No active login transaction — run /login <provider>",
                        );
                    }
                }
                SelectorOutcome::Action(AuthLoginAction::CopyUrl(url)) => {
                    cmds.push(AppCommand::CopyToClipboard(url));
                    app.store.push_notification(NotifyLevel::Info, "Authorization URL copied to clipboard");
                }
                SelectorOutcome::Action(AuthLoginAction::CopySelection(text)) => {
                    cmds.extend(app.copy_with_toast(text));
                }
                SelectorOutcome::Action(AuthLoginAction::SubmitOAuthCode { login_id, code }) => {
                    let provider = match &a.phase {
                        metis_tui_widgets::AuthLoginPhase::OAuth { provider, .. } => provider.clone(),
                        _ => "oauth".to_string(),
                    };
                    cmds.extend(submit_auth_login_reply(
                        app,
                        a,
                        provider,
                        login_id,
                        code,
                        "Verifying authorization code...",
                    ));
                }
                SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
            }
        }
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
        ActiveSelector::Trust { cwd, selected, .. } => {
            let mut apply_choice: Option<(String, bool, bool)> = None;
            if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
                keep = false;
            } else if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) && key.modifiers.is_empty() {
                *selected = (*selected + 2) % 3;
            } else if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) && key.modifiers.is_empty() {
                *selected = (*selected + 1) % 3;
            } else if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                let (trusted, remember) = match *selected {
                    0 => (true, true),
                    1 => (true, false),
                    _ => (false, true),
                };
                apply_choice = Some((cwd.clone(), trusted, remember));
                keep = false;
            }
            if let Some((target_cwd, trusted, remember)) = apply_choice {
                app.modals.selector = None;
                return send_control_op(
                    app,
                    "trust",
                    Message::TrustSet(TrustSetPayload {
                        cwd: target_cwd,
                        trusted,
                        remember,
                    }),
                    PendingControlOp::TrustSet,
                );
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
    } else {
        app.modals.close_selector();
    }
    cmds
}

pub fn select_auth_provider_by_index(app: &mut AppState, idx: usize) -> Vec<AppCommand> {
    let provider = match &mut app.modals.selector {
        Some(ActiveSelector::AuthLogin(a)) => match &mut a.phase {
            metis_tui_widgets::AuthLoginPhase::PickProvider { providers, selected } => {
                let Some(choice) = providers.get(idx) else {
                    return Vec::new();
                };
                *selected = idx;
                let id = choice.id.clone();
                *a = AuthLoginModal::progress(id.clone(), "", format!("Starting login for {id}..."));
                id
            }
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    send_control_op(
        app,
        "login",
        Message::AuthLoginBegin(AuthProviderPayload {
            provider: provider.clone(),
        }),
        PendingControlOp::AuthLoginBegin { provider },
    )
}

pub fn handle_selector_mouse(app: &mut AppState, event: MouseEvent) -> Vec<AppCommand> {
    let Some(mut selector) = app.modals.selector.take() else {
        return Vec::new();
    };
    let mut keep = true;
    let mut cmds = Vec::new();

    match &mut selector {
        ActiveSelector::Model(m) => apply_model_outcome(app, m.handle_mouse(event), &mut keep, &mut cmds),
        ActiveSelector::Thinking(t) => apply_thinking_outcome(app, t.handle_mouse(event), &mut keep, &mut cmds),
        ActiveSelector::ScopedModels(s) => {
            apply_scoped_models_outcome(app, s.handle_mouse(event), true, &mut keep, &mut cmds);
        }
        ActiveSelector::Tree(t) => {
            if t.is_browsing() {
                let max_idx = t.visible_indices().len().saturating_sub(1);
                match event.kind {
                    metis_tui_widgets::MouseKind::WheelUp => t.selected = t.selected.saturating_sub(3),
                    metis_tui_widgets::MouseKind::WheelDown => {
                        t.selected = (t.selected + 3).min(max_idx);
                    }
                    _ => {}
                }
            }
        }
        ActiveSelector::Resume(r) => match r.handle_mouse(event) {
            SelectorOutcome::Closed => {
                keep = false;
                cmds.extend(cancel_pending_session_list(app, "resume_closed"));
            }
            SelectorOutcome::Action(ResumeSelectorAction::Resume { session_id }) => {
                keep = false;
                cmds.extend(dispatch_resume_switch(app, &r.sessions, &session_id));
            }
            _ => {}
        },
        ActiveSelector::Settings(s) => {
            let max_idx = s.filtered_len().saturating_sub(1);
            match event.kind {
                metis_tui_widgets::MouseKind::WheelUp => s.selected = s.selected.saturating_sub(1),
                metis_tui_widgets::MouseKind::WheelDown => {
                    s.selected = s.selected.saturating_add(1).min(max_idx);
                }
                _ => {}
            }
        }
        ActiveSelector::Hotkeys(h) => {
            let max_scroll = h.entries.len().saturating_sub(1);
            match event.kind {
                metis_tui_widgets::MouseKind::WheelUp => h.scroll = h.scroll.saturating_sub(3),
                metis_tui_widgets::MouseKind::WheelDown => {
                    h.scroll = h.scroll.saturating_add(3).min(max_scroll);
                }
                _ => {}
            }
        }
        ActiveSelector::Logout(l) => {
            let _ = l.handle_mouse(event);
        }
        ActiveSelector::Changelog { lines, scroll, .. } => match event.kind {
            metis_tui_widgets::MouseKind::WheelUp => *scroll = scroll.saturating_sub(3),
            metis_tui_widgets::MouseKind::WheelDown => {
                *scroll = (*scroll + 3).min(lines.len().saturating_sub(1));
            }
            _ => {}
        },
        _ => {}
    }

    if keep {
        app.modals.selector = Some(selector);
    } else {
        app.modals.close_selector();
    }
    cmds
}

pub fn handle_search_key(app: &mut AppState, key: KeyEvent) {
    let Some(mut overlay) = app.modals.search.take() else {
        return;
    };
    let view_h = usize::from(app.last_geometry.transcript.height.max(1));
    let is_nav = ((key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c'))
        || (key.code == KeyCode::Enter && key.modifiers.shift)
        || key.code == KeyCode::BackTab
        || (matches!(key.code, KeyCode::Enter | KeyCode::Up | KeyCode::Down)
            && key.modifiers.is_empty())
        || (key.modifiers.ctrl && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G')));
    if is_nav {
        match overlay.handle_key(key, &[]) {
            SelectorOutcome::Closed => {}
            SelectorOutcome::Action(SearchOverlayAction::JumpToRow { row, .. }) => {
                app.store.doc.jump_to_viewport_row(row, view_h);
                app.modals.search = Some(overlay);
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {
                app.modals.search = Some(overlay);
            }
        }
        return;
    }
    if overlay.query.handle_key(key) {
        ensure_searchable_rows_rendered(app);
        overlay.update_matches_iter(app.store.doc.iter_rendered_rows());
        if let Some(m) = overlay.matches.get(overlay.current_index) {
            app.store.doc.jump_to_viewport_row(m.row, view_h);
        }
    }
    app.modals.search = Some(overlay);
}

pub fn handle_search_paste(app: &mut AppState, text: &str) {
    if text.is_empty() {
        return;
    }
    ensure_searchable_rows_rendered(app);
    let Some(mut overlay) = app.modals.search.take() else {
        return;
    };
    let view_h = usize::from(app.last_geometry.transcript.height.max(1));
    if let SelectorOutcome::Action(SearchOverlayAction::JumpToRow { row, .. }) =
        overlay.handle_paste_iter(text, app.store.doc.iter_rendered_rows())
    {
        app.store.doc.jump_to_viewport_row(row, view_h);
    }
    app.modals.search = Some(overlay);
}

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

fn apply_model_selection(
    app: &mut AppState,
    provider: String,
    model_id: String,
    persist: bool,
) -> Vec<AppCommand> {
    let prev_provider = app.store.footer_snapshot.provider.clone();
    let prev_model_id = app.store.footer_snapshot.model_id.clone();
    let cmds = send_control_op(
        app,
        "mset",
        Message::ModelSet(ModelSetPayload {
            provider: provider.clone(),
            model_id: model_id.clone(),
            persist,
        }),
        PendingControlOp::ModelSet {
            prev_provider,
            prev_model_id,
        },
    );
    if !cmds.is_empty() {
        app.store
            .set_model_info(Some(provider), Some(model_id), None, false);
    }
    cmds
}

fn send_thinking_set(app: &mut AppState, level: String, persist: bool) -> Vec<AppCommand> {
    let prev_level = app.store.footer_snapshot.thinking_level.clone();
    let cmds = send_control_op(
        app,
        "tset",
        Message::ThinkingSet(ThinkingSetPayload {
            level: level.clone(),
            persist,
        }),
        PendingControlOp::ThinkingSet { prev_level },
    );
    if !cmds.is_empty() {
        app.store.set_thinking_level(Some(level));
    }
    cmds
}

fn reject_if_disconnected(app: &mut AppState) -> bool {
    if app.store.connection.is_disconnected() {
        app.store.push_notification(
            NotifyLevel::Error,
            "Backend disconnected — control commands unavailable in read-only mode",
        );
        return true;
    }
    false
}

pub(super) fn send_control_op(
    app: &mut AppState,
    prefix: &str,
    message: Message,
    op: PendingControlOp,
) -> Vec<AppCommand> {
    if reject_if_disconnected(app) {
        return Vec::new();
    }
    let req_id = app.next_req_id(prefix);
    app.pending_ops.insert(req_id.clone(), op);
    vec![AppCommand::control(Some(req_id), message)]
}

fn ensure_searchable_rows_rendered(app: &mut AppState) {
    if !app.store.doc.entries().is_empty() {
        let width = app.last_geometry.transcript.width.max(8);
        app.store.doc.ensure_all_entries_rendered(
            width,
            &app.theme,
            app.store.tools_expanded,
            app.store.thinking_mode,
        );
    }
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
                        .or_else(|| h.tool_card.as_ref().map(|t| t.card.tool_name.as_str()))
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

pub(super) fn build_local_settings(app: &AppState) -> Vec<SettingItem> {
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

pub(super) fn parse_thinking_display_mode(s: &str) -> ThinkingDisplayMode {
    match s {
        "peek" => ThinkingDisplayMode::Peek,
        "expanded" => ThinkingDisplayMode::Expanded,
        _ => ThinkingDisplayMode::Hidden,
    }
}

fn apply_local_setting(app: &mut AppState, id: &str, value: &Value) -> Vec<AppCommand> {
    match id {
        "ui.toolsExpanded" => {
            if let Some(b) = value.as_bool() {
                return app.set_tools_expanded(b);
            }
        }
        "ui.thinkingMode" => {
            if let Some(s) = value.as_str() {
                app.set_thinking_mode(parse_thinking_display_mode(s));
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
        "showImages" => {
            if let Some(b) = value.as_bool() {
                app.store.doc.set_show_images(b);
            }
        }
        "hideThinkingBlock" => {
            if let Some(b) = value.as_bool() {
                let mode = if b {
                    ThinkingDisplayMode::Hidden
                } else {
                    ThinkingDisplayMode::Expanded
                };
                app.set_thinking_mode(mode);
            }
        }
        "fullscreenCopyOnSelect" => {
            if let Some(b) = value.as_bool() {
                app.copy_on_select = b;
            }
        }
        "showHardwareCursor" => {
            if let Some(b) = value.as_bool() {
                app.show_hardware_cursor = b;
            }
        }
        "autocompleteMaxVisible" => {
            if let Some(n) = value.as_u64() {
                app.layout_cfg.autocomplete_max_visible = (n as usize).clamp(3, 20);
            }
        }
        "doubleEscapeAction" => {
            if let Some(s) = value.as_str() {
                app.double_escape_action = s.to_string();
            }
        }
        "theme" => {
            if let Some(s) = value.as_str() {
                app.reload_theme_by_name(s);
            }
        }
        _ => {}
    }
    Vec::new()
}

fn write_debug_dump(app: &AppState, summary: &str) -> std::io::Result<std::path::PathBuf> {
    let base_dir = metis_sys::resolve_agent_dir()
        .map(|d| d.join("debug"))
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&base_dir)?;
    let ts = crate::panels::now_epoch_ms();
    let path = base_dir.join(format!("metis-debug-{ts}.txt"));
    let mut out = String::new();
    out.push_str(summary);
    out.push_str("\n\n--- TRANSCRIPT TAIL ---\n");
    out.push_str(&app.store.doc.plain_transcript_dump(120));
    out.push_str("\n\n--- VISIBLE ROWS ---\n");
    for row in &app.last_transcript_rows {
        out.push_str(&row.plain_text());
        out.push('\n');
    }
    std::fs::write(&path, out)?;
    Ok(path)
}

fn default_hotkeys(kb: &crate::keybindings::KeybindingsConfig) -> Vec<HotkeyEntry> {
    let mut entries = vec![
        (
            "Navigation",
            format!(
                "{} / {}",
                kb.display_keys("tui.altScreen.previousPrompt"),
                kb.display_keys("tui.altScreen.nextPrompt")
            ),
            "Jump to previous / next user prompt (OSC 133)",
        ),
        (
            "Navigation",
            format!(
                "{} / {}",
                kb.display_keys("tui.altScreen.pageUp"),
                kb.display_keys("tui.altScreen.pageDown")
            ),
            "Scroll transcript one page",
        ),
        ("Navigation", kb.display_keys("tui.altScreen.search"), "Search transcript (whitespace-normalized)"),
        ("Navigation", "Esc Esc".to_string(), "Open session branch tree (/tree)"),
        ("Model", kb.display_keys("app.model.select"), "Open model selector (/model)"),
        (
            "Model",
            format!(
                "{} / {}",
                kb.display_keys("app.model.cycleForward"),
                kb.display_keys("app.model.cycleBackward")
            ),
            "Cycle scoped model forward / backward",
        ),
        ("Model", kb.display_keys("app.thinking.cycle"), "Cycle thinking level (/thinking)"),
        ("Display", kb.display_keys("app.tools.expand"), "Toggle expanded tool outputs & diffs"),
        ("Display", kb.display_keys("app.thinking.toggle"), "Toggle thinking blocks"),
        ("Composer", kb.display_keys("tui.input.newLine"), "Insert newline in composer"),
        ("Composer", kb.display_keys("app.message.followUp"), "Queue follow-up message while streaming"),
        ("Composer", kb.display_keys("app.message.dequeue"), "Restore queued messages to editor"),
        ("Composer", kb.display_keys("app.editor.external"), "Edit draft in external $EDITOR"),
        ("Composer", kb.display_keys("app.clipboard.pasteImage"), "Paste clipboard image or text"),
        ("Composer", kb.display_keys("app.message.copy"), "Copy active selection or latest assistant message"),
        (
            "Composer",
            format!(
                "{} / {} / {}",
                kb.display_keys("tui.editor.deleteWordBackward"),
                kb.display_keys("tui.editor.deleteToLineEnd"),
                kb.display_keys("tui.editor.deleteToLineStart")
            ),
            "Kill word / to line end / to line start",
        ),
        (
            "Composer",
            format!(
                "{} / {} / {}",
                kb.display_keys("tui.editor.yank"),
                kb.display_keys("tui.editor.yankPop"),
                kb.display_keys("tui.editor.undo")
            ),
            "Yank / yank-pop / undo",
        ),
        ("Metis", "Ctrl+]".to_string(), "Hide or reopen active Questionnaire modal"),
        ("Metis", "Alt+W / Alt+Q / Alt+E / Alt+R".to_string(), "Background shells: fold / prev / next / close"),
        ("Session", kb.display_keys("app.interrupt"), "Cancel modal, selection, autocomplete, or active run"),
        (
            "Session",
            format!("{} (twice)", kb.display_keys("app.clear")),
            "Clear draft (first) / exit Metis (second)",
        ),
        ("Session", kb.display_keys("app.exit"), "Exit when editor is empty"),
        ("Session", kb.display_keys("app.suspend"), "Suspend TUI to background shell"),
    ];
    for (action, desc) in [
        ("app.session.new", "Start a new session (/new)"),
        ("app.session.tree", "Open session tree (/tree)"),
        ("app.session.fork", "Fork current session (/fork)"),
        ("app.session.resume", "Resume a session (/resume)"),
    ] {
        if !kb.keys_for(action).is_empty() {
            entries.push(("Session", kb.display_keys(action), desc));
        }
    }
    entries
        .into_iter()
        .map(|(cat, key, desc)| HotkeyEntry {
            category: cat.to_string(),
            shortcut: key,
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
