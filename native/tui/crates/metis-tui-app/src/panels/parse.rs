use std::collections::HashMap;

use metis_tui_protocol::DecisionOpenPayload;
use metis_tui_render::{CopySpanKind, RowBreakKind, StyledRow, StyledSpan, Theme, ThemeToken};
use metis_tui_widgets::{
    BgShellSession, BtwAccess, BtwPanel, CondenseFormModal, CondenseProgressWidget, CpActionSpec,
    CpDetailField, CpDetailSection, CpFieldEditor, CpItem, CustomProvidersState, GoalGateView,
    GoalJudgeViewer, GoalPopup, GoalSnapshot, GoalStatus, GoalWaitBarrier, JudgeTurnView,
    McpServerItem, McpServerStatus, QuestionData, QuestionMode, QuestionOption, QuestionParams,
    SubagentSummary, SubagentViewer, SubagentViewerTab,
};
use serde_json::Value;

use crate::json_util::{array_field, bool_field, i32_field, parse_lines_json, str_field, u64_field};

use super::ActiveMetisPanel;

pub fn parse_subagent_widget_lines(lines: &[String]) -> Vec<SubagentSummary> {
    if let Some(val) = parse_lines_json(lines) {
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

pub fn parse_bg_shell_lines(lines: &[String]) -> Vec<BgShellSession> {
    if let Some(val) = parse_lines_json(lines) {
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

pub fn parse_bg_shells_json(val: &Value) -> Vec<BgShellSession> {
    let Some(items) = array_field(val, &["sessions", "items"]) else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let (running, terminating) = match item.get("status").and_then(Value::as_str) {
                Some("running") => (true, false),
                Some("terminating") => (true, true),
                Some("exited" | "failed") => (false, false),
                _ => (
                    bool_field(item, &["running"]).unwrap_or(true),
                    bool_field(item, &["terminating"]).unwrap_or(false),
                ),
            };
            let output_tail = item
                .get("tailLines")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"))
                .or_else(|| str_field(item, &["outputTail", "output_tail", "output"]))
                .unwrap_or_default();
            BgShellSession {
                id: u64_field(item, &["id", "sessionId"]).unwrap_or((idx + 1) as u64) as u32,
                command: str_field(item, &["command", "cmd"]).unwrap_or_default(),
                running,
                terminating,
                exit_code: i32_field(item, &["exitCode", "exit_code"]),
                output_tail,
                updated_ago_secs: u64_field(item, &["updatedAgoSecs", "updated_ago_secs"]).unwrap_or(0),
            }
        })
        .collect()
}

pub fn parse_condense_progress(text: &str) -> CondenseProgressWidget {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        return CondenseProgressWidget {
            active: bool_field(&val, &["active"]).unwrap_or(true),
            phase: str_field(&val, &["phase", "stage"]).unwrap_or_else(|| "context".into()),
            completed: u64_field(&val, &["completed", "done"]).unwrap_or(0) as u32,
            total: u64_field(&val, &["total"]).unwrap_or(1) as u32,
            saved_tokens: u64_field(&val, &["savedTokens", "saved_tokens"]).unwrap_or(0),
        };
    }
    let trimmed = text.trim();
    CondenseProgressWidget {
        active: !trimmed.is_empty() && !trimmed.to_ascii_lowercase().contains("idle"),
        phase: trimmed.to_string(),
        completed: 0,
        total: 0,
        saved_tokens: 0,
    }
}

pub(super) fn parse_question_params(payload: &DecisionOpenPayload) -> Option<QuestionParams> {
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
                .and_then(|v| str_field(v, &["header"]))
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.chars().take(16).collect())
                .unwrap_or_else(|| f.id.chars().take(16).collect());
            let multi_select = f.kind.eq_ignore_ascii_case("multi_select")
                || f.kind.eq_ignore_ascii_case("multi")
                || f.default_value
                    .as_ref()
                    .and_then(|v| bool_field(v, &["multiSelect"]))
                    .unwrap_or(false);
            let options = f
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

pub(super) fn apply_btw_state(btw: &mut BtwPanel, state: &Value, theme: &Theme) {
    if let Some(acc) = str_field(state, &["access", "mode"]) {
        btw.access = if acc.to_ascii_lowercase().contains("write") {
            BtwAccess::ReadWrite
        } else {
            BtwAccess::ReadOnly
        };
    }
    if let Some(busy) = bool_field(state, &["busy"]) {
        btw.busy = busy;
    }
    if let Some(status) = str_field(state, &["status"]) {
        let busy = bool_field(state, &["busy"]).unwrap_or(btw.busy);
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
    if let Some(draft) = str_field(state, &["draft"])
        && !draft.is_empty()
        && btw.draft.text().trim().is_empty()
    {
        btw.draft.set_text(draft);
    }
    if state.get("thread").is_some() || state.get("pendingQuestion").is_some() {
        let mut rows = Vec::new();
        if let Some(thread) = state.get("thread").and_then(Value::as_array) {
            for item in thread {
                if let Some(q) = str_field(item, &["question"]) {
                    rows.push(plain_styled_row(&format!("› {q}"), theme));
                }
                if let Some(ans) = str_field(item, &["answer"])
                    && !ans.is_empty()
                {
                    for line in ans.lines() {
                        rows.push(plain_styled_row(line, theme));
                    }
                }
                if let Some(err) = str_field(item, &["error"])
                    && !err.is_empty()
                {
                    rows.push(plain_styled_row(&format!("Error: {err}"), theme));
                }
            }
        }
        if let Some(pending) = str_field(state, &["pendingQuestion"])
            && !pending.is_empty()
        {
            rows.push(plain_styled_row(&format!("› {pending}"), theme));
            rows.push(plain_styled_row("…", theme));
        }
        btw.rows = rows;
    } else if let Some(lines) = array_field(state, &["lines", "rows", "messages"]) {
        btw.rows = lines
            .iter()
            .filter_map(|item| {
                if let Some(s) = item.as_str() {
                    Some(plain_styled_row(s, theme))
                } else {
                    let role = str_field(item, &["role"]).unwrap_or_default();
                    let text = str_field(item, &["text", "content"])?;
                    let line = if role.is_empty() { text } else { format!("{role}: {text}") };
                    Some(plain_styled_row(&line, theme))
                }
            })
            .collect();
    }
}

pub(super) fn build_goal_or_judge_panel(title: &str, state: &Value) -> ActiveMetisPanel {
    if state.get("view").and_then(Value::as_str) == Some("judge") || state.get("turns").is_some() {
        let turns = parse_judge_turns(state).unwrap_or_default();
        let active_op_id = str_field(state, &["activeJudgeOpId", "activeOpId", "active_op_id"]);
        let t = str_field(state, &["title"]).unwrap_or_else(|| title.to_string());
        return ActiveMetisPanel::GoalJudge(GoalJudgeViewer::new(t, turns, active_op_id));
    }
    let goal_obj = state.get("goal").filter(|g| g.is_object()).unwrap_or(state);
    let mut snapshot = GoalSnapshot {
        id: str_field(goal_obj, &["id", "goalId"]).unwrap_or_else(|| "goal-1".into()),
        objective: str_field(goal_obj, &["objective", "title"]).unwrap_or_else(|| title.to_string()),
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

pub(super) fn apply_goal_patch(goal: &mut GoalSnapshot, root: &Value) {
    let v = root.get("goal").filter(|g| g.is_object()).unwrap_or(root);
    if let Some(id) = str_field(v, &["id", "goalId"]) {
        goal.id = id;
    }
    if let Some(obj) = str_field(v, &["objective"]) {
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
                mode: str_field(g, &["mode"]).unwrap_or_else(|| "check".into()),
                command: str_field(g, &["command", "cmd"]).unwrap_or_default(),
                status: str_field(g, &["status"]),
            })
            .collect();
    }
    if let Some(summary) = v.get("lastJudgeSummary") {
        if let Some(s) = summary.as_str() {
            goal.last_judge_reason = Some(s.to_string());
        } else if summary.is_object() {
            if let Some(vd) = str_field(summary, &["verdict"]) {
                goal.last_judge_verdict = Some(vd);
            }
            if let Some(rs) = str_field(summary, &["summaryLine", "reasoning", "reason"]) {
                goal.last_judge_reason = Some(rs);
            }
            if let Some(nx) = str_field(summary, &["nextStep", "evidenceSummary"]) {
                goal.last_judge_next_step = Some(nx);
            }
        }
    }
    if let Some(verdict) = str_field(v, &["lastJudgeVerdict", "last_judge_verdict"]) {
        goal.last_judge_verdict = Some(verdict);
    }
    if let Some(reason) = str_field(v, &["lastJudgeReason", "last_judge_reason"]) {
        goal.last_judge_reason = Some(reason);
    }
    if let Some(next) = str_field(v, &["lastJudgeNextStep", "last_judge_next_step"]) {
        goal.last_judge_next_step = Some(next);
    }
    if let Some(wb) = v.get("waitBarrier").or_else(|| v.get("wait_barrier")) {
        goal.wait_barrier = (!wb.is_null()).then(|| GoalWaitBarrier {
            kind: str_field(wb, &["kind"]).unwrap_or_else(|| "wait".into()),
            reason: str_field(wb, &["reason"]).unwrap_or_default(),
            remaining_secs: u64_field(wb, &["remainingSecs", "remaining_secs"]).unwrap_or(0),
        });
    }
    if let Some(notes) = v.get("notes").and_then(Value::as_array) {
        goal.notes = notes.iter().filter_map(Value::as_str).map(ToString::to_string).collect();
    }
    if root.get("activeGateOpId").is_some()
        || root.get("activeJudgeOpId").is_some()
        || root.get("activeOpId").is_some()
        || root.get("active_op_id").is_some()
    {
        goal.active_op_id = str_field(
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

pub(super) fn parse_judge_turns(v: &Value) -> Option<Vec<JudgeTurnView>> {
    let arr = v
        .get("turns")
        .or_else(|| v.get("judgeTurns"))
        .and_then(Value::as_array)?;
    Some(
        arr.iter()
            .enumerate()
            .map(|(idx, item)| JudgeTurnView {
                turn: u64_field(item, &["turn"]).unwrap_or((idx + 1) as u64) as u32,
                verdict: str_field(item, &["verdict"]).unwrap_or_else(|| "continue".into()),
                reason: str_field(item, &["reasoning", "reason", "summaryLine", "summary"]).unwrap_or_default(),
                next_step: str_field(item, &["evidenceSummary", "nextStep", "next_step"]),
            })
            .collect(),
    )
}

fn parse_subagent_summaries_json(v: &Value) -> Vec<SubagentSummary> {
    let Some(items) = array_field(v, &["agents", "items"]) else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| SubagentSummary {
            id: str_field(item, &["id", "agentId"]).unwrap_or_else(|| format!("agent-{}", idx + 1)),
            name: str_field(item, &["name", "label"]).unwrap_or_else(|| "subagent".into()),
            state: str_field(item, &["state", "status"]).unwrap_or_else(|| "running".into()),
            active_tools: item
                .get("activeTools")
                .or_else(|| item.get("active_tools"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
                .unwrap_or_default(),
            tool_uses: u64_field(item, &["toolUses", "tool_uses"]).unwrap_or(0) as u32,
            total_tokens: u64_field(item, &["totalTokens", "total_tokens"]).unwrap_or(0),
            thinking: bool_field(item, &["thinking"]).unwrap_or(false),
            elapsed_secs: u64_field(item, &["elapsedSecs", "elapsed_secs"]).unwrap_or(0),
            running_elapsed_ms: u64_field(item, &["runningElapsedMs", "running_elapsed_ms"]).unwrap_or(0),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentQuestionRef {
    pub ui_request_id: String,
    pub method: Option<String>,
}

pub(super) fn parse_subagent_viewer(
    v: &Value,
    theme: &Theme,
) -> (SubagentViewer, HashMap<String, SubagentQuestionRef>) {
    let mut tabs = parse_subagent_tabs(v, theme);
    apply_subagent_inspection(&mut tabs, v, theme);
    let ui_request_ids = extract_subagent_ui_request_ids(v);
    let initial = str_field(v, &["selectedAgentId", "activeAgentId", "initialAgentId", "agentId"]);
    (SubagentViewer::new(tabs, initial.as_deref()), ui_request_ids)
}

pub(super) fn apply_subagent_viewer_patch(
    viewer: &mut SubagentViewer,
    ui_request_ids: &mut HashMap<String, SubagentQuestionRef>,
    patch: &Value,
    theme: &Theme,
) {
    let new_req_ids = extract_subagent_ui_request_ids(patch);
    if !new_req_ids.is_empty() || patch.get("notices").is_some() {
        *ui_request_ids = new_req_ids;
    }
    let mut tabs = parse_subagent_tabs(patch, theme);
    if !tabs.is_empty() {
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
        if let Some(id) = str_field(patch, &["selectedAgentId", "activeAgentId", "agentId"]).or(cur_id)
            && let Some(pos) = viewer.tabs.iter().position(|t| t.agent_id == id)
        {
            viewer.active_tab = pos;
        }
        viewer.active_tab = viewer.active_tab.min(viewer.tabs.len().saturating_sub(1));
        return;
    }
    apply_subagent_inspection(&mut viewer.tabs, patch, theme);
    if let Some(agent_id) = str_field(patch, &["selectedAgentId", "agentId", "id"])
        && let Some(tab) = viewer.tabs.iter_mut().find(|t| t.agent_id == agent_id)
    {
        if let Some(st) = str_field(patch, &["state", "status"]) {
            tab.state = st;
        }
        if let Some(lines) = patch.get("lines").and_then(Value::as_array) {
            for l in lines.iter().filter_map(Value::as_str) {
                tab.rows.push(plain_styled_row(l, theme));
            }
        }
        if let Some(cursor) = u64_field(patch, &["nextCursor", "next_cursor"]) {
            tab.next_cursor = Some(cursor);
        }
    }
}

fn apply_subagent_inspection(tabs: &mut [SubagentViewerTab], v: &Value, theme: &Theme) {
    let Some(insp) = v.get("inspection").filter(|x| x.is_object()) else {
        return;
    };
    let Some(agent_id) = str_field(insp, &["agentId", "id"]) else {
        return;
    };
    let Some(tab) = tabs.iter_mut().find(|t| t.agent_id == agent_id) else {
        return;
    };
    let mut rows = Vec::new();
    if let Some(entries) = insp.get("entries").and_then(Value::as_array) {
        for entry in entries {
            let line = format_subagent_inspection_entry(entry);
            for sub in line.lines() {
                rows.push(plain_styled_row(sub, theme));
            }
        }
    }
    if bool_field(insp, &["loading"]) == Some(true) {
        rows.push(plain_styled_row("Loading inspection…", theme));
    }
    if let Some(err) = str_field(insp, &["error"])
        && !err.is_empty()
    {
        rows.push(plain_styled_row(&format!("Error: {err}"), theme));
    }
    if bool_field(insp, &["truncated"]) == Some(true) {
        rows.push(plain_styled_row("(older entries truncated)", theme));
    }
    tab.rows = rows;
    tab.next_cursor = insp
        .get("cursor")
        .and_then(|c| c.as_u64().or_else(|| (!c.is_null()).then_some(1)));
}

fn format_subagent_inspection_entry(entry: &Value) -> String {
    if let Some(s) = entry.as_str() {
        return s.to_string();
    }
    if let Some(msg) = entry.get("message").filter(|m| m.is_object()) {
        let role = str_field(msg, &["role"]).unwrap_or_default();
        let tool = str_field(msg, &["toolName"]);
        let prefix = match (role.as_str(), tool.as_deref()) {
            ("", Some(t)) => t.to_string(),
            (r, Some(t)) => format!("{r} ({t})"),
            (r, None) => r.to_string(),
        };
        let mut parts = Vec::new();
        if let Some(s) = msg.get("content").and_then(Value::as_str)
            && !s.is_empty()
        {
            parts.push(s.to_string());
        } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
            for block in arr {
                if let Some(t) = str_field(block, &["text", "thinking"])
                    && !t.is_empty()
                {
                    parts.push(t);
                } else if let Some(name) = str_field(block, &["name"]) {
                    parts.push(format!("[tool: {name}]"));
                }
            }
        }
        if let Some(err) = str_field(msg, &["errorMessage"])
            && !err.is_empty()
        {
            parts.push(format!("error: {err}"));
        }
        let body = parts.join("\n");
        if !body.is_empty() {
            return if prefix.is_empty() { body } else { format!("{prefix}: {body}") };
        }
    }
    if let Some(txt) = str_field(entry, &["text", "message", "summary", "content"]) {
        let role = str_field(entry, &["role", "kind", "type"]).unwrap_or_default();
        return if role.is_empty() { txt } else { format!("{role}: {txt}") };
    }
    serde_json::to_string(entry).unwrap_or_default()
}

fn extract_subagent_ui_request_ids(v: &Value) -> HashMap<String, SubagentQuestionRef> {
    let mut map = HashMap::new();
    if let Some(notices) = v.get("notices").and_then(Value::as_array) {
        for n in notices {
            if let (Some(aid), Some(uid)) = (
                str_field(n, &["agentId", "id"]),
                str_field(n, &["uiRequestId", "ui_request_id"]),
            ) {
                let method = str_field(n, &["questionMethod", "question_method", "method"]);
                map.insert(aid, SubagentQuestionRef { ui_request_id: uid, method });
            }
        }
    }
    map
}

fn parse_subagent_tabs(v: &Value, theme: &Theme) -> Vec<SubagentViewerTab> {
    let Some(items) = v
        .get("tabs")
        .or_else(|| v.get("agents"))
        .and_then(Value::as_array)
    else {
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
                agent_id: str_field(item, &["agentId", "id"]).unwrap_or_else(|| format!("agent-{}", idx + 1)),
                name: str_field(item, &["name", "label"]).unwrap_or_else(|| "subagent".into()),
                state: str_field(item, &["state", "status"]).unwrap_or_else(|| "running".into()),
                model: str_field(item, &["model"]),
                rows,
                next_cursor: u64_field(item, &["nextCursor", "next_cursor"]),
                scroll: 0,
            }
        })
        .collect()
}

pub(super) fn parse_condense_form(v: &Value) -> CondenseFormModal {
    let mut form = CondenseFormModal::default_pruner_form();
    apply_condense_values(&mut form, v);
    form
}

pub(super) fn apply_condense_values(form: &mut CondenseFormModal, v: &Value) {
    let Some(map) = v.get("values").unwrap_or(v).as_object() else {
        return;
    };
    for field in &mut form.fields {
        if let Some(val) = map.get(&field.id) {
            if let Some(pos) = field.options.iter().position(|o| &o.value == val) {
                field.selected = pos;
            } else if !val.is_null() {
                let label = match val {
                    Value::String(s) => format!("{s} (current)"),
                    other => format!("{other} (current)"),
                };
                field.options.push(metis_tui_widgets::CondenseOption {
                    label,
                    value: val.clone(),
                });
                field.selected = field.options.len() - 1;
            }
        }
    }
}

pub(super) fn parse_mcp_servers(v: &Value) -> Vec<McpServerItem> {
    let Some(items) = array_field(v, &["servers", "items"]) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = str_field(item, &["name", "id"])?;
            let transport = str_field(item, &["transport"]).unwrap_or_else(|| "stdio".into());
            let status_raw = str_field(item, &["status", "state"]).unwrap_or_else(|| "disconnected".into());
            let status_lower = status_raw.to_ascii_lowercase();
            let status = match status_lower.as_str() {
                "connected" => McpServerStatus::Connected,
                "connecting" => McpServerStatus::Connecting,
                "auth_required" | "auth required" | "authrequired" => McpServerStatus::AuthRequired,
                "disconnected" | "disabled" => McpServerStatus::Disconnected,
                _ => McpServerStatus::Error(str_field(item, &["error"]).unwrap_or(status_raw)),
            };
            let tools: Vec<String> = item
                .get("tools")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|t| {
                            t.as_str()
                                .map(ToString::to_string)
                                .or_else(|| str_field(t, &["name"]))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let tool_count = u64_field(item, &["toolsCount", "toolCount", "tool_count"])
                .map(|n| n as usize)
                .unwrap_or(tools.len());
            let resource_count = u64_field(item, &["resourceCount", "resource_count"]).unwrap_or(0) as usize;
            let enabled = bool_field(item, &["enabled"]).unwrap_or(status_lower != "disabled");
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

pub(super) fn parse_custom_providers_state(v: &Value, fallback_title: &str) -> CustomProvidersState {
    let parse_editor = |raw: &Value| -> Option<CpFieldEditor> {
        match str_field(raw, &["kind"]).as_deref() {
            Some("text") => Some(CpFieldEditor::Text {
                value: str_field(raw, &["value"]).unwrap_or_default(),
                placeholder: str_field(raw, &["placeholder"]).unwrap_or_default(),
            }),
            Some("choice") => {
                let choices = raw
                    .get("choices")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|c| {
                                let val = str_field(c, &["value"])?;
                                let label = str_field(c, &["label"]).unwrap_or_else(|| val.clone());
                                Some((val, label))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Some(CpFieldEditor::Choice {
                    value: str_field(raw, &["value"]).unwrap_or_default(),
                    choices,
                })
            }
            _ => None,
        }
    };

    let items: Vec<CpItem> = v
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let value = str_field(item, &["value"])?;
                    let label = str_field(item, &["label"]).unwrap_or_else(|| value.clone());
                    let details = item
                        .get("details")
                        .and_then(Value::as_array)
                        .map(|secs| {
                            secs.iter()
                                .map(|sec| {
                                    let fields = sec
                                        .get("fields")
                                        .and_then(Value::as_array)
                                        .map(|fs| {
                                            fs.iter()
                                                .map(|f| CpDetailField {
                                                    label: str_field(f, &["label"]).unwrap_or_default(),
                                                    value: str_field(f, &["value"]).unwrap_or_default(),
                                                    source: str_field(f, &["source"]),
                                                    action: str_field(f, &["action"]),
                                                    editor: f.get("editor").and_then(parse_editor),
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let lines = sec
                                        .get("lines")
                                        .and_then(Value::as_array)
                                        .map(|ls| {
                                            ls.iter()
                                                .filter_map(Value::as_str)
                                                .map(ToString::to_string)
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    CpDetailSection {
                                        title: str_field(sec, &["title"]).unwrap_or_default(),
                                        fields,
                                        lines,
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(CpItem {
                        value,
                        label,
                        description: str_field(item, &["description"]),
                        tag: str_field(item, &["tag"]),
                        mark: str_field(item, &["mark"]),
                        search_text: str_field(item, &["searchText"]).unwrap_or_default(),
                        details,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let actions: Vec<CpActionSpec> = v
        .get("actions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|act| {
                    let id = str_field(act, &["id"])?;
                    let label = str_field(act, &["label"]).unwrap_or_else(|| id.clone());
                    Some(CpActionSpec {
                        id,
                        label,
                        shortcut: str_field(act, &["shortcut"]),
                        disabled: bool_field(act, &["disabled"]).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    CustomProvidersState {
        screen: str_field(v, &["screen"]).unwrap_or_else(|| "providers".into()),
        title: str_field(v, &["title"]).unwrap_or_else(|| fallback_title.to_string()),
        subtitle: str_field(v, &["subtitle"]),
        status: str_field(v, &["status"]),
        busy: str_field(v, &["busy"]),
        error: str_field(v, &["error"]),
        field_error: str_field(v, &["fieldError"]),
        empty: str_field(v, &["empty"]),
        form_mode: bool_field(v, &["formMode"]).unwrap_or(false),
        selectable: bool_field(v, &["selectable"]).unwrap_or(false),
        selected_value: str_field(v, &["selectedValue"]),
        items,
        actions,
        can_go_back: bool_field(v, &["canGoBack"]).unwrap_or(false),
    }
}

pub(super) fn plain_styled_row(line: &str, theme: &Theme) -> StyledRow {
    StyledRow::from_parts(
        vec![(
            StyledSpan::new(line.to_string(), theme.fg(ThemeToken::Text)),
            CopySpanKind::Literal(line.to_string()),
        )],
        RowBreakKind::HardNewline,
    )
}
