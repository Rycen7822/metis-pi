//! First-class Metis native panels & protocol adapters aligned with `src/tui-host/metis-bridges/`:
//! `QuestionnaireModal`, `BtwPanel`, `GoalPopup`, `GoalJudgeViewer`,
//! `SubagentWidget`/`SubagentViewer`, `BackgroundShellWidget`,
//! `CondenseFormModal`/`CondenseProgressWidget`, and `McpPanel`.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use metis_tui_protocol::{
    ActionPayload, DecisionOpenPayload, DecisionReplyPayload, Message, NativeViewKind, NotifyLevel,
    OpCancelPayload, ViewOpenPayload, ViewStatePatchPayload, WireEnvelope,
};
use metis_tui_render::{
    CopySpanKind, RowBreakKind, Style, StyledRow, StyledSpan, Theme, ThemeToken,
};
use metis_tui_widgets::{
    BackgroundShellWidget, BgShellAction, BgShellSession, BtwAccess, BtwAction, BtwPanel,
    CondenseField, CondenseFormAction, CondenseFormModal, CondenseOption, CondenseProgressWidget,
    GoalAction, GoalGateView, GoalJudgeAction, GoalJudgeViewer, GoalPopup, GoalSnapshot,
    GoalStatus, GoalWaitBarrier, JudgeTurnView, KeyEvent, McpAction, McpPanel, McpServerItem,
    McpServerStatus, MouseEvent, QuestionData, QuestionMode, QuestionOption, QuestionParams,
    QuestionnaireModal, QuestionnaireOutcome, QuestionnaireResult, SKIP_TIMEOUT_MS,
    SelectorOutcome, SubagentSummary, SubagentViewer, SubagentViewerAction, SubagentViewerTab,
    validate_question_params,
};
use serde_json::{Map, Value, json};

use crate::app::{AppCommand, AppState};
use crate::modals::NativeOverlayView;

/// First-class Metis floating overlay panel bound to a protocol `(view_id, generation)`.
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
        ui_request_ids: HashMap<String, String>,
    },
    CondenseForm {
        form: CondenseFormModal,
        decision_request_id: Option<String>,
    },
    Mcp(McpPanel),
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
                    extract_str(&payload.state, &["activeJudgeOpId", "activeOpId", "active_op_id"]);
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
                let servers = parse_mcp_servers(&payload.state);
                ActiveMetisPanel::Mcp(McpPanel::new(servers))
            }
            NativeViewKind::Unknown(k)
                if k.eq_ignore_ascii_case("pruner") || k.eq_ignore_ascii_case("condense") =>
            {
                ActiveMetisPanel::CondenseForm {
                    form: parse_condense_form(&payload.state),
                    decision_request_id: None,
                }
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

    pub fn apply_patch(&mut self, patch: ViewStatePatchPayload, theme: &Theme) {
        if patch.generation < self.generation {
            return;
        }
        self.generation = patch.generation;
        match &mut self.panel {
            ActiveMetisPanel::Btw(btw) => apply_btw_state(btw, &patch.patch, theme),
            ActiveMetisPanel::Goal {
                popup,
                original_objective,
            } => {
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
            }
            ActiveMetisPanel::Generic(ov) => ov.apply_patch(patch),
        }
    }
}

/// Build a native `QuestionnaireModal` from `decision.open` (`DecisionKind::Questionnaire`),
/// supporting both structured `DecisionField`s from `questionnaire.ts` (ignoring `global_note`
/// field and reading `defaultValue.header`) and JSON `QuestionParams` in `prefill`.
pub fn try_build_questionnaire(payload: &DecisionOpenPayload) -> Option<QuestionnaireModal> {
    let params = parse_question_params(payload)?;
    validate_question_params(&params).ok()?;
    let mut modal = QuestionnaireModal::new(payload.request_id.clone(), params);
    if let Some(dl) = payload.deadline_ms {
        let now_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        if dl > now_epoch_ms {
            modal.set_remaining_skip_ms(dl.saturating_sub(now_epoch_ms));
        } else if dl > 0 && dl <= SKIP_TIMEOUT_MS {
            modal.set_remaining_skip_ms(dl);
        }
    }
    Some(modal)
}

/// Check if a `DecisionKind::Form` payload represents the `/pruner` condense settings form.
pub fn is_pruner_form_decision(payload: &DecisionOpenPayload) -> bool {
    let title = payload.title.to_ascii_lowercase();
    title.contains("pruner") || title.contains("condense")
}

/// Build a `CondenseFormModal` from a `DecisionKind::Form` payload, preserving `kind: "text"`
/// fields (such as `protectedTools` / `protectedPaths`) as string values instead of booleans.
pub fn build_condense_form_from_decision(payload: &DecisionOpenPayload) -> CondenseFormModal {
    if payload.fields.is_empty() {
        return CondenseFormModal::default_pruner_form();
    }
    let fields: Vec<CondenseField> = payload
        .fields
        .iter()
        .map(|f| {
            let options: Vec<CondenseOption> = if !f.options.is_empty() {
                f.options
                    .iter()
                    .map(|o| CondenseOption {
                        value: json!(o.id),
                        label: o.label.clone(),
                    })
                    .collect()
            } else if f.kind.eq_ignore_ascii_case("boolean") {
                vec![
                    CondenseOption {
                        value: json!(true),
                        label: "ON".into(),
                    },
                    CondenseOption {
                        value: json!(false),
                        label: "OFF".into(),
                    },
                ]
            } else {
                // Text field (e.g. `protectedTools`, `protectedPaths`): preserve string type!
                let default_str = f
                    .default_value
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut opts = vec![CondenseOption {
                    value: json!(default_str),
                    label: if default_str.is_empty() {
                        "(none)".into()
                    } else {
                        default_str.clone()
                    },
                }];
                if !default_str.is_empty() {
                    opts.push(CondenseOption {
                        value: json!(""),
                        label: "(none)".into(),
                    });
                }
                opts
            };
            let selected = f
                .default_value
                .as_ref()
                .and_then(|def| {
                    options
                        .iter()
                        .position(|o| &o.value == def || (def.as_str() == Some(o.label.as_str())))
                })
                .unwrap_or(0);
            CondenseField {
                id: f.id.clone(),
                label: f.label.clone(),
                description: f.placeholder.clone().unwrap_or_default(),
                options,
                selected,
                default_index: selected,
            }
        })
        .collect();
    CondenseFormModal::new(fields)
}

/// Convert a `QuestionnaireOutcome` into `AppCommand`s (including fail-closed `DecisionReply`
/// on cancel/timeout and `$EDITOR` handoff).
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
            app.modals.questionnaire = None;
            vec![build_questionnaire_reply_cmd(request_id, result)]
        }
    }
}

/// Build the wire `decision.reply` envelope for a completed/cancelled/timed-out questionnaire,
/// encoding `values` keyed by `"q:<idx>"` and `"global_note"` to match
/// `mapDecisionReplyToQuestionnaireResult` in `src/tui-host/metis-bridges/questionnaire.ts`.
pub fn build_questionnaire_reply_cmd(
    request_id: String,
    result: QuestionnaireResult,
) -> AppCommand {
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
    AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
        None,
        None,
        Message::DecisionReply(DecisionReplyPayload {
            request_id,
            choice_id: None,
            confirmed: Some(!cancelled),
            value: None,
            values: Some(Value::Object(values_map)),
            cancelled,
            timed_out,
        }),
    )))
}

/// Handle a key event on the active `MetisOverlayEntry` (`BtwPanel`, `GoalPopup`, `GoalJudgeViewer`,
/// `SubagentViewer`, `CondenseFormModal`, `McpPanel`, or generic overlay).
pub fn handle_metis_overlay_key(app: &mut AppState, key: KeyEvent) -> Vec<AppCommand> {
    let Some(mut entry) = app.modals.overlays.pop() else {
        return Vec::new();
    };
    let mut keep = true;
    let mut cmds = Vec::new();

    match &mut entry.panel {
        ActiveMetisPanel::Btw(btw) => match btw.handle_key(key) {
            SelectorOutcome::Action(act) => {
                handle_btw_action(app, entry.generation, act, &mut keep, &mut cmds);
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::Goal {
            popup,
            original_objective,
        } => match popup.handle_key(key) {
            SelectorOutcome::Action(act) => {
                let goal_id = popup.goal.id.clone();
                handle_goal_action(
                    app,
                    entry.generation,
                    &goal_id,
                    original_objective,
                    act,
                    &mut keep,
                    &mut cmds,
                );
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::GoalJudge(viewer) => match viewer.handle_key(key) {
            SelectorOutcome::Action(GoalJudgeAction::CancelOp { op_id }) => {
                viewer.active_op_id = None;
                cmds.push(build_op_cancel_cmd(op_id, "goal_judge_esc"));
            }
            SelectorOutcome::Action(GoalJudgeAction::Close) | SelectorOutcome::Closed => {
                keep = false;
                cmds.push(build_action_cmd(
                    app,
                    "goal_judge",
                    entry.generation,
                    "close",
                    json!({}),
                ));
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::SubagentViewer {
            viewer,
            ui_request_ids,
        } => match viewer.handle_key(key) {
            SelectorOutcome::Action(act) => {
                handle_subagent_viewer_action(
                    app,
                    entry.generation,
                    ui_request_ids,
                    act,
                    &mut keep,
                    &mut cmds,
                );
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::CondenseForm {
            form,
            decision_request_id,
        } => match form.handle_key(key) {
            SelectorOutcome::Action(CondenseFormAction::Save(map)) => {
                keep = false;
                if let Some(req_id) = decision_request_id.take() {
                    cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                        None,
                        None,
                        Message::DecisionReply(DecisionReplyPayload {
                            request_id: req_id,
                            choice_id: None,
                            confirmed: Some(true),
                            value: None,
                            values: Some(Value::Object(map)),
                            cancelled: false,
                            timed_out: false,
                        }),
                    ))));
                } else {
                    cmds.push(build_action_cmd(
                        app,
                        "pruner",
                        entry.generation,
                        "save",
                        Value::Object(map),
                    ));
                }
                app.store
                    .push_notification(NotifyLevel::Info, "Pruner settings saved");
            }
            SelectorOutcome::Action(CondenseFormAction::Close) | SelectorOutcome::Closed => {
                keep = false;
                if let Some(req_id) = decision_request_id.take() {
                    cmds.push(AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
                        None,
                        None,
                        Message::DecisionReply(DecisionReplyPayload {
                            request_id: req_id,
                            choice_id: None,
                            confirmed: Some(false),
                            value: None,
                            values: None,
                            cancelled: true,
                            timed_out: false,
                        }),
                    ))));
                }
            }
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::Mcp(panel) => match panel.handle_key(key) {
            SelectorOutcome::Action(act) => {
                handle_mcp_action(app, entry.generation, act, &mut keep, &mut cmds);
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::Generic(ov) => match key.code {
            metis_tui_widgets::KeyCode::Esc | metis_tui_widgets::KeyCode::Char('q') => keep = false,
            metis_tui_widgets::KeyCode::Up | metis_tui_widgets::KeyCode::Char('k') => {
                ov.scroll_y = ov.scroll_y.saturating_sub(1);
            }
            metis_tui_widgets::KeyCode::Down | metis_tui_widgets::KeyCode::Char('j') => {
                ov.scroll_y = ov.scroll_y.saturating_add(1);
            }
            metis_tui_widgets::KeyCode::PageUp => ov.scroll_y = ov.scroll_y.saturating_sub(10),
            metis_tui_widgets::KeyCode::PageDown => ov.scroll_y = ov.scroll_y.saturating_add(10),
            _ => {}
        },
    }

    if keep {
        app.modals.overlays.push(entry);
    }
    cmds
}

/// Handle a mouse event on the active `MetisOverlayEntry`.
pub fn handle_metis_overlay_mouse(app: &mut AppState, event: MouseEvent) -> Vec<AppCommand> {
    let Some(mut entry) = app.modals.overlays.pop() else {
        return Vec::new();
    };
    let mut keep = true;
    let mut cmds = Vec::new();

    match &mut entry.panel {
        ActiveMetisPanel::Btw(btw) => match btw.handle_mouse(event) {
            SelectorOutcome::Action(act) => {
                handle_btw_action(app, entry.generation, act, &mut keep, &mut cmds);
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::Goal {
            popup,
            original_objective,
        } => match popup.handle_mouse(event) {
            SelectorOutcome::Action(act) => {
                let goal_id = popup.goal.id.clone();
                handle_goal_action(
                    app,
                    entry.generation,
                    &goal_id,
                    original_objective,
                    act,
                    &mut keep,
                    &mut cmds,
                );
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::GoalJudge(viewer) => match event.kind {
            metis_tui_widgets::MouseKind::WheelUp => {
                viewer.scroll = viewer.scroll.saturating_sub(3);
            }
            metis_tui_widgets::MouseKind::WheelDown => {
                viewer.scroll = viewer.scroll.saturating_add(3).min(viewer.lines().len());
            }
            _ => {}
        },
        ActiveMetisPanel::SubagentViewer {
            viewer,
            ui_request_ids,
        } => match viewer.handle_mouse(event) {
            SelectorOutcome::Action(act) => {
                handle_subagent_viewer_action(
                    app,
                    entry.generation,
                    ui_request_ids,
                    act,
                    &mut keep,
                    &mut cmds,
                );
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::Mcp(panel) => match panel.handle_mouse(event) {
            SelectorOutcome::Action(act) => {
                handle_mcp_action(app, entry.generation, act, &mut keep, &mut cmds);
            }
            SelectorOutcome::Closed => keep = false,
            SelectorOutcome::Handled | SelectorOutcome::Ignored => {}
        },
        ActiveMetisPanel::Generic(ov) => match event.kind {
            metis_tui_widgets::MouseKind::WheelUp => ov.scroll_y = ov.scroll_y.saturating_sub(3),
            metis_tui_widgets::MouseKind::WheelDown => ov.scroll_y = ov.scroll_y.saturating_add(3),
            _ => {}
        },
        ActiveMetisPanel::CondenseForm { .. } => {}
    }

    if keep {
        app.modals.overlays.push(entry);
    }
    cmds
}

/// Convert `BgShellAction` into an `AppCommand` matching `src/tui-host/metis-bridges/bg-shell.ts`.
pub fn handle_bg_shell_action(app: &mut AppState, action: BgShellAction) -> Vec<AppCommand> {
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

/// Apply `BgShellPanelState` (`open`, `folded`, `activeSessionId`, `sessions`) from `view.open` / `view.state_patch`.
pub fn apply_bg_shell_state(widget: &mut BackgroundShellWidget, state: &Value) {
    if state.get("sessions").is_some() || state.is_array() {
        widget.sessions = parse_bg_shells_json(state);
    }
    if let Some(folded) = state.get("folded").and_then(Value::as_bool) {
        widget.folded = folded;
    }
    if let Some(active_val) = state
        .get("activeSessionId")
        .or_else(|| state.get("active_session_id"))
    {
        widget.active_session_id = active_val.as_u64().map(|id| id as u32);
    }
}

/// Open `GoalJudgeViewer` when clicking a `goal-judge-summary` card in the transcript.
pub fn open_goal_judge_from_entry(app: &mut AppState, entry_id: &str) -> Vec<AppCommand> {
    let payload = app
        .store
        .doc
        .entries()
        .iter()
        .find(|e| e.id == entry_id)
        .and_then(|e| e.hydrated.as_ref())
        .and_then(|h| h.custom_payload.clone())
        .unwrap_or(Value::Null);

    let turn_id = extract_str(&payload, &["turnId", "turn_id"]).or_else(|| {
        payload
            .get("action")
            .and_then(|a| a.get("payload"))
            .and_then(|p| extract_str(p, &["turnId", "turn_id"]))
    });

    let turns = parse_judge_turns(&payload).unwrap_or_else(|| {
        let verdict = extract_str(&payload, &["verdict"]).unwrap_or_else(|| "summary".into());
        let reason = extract_str(&payload, &["reasoning", "reason", "summaryLine", "summary", "text"])
            .unwrap_or_else(|| format!("Judge summary for {entry_id}"));
        let next_step = extract_str(&payload, &["evidenceSummary", "nextStep", "next_step"]);
        vec![JudgeTurnView {
            turn: extract_u64(&payload, &["turn"]).unwrap_or(1) as u32,
            verdict,
            reason,
            next_step,
        }]
    });
    let title = extract_str(&payload, &["title"]).unwrap_or_else(|| "Goal Judge".into());
    let active_op_id = extract_str(&payload, &["activeJudgeOpId", "activeOpId", "active_op_id"]);
    app.modals.open_metis_overlay(MetisOverlayEntry {
        view_id: "goal_judge".into(),
        generation: 0,
        kind: NativeViewKind::Unknown("goal_judge".into()),
        panel: ActiveMetisPanel::GoalJudge(GoalJudgeViewer::new(title, turns, active_op_id)),
    });
    let action_payload = match turn_id {
        Some(tid) => json!({ "turnId": tid }),
        None => json!({}),
    };
    vec![build_action_cmd(
        app,
        "goal-judge-summary",
        0,
        "open_judge",
        action_payload,
    )]
}

/// Open `SubagentViewer` (`view_id: "agents"`, `target: "agents"`) for a clicked agent row.
pub fn open_subagent_viewer_for(app: &mut AppState, agent_id: String) -> Vec<AppCommand> {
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

/// Parse structured or compact text widget lines for `"metis-subagents"` into `Vec<SubagentSummary>`,
/// filtering out `"Subagents · ..."` headers and `"+N more active"` overflow lines.
pub fn parse_subagent_widget_lines(lines: &[String]) -> Vec<SubagentSummary> {
    if let Some(first) = lines.first()
        && let Ok(val) = serde_json::from_str::<Value>(first)
    {
        return parse_subagent_summaries_json(&val);
    }
    let joined = lines.join("\n");
    if let Ok(val) = serde_json::from_str::<Value>(&joined) {
        return parse_subagent_summaries_json(&val);
    }
    lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("● Subagents")
                || trimmed.starts_with("Subagents ·")
                || (trimmed.starts_with('+') && trimmed.ends_with("more active"))
            {
                return None;
            }
            let state = if trimmed.contains("waiting") || trimmed.contains("needs_input") {
                "needs_input"
            } else if trimmed.contains("running") {
                "running"
            } else if trimmed.contains("done") || trimmed.contains("completed") {
                "completed"
            } else {
                "running"
            };
            let name = trimmed
                .split(" · ")
                .next()
                .unwrap_or(trimmed)
                .trim()
                .chars()
                .take(32)
                .collect();
            Some(SubagentSummary {
                id: format!("agent-{}", idx + 1),
                name,
                state: state.to_string(),
                active_tools: Vec::new(),
                tool_uses: 0,
                total_tokens: 0,
                thinking: trimmed.contains("thinking"),
                elapsed_secs: 0,
                running_elapsed_ms: 0,
            })
        })
        .collect()
}

/// Parse structured or text lines for `"codex-background-bashes"` / `NativeViewKind::BgShell`.
pub fn parse_bg_shell_lines(lines: &[String]) -> Vec<BgShellSession> {
    if let Some(first) = lines.first()
        && let Ok(val) = serde_json::from_str::<Value>(first)
    {
        return parse_bg_shells_json(&val);
    }
    let joined = lines.join("\n");
    if let Ok(val) = serde_json::from_str::<Value>(&joined) {
        return parse_bg_shells_json(&val);
    }
    lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(BgShellSession {
                id: (idx + 1) as u32,
                command: trimmed.to_string(),
                running: !trimmed.contains("exited") && !trimmed.contains("failed"),
                terminating: trimmed.contains("terminating"),
                exit_code: if trimmed.contains("exited 0") { Some(0) } else { None },
                output_tail: String::new(),
                updated_ago_secs: 0,
            })
        })
        .collect()
}

/// Parse JSON payload for `NativeViewKind::BgShell` (`BgShellSessionState` with `status` & `tailLines`
/// or legacy `running`/`outputTail`).
pub fn parse_bg_shells_json(val: &Value) -> Vec<BgShellSession> {
    let arr = val
        .as_array()
        .or_else(|| val.get("sessions").and_then(Value::as_array))
        .or_else(|| val.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let status_str = item.get("status").and_then(Value::as_str);
            let (running, terminating) = match status_str {
                Some("running") => (true, false),
                Some("terminating") => (true, true),
                Some("exited") | Some("failed") => (false, false),
                _ => (
                    item.get("running").and_then(Value::as_bool).unwrap_or(true),
                    item.get("terminating")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
            };
            let output_tail = item
                .get("tailLines")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .or_else(|| extract_str(item, &["outputTail", "output_tail", "output"]))
                .unwrap_or_default();
            BgShellSession {
                id: extract_u64(item, &["id", "sessionId"]).unwrap_or((idx + 1) as u64) as u32,
                command: extract_str(item, &["command", "cmd"]).unwrap_or_default(),
                running,
                terminating,
                exit_code: item
                    .get("exitCode")
                    .or_else(|| item.get("exit_code"))
                    .and_then(Value::as_i64)
                    .map(|c| c as i32),
                output_tail,
                updated_ago_secs: extract_u64(item, &["updatedAgoSecs", "updated_ago_secs"])
                    .unwrap_or(0),
            }
        })
        .collect()
}

/// Parse `"metis-condense-progress"` / `"pruner-progress"` widget or `"metis-condense"` status.
pub fn parse_condense_progress(text: &str) -> CondenseProgressWidget {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        return CondenseProgressWidget {
            active: val.get("active").and_then(Value::as_bool).unwrap_or(true),
            phase: extract_str(&val, &["phase", "stage"]).unwrap_or_else(|| "context".into()),
            completed: extract_u64(&val, &["completed", "done"]).unwrap_or(0) as u32,
            total: extract_u64(&val, &["total"]).unwrap_or(1) as u32,
            saved_tokens: extract_u64(&val, &["savedTokens", "saved_tokens"]).unwrap_or(0),
        };
    }
    let trimmed = text.trim();
    let active = !trimmed.is_empty() && !trimmed.to_ascii_lowercase().contains("idle");
    CondenseProgressWidget {
        active,
        phase: trimmed.to_string(),
        completed: 0,
        total: 0,
        saved_tokens: 0,
    }
}

/// Dispatch Metis feature slash commands (`/btw`, `/goal`, `/mcp`, `/pruner`, `/agents`).
pub fn dispatch_metis_slash_command(
    app: &mut AppState,
    head: &str,
    arg: &str,
) -> Option<Vec<AppCommand>> {
    match head {
        "/btw" => {
            let mut btw = BtwPanel::new();
            if !arg.is_empty() {
                btw.rows.push(plain_styled_row(&format!("› {arg}"), &app.theme));
                btw.status = "running".into();
            }
            app.modals.open_metis_overlay(MetisOverlayEntry {
                view_id: "btw".into(),
                generation: 0,
                kind: NativeViewKind::Btw,
                panel: ActiveMetisPanel::Btw(btw),
            });
            let payload = if arg.is_empty() {
                json!({})
            } else {
                json!({ "question": arg })
            };
            Some(vec![build_action_cmd(app, "btw", 0, "open", payload)])
        }
        "/goal" => {
            let payload = if arg.is_empty() {
                json!({})
            } else {
                json!({ "objective": arg })
            };
            Some(vec![build_action_cmd(app, "goal", 0, "open", payload)])
        }
        "/mcp" => {
            app.modals.open_metis_overlay(MetisOverlayEntry {
                view_id: "mcp".into(),
                generation: 0,
                kind: NativeViewKind::Mcp,
                panel: ActiveMetisPanel::Mcp(McpPanel::new(Vec::new())),
            });
            Some(vec![build_action_cmd(app, "mcp", 0, "open", json!({}))])
        }
        "/pruner" => {
            app.modals.open_metis_overlay(MetisOverlayEntry {
                view_id: "pruner".into(),
                generation: 0,
                kind: NativeViewKind::Unknown("pruner".into()),
                panel: ActiveMetisPanel::CondenseForm {
                    form: CondenseFormModal::default_pruner_form(),
                    decision_request_id: None,
                },
            });
            Some(vec![build_action_cmd(app, "pruner", 0, "open", json!({}))])
        }
        "/agents" => {
            let first_id = app
                .store
                .subagent_widget
                .agents
                .first()
                .map(|a| a.id.clone())
                .unwrap_or_default();
            Some(open_subagent_viewer_for(app, first_id))
        }
        _ => None,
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
            cmds.push(build_action_cmd(
                app,
                "btw",
                generation,
                "prompt",
                json!({ "text": text }),
            ));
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
            let prev = original_objective.clone();
            *original_objective = objective.clone();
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

fn handle_subagent_viewer_action(
    app: &mut AppState,
    generation: u64,
    ui_request_ids: &HashMap<String, String>,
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
            body.insert("answer".into(), json!(text));
            if let Some(req_id) = ui_request_ids.get(&agent_id) {
                body.insert("uiRequestId".into(), json!(req_id));
            }
            cmds.push(build_action_cmd(
                app,
                "agents",
                generation,
                "answer",
                Value::Object(body),
            ));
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
            cmds.push(build_action_cmd(
                app,
                "mcp",
                generation,
                "reconnect",
                json!({ "server": server }),
            ));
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
        McpAction::Close => {
            *keep = false;
            cmds.push(build_action_cmd(app, "mcp", generation, "close", json!({})));
        }
    }
}

fn build_action_cmd(
    app: &mut AppState,
    target: &str,
    generation: u64,
    kind: &str,
    payload: Value,
) -> AppCommand {
    let req_id = app.next_req_id("act");
    AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
        Some(req_id),
        None,
        Message::Action(ActionPayload {
            target: target.to_string(),
            generation,
            kind: kind.to_string(),
            payload,
        }),
    )))
}

fn build_op_cancel_cmd(target_request_id: String, reason: &str) -> AppCommand {
    AppCommand::SendEnvelope(Box::new(WireEnvelope::control(
        None,
        None,
        Message::OpCancel(OpCancelPayload {
            target_request_id,
            reason: Some(reason.to_string()),
        }),
    )))
}

fn parse_question_params(payload: &DecisionOpenPayload) -> Option<QuestionParams> {
    if let Some(raw) = payload.prefill.as_deref()
        && let Ok(mut parsed) = serde_json::from_str::<QuestionParams>(raw)
    {
        if payload.deadline_ms.is_some() {
            parsed.mode = QuestionMode::Skip;
        }
        return Some(parsed);
    }

    let questions: Vec<QuestionData> = payload
        .fields
        .iter()
        .filter(|f| f.id != "global_note" && !f.options.is_empty())
        .map(|f| {
            let header = f
                .default_value
                .as_ref()
                .and_then(|v| v.get("header").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.chars().take(16).collect())
                .unwrap_or_else(|| f.id.chars().take(16).collect());
            let multi_select = f.kind.eq_ignore_ascii_case("multi_select")
                || f.kind.eq_ignore_ascii_case("multi")
                || f.default_value
                    .as_ref()
                    .and_then(|v| v.get("multiSelect").and_then(Value::as_bool))
                    .unwrap_or(false);
            let options: Vec<QuestionOption> = f
                .options
                .iter()
                .map(|o| QuestionOption {
                    label: o.label.clone(),
                    description: o.description.clone().unwrap_or_default(),
                    preview: o.preview_markdown.clone(),
                })
                .collect();
            QuestionData {
                question: f.label.clone(),
                header,
                options,
                multi_select,
            }
        })
        .collect();
    if questions.is_empty() {
        return None;
    }
    let mode = if payload.deadline_ms.is_some() {
        QuestionMode::Skip
    } else {
        QuestionMode::Blocking
    };
    Some(QuestionParams { questions, mode })
}

fn apply_btw_state(btw: &mut BtwPanel, state: &Value, theme: &Theme) {
    if let Some(acc) = extract_str(state, &["access", "mode"]) {
        btw.access = if acc.to_ascii_lowercase().contains("write") {
            BtwAccess::ReadWrite
        } else {
            BtwAccess::ReadOnly
        };
    }
    if let Some(status) = extract_str(state, &["status"]) {
        let busy = state.get("busy").and_then(Value::as_bool).unwrap_or(false);
        let tools_hint = state
            .get("activeTools")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
            .filter(|s| !s.is_empty());
        btw.status = match (busy, tools_hint) {
            (true, Some(tools)) => format!("{status} [{tools}]"),
            _ => status,
        };
    }
    if state.get("thread").is_some() || state.get("pendingQuestion").is_some() {
        let mut rows = Vec::new();
        if let Some(thread) = state.get("thread").and_then(Value::as_array) {
            for item in thread {
                if let Some(q) = extract_str(item, &["question"]) {
                    rows.push(plain_styled_row(&format!("› {q}"), theme));
                }
                if let Some(ans) = extract_str(item, &["answer"])
                    && !ans.is_empty()
                {
                    for line in ans.lines() {
                        rows.push(plain_styled_row(line, theme));
                    }
                }
                if let Some(err) = extract_str(item, &["error"])
                    && !err.is_empty()
                {
                    rows.push(plain_styled_row(&format!("Error: {err}"), theme));
                }
            }
        }
        if let Some(pending) = state.get("pendingQuestion").and_then(Value::as_str)
            && !pending.is_empty()
        {
            rows.push(plain_styled_row(&format!("› {pending}"), theme));
            rows.push(plain_styled_row("…", theme));
        }
        btw.rows = rows;
    } else if let Some(lines) = state
        .get("lines")
        .or_else(|| state.get("rows"))
        .or_else(|| state.get("messages"))
        .and_then(Value::as_array)
    {
        btw.rows = lines
            .iter()
            .filter_map(|item| {
                if let Some(s) = item.as_str() {
                    Some(plain_styled_row(s, theme))
                } else {
                    let role = extract_str(item, &["role"]).unwrap_or_default();
                    let text = extract_str(item, &["text", "content"])?;
                    let line = if role.is_empty() {
                        text
                    } else {
                        format!("{role}: {text}")
                    };
                    Some(plain_styled_row(&line, theme))
                }
            })
            .collect();
    }
}

fn build_goal_or_judge_panel(title: &str, state: &Value) -> ActiveMetisPanel {
    if state.get("view").and_then(Value::as_str) == Some("judge") || state.get("turns").is_some() {
        let turns = parse_judge_turns(state).unwrap_or_default();
        let active_op_id = extract_str(state, &["activeJudgeOpId", "activeOpId", "active_op_id"]);
        let t = extract_str(state, &["title"]).unwrap_or_else(|| title.to_string());
        return ActiveMetisPanel::GoalJudge(GoalJudgeViewer::new(t, turns, active_op_id));
    }
    let goal_obj = state.get("goal").filter(|g| g.is_object()).unwrap_or(state);
    let mut snapshot = GoalSnapshot {
        id: extract_str(goal_obj, &["id", "goalId"]).unwrap_or_else(|| "goal-1".into()),
        objective: extract_str(goal_obj, &["objective", "title"])
            .unwrap_or_else(|| title.to_string()),
        status: parse_goal_status(goal_obj.get("status").and_then(Value::as_str)),
        contract: None,
        gates: Vec::new(),
        last_judge_verdict: None,
        last_judge_reason: None,
        last_judge_next_step: None,
        wait_barrier: None,
        notes: Vec::new(),
        active_op_id: None,
    };
    apply_goal_patch(&mut snapshot, state);
    let original_objective = snapshot.objective.clone();
    ActiveMetisPanel::Goal {
        popup: Box::new(GoalPopup::new(snapshot)),
        original_objective,
    }
}

fn apply_goal_patch(goal: &mut GoalSnapshot, root: &Value) {
    let v = root.get("goal").filter(|g| g.is_object()).unwrap_or(root);
    if let Some(id) = extract_str(v, &["id", "goalId"]) {
        goal.id = id;
    }
    if let Some(obj) = extract_str(v, &["objective"]) {
        goal.objective = obj;
    }
    if let Some(st) = v.get("status").and_then(Value::as_str) {
        goal.status = parse_goal_status(Some(st));
    }
    if let Some(c) = v.get("contract") {
        goal.contract = if c.is_null() {
            None
        } else if let Some(s) = c.as_str() {
            Some(s.to_string())
        } else {
            serde_json::to_string(c).ok()
        };
    }
    if let Some(gates) = v.get("gates").and_then(Value::as_array) {
        goal.gates = gates
            .iter()
            .map(|g| GoalGateView {
                mode: extract_str(g, &["mode"]).unwrap_or_else(|| "check".into()),
                command: extract_str(g, &["command", "cmd"]).unwrap_or_default(),
                status: extract_str(g, &["status"]),
            })
            .collect();
    }
    if let Some(summary) = v.get("lastJudgeSummary") {
        if let Some(s) = summary.as_str() {
            goal.last_judge_reason = Some(s.to_string());
        } else if summary.is_object() {
            if let Some(vd) = extract_str(summary, &["verdict"]) {
                goal.last_judge_verdict = Some(vd);
            }
            if let Some(rs) = extract_str(summary, &["summaryLine", "reasoning", "reason"]) {
                goal.last_judge_reason = Some(rs);
            }
            if let Some(nx) = extract_str(summary, &["nextStep", "evidenceSummary"]) {
                goal.last_judge_next_step = Some(nx);
            }
        }
    }
    if let Some(verdict) = extract_str(v, &["lastJudgeVerdict", "last_judge_verdict"]) {
        goal.last_judge_verdict = Some(verdict);
    }
    if let Some(reason) = extract_str(v, &["lastJudgeReason", "last_judge_reason"]) {
        goal.last_judge_reason = Some(reason);
    }
    if let Some(next) = extract_str(v, &["lastJudgeNextStep", "last_judge_next_step"]) {
        goal.last_judge_next_step = Some(next);
    }
    if let Some(wb) = v.get("waitBarrier").or_else(|| v.get("wait_barrier")) {
        if wb.is_null() {
            goal.wait_barrier = None;
        } else {
            goal.wait_barrier = Some(GoalWaitBarrier {
                kind: extract_str(wb, &["kind"]).unwrap_or_else(|| "wait".into()),
                reason: extract_str(wb, &["reason"]).unwrap_or_default(),
                remaining_secs: extract_u64(wb, &["remainingSecs", "remaining_secs"]).unwrap_or(0),
            });
        }
    }
    if let Some(notes) = v.get("notes").and_then(Value::as_array) {
        goal.notes = notes
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();
    }
    if root.get("activeGateOpId").is_some()
        || root.get("activeJudgeOpId").is_some()
        || root.get("activeOpId").is_some()
        || root.get("active_op_id").is_some()
    {
        goal.active_op_id = extract_str(
            root,
            &["activeGateOpId", "activeJudgeOpId", "activeOpId", "active_op_id"],
        );
    }
}

fn parse_goal_status(raw: Option<&str>) -> GoalStatus {
    match raw.unwrap_or("active").to_ascii_lowercase().as_str() {
        "paused" => GoalStatus::Paused,
        "blocked" => GoalStatus::Blocked,
        "complete" | "completed" => GoalStatus::Complete,
        "usage_limited" | "usagelimited" => GoalStatus::UsageLimited,
        "budget_limited" | "budgetlimited" => GoalStatus::BudgetLimited,
        _ => GoalStatus::Active,
    }
}

fn parse_judge_turns(v: &Value) -> Option<Vec<JudgeTurnView>> {
    let arr = v
        .get("turns")
        .or_else(|| v.get("judgeTurns"))
        .and_then(Value::as_array)?;
    let turns = arr
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let reason = extract_str(item, &["reasoning", "reason", "summaryLine", "summary"])
                .unwrap_or_default();
            let next_step = extract_str(item, &["evidenceSummary", "nextStep", "next_step"]);
            JudgeTurnView {
                turn: extract_u64(item, &["turn"]).unwrap_or((idx + 1) as u64) as u32,
                verdict: extract_str(item, &["verdict"]).unwrap_or_else(|| "continue".into()),
                reason,
                next_step,
            }
        })
        .collect();
    Some(turns)
}

fn parse_subagent_summaries_json(v: &Value) -> Vec<SubagentSummary> {
    let arr = v
        .as_array()
        .or_else(|| v.get("agents").and_then(Value::as_array))
        .or_else(|| v.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| SubagentSummary {
            id: extract_str(item, &["id", "agentId"])
                .unwrap_or_else(|| format!("agent-{}", idx + 1)),
            name: extract_str(item, &["name", "label"]).unwrap_or_else(|| "subagent".into()),
            state: extract_str(item, &["state", "status"]).unwrap_or_else(|| "running".into()),
            active_tools: item
                .get("activeTools")
                .or_else(|| item.get("active_tools"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
                .unwrap_or_default(),
            tool_uses: extract_u64(item, &["toolUses", "tool_uses"]).unwrap_or(0) as u32,
            total_tokens: extract_u64(item, &["totalTokens", "total_tokens"]).unwrap_or(0),
            thinking: item.get("thinking").and_then(Value::as_bool).unwrap_or(false),
            elapsed_secs: extract_u64(item, &["elapsedSecs", "elapsed_secs"]).unwrap_or(0),
            running_elapsed_ms: extract_u64(item, &["runningElapsedMs", "running_elapsed_ms"])
                .unwrap_or(0),
        })
        .collect()
}

fn parse_subagent_viewer(v: &Value, theme: &Theme) -> (SubagentViewer, HashMap<String, String>) {
    let mut tabs = parse_subagent_tabs(v, theme);
    apply_subagent_inspection(&mut tabs, v, theme);
    let ui_request_ids = extract_subagent_ui_request_ids(v);
    let initial = extract_str(v, &["selectedAgentId", "activeAgentId", "initialAgentId", "agentId"]);
    (SubagentViewer::new(tabs, initial.as_deref()), ui_request_ids)
}

fn apply_subagent_viewer_patch(
    viewer: &mut SubagentViewer,
    ui_request_ids: &mut HashMap<String, String>,
    patch: &Value,
    theme: &Theme,
) {
    let new_req_ids = extract_subagent_ui_request_ids(patch);
    if !new_req_ids.is_empty() || patch.get("notices").is_some() {
        *ui_request_ids = new_req_ids;
    }
    let mut tabs = parse_subagent_tabs(patch, theme);
    if !tabs.is_empty() {
        // Preserve already-loaded rows per agent when patch carries agent list + optional inspection.
        for tab in &mut tabs {
            if tab.rows.is_empty()
                && let Some(prev) = viewer.tabs.iter().find(|t| t.agent_id == tab.agent_id)
            {
                tab.rows = prev.rows.clone();
                tab.next_cursor = prev.next_cursor;
                tab.scroll = prev.scroll;
            }
        }
        apply_subagent_inspection(&mut tabs, patch, theme);
        let cur_id = viewer.active().map(|t| t.agent_id.clone());
        viewer.tabs = tabs;
        if let Some(id) = extract_str(patch, &["selectedAgentId", "activeAgentId", "agentId"]).or(cur_id)
            && let Some(pos) = viewer.tabs.iter().position(|t| t.agent_id == id)
        {
            viewer.active_tab = pos;
        }
        viewer.active_tab = viewer.active_tab.min(viewer.tabs.len().saturating_sub(1));
        return;
    }
    apply_subagent_inspection(&mut viewer.tabs, patch, theme);
    if let Some(agent_id) = extract_str(patch, &["selectedAgentId", "agentId", "id"])
        && let Some(tab) = viewer.tabs.iter_mut().find(|t| t.agent_id == agent_id)
    {
        if let Some(st) = extract_str(patch, &["state", "status"]) {
            tab.state = st;
        }
        if let Some(lines) = patch.get("lines").and_then(Value::as_array) {
            for l in lines.iter().filter_map(Value::as_str) {
                tab.rows.push(plain_styled_row(l, theme));
            }
        }
        if let Some(cursor) = extract_u64(patch, &["nextCursor", "next_cursor"]) {
            tab.next_cursor = Some(cursor);
        }
    }
}

fn apply_subagent_inspection(tabs: &mut [SubagentViewerTab], v: &Value, theme: &Theme) {
    let Some(insp) = v.get("inspection").filter(|x| x.is_object()) else {
        return;
    };
    let Some(agent_id) = extract_str(insp, &["agentId", "id"]) else {
        return;
    };
    let Some(tab) = tabs.iter_mut().find(|t| t.agent_id == agent_id) else {
        return;
    };
    let mut rows = Vec::new();
    if let Some(entries) = insp.get("entries").and_then(Value::as_array) {
        for entry in entries {
            let line = if let Some(s) = entry.as_str() {
                s.to_string()
            } else if let Some(txt) = extract_str(entry, &["text", "message", "summary", "content"]) {
                let role = extract_str(entry, &["role", "kind", "type"]).unwrap_or_default();
                if role.is_empty() { txt } else { format!("{role}: {txt}") }
            } else {
                serde_json::to_string(entry).unwrap_or_default()
            };
            for sub in line.lines() {
                rows.push(plain_styled_row(sub, theme));
            }
        }
    }
    if insp.get("loading").and_then(Value::as_bool) == Some(true) {
        rows.push(plain_styled_row("Loading inspection…", theme));
    }
    if let Some(err) = extract_str(insp, &["error"])
        && !err.is_empty()
    {
        rows.push(plain_styled_row(&format!("Error: {err}"), theme));
    }
    if insp.get("truncated").and_then(Value::as_bool) == Some(true) {
        rows.push(plain_styled_row("(older entries truncated)", theme));
    }
    tab.rows = rows;
    tab.next_cursor = insp
        .get("cursor")
        .and_then(|c| c.as_u64().or_else(|| (!c.is_null()).then_some(1)));
}

fn extract_subagent_ui_request_ids(v: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(notices) = v.get("notices").and_then(Value::as_array) {
        for n in notices {
            if let (Some(aid), Some(uid)) = (
                extract_str(n, &["agentId", "id"]),
                extract_str(n, &["uiRequestId", "ui_request_id"]),
            ) {
                map.insert(aid, uid);
            }
        }
    }
    map
}

fn parse_subagent_tabs(v: &Value, theme: &Theme) -> Vec<SubagentViewerTab> {
    let arr = v
        .get("tabs")
        .or_else(|| v.get("agents"))
        .and_then(Value::as_array);
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let rows = item
                .get("lines")
                .or_else(|| item.get("rows"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| plain_styled_row(s, theme))
                        .collect()
                })
                .unwrap_or_default();
            SubagentViewerTab {
                agent_id: extract_str(item, &["agentId", "id"])
                    .unwrap_or_else(|| format!("agent-{}", idx + 1)),
                name: extract_str(item, &["name", "label"]).unwrap_or_else(|| "subagent".into()),
                state: extract_str(item, &["state", "status"]).unwrap_or_else(|| "running".into()),
                model: extract_str(item, &["model"]),
                rows,
                next_cursor: extract_u64(item, &["nextCursor", "next_cursor"]),
                scroll: 0,
            }
        })
        .collect()
}

fn parse_condense_form(v: &Value) -> CondenseFormModal {
    let mut form = CondenseFormModal::default_pruner_form();
    apply_condense_values(&mut form, v);
    form
}

fn apply_condense_values(form: &mut CondenseFormModal, v: &Value) {
    let obj = v.get("values").unwrap_or(v);
    let Some(map) = obj.as_object() else {
        return;
    };
    for field in &mut form.fields {
        if let Some(val) = map.get(&field.id)
            && let Some(pos) = field.options.iter().position(|o| &o.value == val)
        {
            field.selected = pos;
        }
    }
}

fn parse_mcp_servers(v: &Value) -> Vec<McpServerItem> {
    let arr = v
        .as_array()
        .or_else(|| v.get("servers").and_then(Value::as_array))
        .or_else(|| v.get("items").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = extract_str(item, &["name", "id"])?;
            let transport = extract_str(item, &["transport"]).unwrap_or_else(|| "stdio".into());
            let status_raw =
                extract_str(item, &["status", "state"]).unwrap_or_else(|| "disconnected".into());
            let status_lower = status_raw.to_ascii_lowercase();
            let status = match status_lower.as_str() {
                "connected" => McpServerStatus::Connected,
                "connecting" => McpServerStatus::Connecting,
                "auth_required" | "auth required" | "authrequired" => McpServerStatus::AuthRequired,
                "disconnected" | "disabled" => McpServerStatus::Disconnected,
                _ => McpServerStatus::Error(extract_str(item, &["error"]).unwrap_or(status_raw)),
            };
            let tools: Vec<String> = item
                .get("tools")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|t| {
                            t.as_str()
                                .map(ToString::to_string)
                                .or_else(|| extract_str(t, &["name"]))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let tool_count = extract_u64(item, &["toolsCount", "toolCount", "tool_count"])
                .map(|n| n as usize)
                .unwrap_or(tools.len());
            let resource_count =
                extract_u64(item, &["resourceCount", "resource_count"]).unwrap_or(0) as usize;
            let enabled = item
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(status_lower != "disabled");
            Some(McpServerItem {
                name,
                transport,
                status,
                enabled,
                tool_count,
                resource_count,
                tools,
            })
        })
        .collect()
}

fn plain_styled_row(line: &str, theme: &Theme) -> StyledRow {
    StyledRow::from_parts(
        vec![(
            StyledSpan::new(
                line.to_string(),
                Style::new().fg(theme.color(ThemeToken::Text)),
            ),
            CopySpanKind::Literal(line.to_string()),
        )],
        RowBreakKind::HardNewline,
    )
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
