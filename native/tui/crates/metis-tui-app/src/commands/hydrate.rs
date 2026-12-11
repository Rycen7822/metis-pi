use std::collections::HashMap;

use metis_tui_protocol::{
    Message, NotifyLevel, ResponsePayload, SessionOpPayload, TreeChildItem, TreeChildrenRequestPayload,
    TreeChildrenResultPayload,
};
use metis_tui_widgets::{
    AuthLoginModal, AuthProviderChoice, CredentialChoice, LogoutSelector, ModelChoice,
    ModelSelector, ResumeScope, ResumeSessionItem, ScopedModelEntry, ScopedModelsSelector,
    SettingItem, SettingKind, TreeNode, TreeSelector,
};
use serde_json::{Value, json};

use crate::app::{AppCommand, AppState};
use crate::json_util::{array_field, bool_field, f64_field, i32_field, str_field, u64_field};
use crate::modals::ActiveSelector;

use super::{PendingControlOp, build_local_settings, resume_scope_str, send_control_op};

pub fn handle_control_response(app: &mut AppState, response: ResponsePayload) -> Vec<AppCommand> {
    let op = app.pending_ops.remove(&response.request_id);
    if !response.ok {
        app.store.doc.fail_body_request(&response.request_id);
        app.restore_pending_prompt_on_error(&response.request_id);
        if let Some(PendingControlOp::AuthLoginReply {
            login_id: Some(lid),
            ..
        }) = &op
        {
            app.pending_ops.remove(&format!("auth-done:{lid}"));
        }
        let is_cancelled = response
            .error
            .as_ref()
            .is_some_and(|e| e.code.eq_ignore_ascii_case("CANCELLED"));
        if is_cancelled {
            return Vec::new();
        }
        let msg = response
            .error
            .map(|e| e.message)
            .unwrap_or_else(|| "Control operation failed".to_string());
        if matches!(
            op,
            Some(
                PendingControlOp::AuthListProviders(_)
                    | PendingControlOp::AuthLoginBegin { .. }
                    | PendingControlOp::AuthLoginReply { .. }
            )
        ) && matches!(app.modals.selector, Some(ActiveSelector::AuthLogin(_)))
        {
            app.modals.selector = None;
        }
        if let Some(PendingControlOp::Bash { entry_id }) = &op {
            app.store.doc.finish_bash_entry(entry_id, msg.clone(), Some(1), None);
            if app.active_bash_entry_id.as_deref() == Some(entry_id.as_str()) {
                app.active_bash_entry_id = None;
            }
        }
        if let Some(PendingControlOp::ModelSet {
            prev_provider,
            prev_model_id,
        }) = &op
        {
            app.store
                .set_model_info(prev_provider.clone(), prev_model_id.clone(), None, false);
        }
        if let Some(PendingControlOp::ThinkingSet { prev_level }) = &op {
            app.store.set_thinking_level(prev_level.clone());
        }
        if let Some(PendingControlOp::SessionList { generation, .. }) = &op
            && let Some(ActiveSelector::Resume(existing)) = &mut app.modals.selector
            && existing.list_gen == *generation
        {
            existing.loading = false;
        }
        app.store.push_notification(NotifyLevel::Error, msg);
        return Vec::new();
    }

    app.clear_pending_prompt(&response.request_id);

    let Some(op) = op else {
        return Vec::new();
    };
    let result = response.result.unwrap_or(Value::Null);
    let mut cmds = Vec::new();

    match op {
        PendingControlOp::ModelsList { sel_gen, prefill } => {
            if app.modals.selector_gen == sel_gen
                && let Some(ActiveSelector::Model(existing)) = &app.modals.selector
            {
                let typed = existing.query.text().to_string();
                let choices = parse_model_choices(&result, app.store.footer_snapshot.model_id.as_deref());
                let scoped_keys = parse_string_list(&result, &["scopedModels", "scoped_models"]);
                if !choices.is_empty() {
                    let mut selector = ModelSelector::with_scoped_keys(choices, scoped_keys);
                    let query = if !typed.is_empty() { Some(typed.as_str()) } else { prefill.as_deref() };
                    if let Some(q) = query {
                        selector.set_query(q);
                    }
                    app.modals.selector = Some(ActiveSelector::Model(selector));
                }
            }
        }
        PendingControlOp::ModelCycle | PendingControlOp::ModelSet { .. } => {
            apply_model_response(app, &result);
        }
        PendingControlOp::ThinkingCycle => {
            let supported = bool_field(&result, &["supported"]).unwrap_or(true);
            if let Some(lvl) = str_field(&result, &["level", "thinkingLevel", "thinking_level"]) {
                app.store.set_thinking_level(Some(lvl.clone()));
                app.store
                    .push_notification(NotifyLevel::Info, format!("Thinking level: {lvl}"));
            } else if !supported {
                app.store
                    .push_notification(NotifyLevel::Info, "Current model does not support thinking");
            }
        }
        PendingControlOp::ThinkingSet { .. } => {
            if let Some(lvl) = str_field(&result, &["level", "thinkingLevel", "thinking_level"]) {
                app.store.set_thinking_level(Some(lvl.clone()));
                app.store
                    .push_notification(NotifyLevel::Info, format!("Thinking level: {lvl}"));
            }
        }
        PendingControlOp::ScopedModelsGet(sel_gen) => {
            if app.modals.selector_gen == sel_gen
                && let Some(ActiveSelector::ScopedModels(existing)) = &app.modals.selector
            {
                let typed = existing.query.text().to_string();
                let entries = parse_scoped_models(&result);
                let mut selector = ScopedModelsSelector::new(entries);
                if !typed.is_empty() {
                    selector.set_query(&typed);
                }
                app.modals.selector = Some(ActiveSelector::ScopedModels(selector));
            }
        }
        PendingControlOp::ScopedModelsSet => {
            app.store
                .push_notification(NotifyLevel::Info, "Scoped models saved");
        }
        PendingControlOp::SessionList { scope, generation } => {
            let sessions = parse_resume_sessions(&result, &app.cwd_display);
            let rename_enabled = result
                .get("capabilities")
                .and_then(|c| bool_field(c, &["rename"]))
                .unwrap_or(false);
            let delete_enabled = result
                .get("capabilities")
                .and_then(|c| bool_field(c, &["delete"]))
                .unwrap_or(false);
            let current_session_path = str_field(&result, &["currentSessionPath", "current_session_path"]);
            if let Some(ActiveSelector::Resume(existing)) = &mut app.modals.selector {
                if existing.list_gen != generation {
                    return cmds;
                }
                existing.rename_enabled = rename_enabled;
                existing.delete_enabled = delete_enabled;
                existing.mutations_enabled = rename_enabled || delete_enabled;
                if current_session_path.is_some() {
                    existing.current_session_path = current_session_path;
                }
                existing.append_sessions(sessions);
                if bool_field(&result, &["hasMore", "has_more"]) == Some(true)
                    && let Some(cursor) = str_field(&result, &["nextCursor", "next_cursor"])
                {
                    cmds.extend(send_control_op(
                        app,
                        "slist",
                        Message::SessionList(SessionOpPayload {
                            params: json!({ "scope": resume_scope_str(scope), "cursor": cursor }),
                        }),
                        PendingControlOp::SessionList { scope, generation },
                    ));
                } else {
                    existing.loading = false;
                    match scope {
                        ResumeScope::Local => existing.local_loaded = true,
                        ResumeScope::Global => existing.global_loaded = true,
                    }
                }
            }
        }
        PendingControlOp::StartupSettingsSync => {
            apply_host_display_settings(app, &result);
        }
        PendingControlOp::SettingsGet(sel_gen) => {
            apply_host_display_settings(app, &result);
            if app.modals.selector_gen == sel_gen
                && matches!(app.modals.selector, Some(ActiveSelector::Settings(_)))
            {
                let mut items = build_local_settings(app);
                let mut local_ids = std::collections::HashSet::new();
                collect_setting_ids(&items, &mut local_ids);
                local_ids.insert("fullscreenScrollbar".to_string());
                items.extend(parse_host_settings(&result, &local_ids));
                if let Some(ActiveSelector::Settings(existing)) = &mut app.modals.selector {
                    existing.root = items;
                    existing.selected = existing.selected.min(existing.root.len().saturating_sub(1));
                }
            }
        }
        PendingControlOp::AuthListProviders(sel_gen) => {
            if app.modals.selector_gen != sel_gen
                || !matches!(app.modals.selector, Some(ActiveSelector::AuthLogin(_)))
            {
                return cmds;
            }
            let providers = parse_auth_providers(&result);
            if providers.is_empty() {
                app.modals.close_selector();
                app.store.push_notification(
                    NotifyLevel::Warning,
                    "No interactive login providers available — set an API key env var or run `pi /login`",
                );
            } else {
                app.modals.selector = Some(ActiveSelector::AuthLogin(
                    AuthLoginModal::pick_provider_choices(providers),
                ));
            }
        }
        PendingControlOp::AuthListCredentials(sel_gen) => {
            if app.modals.selector_gen == sel_gen
                && matches!(app.modals.selector, Some(ActiveSelector::Logout(_)))
            {
                let creds = parse_credentials(&result);
                app.modals.selector = Some(ActiveSelector::Logout(LogoutSelector::new(creds)));
            }
        }
        PendingControlOp::AuthLoginBegin { provider } => {
            cmds.extend(apply_auth_step_response(app, &provider, None, &result));
        }
        PendingControlOp::AuthLoginReply { provider, login_id } => {
            cmds.extend(apply_auth_step_response(app, &provider, login_id.as_deref(), &result));
        }
        PendingControlOp::TrustGet => {
            let trusted = bool_field(&result, &["trusted"]).unwrap_or(false);
            let cwd = str_field(&result, &["cwd"]).unwrap_or_else(|| app.cwd_display.clone());
            if let crate::store::ConnectionState::Ready { project_trusted, .. } = &mut app.store.connection {
                *project_trusted = trusted;
            }
            if app.modals.selector.is_none() {
                let _ = app.modals.open_selector(ActiveSelector::Trust {
                    cwd,
                    current_trusted: trusted,
                    selected: if trusted { 0 } else { 2 },
                });
            }
        }
        PendingControlOp::TrustSet => {
            let trusted = bool_field(&result, &["trusted"]).unwrap_or(false);
            if let crate::store::ConnectionState::Ready { project_trusted, .. } = &mut app.store.connection {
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
        PendingControlOp::SessionStats { entry_id } => {
            apply_session_stats_response(app, &entry_id, &result);
        }
        PendingControlOp::Bash { entry_id } => {
            let output = str_field(&result, &["output", "stdout", "text"]).unwrap_or_default();
            let exit_code = i32_field(&result, &["exitCode", "exit_code"]);
            let duration_ms = u64_field(&result, &["durationMs", "duration_ms"]);
            app.store
                .doc
                .finish_bash_entry(&entry_id, output, exit_code, duration_ms);
            if app.active_bash_entry_id.as_deref() == Some(entry_id.as_str()) {
                app.active_bash_entry_id = None;
            }
        }
        PendingControlOp::Export => {
            let msg = match str_field(&result, &["path", "outputPath", "file"]) {
                Some(path) => format!("Session exported to {path}"),
                None => "Session exported".to_string(),
            };
            app.store.push_notification(NotifyLevel::Info, msg);
        }
        PendingControlOp::TreeNavigate => {
            if bool_field(&result, &["cancelled"]) != Some(true) {
                if let Some(editor_text) = str_field(&result, &["editorText", "selectedText"])
                    && !editor_text.is_empty()
                {
                    app.composer.set_text(editor_text);
                }
                app.store
                    .push_notification(NotifyLevel::Info, "Navigated session tree");
            }
        }
        PendingControlOp::ClearQueue => {
            let mut restored: Vec<String> = Vec::new();
            for key in ["steering", "followUp"] {
                if let Some(arr) = array_field(&result, &[key]) {
                    for item in arr {
                        if let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) {
                            restored.push(s.to_string());
                        }
                    }
                }
            }
            if restored.is_empty() {
                restored.append(&mut app.store.pending_steering);
                restored.append(&mut app.store.pending_follow_up);
            } else {
                app.store.pending_steering.clear();
                app.store.pending_follow_up.clear();
            }
            if !restored.is_empty() {
                let count = restored.len();
                let existing = app.composer.expand_text().trim().to_string();
                let mut combined = restored.join("\n\n");
                if !existing.is_empty() {
                    combined.push_str("\n\n");
                    combined.push_str(&existing);
                }
                app.composer.set_text(combined);
                app.store.push_notification(
                    NotifyLevel::Info,
                    format!(
                        "Restored {count} queued message{} to editor",
                        if count == 1 { "" } else { "s" }
                    ),
                );
            }
        }
        PendingControlOp::ExtRender => {
            if let Some(obj) = result.get("rendered").and_then(Value::as_object) {
                let mut map: HashMap<String, Vec<String>> = HashMap::with_capacity(obj.len());
                for (id, val) in obj {
                    if let Some(arr) = val.as_array() {
                        let lines: Vec<String> = arr
                            .iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect();
                        if !lines.is_empty() {
                            map.insert(id.clone(), lines);
                        }
                    }
                }
                if !map.is_empty() {
                    app.store.doc.apply_custom_rendered_map(&map);
                    app.mark_full_dirty();
                }
            }
        }
        PendingControlOp::SessionReload => {
            app.keybindings.reload();
            if let Some(err) = app.keybindings.load_error().map(str::to_string)
                && !app.store.notifications.iter().any(|n| n.message == err)
            {
                app.store.push_notification(NotifyLevel::Warning, err);
            }
            if bool_field(&result, &["cancelled"]) != Some(true) {
                app.store.push_notification(NotifyLevel::Info, "Session reloaded");
            }
            cmds.extend(super::request_startup_settings_sync(app));
        }
        PendingControlOp::Notice(msg) => {
            if bool_field(&result, &["cancelled"]) != Some(true) {
                app.store.push_notification(NotifyLevel::Info, msg);
            }
        }
    }
    cmds
}

pub fn handle_tree_children(app: &mut AppState, result: TreeChildrenResultPayload) -> Vec<AppCommand> {
    if result.items.is_empty() {
        return Vec::new();
    }
    let Some(ActiveSelector::Tree(existing)) = &mut app.modals.selector else {
        return Vec::new();
    };
    const MAX_TREE_NODES: usize = 2048;
    let selected_id = existing
        .visible_indices()
        .get(existing.selected)
        .and_then(|&idx| existing.nodes.get(idx))
        .map(|n| n.entry_id.clone());

    if result.window_complete == Some(true) {
        apply_tree_window(existing, &result, selected_id.as_deref());
        return Vec::new();
    }

    let batch_parent_id = result.items.first().and_then(|i| i.parent_id.clone());

    let mut active_branch_ids: std::collections::HashSet<String> = existing
        .nodes
        .iter()
        .filter(|n| n.is_active_branch)
        .map(|n| n.entry_id.clone())
        .collect();
    if let Some(leaf_id) = result.snapshot.snapshot_leaf_id.as_ref() {
        active_branch_ids.insert(leaf_id.clone());
    }
    for n in &existing.nodes {
        if active_branch_ids.contains(&n.entry_id)
            && let Some(pid) = &n.parent_id
        {
            active_branch_ids.insert(pid.clone());
        }
    }

    let mut id_to_idx: std::collections::HashMap<String, usize> = existing
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.entry_id.clone(), i))
        .collect();

    let mut children_to_fetch = Vec::new();
    for item in &result.items {
        if item.child_count > 0 {
            children_to_fetch.push(item.entry_id.clone());
        }
        let parent_depth = item
            .parent_id
            .as_deref()
            .and_then(|pid| id_to_idx.get(pid).copied())
            .map(|pidx| existing.nodes[pidx].depth + 1);
        if let Some(&idx) = id_to_idx.get(&item.entry_id) {
            let node = &mut existing.nodes[idx];
            node.parent_id = item.parent_id.clone();
            if let Some(d) = parent_depth {
                node.depth = d;
            }
            node.entry_type = item.entry_type.clone();
            node.role = item.role.clone();
            node.timestamp = item.timestamp.clone();
            node.label = item.label.clone();
            if let Some(p) = &item.preview
                && !p.is_empty()
            {
                node.preview = p.clone();
            }
            node.has_children = item.child_count > 0;
            continue;
        }
        if existing.nodes.len() >= MAX_TREE_NODES {
            continue;
        }
        let insert_at = if let Some(pid) = item.parent_id.as_deref() {
            if let Some(&pidx) = id_to_idx.get(pid) {
                let pdepth = existing.nodes[pidx].depth;
                let mut pos = pidx + 1;
                while pos < existing.nodes.len() && existing.nodes[pos].depth > pdepth {
                    pos += 1;
                }
                Some((pos, pdepth + 1))
            } else {
                None
            }
        } else {
            Some((0, 0))
        };
        let (pos, depth) = insert_at.unwrap_or((existing.nodes.len(), 0));
        existing.nodes.insert(
            pos,
            tree_node_from_item(item, depth, active_branch_ids.contains(&item.entry_id)),
        );
        for v in id_to_idx.values_mut() {
            if *v >= pos {
                *v += 1;
            }
        }
        id_to_idx.insert(item.entry_id.clone(), pos);
    }

    if let Some(sel_id) = selected_id {
        let vis = existing.visible_indices();
        if let Some(vpos) = vis.iter().position(|&idx| existing.nodes[idx].entry_id == sel_id) {
            existing.selected = vpos;
        }
    }

    let node_count = existing.nodes.len();
    let mut cmds = Vec::new();
    if app.store.connection.is_disconnected() || node_count >= MAX_TREE_NODES {
        return cmds;
    }
    if result.has_more
        && let Some(cursor) = result.next_cursor
    {
        let req_id = app.next_req_id("tree");
        cmds.push(AppCommand::control(
            Some(req_id),
            Message::TreeChildren(TreeChildrenRequestPayload {
                snapshot: result.snapshot.clone(),
                parent_id: batch_parent_id,
                max_items: 200,
                cursor: Some(cursor),
                window: None,
            }),
        ));
    }
    for parent_id in children_to_fetch {
        if node_count + cmds.len() >= MAX_TREE_NODES {
            break;
        }
        let req_id = app.next_req_id("tree");
        cmds.push(AppCommand::control(
            Some(req_id),
            Message::TreeChildren(TreeChildrenRequestPayload {
                snapshot: result.snapshot.clone(),
                parent_id: Some(parent_id),
                max_items: 200,
                cursor: None,
                window: None,
            }),
        ));
    }
    cmds
}

fn tree_node_from_item(item: &TreeChildItem, depth: usize, is_active_branch: bool) -> TreeNode {
    TreeNode {
        entry_id: item.entry_id.clone(),
        parent_id: item.parent_id.clone(),
        depth,
        entry_type: item.entry_type.clone(),
        role: item.role.clone(),
        timestamp: item.timestamp.clone(),
        label: item.label.clone(),
        preview: item.preview.clone().unwrap_or_default(),
        is_active_branch,
        has_children: item.child_count > 0,
    }
}

fn apply_tree_window(
    existing: &mut TreeSelector,
    result: &TreeChildrenResultPayload,
    selected_id: Option<&str>,
) {
    let parent_by_id: std::collections::HashMap<&str, Option<&str>> = result
        .items
        .iter()
        .map(|item| (item.entry_id.as_str(), item.parent_id.as_deref()))
        .collect();
    let mut active_branch_ids = std::collections::HashSet::new();
    let mut cur = result.snapshot.snapshot_leaf_id.as_deref();
    while let Some(id) = cur {
        if !active_branch_ids.insert(id) {
            break;
        }
        cur = parent_by_id.get(id).copied().flatten();
    }

    let mut depth_by_id: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(result.items.len());
    existing.nodes = result
        .items
        .iter()
        .map(|item| {
            let depth = item
                .parent_id
                .as_deref()
                .and_then(|pid| depth_by_id.get(pid).copied())
                .map_or(0, |d| d + 1);
            depth_by_id.insert(item.entry_id.as_str(), depth);
            tree_node_from_item(item, depth, active_branch_ids.contains(item.entry_id.as_str()))
        })
        .collect();

    let vis = existing.visible_indices();
    let target_id = selected_id.or(result.snapshot.snapshot_leaf_id.as_deref());
    existing.selected = target_id
        .and_then(|tid| vis.iter().position(|&idx| existing.nodes[idx].entry_id == tid))
        .unwrap_or_else(|| vis.len().saturating_sub(1));
}

fn parse_string_list(v: &Value, keys: &[&str]) -> Vec<String> {
    let Some(items) = array_field(v, keys) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.as_str()
                .map(ToString::to_string)
                .or_else(|| str_field(item, &["id", "provider", "name"]))
        })
        .collect()
}

fn parse_auth_providers(v: &Value) -> Vec<AuthProviderChoice> {
    let Some(items) = array_field(v, &["providers", "items"]) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(id) = item.as_str() {
                return Some(AuthProviderChoice::from_id(id));
            }
            let id = str_field(item, &["id", "provider", "name"])?;
            let display_label = str_field(item, &["name"]).unwrap_or_else(|| id.clone());
            Some(AuthProviderChoice {
                id,
                display_label,
                login_label: str_field(item, &["loginLabel", "login_label"]),
                signed_in_label: str_field(item, &["signedInLabel", "signed_in_label"]),
            })
        })
        .collect()
}

fn parse_model_choices(v: &Value, current_model: Option<&str>) -> Vec<ModelChoice> {
    let Some(items) = array_field(v, &["models", "items"]) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let model_id = str_field(item, &["modelId", "model_id", "id"])?;
            let provider = str_field(item, &["provider"]).unwrap_or_else(|| "default".into());
            let display_name = str_field(item, &["displayName", "display_name", "name"])
                .unwrap_or_else(|| model_id.clone());
            let is_current = bool_field(item, &["isCurrent", "current"])
                .unwrap_or_else(|| current_model.is_some_and(|c| c == model_id));
            Some(ModelChoice {
                provider,
                model_id,
                display_name,
                label: str_field(item, &["label"]),
                rank: i32_field(item, &["rank"]).unwrap_or(0),
                context_window: u64_field(item, &["contextWindow", "context_window"]),
                input_cost_per_m: f64_field(item, &["inputCostPerM", "input_cost_per_m"]),
                output_cost_per_m: f64_field(item, &["outputCostPerM", "output_cost_per_m"]),
                is_subscription: bool_field(item, &["isSubscription", "is_subscription"]).unwrap_or(false),
                is_current,
            })
        })
        .collect()
}

fn apply_model_response(app: &mut AppState, v: &Value) {
    let obj = v.get("model").unwrap_or(v);
    let model_id = str_field(obj, &["modelId", "model_id", "id"]);
    let provider = str_field(obj, &["provider"]);
    let routed = str_field(obj, &["routedModelId", "routed_model_id"]);
    let is_sub = bool_field(obj, &["isSubscription", "is_subscription"]).unwrap_or(false);
    if let Some(ref mid) = model_id {
        app.store
            .set_model_info(provider, Some(mid.clone()), routed, is_sub);
        app.store
            .push_notification(NotifyLevel::Info, format!("Model: {mid}"));
    }
}

fn parse_scoped_models(v: &Value) -> Vec<ScopedModelEntry> {
    let Some(items) = array_field(v, &["models", "items"]) else {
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
                    label: None,
                    rank: 0,
                    enabled: true,
                });
            }
            let model_id = str_field(item, &["modelId", "model_id", "id"])?;
            let provider = str_field(item, &["provider"]).unwrap_or_else(|| "default".into());
            let enabled = bool_field(item, &["enabled"]).unwrap_or(true);
            Some(ScopedModelEntry {
                provider,
                model_id,
                label: str_field(item, &["label"]),
                rank: i32_field(item, &["rank"]).unwrap_or(0),
                enabled,
            })
        })
        .collect()
}

fn parse_resume_sessions(v: &Value, current_cwd: &str) -> Vec<ResumeSessionItem> {
    let Some(items) = array_field(v, &["sessions", "items"]) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let session_id = str_field(item, &["sessionId", "session_id", "id"])?;
            let cwd = str_field(item, &["cwd"]).unwrap_or_default();
            let is_local = bool_field(item, &["isLocal", "is_local"])
                .unwrap_or_else(|| cwd.is_empty() || cwd == current_cwd);
            Some(ResumeSessionItem {
                session_id: session_id.clone(),
                name: str_field(item, &["name", "title"]),
                cwd,
                path: str_field(item, &["path", "filePath"]).unwrap_or_default(),
                updated_at_ms: u64_field(item, &["updatedAtMs", "updated_at_ms", "updatedAt"]).unwrap_or(0),
                message_count: u64_field(item, &["messageCount", "message_count", "messages"]).unwrap_or(0) as u32,
                preview: str_field(item, &["preview", "firstMessage"]).unwrap_or(session_id),
                is_local,
                parent_session_path: str_field(item, &["parentSessionPath", "parent_session_path"]),
            })
        })
        .collect()
}

fn collect_setting_ids(items: &[SettingItem], out: &mut std::collections::HashSet<String>) {
    for item in items {
        out.insert(item.id.clone());
        if let SettingKind::Submenu(children) = &item.kind {
            collect_setting_ids(children, out);
        }
    }
}

fn parse_host_settings(v: &Value, skip_ids: &std::collections::HashSet<String>) -> Vec<SettingItem> {
    let Some(obj) = v.as_object() else {
        return Vec::new();
    };
    let theme_options: Vec<String> = v
        .get("availableThemes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|list| !list.is_empty())
        .unwrap_or_else(|| vec!["metis-pi".into(), "dark".into(), "light".into()]);
    let mut out = Vec::new();
    for (k, val) in obj {
        if skip_ids.contains(k.as_str()) {
            continue;
        }
        let kind = if let Some(b) = val.as_bool() {
            SettingKind::Bool(b)
        } else if let Some(i) = val.as_i64() {
            SettingKind::Int {
                value: i,
                min: 0,
                max: i.max(1000),
                step: 1,
            }
        } else if let Some(s) = val.as_str() {
            let mut options: Vec<String> = match k.as_str() {
                "doubleEscapeAction" => vec!["tree".into(), "fork".into(), "none".into()],
                "steeringMode" | "followUpMode" => vec!["one-at-a-time".into(), "all".into()],
                "theme" => theme_options.clone(),
                _ => vec![s.to_string()],
            };
            let index = if let Some(pos) = options.iter().position(|o| o == s) {
                pos
            } else {
                options.insert(0, s.to_string());
                0
            };
            SettingKind::Choice { options, index }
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
    let Some(items) = array_field(v, &["credentials", "items"]) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            Some(CredentialChoice {
                provider: str_field(item, &["provider", "id"])?,
                kind: str_field(item, &["kind", "type"]).unwrap_or_else(|| "api_key".into()),
                label: str_field(item, &["label", "account"]).unwrap_or_else(|| "configured".into()),
            })
        })
        .collect()
}

fn clear_auth_login_state(app: &mut AppState, login_id: Option<&str>) {
    if let Some(lid) = login_id {
        app.pending_ops.remove(&format!("auth-done:{lid}"));
    }
    if matches!(app.modals.selector, Some(ActiveSelector::AuthLogin(_))) {
        app.modals.selector = None;
    }
}

fn apply_auth_step_response(
    app: &mut AppState,
    provider: &str,
    fallback_login_id: Option<&str>,
    v: &Value,
) -> Vec<AppCommand> {
    let login_id = str_field(v, &["loginId", "login_id"]).or_else(|| fallback_login_id.map(ToString::to_string));
    if bool_field(v, &["cancelled"]) == Some(true) {
        clear_auth_login_state(app, login_id.as_deref());
        return Vec::new();
    }
    if bool_field(v, &["done"]) == Some(true) {
        clear_auth_login_state(app, login_id.as_deref());
        if let crate::store::ConnectionState::Ready {
            has_model,
            needs_login,
            ..
        } = &mut app.store.connection
        {
            *needs_login = false;
            if v.get("model").is_some() {
                *has_model = true;
            }
        }
        if v.get("model").is_some() {
            apply_model_response(app, v);
        }
        let status = str_field(v, &["status", "signedInLabel", "signed_in_label"])
            .unwrap_or_else(|| format!("Logged in to {provider}"));
        app.store.push_notification(NotifyLevel::Info, status);
        return Vec::new();
    }
    if let Some(modal) = parse_auth_login_modal(provider, v) {
        if !matches!(app.modals.selector, Some(ActiveSelector::AuthLogin(_))) {
            if let Some(lid) = modal.login_id() {
                app.pending_ops.remove(&format!("auth-done:{lid}"));
                return vec![AppCommand::control(
                    None,
                    Message::AuthLoginCancel(metis_tui_protocol::AuthLoginCancelPayload {
                        login_id: lid.to_string(),
                    }),
                )];
            }
            return Vec::new();
        }
        if let Some(lid) = modal.login_id() {
            app.pending_ops.insert(
                format!("auth-done:{lid}"),
                PendingControlOp::AuthLoginReply {
                    provider: provider.to_string(),
                    login_id: Some(lid.to_string()),
                },
            );
        }
        app.modals.selector = Some(ActiveSelector::AuthLogin(modal));
    } else {
        clear_auth_login_state(app, login_id.as_deref());
        app.store.push_notification(
            NotifyLevel::Error,
            format!("Login flow for {provider} did not return a valid session"),
        );
    }
    Vec::new()
}

fn parse_auth_login_modal(provider: &str, v: &Value) -> Option<AuthLoginModal> {
    let login_id = str_field(v, &["loginId", "login_id"])?;
    let mode = str_field(v, &["mode", "kind", "flow"]).unwrap_or_default();
    if mode.eq_ignore_ascii_case("oauth") || v.get("authUrl").is_some() || v.get("auth_url").is_some() {
        let auth_url = str_field(v, &["authUrl", "auth_url", "url"]).unwrap_or_default();
        let instructions = str_field(v, &["instructions", "message"])
            .unwrap_or_else(|| "Open the URL and paste the authorization code:".into());
        return Some(AuthLoginModal::oauth(provider, login_id, auth_url, instructions));
    }
    if mode.eq_ignore_ascii_case("device_code")
        || v.get("userCode").is_some()
        || v.get("user_code").is_some()
    {
        let user_code = str_field(v, &["userCode", "user_code"]).unwrap_or_default();
        let verification_url = str_field(v, &["verificationUrl", "verification_url", "url"]).unwrap_or_default();
        let status = str_field(v, &["status", "message"]).unwrap_or_else(|| "Waiting for authorization...".into());
        return Some(AuthLoginModal::device_code(
            provider,
            login_id,
            user_code,
            verification_url,
            status,
        ));
    }
    if mode.eq_ignore_ascii_case("progress") {
        let msg = str_field(v, &["message", "status"]).unwrap_or_else(|| "Authenticating...".into());
        return Some(AuthLoginModal::progress(provider, login_id, msg));
    }
    let prompt = str_field(v, &["prompt", "message"])
        .unwrap_or_else(|| format!("Enter API key for {provider}:"));
    Some(AuthLoginModal::api_key_with_login_id(provider, login_id, prompt))
}

fn apply_session_stats_response(app: &mut AppState, entry_id: &str, v: &Value) {
    let tokens_obj = v.get("tokens").filter(|t| t.is_object());
    let input = tokens_obj
        .and_then(|t| u64_field(t, &["input"]))
        .or_else(|| u64_field(v, &["inputTokens", "input_tokens"]))
        .unwrap_or(0);
    let output = tokens_obj
        .and_then(|t| u64_field(t, &["output"]))
        .or_else(|| u64_field(v, &["outputTokens", "output_tokens"]))
        .unwrap_or(0);
    let cache_read = tokens_obj
        .and_then(|t| u64_field(t, &["cacheRead", "cache_read"]))
        .or_else(|| u64_field(v, &["cacheReadTokens", "cache_read_tokens"]))
        .unwrap_or(0);
    let cache_write = tokens_obj
        .and_then(|t| u64_field(t, &["cacheWrite", "cache_write"]))
        .or_else(|| u64_field(v, &["cacheWriteTokens", "cache_write_tokens"]))
        .unwrap_or(0);
    let hit_pct = f64_field(v, &["cacheHitPct", "cache_hit_pct"]).or_else(|| {
        let denom = input.saturating_add(cache_read).saturating_add(cache_write);
        (cache_read > 0 && denom > 0).then(|| (cache_read as f64) * 100.0 / (denom as f64))
    });
    let cost = f64_field(v, &["cost", "totalCostUsd", "costUsd", "total_cost_usd"]);

    if let Some(ctx) = v.get("contextUsage").filter(|c| c.is_object()) {
        let used = u64_field(ctx, &["tokens", "usedTokens", "used"]);
        let window = u64_field(ctx, &["contextWindow", "context_window", "limit"]).unwrap_or(0);
        let pct = f64_field(ctx, &["percent"])
            .or_else(|| used.filter(|_| window > 0).map(|t| (t as f64) * 100.0 / (window as f64)));
        if window > 0 {
            app.store.set_context_usage(used, window, pct);
        }
    }

    app.store.footer_snapshot.session_input_tokens = input;
    app.store.footer_snapshot.session_output_tokens = output;
    if let Some(c) = cost {
        app.store.footer_snapshot.cost_usd = Some(c);
    }

    let mut data = metis_tui_widgets::SessionStatsData {
        session_name: app.store.footer_snapshot.session_name.clone(),
        model_id: app.store.footer_snapshot.model_id.clone(),
        turns: u64_field(v, &["turns", "turnCount", "userMessages", "assistantMessages"]).unwrap_or(0) as u32,
        messages: u64_field(v, &["messages", "messageCount", "totalMessages"]).unwrap_or(0) as u32,
        tool_calls: u64_field(v, &["toolCalls", "tool_calls"]).unwrap_or(0) as u32,
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        cache_hit_pct: hit_pct,
        total_cost_usd: cost.unwrap_or_else(|| app.store.footer_snapshot.cost_usd.unwrap_or(0.0)),
        by_model: Vec::new(),
        cache_waste: Vec::new(),
    };
    if let Some(arr) = array_field(v, &["byModel", "by_model"]) {
        data.by_model = arr
            .iter()
            .filter_map(|item| {
                let model = str_field(item, &["model", "modelId", "id"])?;
                Some(metis_tui_widgets::ModelCostBreakdown {
                    model,
                    input_tokens: u64_field(item, &["input", "inputTokens"]).unwrap_or(0),
                    output_tokens: u64_field(item, &["output", "outputTokens"]).unwrap_or(0),
                    cost_usd: f64_field(item, &["cost", "costUsd"]).unwrap_or(0.0),
                })
            })
            .collect();
    }
    let session_file = str_field(v, &["sessionFile", "session_file"]);
    let session_id = str_field(v, &["sessionId", "session_id"])
        .or_else(|| app.store.doc.snapshot().map(|s| s.session_id.clone()));
    let md = super::format_session_stats_markdown(&data, session_file.as_deref(), session_id.as_deref());
    app.store
        .record_local_info(entry_id.to_string(), "Session Info", md);
}

fn apply_host_display_settings(app: &mut AppState, result: &Value) {
    let settings = result.get("settings").filter(|v| v.is_object()).unwrap_or(result);
    if let Some(show_images) = settings.get("showImages").and_then(Value::as_bool) {
        app.store.doc.set_show_images(show_images);
    }
    if let Some(mode_str) = settings.get("ui.thinkingMode").and_then(Value::as_str) {
        app.set_thinking_mode(super::parse_thinking_display_mode(mode_str));
    } else if let Some(hide_thinking) = settings.get("hideThinkingBlock").and_then(Value::as_bool) {
        if hide_thinking {
            app.apply_hide_thinking_block(true);
        } else {
            use crate::appearance_config::{ThinkingCompletedPolicy, ThinkingStreamingPolicy};
            use metis_tui_widgets::ThinkingDisplayMode;
            app.store.thinking_mode = match (app.appearance.thinking_streaming, app.appearance.thinking_completed) {
                (_, ThinkingCompletedPolicy::Full) => ThinkingDisplayMode::Expanded,
                (ThinkingStreamingPolicy::Peek, _) => ThinkingDisplayMode::Peek,
                _ => ThinkingDisplayMode::Hidden,
            };
            app.store.doc.set_thinking_explicitly_hidden(false);
            app.store.doc.invalidate_all_renders();
            app.mark_full_dirty();
        }
    }
    if let Some(tools_exp) = settings.get("ui.toolsExpanded").and_then(Value::as_bool) {
        app.store.tools_expanded = tools_exp;
    }
    if let Some(reduced) = settings.get("ui.reducedMotion").and_then(Value::as_bool) {
        app.store.working_indicator.reduced_motion = reduced;
        app.store.subagent_widget.reduced_motion = reduced;
    }
    for (key, slot) in [
        ("footer.details", &mut app.store.footer.show.details),
        ("footer.showCache", &mut app.store.footer.show.show_cache),
        ("footer.showChanges", &mut app.store.footer.show.show_changes),
        ("footer.showSpeed", &mut app.store.footer.show.show_speed),
        ("footer.showCost", &mut app.store.footer.show.show_cost),
    ] {
        if let Some(v) = settings.get(key).and_then(Value::as_bool) {
            *slot = v;
        }
    }
    if let Some(copy_sel) = settings.get("fullscreenCopyOnSelect").and_then(Value::as_bool) {
        app.copy_on_select = copy_sel;
    }
    if let Some(sb) = settings.get("fullscreenScrollbar").and_then(Value::as_str) {
        app.layout_cfg.scrollbar = match sb {
            "always" => crate::layout::ScrollbarMode::Always,
            "never" | "hidden" => crate::layout::ScrollbarMode::Never,
            _ => crate::layout::ScrollbarMode::Auto,
        };
    }
    if let Some(lines) = settings.get("fullscreenWheelScrollLines").and_then(Value::as_u64) {
        app.wheel_scroll_lines = (lines as i32).clamp(1, 20);
    }
    if let Some(hw_cursor) = settings.get("showHardwareCursor").and_then(Value::as_bool) {
        app.show_hardware_cursor = hw_cursor;
    }
    if let Some(ac_max) = settings.get("autocompleteMaxVisible").and_then(Value::as_u64) {
        app.layout_cfg.autocomplete_max_visible = (ac_max as usize).clamp(3, 20);
    }
    if let Some(dbl_esc) = settings.get("doubleEscapeAction").and_then(Value::as_str) {
        app.double_escape_action = dbl_esc.to_string();
    }
    if let Some(editor) = settings.get("externalEditor").and_then(Value::as_str) {
        app.external_editor = (!editor.trim().is_empty()).then(|| editor.to_string());
    }
    if let Some(theme_name) = settings.get("theme").and_then(Value::as_str) {
        let trimmed = theme_name.trim();
        if !trimmed.is_empty() && trimmed != app.theme.name {
            app.reload_theme_by_name(trimmed);
        }
    }
    if let Some(levels) = result.get("availableThinkingLevels").and_then(Value::as_array) {
        let parsed: Vec<String> = levels
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();
        if !parsed.is_empty() {
            app.available_thinking_levels = parsed;
        }
    }
    if let Some(kb) = result.get("effectiveKeybindings").and_then(Value::as_object) {
        app.keybindings.apply_effective_from_host(kb);
    }
    if let Some(shortcuts) = result.get("extensionShortcuts").and_then(Value::as_array) {
        app.extension_shortcuts = shortcuts
            .iter()
            .filter_map(|item| {
                let key = str_field(item, &["key"])?.trim().to_ascii_lowercase();
                if key.is_empty() {
                    return None;
                }
                let desc = str_field(item, &["description"]).unwrap_or_else(|| "Extension shortcut".into());
                Some((key, desc))
            })
            .collect();
    } else if result.get("effectiveKeybindings").is_some() {
        app.extension_shortcuts.clear();
    }
}
