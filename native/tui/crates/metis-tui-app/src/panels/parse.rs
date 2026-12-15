use std::collections::HashMap;

use metis_tui_protocol::DecisionOpenPayload;
use metis_tui_render::{CopySpanKind, RowBreakKind, Style, StyledRow, StyledSpan, Theme, ThemeToken};
use metis_tui_widgets::{
    BtwAccess, BtwPanel, BtwRowKind, CondenseFormModal, CondenseProgressWidget,
    ContextViewState, CustomProvidersState, GoalGateView,
    GoalJudgeViewer, GoalPopup, GoalSnapshot, GoalStatus, GoalWaitBarrier, JudgeTurnView,
    McpServerItem, McpServerStatus, QuestionData, QuestionMode, QuestionOption, QuestionParams,
    SubagentSummary, SubagentViewer, SubagentViewerTab, UsagePanelState,
};
use serde_json::Value;

use crate::json_util::{array_field, bool_field, parse_lines_json, str_field, u64_field};

use super::{ActiveMetisPanel, now_epoch_ms};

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
                || trimmed.starts_with("• Subagents")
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
    if let Some(model_val) = state.get("model") {
        btw.model = model_val.as_str().filter(|s| !s.is_empty()).map(ToString::to_string);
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
        let mut tagged = Vec::new();
        let thinking_style = theme.fg(ThemeToken::ThinkingText);
        if let Some(thread) = state.get("thread").and_then(Value::as_array) {
            for item in thread {
                if let Some(q) = str_field(item, &["question"]) {
                    tagged.push((plain_styled_row(&format!("› {q}"), theme), BtwRowKind::Normal));
                }
                if let Some(thinking) = str_field(item, &["thinking"])
                    && !thinking.is_empty()
                {
                    for line in thinking.lines() {
                        tagged.push((styled_row(line, thinking_style), BtwRowKind::Thinking));
                    }
                }
                if let Some(tools) = item.get("tools").and_then(Value::as_array) {
                    for tool in tools {
                        let Some(name) = str_field(tool, &["name"]) else {
                            continue;
                        };
                        let icon = if bool_field(tool, &["isError"]).unwrap_or(false) { "✗" } else { "✓" };
                        let preview = str_field(tool, &["preview"]);
                        let summary = if preview.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                            format!("{icon} {name} (Ctrl+O to expand)")
                        } else {
                            format!("{icon} {name}")
                        };
                        push_btw_tool_rows(
                            &mut |row, kind| tagged.push((row, kind)),
                            &summary,
                            preview.as_deref(),
                            theme,
                        );
                    }
                }
                if let Some(ans) = str_field(item, &["answer"])
                    && !ans.is_empty()
                {
                    for line in ans.lines() {
                        tagged.push((plain_styled_row(line, theme), BtwRowKind::Normal));
                    }
                }
                if let Some(err) = str_field(item, &["error"])
                    && !err.is_empty()
                {
                    tagged.push((plain_styled_row(&format!("Error: {err}"), theme), BtwRowKind::Normal));
                }
            }
        }
        if let Some(pending) = str_field(state, &["pendingQuestion"])
            && !pending.is_empty()
        {
            tagged.push((plain_styled_row(&format!("› {pending}"), theme), BtwRowKind::Normal));
            tagged.push((plain_styled_row("…", theme), BtwRowKind::Normal));
        }
        btw.set_tagged_rows(tagged);
    } else if let Some(lines) = array_field(state, &["lines", "rows", "messages"]) {
        let tagged = lines
            .iter()
            .filter_map(|item| {
                if let Some(s) = item.as_str() {
                    Some((plain_styled_row(s, theme), BtwRowKind::Normal))
                } else {
                    let role = str_field(item, &["role"]).unwrap_or_default();
                    let text = str_field(item, &["text", "content"])?;
                    let line = if role.is_empty() { text } else { format!("{role}: {text}") };
                    Some((plain_styled_row(&line, theme), BtwRowKind::Normal))
                }
            })
            .collect();
        btw.set_tagged_rows(tagged);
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
        } else if let Some(obj) = c.as_object() {
            let mut parts = Vec::new();
            for (k, val) in obj {
                if val.is_null() {
                    continue;
                }
                let formatted = match val {
                    Value::String(s) if !s.trim().is_empty() => s.trim().to_string(),
                    Value::Array(arr) if !arr.is_empty() => arr
                        .iter()
                        .filter_map(|x| x.as_str().map(str::to_string).or_else(|| serde_json::to_string(x).ok()))
                        .collect::<Vec<_>>()
                        .join("; "),
                    Value::Bool(b) => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => continue,
                };
                if !formatted.is_empty() {
                    parts.push(format!("{k}: {formatted}"));
                }
            }
            if parts.is_empty() {
                serde_json::to_string(c).ok()
            } else {
                Some(parts.join("\n"))
            }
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
        goal.wait_barrier = (!wb.is_null()).then(|| {
            let remaining_secs = u64_field(wb, &["remainingSecs", "remaining_secs"]).unwrap_or_else(|| {
                u64_field(wb, &["untilMs", "until_ms"])
                    .map(|until| until.saturating_sub(now_epoch_ms()).div_ceil(1000))
                    .unwrap_or(0)
            });
            GoalWaitBarrier {
                kind: str_field(wb, &["kind"]).unwrap_or_else(|| "wait".into()),
                reason: str_field(wb, &["reason"]).unwrap_or_default(),
                remaining_secs,
            }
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
            elapsed_secs: u64_field(item, &["elapsedSecs", "elapsed_secs"]).unwrap_or_else(|| {
                u64_field(item, &["started", "startedAt", "started_at"])
                    .map(|ts| {
                        let ts_ms = if ts < 10_000_000_000 { ts.saturating_mul(1000) } else { ts };
                        now_epoch_ms().saturating_sub(ts_ms) / 1000
                    })
                    .unwrap_or(0)
            }),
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
    let tabs = parse_subagent_tabs(v, theme);
    let ui_request_ids = extract_subagent_ui_request_ids(v);
    let initial = str_field(v, &["selectedAgentId", "activeAgentId", "initialAgentId", "agentId"]);
    let mut viewer = SubagentViewer::new(tabs, initial.as_deref());
    apply_subagent_inspection(&mut viewer, v, theme);
    (viewer, ui_request_ids)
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
        let cur_id = viewer.active().map(|t| t.agent_id.clone());
        viewer.tabs = tabs;
        apply_subagent_inspection(viewer, patch, theme);
        if let Some(id) = str_field(patch, &["selectedAgentId", "activeAgentId", "agentId"]).or(cur_id)
            && let Some(pos) = viewer.tabs.iter().position(|t| t.agent_id == id)
        {
            viewer.active_tab = pos;
        }
        viewer.active_tab = viewer.active_tab.min(viewer.tabs.len().saturating_sub(1));
        return;
    }
    apply_subagent_inspection(viewer, patch, theme);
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

fn apply_subagent_inspection(viewer: &mut SubagentViewer, v: &Value, theme: &Theme) {
    let Some(insp) = v.get("inspection").filter(|x| x.is_object()) else {
        return;
    };
    let Some(agent_id) = str_field(insp, &["agentId", "id"]) else {
        return;
    };
    if !viewer.tabs.iter().any(|t| t.agent_id == agent_id) {
        return;
    }
    let mut rows = Vec::new();
    let mut kinds = Vec::new();
    let mut push = |row: StyledRow, kind: BtwRowKind| {
        rows.push(row);
        kinds.push(kind);
    };
    if bool_field(insp, &["truncated"]) == Some(true) {
        push(styled_row("… older entries truncated", theme.fg(ThemeToken::Dim)), BtwRowKind::Normal);
    }
    let has_entries = insp.get("entries").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    if let Some(entries) = insp.get("entries").and_then(Value::as_array) {
        for entry in entries {
            push_subagent_inspection_entry(entry, theme, &mut push);
        }
    }
    if !has_entries && bool_field(insp, &["loading"]) == Some(true) {
        push(styled_row("Loading inspection…", theme.fg(ThemeToken::Dim)), BtwRowKind::Normal);
    }
    if let Some(err) = str_field(insp, &["error"])
        && !err.is_empty()
    {
        push(styled_row(&format!("Error: {err}"), theme.fg(ThemeToken::Error)), BtwRowKind::Normal);
    }
    push_subagent_live_activity(v, &agent_id, theme, &mut push);
    let next_cursor = insp
        .get("cursor")
        .and_then(|c| c.as_u64().or_else(|| (!c.is_null()).then_some(1)));
    viewer.set_tab_tagged_rows(&agent_id, rows, kinds);
    if let Some(tab) = viewer.tabs.iter_mut().find(|t| t.agent_id == agent_id) {
        tab.next_cursor = next_cursor;
    }
}

fn push_subagent_live_activity(
    v: &Value,
    agent_id: &str,
    theme: &Theme,
    push: &mut impl FnMut(StyledRow, BtwRowKind),
) {
    let Some(agent_obj) = v
        .get("agents")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|a| str_field(a, &["id", "agentId"]).as_deref() == Some(agent_id)))
    else {
        return;
    };
    let st = str_field(agent_obj, &["state", "status"]).unwrap_or_default();
    if !matches!(st.as_str(), "starting" | "running" | "needs_input" | "stopping") {
        return;
    }
    let act = str_field(agent_obj, &["activity"]).unwrap_or_default();
    let tools = u64_field(agent_obj, &["toolUses", "tool_uses"]).unwrap_or(0);
    let toks = u64_field(agent_obj, &["totalTokens", "total_tokens"]).unwrap_or(0);
    let mut meta = Vec::new();
    if tools > 0 {
        meta.push(format!("{tools} {}", if tools == 1 { "tool" } else { "tools" }));
    }
    if toks > 0 {
        let tok_s = if toks >= 1000 { format!("{:.1}k tokens", toks as f64 / 1000.0) } else { format!("{toks} tokens") };
        meta.push(tok_s);
    }
    let status_txt = match (act.is_empty(), meta.is_empty()) {
        (false, false) => format!("{act} · {}", meta.join(" · ")),
        (false, true) => act,
        (true, false) => format!("{st} · {}", meta.join(" · ")),
        (true, true) => return,
    };
    let dot_style = if st == "needs_input" {
        theme.fg(ThemeToken::Warning).bold()
    } else {
        theme.fg(ThemeToken::Accent)
    };
    push(
        StyledRow::from_parts(
            vec![
                (StyledSpan::new("• ", dot_style), CopySpanKind::Decoration),
                (StyledSpan::new(status_txt.clone(), theme.fg(ThemeToken::Muted)), CopySpanKind::Literal(status_txt)),
            ],
            RowBreakKind::HardNewline,
        ),
        BtwRowKind::Normal,
    );
}

fn compact_one_line(raw: &str, max_chars: usize) -> String {
    let flat: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        let head: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn summarize_tool_args_for_panel(args: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(map) = args.and_then(Value::as_object) else {
        return (None, None);
    };
    let tool_summary = map
        .get("toolSummary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| compact_one_line(s, 110));
    let target = ["path", "command", "query", "pattern", "url", "name", "action"]
        .iter()
        .find_map(|k| {
            map.get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| compact_one_line(s, 96))
        })
        .or_else(|| {
            let mut pairs = Vec::new();
            for (k, v) in map {
                if matches!(k.as_str(), "toolSummary" | "code" | "script" | "content" | "oldText" | "newText") {
                    continue;
                }
                if let Some(s) = v.as_str() {
                    pairs.push(format!("{k}={}", compact_one_line(s, 40)));
                } else if v.is_number() || v.is_boolean() {
                    pairs.push(format!("{k}={v}"));
                }
                if pairs.len() >= 2 {
                    break;
                }
            }
            (!pairs.is_empty()).then(|| pairs.join(", "))
        });
    (tool_summary, target)
}

fn extract_tool_result_text(msg: &Value) -> String {
    if let Some(s) = msg.get("content").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(arr) = msg.get("content").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|b| str_field(b, &["text"]))
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

fn push_subagent_tool_result(
    msg: &Value,
    tool: Option<&str>,
    theme: &Theme,
    push: &mut impl FnMut(StyledRow, BtwRowKind),
) {
    let dim = theme.fg(ThemeToken::Dim);
    let muted = theme.fg(ThemeToken::Muted);
    let label = tool.unwrap_or("tool");
    let err_msg = str_field(msg, &["errorMessage"]).filter(|s| !s.is_empty());
    let is_err = bool_field(msg, &["isError"]) == Some(true) || err_msg.is_some();
    let icon = if is_err { "✗" } else { "✓" };
    let icon_style = if is_err { theme.fg(ThemeToken::Error) } else { theme.fg(ThemeToken::Success) };
    let mut spans = vec![
        (StyledSpan::new(format!("  {icon} "), icon_style), CopySpanKind::Decoration),
        (StyledSpan::new(label, theme.fg(ThemeToken::ToolTitle)), CopySpanKind::Literal(label.into())),
    ];
    if let Some(ms) = u64_field(msg, &["durationMs"]).filter(|&m| m >= 100) {
        let dur = if ms < 1000 { format!(" · {ms}ms") } else { format!(" · {:.1}s", ms as f64 / 1000.0) };
        spans.push((StyledSpan::new(dur, dim), CopySpanKind::Decoration));
    }
    let nested_calls = msg
        .get("details")
        .and_then(|d| d.get("nestedCalls"))
        .or_else(|| msg.get("nestedCalls"))
        .and_then(|nc| nc.get("calls").or(Some(nc)))
        .and_then(Value::as_array);
    let body_text = extract_tool_result_text(msg);
    let lines: Vec<&str> = body_text.lines().collect();
    let preview_snippet = if let Some(calls) = nested_calls
        && !calls.is_empty()
    {
        let names: Vec<String> = calls
            .iter()
            .filter_map(|c| str_field(c, &["name", "toolName"]))
            .take(4)
            .collect();
        let extra = if calls.len() > 4 { format!(" +{}", calls.len() - 4) } else { String::new() };
        format!(" ({} calls: {}{})", calls.len(), names.join(", "), extra)
    } else if let Some(err) = err_msg.as_deref() {
        format!(" — {}", compact_one_line(err, 90))
    } else if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty()) {
        let suffix = if lines.len() > 1 { format!(" (+{} lines)", lines.len() - 1) } else { String::new() };
        format!(" — {}{}", compact_one_line(first, 80), suffix)
    } else {
        String::new()
    };
    if !preview_snippet.is_empty() {
        let snip_style = if is_err { theme.fg(ThemeToken::Error) } else { muted };
        spans.push((
            StyledSpan::new(preview_snippet.clone(), snip_style),
            CopySpanKind::Literal(preview_snippet),
        ));
    }
    push(StyledRow::from_parts(spans, RowBreakKind::HardNewline), BtwRowKind::ToolSummary);
    if let Some(calls) = nested_calls {
        for call in calls {
            let cname = str_field(call, &["name", "toolName"]).unwrap_or_else(|| "tool".into());
            let cerr = bool_field(call, &["isError"]) == Some(true);
            let (csum, ctgt) = summarize_tool_args_for_panel(call.get("arguments").or_else(|| call.get("args")));
            let desc = csum.or(ctgt).unwrap_or_default();
            let mark = if cerr { "✗" } else { "•" };
            let line = if desc.is_empty() {
                format!("    {mark} {cname}")
            } else {
                format!("    {mark} {cname}: {desc}")
            };
            let st = if cerr { theme.fg(ThemeToken::Error) } else { muted };
            push(styled_row(&line, st), BtwRowKind::ToolDetail);
        }
    }
    for line in lines {
        push(styled_row(&format!("    {line}"), dim), BtwRowKind::ToolDetail);
    }
    if let Some(err) = err_msg {
        push(styled_row(&format!("    error: {err}"), theme.fg(ThemeToken::Error)), BtwRowKind::ToolDetail);
    }
}

fn push_subagent_inspection_entry(
    entry: &Value,
    theme: &Theme,
    push: &mut impl FnMut(StyledRow, BtwRowKind),
) {
    if let Some(s) = entry.as_str() {
        for line in s.lines() {
            push(plain_styled_row(line, theme), BtwRowKind::Normal);
        }
        return;
    }
    if let Some(msg) = entry.get("message").filter(|m| m.is_object()) {
        let role = str_field(msg, &["role"]).unwrap_or_default();
        let tool = str_field(msg, &["toolName"]);
        let dim = theme.fg(ThemeToken::Dim);
        let muted = theme.fg(ThemeToken::Muted);
        let thinking_style = theme.fg(ThemeToken::ThinkingText);
        if role == "toolResult" {
            push_subagent_tool_result(msg, tool.as_deref(), theme, push);
            return;
        }
        if let Some(arr) = msg.get("content").and_then(Value::as_array) {
            let mut prefixed = false;
            for block in arr {
                let btype = str_field(block, &["type"]).unwrap_or_default();
                if btype == "thinking" {
                    if let Some(t) = str_field(block, &["thinking", "text"]) {
                        for line in t.lines() {
                            push(styled_row(line, thinking_style), BtwRowKind::Thinking);
                        }
                    }
                } else if btype == "toolCall" || block.get("name").is_some() {
                    let name = str_field(block, &["name"]).unwrap_or_else(|| "tool".into());
                    let args = block.get("arguments").filter(|v| !v.is_null());
                    let (tool_summary, target) = summarize_tool_args_for_panel(args);
                    let mut spans = vec![
                        (StyledSpan::new("• ", theme.fg(ThemeToken::ToolTitle)), CopySpanKind::Decoration),
                        (StyledSpan::new(name.clone(), theme.fg(ThemeToken::ToolTitle).bold()), CopySpanKind::Literal(name)),
                    ];
                    if let Some(ts) = tool_summary {
                        spans.push((StyledSpan::new(" — ", dim), CopySpanKind::Decoration));
                        spans.push((StyledSpan::new(ts.clone(), theme.fg(ThemeToken::MdHeading)), CopySpanKind::Literal(ts)));
                    } else if let Some(tgt) = target {
                        spans.push((StyledSpan::new(" ", dim), CopySpanKind::Decoration));
                        spans.push((StyledSpan::new(tgt.clone(), muted), CopySpanKind::Literal(tgt)));
                    }
                    push(StyledRow::from_parts(spans, RowBreakKind::HardNewline), BtwRowKind::ToolSummary);
                    if let Some(args) = args {
                        if let Some(code) = args.get("code").or_else(|| args.get("script")).and_then(Value::as_str) {
                            for line in code.lines() {
                                push(styled_row(&format!("  {line}"), dim), BtwRowKind::ToolDetail);
                            }
                        } else if let Ok(raw) = serde_json::to_string(args)
                            && !raw.is_empty()
                            && raw != "{}"
                        {
                            push(styled_row(&format!("  {raw}"), dim), BtwRowKind::ToolDetail);
                        }
                    }
                } else if let Some(t) = str_field(block, &["text"]) {
                    for line in t.lines() {
                        if !prefixed && !role.is_empty() {
                            prefixed = true;
                            push(plain_styled_row(&format!("{role}: {line}"), theme), BtwRowKind::Normal);
                        } else {
                            push(plain_styled_row(line, theme), BtwRowKind::Normal);
                        }
                    }
                }
            }
            if let Some(err) = str_field(msg, &["errorMessage"])
                && !err.is_empty()
            {
                push(styled_row(&format!("error: {err}"), theme.fg(ThemeToken::Error)), BtwRowKind::Normal);
            }
            return;
        }
    }
    let line = format_subagent_inspection_entry(entry);
    if line.is_empty() {
        return;
    }
    for sub in line.lines() {
        push(plain_styled_row(sub, theme), BtwRowKind::Normal);
    }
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
        return if body.is_empty() {
            String::new()
        } else if prefix.is_empty() {
            body
        } else {
            format!("{prefix}: {body}")
        };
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
            if field.is_text() {
                if let Some(s) = val.as_str() {
                    field.text_value = Some(s.to_string());
                } else if !val.is_null() {
                    field.text_value = Some(val.to_string());
                }
                continue;
            }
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

pub(super) fn apply_mcp_meta(panel: &mut metis_tui_widgets::McpPanel, v: &Value) {
    if let Some(errs) = v.get("errors").and_then(Value::as_array) {
        panel.errors = errs.iter().filter_map(Value::as_str).map(ToString::to_string).collect();
    }
    if let Some(busy) = v.get("busyServer").or_else(|| v.get("busy_server")) {
        panel.busy_server = busy.as_str().filter(|s| !s.is_empty()).map(ToString::to_string);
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
    let mut state: CustomProvidersState = serde_json::from_value(v.clone()).unwrap_or_default();
    if state.screen.is_empty() {
        state.screen = "providers".into();
    }
    if state.title.is_empty() {
        state.title = fallback_title.to_string();
    }
    for item in &mut state.items {
        if item.label.is_empty() {
            item.label = item.value.clone();
        }
    }
    for act in &mut state.actions {
        if act.label.is_empty() {
            act.label = act.id.clone();
        }
    }
    state
}

pub(super) fn parse_usage_state(v: &Value) -> UsagePanelState {
    serde_json::from_value(v.clone()).unwrap_or_default()
}

pub(super) fn parse_context_view_state(v: &Value) -> ContextViewState {
    serde_json::from_value(v.clone()).unwrap_or_default()
}

pub(crate) fn styled_row(line: &str, style: Style) -> StyledRow {
    StyledRow::from_parts(
        vec![(StyledSpan::new(line, style), CopySpanKind::Literal(line.to_string()))],
        RowBreakKind::HardNewline,
    )
}

pub(crate) fn push_btw_tool_rows(
    push: &mut impl FnMut(StyledRow, BtwRowKind),
    summary: &str,
    preview: Option<&str>,
    theme: &Theme,
) {
    push(styled_row(summary, theme.fg(ThemeToken::ToolTitle)), BtwRowKind::ToolSummary);
    if let Some(prev) = preview {
        let dim = theme.fg(ThemeToken::Dim);
        for line in prev.lines() {
            push(styled_row(&format!("  {line}"), dim), BtwRowKind::ToolDetail);
        }
    }
}

pub(super) fn plain_styled_row(line: &str, theme: &Theme) -> StyledRow {
    styled_row(line, theme.fg(ThemeToken::Text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_render::{CellBuffer, Rect};
    use metis_tui_widgets::{KeyCode, KeyEvent, SubagentWidget};
    use serde_json::json;

    #[test]
    fn subagent_viewer_renders_rich_tools_uniform_bg_live_activity_and_tail_follow() {
        let theme = Theme::metis_default();
        let state = json!({
            "selectedAgentId": "ag-1",
            "agents": [{
                "id": "ag-1",
                "name": "iccv_ac_redteam",
                "state": "running",
                "activity": "thinking...",
                "toolUses": 5,
                "totalTokens": 82500
            }],
            "inspection": {
                "agentId": "ag-1",
                "cursor": 10,
                "truncated": true,
                "loading": false,
                "entries": [
                    { "id": "e0", "message": { "role": "system", "content": "" } },
                    {
                        "id": "e1",
                        "message": {
                            "role": "user",
                            "content": [{ "type": "text", "text": "line 1\nline 2\nline 3\nline 4\nline 5\nline 6" }]
                        }
                    },
                    {
                        "id": "e2",
                        "message": {
                            "role": "assistant",
                            "content": [
                                {
                                    "type": "toolCall",
                                    "name": "codemode",
                                    "arguments": {
                                        "toolSummary": "Inspect research notes",
                                        "code": "await read({ path: 'a.md' });"
                                    }
                                },
                                { "type": "toolCall", "name": "read", "arguments": { "path": "/repo/notes.md" } }
                            ]
                        }
                    },
                    { "id": "e3", "message": {
                        "role": "toolResult",
                        "toolName": "codemode",
                        "durationMs": 1400,
                        "details": { "nestedCalls": { "calls": [
                            { "name": "read", "arguments": { "path": "a.md" } },
                            { "name": "bash", "arguments": { "command": "wc -l a.md" } }
                        ] } },
                        "content": [{ "type": "text", "text": "ok" }]
                    } },
                    { "id": "e4", "message": {
                        "role": "toolResult",
                        "toolName": "read",
                        "isError": true,
                        "errorMessage": "ENOENT: missing file",
                        "content": []
                    } }
                ]
            }
        });
        let (mut viewer, _reqs) = parse_subagent_viewer(&state, &theme);
        let tab = viewer.active().expect("active tab");
        let raw_lines: Vec<String> = tab.rows.iter().map(StyledRow::plain_text).collect();
        assert_eq!(raw_lines[0], "… older entries truncated");
        assert!(!raw_lines.iter().any(|l| l.contains("\"role\":\"system\"")));
        assert!(raw_lines.iter().any(|l| l.contains("codemode") && l.contains("Inspect research notes")));
        assert!(raw_lines.iter().any(|l| l.contains("read") && l.contains("/repo/notes.md")));
        assert!(raw_lines.iter().any(|l| l.contains("✓ codemode") && l.contains("2 calls: read, bash")));
        assert!(raw_lines.iter().any(|l| l.contains("✗ read") && l.contains("ENOENT: missing file")));
        assert!(raw_lines.last().unwrap().contains("thinking... · 5 tools · 82.5k tokens"));

        let render_text = |b: &CellBuffer| -> String {
            (0..14)
                .map(|y| (0..100).map(|x| b.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut buf = CellBuffer::new(100, 14);
        viewer.render(&mut buf, Rect::new(0, 0, 100, 14), &theme);
        let rendered = render_text(&buf);
        assert!(rendered.contains("thinking... · 5 tools · 82.5k tokens"), "tail follow should show bottom:\n{rendered}");
        assert!(rendered.contains("▸"), "collapsible tool summary should show disclosure cue:\n{rendered}");
        let modal = viewer.modal_rect(Rect::new(0, 0, 100, 14));
        assert!(!rendered.contains('╭'), "subagent viewer must use Codex rail surface, not rounded box:\n{rendered}");
        let rail = buf.get(modal.x, modal.y).unwrap();
        assert_eq!(rail.grapheme.as_str(), "▏");
        assert_eq!(rail.fg, metis_tui_widgets::CODEX_ORANGE);
        assert_eq!(rail.bg, metis_tui_widgets::CODEX_SURFACE_BG);
        for y in modal.y..modal.bottom() {
            for x in modal.x..modal.right() {
                let cell = buf.get(x, y).unwrap();
                assert_eq!(
                    cell.bg,
                    metis_tui_widgets::CODEX_SURFACE_BG,
                    "surface cell ({x},{y}) must uniformly use CODEX_SURFACE_BG (#1f1f1f)"
                );
            }
        }

        let _ = viewer.handle_key(KeyEvent::named(KeyCode::Home));
        buf.clear();
        viewer.render(&mut buf, Rect::new(0, 0, 100, 14), &theme);
        let at_top = render_text(&buf);
        assert!(at_top.contains("… older entries truncated"), "Home should scroll to top:\n{at_top}");
        assert!(!at_top.contains("82.5k tokens"), "scrolling up should pause follow_tail:\n{at_top}");

        let _ = viewer.handle_key(KeyEvent::named(KeyCode::End));
        buf.clear();
        viewer.render(&mut buf, Rect::new(0, 0, 100, 14), &theme);
        let at_bottom = render_text(&buf);
        assert!(at_bottom.contains("82.5k tokens"), "End should resume follow_tail:\n{at_bottom}");

        let mut sw = SubagentWidget::new();
        sw.agents.push(SubagentSummary {
            id: "ag-1".into(),
            name: "iccv_ac_redteam".into(),
            state: "running".into(),
            active_tools: vec![],
            tool_uses: 5,
            total_tokens: 82500,
            thinking: true,
            elapsed_secs: 10,
            running_elapsed_ms: 10000,
        });
        let mut wbuf = CellBuffer::new(80, 4);
        sw.render(&mut wbuf, Rect::new(0, 0, 80, 4), &theme);
        let header: String = (0..80).map(|x| wbuf.get(x, 0).map_or(" ", |c| c.grapheme.as_str())).collect();
        assert!(header.contains("• Subagents · 1 active"), "header={header:?}");
        assert!(!header.contains('●'), "header must not use oversized circle: {header:?}");
    }
}
