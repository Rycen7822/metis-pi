pub(crate) mod parse;

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use metis_tui_protocol::{
    ActionPayload, DecisionOpenPayload, DecisionReplyPayload, Message, NativeViewKind, NotifyLevel,
    OpCancelPayload, ViewOpenPayload, ViewStatePatchPayload,
};
use metis_tui_render::Theme;
use metis_tui_widgets::{
    BackgroundShellWidget, BgShellAction, BtwAccess, BtwAction, BtwPanel, CondenseField,
    CondenseFormAction, CondenseFormModal, CondenseOption, ContextViewAction, ContextViewPanel,
    CustomProvidersAction,
    CustomProvidersPanel, GoalAction, GoalJudgeAction, GoalJudgeViewer, GoalPopup, JudgeTurnView,
    KeyCode, KeyEvent, McpAction, McpPanel, MouseEvent, MouseKind, QuestionnaireModal,
    QuestionnaireOutcome, QuestionnaireResult, SKIP_TIMEOUT_MS, SelectorOutcome, SubagentViewer,
    SubagentViewerAction, SubagentViewerTab, UsageAction, UsagePanel, validate_question_params,
};
use serde_json::{Map, Value, json};

use crate::app::{AppCommand, AppState};
use crate::json_util::{bool_field, str_field, u64_field};
use crate::modals::{ExtCustomOverlay, NativeOverlayView};

use parse::{
    SubagentQuestionRef, apply_btw_state, apply_condense_values, apply_goal_patch,
    apply_mcp_meta, apply_subagent_viewer_patch, build_goal_or_judge_panel, parse_condense_form,
    parse_context_view_state, parse_custom_providers_state, parse_judge_turns, parse_mcp_servers,
    parse_question_params, parse_subagent_viewer, parse_usage_state, plain_styled_row,
};
pub use parse::{
    parse_bg_shell_lines, parse_bg_shells_json, parse_condense_progress,
    parse_subagent_widget_lines,
};

#[derive(Debug, Clone)]
pub struct MetisOverlayEntry {
    pub view_id: String,
    pub generation: u64,
    pub kind: NativeViewKind,
    pub panel: ActiveMetisPanel,
}

#[derive(Debug, Clone)]
pub enum ActiveMetisPanel {
    Btw(BtwPanel),
    Goal {
        popup: Box<GoalPopup>,
        original_objective: String,
    },
    GoalJudge(GoalJudgeViewer),
    SubagentViewer {
        viewer: SubagentViewer,
        ui_request_ids: HashMap<String, SubagentQuestionRef>,
    },
    CondenseForm {
        form: CondenseFormModal,
        decision_request_id: Option<String>,
    },
    Mcp(McpPanel),
    CustomProviders(Box<CustomProvidersPanel>),
    Usage(Box<UsagePanel>),
    ContextView(Box<ContextViewPanel>),
    ExtCustom(ExtCustomOverlay),
    Generic(NativeOverlayView),
}

impl MetisOverlayEntry {
    pub fn from_view_open(payload: ViewOpenPayload, theme: &Theme) -> Self {
        let view_id = payload.view_id.clone();
        let generation = payload.generation;
        let kind = payload.kind.clone();
        let panel = match &payload.kind {
            NativeViewKind::Btw => {
                let mut btw = BtwPanel::new();
                apply_btw_state(&mut btw, &payload.state, theme);
                ActiveMetisPanel::Btw(btw)
            }
            NativeViewKind::Goal => build_goal_or_judge_panel(&payload.title, &payload.state),
            NativeViewKind::Unknown(k) if k.eq_ignore_ascii_case("goal_judge") => {
                let turns = parse_judge_turns(&payload.state).unwrap_or_default();
                let active_op_id =
                    str_field(&payload.state, &["activeJudgeOpId", "activeOpId", "active_op_id"]);
                ActiveMetisPanel::GoalJudge(GoalJudgeViewer::new(payload.title, turns, active_op_id))
            }
            NativeViewKind::Agents => {
                let (viewer, ui_request_ids) = parse_subagent_viewer(&payload.state, theme);
                ActiveMetisPanel::SubagentViewer {
                    viewer,
                    ui_request_ids,
                }
            }
            NativeViewKind::Mcp => {
                let mut panel = McpPanel::new(parse_mcp_servers(&payload.state));
                apply_mcp_meta(&mut panel, &payload.state);
                ActiveMetisPanel::Mcp(panel)
            }
            NativeViewKind::CustomProviders => ActiveMetisPanel::CustomProviders(Box::new(
                CustomProvidersPanel::new(parse_custom_providers_state(&payload.state, &payload.title)),
            )),
            NativeViewKind::Usage => ActiveMetisPanel::Usage(Box::new(
                UsagePanel::new(parse_usage_state(&payload.state)),
            )),
            NativeViewKind::ContextView => ActiveMetisPanel::ContextView(Box::new(
                ContextViewPanel::new(parse_context_view_state(&payload.state)),
            )),
            NativeViewKind::Unknown(k)
                if k.eq_ignore_ascii_case("pruner") || k.eq_ignore_ascii_case("condense") =>
            {
                ActiveMetisPanel::CondenseForm {
                    form: parse_condense_form(&payload.state),
                    decision_request_id: None,
                }
            }
            NativeViewKind::Unknown(k) if k.eq_ignore_ascii_case("ext_custom") => {
                ActiveMetisPanel::ExtCustom(ExtCustomOverlay::from_open(payload))
            }
            _ => ActiveMetisPanel::Generic(NativeOverlayView::from_open(payload)),
        };
        Self {
            view_id,
            generation,
            kind,
            panel,
        }
    }

    pub fn apply_patch(&mut self, patch: ViewStatePatchPayload, theme: &Theme) -> bool {
        if patch.generation < self.generation {
            return true;
        }
        self.generation = patch.generation;
        match &mut self.panel {
            ActiveMetisPanel::Btw(btw) => apply_btw_state(btw, &patch.patch, theme),
            ActiveMetisPanel::Goal {
                popup,
                original_objective,
            } => {
                if patch.patch.get("goal").is_some_and(Value::is_null) {
                    return false;
                }
                if patch.patch.get("turns").is_some()
                    || patch.patch.get("view").and_then(Value::as_str) == Some("judge")
                {
                    self.panel = build_goal_or_judge_panel("Goal Judge", &patch.patch);
                } else {
                    apply_goal_patch(&mut popup.goal, &patch.patch);
                    *original_objective = popup.goal.objective.clone();
                }
            }
            ActiveMetisPanel::GoalJudge(viewer) => {
                if let Some(turns) = parse_judge_turns(&patch.patch) {
                    viewer.turns = turns;
                }
                if let Some(op_id) = patch
                    .patch
                    .get("activeJudgeOpId")
                    .or_else(|| patch.patch.get("activeOpId"))
                    .or_else(|| patch.patch.get("active_op_id"))
                {
                    viewer.active_op_id = op_id.as_str().map(ToString::to_string);
                }
            }
            ActiveMetisPanel::SubagentViewer {
                viewer,
                ui_request_ids,
            } => {
                apply_subagent_viewer_patch(viewer, ui_request_ids, &patch.patch, theme);
            }
            ActiveMetisPanel::CondenseForm { form, .. } => {
                if patch.patch.get("fields").is_some() {
                    *form = parse_condense_form(&patch.patch);
                } else {
                    apply_condense_values(form, &patch.patch);
                }
            }
            ActiveMetisPanel::Mcp(panel) => {
                let servers = parse_mcp_servers(&patch.patch);
                if !servers.is_empty() || patch.patch.get("servers").is_some() {
                    panel.servers = servers;
                    panel.selected = panel.selected.min(panel.servers.len().saturating_sub(1));
                }
                apply_mcp_meta(panel, &patch.patch);
            }
            ActiveMetisPanel::CustomProviders(panel) => {
                let title = panel.state.title.clone();
                panel.apply_state(parse_custom_providers_state(&patch.patch, &title));
            }
            ActiveMetisPanel::Usage(panel) => panel.apply_state(parse_usage_state(&patch.patch)),
            ActiveMetisPanel::ContextView(panel) => panel.apply_state(parse_context_view_state(&patch.patch)),
            ActiveMetisPanel::ExtCustom(ov) => ov.apply_patch(patch),
            ActiveMetisPanel::Generic(ov) => ov.apply_patch(patch),
        }
        true
    }
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn try_build_questionnaire(payload: &DecisionOpenPayload) -> Option<QuestionnaireModal> {
    let params = parse_question_params(payload)?;
    validate_question_params(&params).ok()?;
    let mut modal = QuestionnaireModal::new(payload.request_id.clone(), params);
    if let Some(dl) = payload.deadline_ms {
        let now_ms = now_epoch_ms();
        if dl > now_ms {
            modal.set_remaining_skip_ms(dl.saturating_sub(now_ms));
        } else if dl > 0 && dl <= SKIP_TIMEOUT_MS {
            modal.set_remaining_skip_ms(dl);
        }
    }
    Some(modal)
}

pub fn is_pruner_form_decision(payload: &DecisionOpenPayload) -> bool {
    let title = payload.title.to_ascii_lowercase();
    title.contains("pruner") || title.contains("condense")
}

pub fn build_condense_form_from_decision(payload: &DecisionOpenPayload) -> CondenseFormModal {
    if payload.fields.is_empty() {
        return CondenseFormModal::default_pruner_form();
    }
    let fields: Vec<CondenseField> = payload
        .fields
        .iter()
        .map(|f| {
            let mut options: Vec<CondenseOption> = if !f.options.is_empty() {
                f.options
                    .iter()
                    .map(|o| CondenseOption {
                        value: json!(o.id),
                        label: o.label.clone(),
                    })
                    .collect()
            } else if f.kind.eq_ignore_ascii_case("boolean") {
                vec![
                    CondenseOption { value: json!(true), label: "ON".into() },
                    CondenseOption { value: json!(false), label: "OFF".into() },
                ]
            } else {
                let default_str = f
                    .default_value
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![CondenseOption {
                    value: json!(default_str),
                    label: if default_str.is_empty() {
                        "(none)".into()
                    } else {
                        default_str
                    },
                }]
            };
            let selected = if let Some(def) = f.default_value.as_ref() {
                let def_str = def.as_str().map(str::to_string).unwrap_or_else(|| def.to_string());
                if let Some(pos) = options.iter().position(|o| {
                    &o.value == def
                        || o.value.as_str() == Some(def_str.as_str())
                        || o.label == def_str
                }) {
                    pos
                } else if !def.is_null() {
                    options.push(CondenseOption {
                        value: def.clone(),
                        label: format!("{def_str} (current)"),
                    });
                    options.len() - 1
                } else {
                    0
                }
            } else {
                0
            };
            let is_text_field = f.options.is_empty() && f.kind.eq_ignore_ascii_case("text");
            let text_default = if is_text_field {
                Some(
                    f.default_value
                        .as_ref()
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                )
            } else {
                None
            };
            CondenseField {
                id: f.id.clone(),
                label: f.label.clone(),
                description: f.placeholder.clone().unwrap_or_default(),
                options,
                selected,
                default_index: selected,
                text_value: text_default.clone(),
                default_text: text_default,
            }
        })
        .collect();
    CondenseFormModal::new(fields)
}

pub fn apply_questionnaire_outcome(
    app: &mut AppState,
    request_id: String,
    outcome: QuestionnaireOutcome,
) -> Vec<AppCommand> {
    match outcome {
        QuestionnaireOutcome::Ignored | QuestionnaireOutcome::Handled => Vec::new(),
        QuestionnaireOutcome::CollapsedChanged(collapsed) => {
            app.store.push_notification(
                NotifyLevel::Info,
                if collapsed {
                    "Questionnaire hidden (Ctrl+] to reopen)"
                } else {
                    "Questionnaire reopened"
                },
            );
            Vec::new()
        }
        QuestionnaireOutcome::OpenExternalEditor {
            target,
            initial_value,
        } => vec![AppCommand::OpenExternalEditorForQuestionnaire {
            target,
            initial_value,
        }],
        QuestionnaireOutcome::Done(result) => {
            app.modals.advance_questionnaire();
            vec![bounded_decision_reply_cmd(app, build_questionnaire_reply_payload(request_id, result))]
        }
    }
}

pub(crate) fn fits_control_ipc_frame(id: Option<String>, msg: Message) -> bool {
    let probe = metis_tui_protocol::WireEnvelope::control(id, None, msg);
    metis_tui_protocol::encode_json_line(&probe, metis_tui_protocol::DEFAULT_MAX_JSON_LINE_BYTES).is_ok()
}

pub(crate) fn bounded_decision_reply_cmd(app: &mut AppState, reply: DecisionReplyPayload) -> AppCommand {
    if !fits_control_ipc_frame(None, Message::DecisionReply(reply.clone())) {
        app.store.push_notification(
            NotifyLevel::Error,
            "Dialog reply exceeds the 1 MiB IPC frame limit; cancelled",
        );
        return AppCommand::control(
            None,
            Message::DecisionReply(DecisionReplyPayload {
                request_id: reply.request_id,
                choice_id: None,
                confirmed: Some(false),
                value: None,
                values: None,
                cancelled: true,
                timed_out: false,
            }),
        );
    }
    AppCommand::control(None, Message::DecisionReply(reply))
}

fn build_questionnaire_reply_payload(request_id: String, result: QuestionnaireResult) -> DecisionReplyPayload {
    let timed_out = result.timed_out.unwrap_or(false);
    let cancelled = result.cancelled || timed_out;
    let mut values_map = Map::new();
    for ans in &result.answers {
        let mut entry = Map::new();
        entry.insert("kind".into(), json!(ans.kind));
        entry.insert("answer".into(), json!(ans.answer));
        if let Some(selected) = &ans.selected {
            entry.insert("selected".into(), json!(selected));
        }
        if let Some(notes) = &ans.notes {
            entry.insert("notes".into(), json!(notes));
        }
        values_map.insert(format!("q:{}", ans.question_index), Value::Object(entry));
    }
    if let Some(global_note) = &result.global_note
        && !global_note.trim().is_empty()
    {
        values_map.insert("global_note".into(), json!(global_note));
    }
    DecisionReplyPayload {
        request_id,
        choice_id: None,
        confirmed: Some(!cancelled),
        value: None,
        values: Some(Value::Object(values_map)),
        cancelled,
        timed_out,
    }
}

pub fn build_questionnaire_reply_cmd(request_id: String, result: QuestionnaireResult) -> AppCommand {
    AppCommand::control(None, Message::DecisionReply(build_questionnaire_reply_payload(request_id, result)))
}

fn build_condense_decision_reply(
    app: &mut AppState,
    request_id: String,
    values: Option<Map<String, Value>>,
) -> AppCommand {
    let confirmed = values.is_some();
    bounded_decision_reply_cmd(
        app,
        DecisionReplyPayload {
            request_id,
            choice_id: None,
            confirmed: Some(confirmed),
            value: None,
            values: values.map(Value::Object),
            cancelled: !confirmed,
            timed_out: false,
        },
    )
}

fn apply_outcome<A>(
    outcome: SelectorOutcome<A>,
    keep: &mut bool,
    on_action: impl FnOnce(A, &mut bool),
) {
    match outcome {
        SelectorOutcome::Action(act) => on_action(act, keep),
        SelectorOutcome::Closed => *keep = false,
        SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
    }
}

pub fn handle_metis_overlay_key(app: &mut AppState, key: KeyEvent) -> Vec<AppCommand> {
    let Some(idx) = app.modals.top_visible_overlay_index() else {
        return Vec::new();
    };
    let mut entry = app.modals.overlays.remove(idx);
    let mut keep = true;
    let mut cmds = Vec::new();
    let generation = entry.generation;

    match &mut entry.panel {
        ActiveMetisPanel::Btw(btw) => apply_outcome(btw.handle_key(key), &mut keep, |act, k| {
            handle_btw_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::Goal {
            popup,
            original_objective,
        } => apply_outcome(popup.handle_key(key), &mut keep, |act, k| {
            let goal_id = popup.goal.id.clone();
            handle_goal_action(app, generation, &goal_id, original_objective, act, k, &mut cmds);
        }),
        ActiveMetisPanel::GoalJudge(viewer) => match viewer.handle_key(key) {
            SelectorOutcome::Action(GoalJudgeAction::CancelOp { op_id }) => {
                viewer.active_op_id = None;
                cmds.push(build_op_cancel_cmd(op_id, "goal_judge_esc"));
            }
            SelectorOutcome::Action(GoalJudgeAction::Close) | SelectorOutcome::Closed => {
                keep = false;
                cmds.push(build_action_cmd(app, "goal_judge", generation, "close", json!({})));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::SubagentViewer {
            viewer,
            ui_request_ids,
        } => apply_outcome(viewer.handle_key(key), &mut keep, |act, k| {
            handle_subagent_viewer_action(app, generation, ui_request_ids, act, k, &mut cmds);
        }),
        ActiveMetisPanel::CondenseForm {
            form,
            decision_request_id,
        } => match form.handle_key(key) {
            SelectorOutcome::Action(CondenseFormAction::Save(map)) => {
                keep = false;
                if let Some(req_id) = decision_request_id.take() {
                    cmds.push(build_condense_decision_reply(app, req_id, Some(map)));
                } else {
                    cmds.push(build_action_cmd(app, "pruner", generation, "save", Value::Object(map)));
                    app.store
                        .push_notification(NotifyLevel::Info, "Pruner settings saved");
                }
            }
            SelectorOutcome::Action(CondenseFormAction::Close) | SelectorOutcome::Closed => {
                keep = false;
                if let Some(req_id) = decision_request_id.take() {
                    cmds.push(build_condense_decision_reply(app, req_id, None));
                }
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::Mcp(panel) => apply_outcome(panel.handle_key(key), &mut keep, |act, k| {
            handle_mcp_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::CustomProviders(panel) => apply_outcome(panel.handle_key(key), &mut keep, |act, k| {
            handle_custom_providers_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::Usage(panel) => apply_outcome(panel.handle_key(key), &mut keep, |act, k| {
            handle_usage_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::ContextView(panel) => apply_outcome(panel.handle_key(key), &mut keep, |act, k| {
            handle_context_view_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::ExtCustom(ov) => {
            if let Some(data) = encode_key_to_vt(key) {
                cmds.push(build_action_cmd(
                    app,
                    &ov.view_id,
                    generation,
                    "input",
                    json!({ "data": data }),
                ));
            }
        }
        ActiveMetisPanel::Generic(ov) => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => keep = false,
            KeyCode::Up | KeyCode::Char('k') => ov.scroll_y = ov.scroll_y.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => ov.scroll_y = ov.scroll_y.saturating_add(1),
            KeyCode::PageUp => ov.scroll_y = ov.scroll_y.saturating_sub(10),
            KeyCode::PageDown => ov.scroll_y = ov.scroll_y.saturating_add(10),
            _ => {}
        },
    }

    if keep {
        app.modals.overlays.insert(idx, entry);
    }
    cmds
}

pub fn handle_metis_overlay_mouse(app: &mut AppState, event: MouseEvent) -> Vec<AppCommand> {
    let Some(idx) = app.modals.top_visible_overlay_index() else {
        return Vec::new();
    };
    let mut entry = app.modals.overlays.remove(idx);
    let mut keep = true;
    let mut cmds = Vec::new();
    let generation = entry.generation;

    match &mut entry.panel {
        ActiveMetisPanel::Btw(btw) => apply_outcome(btw.handle_mouse(event), &mut keep, |act, k| {
            handle_btw_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::Goal {
            popup,
            original_objective,
        } => apply_outcome(popup.handle_mouse(event), &mut keep, |act, k| {
            let goal_id = popup.goal.id.clone();
            handle_goal_action(app, generation, &goal_id, original_objective, act, k, &mut cmds);
        }),
        ActiveMetisPanel::GoalJudge(viewer) => match event.kind {
            MouseKind::WheelUp => viewer.scroll = viewer.scroll.saturating_sub(3),
            MouseKind::WheelDown => viewer.scroll = viewer.scroll.saturating_add(3).min(viewer.lines().len()),
            _ => {}
        },
        ActiveMetisPanel::SubagentViewer {
            viewer,
            ui_request_ids,
        } => apply_outcome(viewer.handle_mouse(event), &mut keep, |act, k| {
            handle_subagent_viewer_action(app, generation, ui_request_ids, act, k, &mut cmds);
        }),
        ActiveMetisPanel::Mcp(panel) => apply_outcome(panel.handle_mouse(event), &mut keep, |act, k| {
            handle_mcp_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::CustomProviders(panel) => apply_outcome(panel.handle_mouse(event), &mut keep, |act, k| {
            handle_custom_providers_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::Usage(panel) => apply_outcome(panel.handle_mouse(event), &mut keep, |act, k| {
            handle_usage_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::ContextView(panel) => apply_outcome(panel.handle_mouse(event), &mut keep, |act, k| {
            handle_context_view_action(app, generation, act, k, &mut cmds);
        }),
        ActiveMetisPanel::ExtCustom(ov) => {
            let rel_x = event.x.saturating_sub(ov.last_rect.x);
            let rel_y = event.y.saturating_sub(ov.last_rect.y);
            let btn = match event.button {
                metis_tui_widgets::MouseButton::Left => "left",
                metis_tui_widgets::MouseButton::Middle => "middle",
                metis_tui_widgets::MouseButton::Right => "right",
                metis_tui_widgets::MouseButton::None => "none",
            };
            let payload = match event.kind {
                MouseKind::WheelUp | MouseKind::WheelDown => {
                    let delta = if event.kind == MouseKind::WheelUp { -1 } else { 1 };
                    json!({ "type": "wheel", "wheelDelta": delta, "x": rel_x, "y": rel_y, "button": "none" })
                }
                kind => {
                    let kind_str = match kind {
                        MouseKind::Click => "click",
                        MouseKind::Press => "press",
                        MouseKind::Release => "release",
                        MouseKind::Drag => "drag",
                        _ => "move",
                    };
                    json!({ "type": kind_str, "x": rel_x, "y": rel_y, "button": btn })
                }
            };
            cmds.push(build_action_cmd(app, &ov.view_id, generation, "mouse", payload));
        }
        ActiveMetisPanel::Generic(ov) => match event.kind {
            MouseKind::WheelUp => ov.scroll_y = ov.scroll_y.saturating_sub(3),
            MouseKind::WheelDown => ov.scroll_y = ov.scroll_y.saturating_add(3),
            _ => {}
        },
        ActiveMetisPanel::CondenseForm { form, .. } => {
            let _ = form.handle_mouse(event);
        }
    }

    if keep {
        app.modals.overlays.insert(idx, entry);
    }
    cmds
}

pub fn handle_metis_overlay_paste(app: &mut AppState, text: &str) -> Vec<AppCommand> {
    if text.is_empty() {
        return Vec::new();
    }
    let Some(entry) = app.modals.top_visible_overlay_mut() else {
        return Vec::new();
    };
    let mut cmds = Vec::new();
    let generation = entry.generation;
    let ext_custom_target = match &mut entry.panel {
        ActiveMetisPanel::Btw(btw) => {
            btw.handle_paste(text);
            None
        }
        ActiveMetisPanel::Goal { popup, .. } => {
            popup.handle_paste(text);
            None
        }
        ActiveMetisPanel::SubagentViewer { viewer, .. } => {
            viewer.handle_paste(text);
            None
        }
        ActiveMetisPanel::CustomProviders(panel) => {
            panel.handle_paste(text);
            None
        }
        ActiveMetisPanel::Usage(panel) => {
            if let SelectorOutcome::Action(UsageAction::Send { kind, payload }) = panel.handle_paste(text) {
                cmds.push(build_action_cmd(app, "usage", generation, &kind, payload));
            }
            None
        }
        ActiveMetisPanel::ContextView(panel) => {
            if let SelectorOutcome::Action(ContextViewAction::Send { kind, payload }) = panel.handle_paste(text) {
                cmds.push(build_action_cmd(app, "context_view", generation, &kind, payload));
            }
            None
        }
        ActiveMetisPanel::CondenseForm { form, .. } => {
            if let Some(f) = form.fields.get_mut(form.selected)
                && f.is_text()
                && let Some(val) = &mut f.text_value
            {
                let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                if !clean.is_empty() {
                    val.push_str(&clean);
                    form.dirty = true;
                }
            }
            None
        }
        ActiveMetisPanel::ExtCustom(ov) => Some(ov.view_id.clone()),
        ActiveMetisPanel::GoalJudge(_)
        | ActiveMetisPanel::Mcp(_)
        | ActiveMetisPanel::Generic(_) => None,
    };
    if let Some(target) = ext_custom_target {
        cmds.push(build_action_cmd(
            app,
            &target,
            generation,
            "input",
            json!({ "data": text }),
        ));
    }
    cmds
}

fn csi_modifier_param(m: metis_tui_widgets::KeyModifiers) -> Option<u8> {
    let bits = u8::from(m.shift) | (u8::from(m.alt) << 1) | (u8::from(m.ctrl) << 2);
    (bits != 0).then_some(bits + 1)
}

fn encode_key_to_vt(key: KeyEvent) -> Option<String> {
    let mod_param = csi_modifier_param(key.modifiers);
    let csi_letter = |letter: char| -> String {
        match mod_param {
            Some(m) => format!("\x1b[1;{m}{letter}"),
            None => format!("\x1b[{letter}"),
        }
    };
    let csi_tilde = |code: u8| -> String {
        match mod_param {
            Some(m) => format!("\x1b[{code};{m}~"),
            None => format!("\x1b[{code}~"),
        }
    };
    let s = match key.code {
        KeyCode::Char(c) if key.modifiers.ctrl => {
            let lower = c.to_ascii_lowercase();
            if key.modifiers.shift && !key.modifiers.alt && lower.is_ascii_lowercase() {
                format!("\x1b[{};6u", lower as u8)
            } else {
                let ctrl_str = if lower.is_ascii_lowercase() {
                    ((lower as u8 - b'a' + 1) as char).to_string()
                } else if c == ']' {
                    "\x1d".to_string()
                } else if c == '-' || c == '_' {
                    "\x1f".to_string()
                } else if c == '[' {
                    "\x1b".to_string()
                } else {
                    return None;
                };
                if key.modifiers.alt {
                    format!("\x1b{ctrl_str}")
                } else {
                    ctrl_str
                }
            }
        }
        KeyCode::Char(c) if key.modifiers.alt => format!("\x1b{c}"),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter if key.modifiers.shift && !key.modifiers.alt => "\x1b[13;2u".to_string(),
        KeyCode::Enter if key.modifiers.alt => "\x1b\r".to_string(),
        KeyCode::Enter => "\r".to_string(),
        KeyCode::Esc => "\x1b".to_string(),
        KeyCode::Backspace if key.modifiers.alt => "\x1b\x7f".to_string(),
        KeyCode::Backspace if key.modifiers.ctrl => "\x08".to_string(),
        KeyCode::Backspace => "\x7f".to_string(),
        KeyCode::Delete => csi_tilde(3),
        KeyCode::Tab if key.modifiers.shift => "\x1b[Z".to_string(),
        KeyCode::Tab => "\t".to_string(),
        KeyCode::BackTab => "\x1b[Z".to_string(),
        KeyCode::Up => csi_letter('A'),
        KeyCode::Down => csi_letter('B'),
        KeyCode::Right => csi_letter('C'),
        KeyCode::Left => csi_letter('D'),
        KeyCode::Home => csi_letter('H'),
        KeyCode::End => csi_letter('F'),
        KeyCode::PageUp => csi_tilde(5),
        KeyCode::PageDown => csi_tilde(6),
    };
    Some(s)
}

pub fn handle_bg_shell_action(app: &mut AppState, action: BgShellAction) -> Vec<AppCommand> {
    if app.store.connection.is_disconnected() {
        return Vec::new();
    }
    match action {
        BgShellAction::ToggledFold(_) => {
            vec![build_action_cmd(app, "bg_shell", 0, "toggle", json!({}))]
        }
        BgShellAction::SelectedSession(id) => {
            vec![build_action_cmd(app, "bg_shell", 0, "select", json!({ "sessionId": id }))]
        }
        BgShellAction::CloseSession(id) => {
            vec![build_action_cmd(app, "bg_shell", 0, "close", json!({ "sessionId": id }))]
        }
    }
}

pub fn apply_bg_shell_state(widget: &mut BackgroundShellWidget, state: &Value) {
    if state.get("sessions").is_some() || state.is_array() {
        widget.sessions = parse_bg_shells_json(state);
    }
    if let Some(folded) = bool_field(state, &["folded"]) {
        widget.folded = folded;
    }
    if let Some(active_val) = state
        .get("activeSessionId")
        .or_else(|| state.get("active_session_id"))
    {
        widget.active_session_id = active_val.as_u64().map(|id| id as u32);
    }
}

pub fn open_goal_judge_from_entry(app: &mut AppState, entry_id: &str) -> Vec<AppCommand> {
    let root = app
        .store
        .doc
        .entries()
        .iter()
        .find(|e| e.id == entry_id)
        .and_then(|e| e.hydrated.as_ref())
        .and_then(|h| h.custom_payload.clone())
        .unwrap_or(Value::Null);
    let payload = root
        .get("details")
        .filter(|d| d.is_object())
        .cloned()
        .unwrap_or(root);

    let turn_id = str_field(&payload, &["turnId", "turn_id"]).or_else(|| {
        payload
            .get("action")
            .and_then(|a| a.get("payload"))
            .and_then(|p| str_field(p, &["turnId", "turn_id"]))
    });

    let turns = parse_judge_turns(&payload).unwrap_or_else(|| {
        let verdict = str_field(&payload, &["verdict"]).unwrap_or_else(|| "summary".into());
        let reason = str_field(&payload, &["reasoning", "reason", "summaryLine", "summary", "text"])
            .unwrap_or_else(|| format!("Judge summary for {entry_id}"));
        let next_step = str_field(&payload, &["evidenceSummary", "nextStep", "next_step"]);
        vec![JudgeTurnView {
            turn: u64_field(&payload, &["turn"]).unwrap_or(1) as u32,
            verdict,
            reason,
            next_step,
        }]
    });
    let title = str_field(&payload, &["title"]).unwrap_or_else(|| "Goal Judge".into());
    let active_op_id = str_field(&payload, &["activeJudgeOpId", "activeOpId", "active_op_id"]);
    app.modals.open_metis_overlay(MetisOverlayEntry {
        view_id: "goal_judge".into(),
        generation: 0,
        kind: NativeViewKind::Unknown("goal_judge".into()),
        panel: ActiveMetisPanel::GoalJudge(GoalJudgeViewer::new(title, turns, active_op_id)),
    });
    if app.store.connection.is_disconnected() {
        return Vec::new();
    }
    let action_payload = match turn_id {
        Some(tid) => json!({ "turnId": tid }),
        None => json!({}),
    };
    vec![build_action_cmd(app, "goal-judge-summary", 0, "open_judge", action_payload)]
}

pub fn open_subagent_viewer_for(app: &mut AppState, agent_id: String) -> Vec<AppCommand> {
    if app.store.connection.is_disconnected() {
        return Vec::new();
    }
    let tabs: Vec<SubagentViewerTab> = app
        .store
        .subagent_widget
        .agents
        .iter()
        .map(|a| SubagentViewerTab {
            agent_id: a.id.clone(),
            name: a.name.clone(),
            state: a.state.clone(),
            model: None,
            rows: vec![plain_styled_row(
                &format!("Status: {} ({} tool uses)", a.state, a.tool_uses),
                &app.theme,
            )],
            next_cursor: None,
            scroll: 0,
        })
        .collect();
    let viewer = SubagentViewer::new(tabs, Some(&agent_id));
    app.modals.open_metis_overlay(MetisOverlayEntry {
        view_id: "agents".into(),
        generation: 0,
        kind: NativeViewKind::Agents,
        panel: ActiveMetisPanel::SubagentViewer {
            viewer,
            ui_request_ids: HashMap::new(),
        },
    });
    if agent_id.is_empty() {
        vec![build_action_cmd(app, "agents", 0, "open", json!({}))]
    } else {
        vec![build_action_cmd(
            app,
            "agents",
            0,
            "inspect",
            json!({ "agentId": agent_id, "reset": true }),
        )]
    }
}

fn handle_btw_action(
    app: &mut AppState,
    generation: u64,
    action: BtwAction,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match action {
        BtwAction::Submit(text) => {
            cmds.push(build_action_cmd(app, "btw", generation, "prompt", json!({ "text": text })));
        }
        BtwAction::Abort => {
            cmds.push(build_action_cmd(app, "btw", generation, "abort", json!({})));
        }
        BtwAction::ToggleAccess(access) => {
            let mode = match access {
                BtwAccess::ReadOnly => "read",
                BtwAccess::ReadWrite => "write",
            };
            cmds.push(build_action_cmd(
                app,
                "btw",
                generation,
                "set_access",
                json!({ "access": mode }),
            ));
        }
        BtwAction::Reset => {
            cmds.push(build_action_cmd(app, "btw", generation, "reset", json!({})));
        }
        BtwAction::Handoff => {
            cmds.push(build_action_cmd(app, "btw", generation, "handoff", json!({})));
        }
        BtwAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "btw", generation, "close", json!({})));
        }
    }
}

fn handle_goal_action(
    app: &mut AppState,
    generation: u64,
    goal_id: &str,
    original_objective: &mut String,
    action: GoalAction,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match action {
        GoalAction::CancelOp { op_id } => {
            cmds.push(build_op_cancel_cmd(op_id, "goal_popup_esc"));
        }
        GoalAction::Control(ctrl) => {
            cmds.push(build_action_cmd(
                app,
                "goal",
                generation,
                "control",
                json!({
                    "action": ctrl.label().to_ascii_lowercase(),
                    "goalId": goal_id,
                }),
            ));
        }
        GoalAction::SaveObjective { goal_id, objective } => {
            let prev = std::mem::replace(original_objective, objective.clone());
            cmds.push(build_action_cmd(
                app,
                "goal",
                generation,
                "save_objective",
                json!({
                    "goalId": goal_id,
                    "objective": objective,
                    "originalObjective": prev,
                }),
            ));
        }
        GoalAction::AddNote { goal_id, note } => {
            cmds.push(build_action_cmd(
                app,
                "goal",
                generation,
                "add_note",
                json!({ "goalId": goal_id, "note": note }),
            ));
        }
        GoalAction::OpenJudgeViewer { goal_id } => {
            cmds.push(build_action_cmd(
                app,
                "goal",
                generation,
                "open_judge",
                json!({ "goalId": goal_id }),
            ));
        }
        GoalAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "goal", generation, "close", json!({})));
        }
    }
}

fn parse_confirm_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "true" | "1" => Some(true),
        "n" | "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn handle_subagent_viewer_action(
    app: &mut AppState,
    generation: u64,
    ui_request_ids: &HashMap<String, SubagentQuestionRef>,
    action: SubagentViewerAction,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match action {
        SubagentViewerAction::Inspect { agent_id, after } => {
            let (kind, payload) = if after.is_some() {
                ("poll_inspect", json!({ "agentId": agent_id }))
            } else {
                ("inspect", json!({ "agentId": agent_id, "reset": true }))
            };
            cmds.push(build_action_cmd(app, "agents", generation, kind, payload));
        }
        SubagentViewerAction::Answer { agent_id, text } => {
            let mut body = Map::new();
            body.insert("agentId".into(), json!(agent_id));
            if let Some(qref) = ui_request_ids.get(&agent_id) {
                if qref.method.as_deref() == Some("confirm") {
                    let Some(confirmed) = parse_confirm_bool(&text) else {
                        app.store.push_notification(
                            NotifyLevel::Warning,
                            "Confirm prompt requires yes/no (y/n/true/false)",
                        );
                        return;
                    };
                    body.insert("uiRequestId".into(), json!(qref.ui_request_id));
                    body.insert("answer".into(), json!(confirmed));
                } else {
                    body.insert("uiRequestId".into(), json!(qref.ui_request_id));
                    body.insert("answer".into(), json!(text));
                }
            } else {
                body.insert("answer".into(), json!(text));
            }
            cmds.push(build_action_cmd(app, "agents", generation, "answer", Value::Object(body)));
        }
        SubagentViewerAction::Interrupt { agent_id } => {
            cmds.push(build_action_cmd(
                app,
                "agents",
                generation,
                "interrupt",
                json!({ "agentId": agent_id }),
            ));
        }
        SubagentViewerAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "agents", generation, "close", json!({})));
        }
    }
}

fn handle_mcp_action(
    app: &mut AppState,
    generation: u64,
    action: McpAction,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match action {
        McpAction::Reconnect { server } => {
            cmds.push(build_action_cmd(app, "mcp", generation, "reconnect", json!({ "server": server })));
        }
        McpAction::Authenticate { server } => {
            cmds.push(build_action_cmd(
                app,
                "mcp",
                generation,
                "auth",
                json!({ "server": server, "mode": "login" }),
            ));
        }
        McpAction::Logout { server } => {
            cmds.push(build_action_cmd(
                app,
                "mcp",
                generation,
                "auth",
                json!({ "server": server, "mode": "logout" }),
            ));
        }
        McpAction::ToggleEnabled { server, enabled } => {
            cmds.push(build_action_cmd(
                app,
                "mcp",
                generation,
                "toggle",
                json!({ "server": server, "enabled": enabled }),
            ));
        }
        McpAction::Refresh => {
            cmds.push(build_action_cmd(app, "mcp", generation, "refresh", json!({})));
        }
        McpAction::Reload => {
            cmds.push(build_action_cmd(app, "mcp", generation, "reload", json!({})));
        }
        McpAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "mcp", generation, "close", json!({})));
        }
    }
}

fn handle_custom_providers_action(
    app: &mut AppState,
    generation: u64,
    action: CustomProvidersAction,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match action {
        CustomProvidersAction::Select { value } => {
            cmds.push(build_action_cmd(app, "custom_providers", generation, "select", json!({ "value": value })));
        }
        CustomProvidersAction::Toggle { value } => {
            cmds.push(build_action_cmd(app, "custom_providers", generation, "toggle", json!({ "value": value })));
        }
        CustomProvidersAction::ToggleAll { values } => {
            cmds.push(build_action_cmd(app, "custom_providers", generation, "toggle_all", json!({ "values": values })));
        }
        CustomProvidersAction::EditField {
            item_value,
            field_action,
            value,
        } => {
            cmds.push(build_action_cmd(
                app,
                "custom_providers",
                generation,
                "edit_field",
                json!({ "itemValue": item_value, "fieldAction": field_action, "value": value }),
            ));
        }
        CustomProvidersAction::Invoke { action_id, item_value } => {
            let payload = match item_value {
                Some(v) => json!({ "actionId": action_id, "itemValue": v }),
                None => json!({ "actionId": action_id }),
            };
            cmds.push(build_action_cmd(app, "custom_providers", generation, "action", payload));
        }
        CustomProvidersAction::Back => {
            cmds.push(build_action_cmd(app, "custom_providers", generation, "back", json!({})));
        }
        CustomProvidersAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "custom_providers", generation, "close", json!({})));
        }
    }
}

fn handle_usage_action(
    app: &mut AppState,
    generation: u64,
    action: UsageAction,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match action {
        UsageAction::Send { kind, payload } => {
            cmds.push(build_action_cmd(app, "usage", generation, &kind, payload));
        }
        UsageAction::CopyText(text) => {
            cmds.push(AppCommand::CopyToClipboard(text));
            app.store.push_notification(NotifyLevel::Info, "Usage summary copied to clipboard");
        }
        UsageAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "usage", generation, "close", json!({})));
        }
    }
}

fn handle_context_view_action(
    app: &mut AppState,
    generation: u64,
    action: ContextViewAction,
    keep: &mut bool,
    cmds: &mut Vec<AppCommand>,
) {
    match action {
        ContextViewAction::Send { kind, payload } => {
            cmds.push(build_action_cmd(app, "context_view", generation, &kind, payload));
        }
        ContextViewAction::CopyText(text) => {
            cmds.push(AppCommand::CopyToClipboard(text));
            app.store.push_notification(NotifyLevel::Info, "Copied context text to clipboard");
        }
        ContextViewAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "context_view", generation, "close", json!({})));
        }
    }
}

pub(crate) fn build_action_cmd(
    app: &mut AppState,
    target: &str,
    generation: u64,
    kind: &str,
    payload: Value,
) -> AppCommand {
    let req_id = app.next_req_id("act");
    AppCommand::control(
        Some(req_id),
        Message::Action(ActionPayload {
            target: target.to_string(),
            generation,
            kind: kind.to_string(),
            payload,
        }),
    )
}

fn build_op_cancel_cmd(target_request_id: String, reason: &str) -> AppCommand {
    AppCommand::control(
        None,
        Message::OpCancel(OpCancelPayload {
            target_request_id,
            reason: Some(reason.to_string()),
        }),
    )
}
