use serde_json::Value;

pub(super) fn summarize_tool_search_json(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = v.as_object()?;
    if let Some(matches) = obj.get("matches").and_then(Value::as_array) {
        let count = matches.len();
        let activated = obj.get("activated").and_then(Value::as_array).map_or(0, Vec::len);
        return Some(if activated > 0 {
            format!("{count} match{}, activated {activated}", if count == 1 { "" } else { "es" })
        } else {
            format!("{count} match{}", if count == 1 { "" } else { "es" })
        });
    }
    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str).or_else(|| item.as_str()))
            .take(5)
            .collect();
        let count = tools.len();
        return Some(if names.is_empty() {
            format!("{count} tool{}", if count == 1 { "" } else { "s" })
        } else {
            format!("{count} tool{}: {}", if count == 1 { "" } else { "s" }, names.join(", "))
        });
    }
    if let Some(name) = obj.get("name").and_then(Value::as_str) {
        let desc = obj.get("description").and_then(Value::as_str).unwrap_or("described");
        let first = desc.lines().next().unwrap_or(desc).trim();
        return Some(format!("{name}: {first}"));
    }
    None
}

pub(super) fn summarize_session_recall(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((_, after)) = trimmed.split_once("\n---\n") {
        return after
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_string);
    }
    trimmed.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
}

pub(super) fn summarize_web_access(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed)
        && let Some(obj) = v.as_object()
    {
        if let Some(s) = obj.get("summary").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return Some(s.lines().next().unwrap_or(s).trim().to_string());
        }
        if let Some(urls) = obj.get("urls").and_then(Value::as_array) {
            return Some(format!("{} URL(s) fetched", urls.len()));
        }
    }
    trimmed.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
}

fn subagent_suffix(name: &str) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    lower
        .strip_prefix("subagents_")
        .or_else(|| lower.strip_prefix("pi_"))
        .map(str::to_string)
}

pub(super) fn is_subagent_tool_name(name: &str) -> bool {
    matches!(
        subagent_suffix(name).as_deref(),
        Some(
            "spawn_agent"
                | "wait_agent"
                | "list_agents"
                | "inspect_agent"
                | "agent_result"
                | "answer_agent"
                | "send_message"
                | "followup_task"
                | "interrupt_agent"
                | "spawn"
                | "view"
        )
    )
}

pub(super) fn subagent_tool_titles(name: &str) -> (&'static str, &'static str) {
    match subagent_suffix(name).as_deref() {
        Some("spawn_agent" | "spawn") => ("Starting subagent", "Started subagent"),
        Some("wait_agent") => ("Waiting for subagents", "Waited for subagents"),
        Some("list_agents") => ("Listing subagents", "Listed subagents"),
        Some("inspect_agent" | "view") => ("Inspecting subagent", "Inspected subagent"),
        Some("agent_result") => ("Reading subagent result", "Read subagent result"),
        Some("answer_agent") => ("Answering subagent", "Answered subagent"),
        Some("send_message") => ("Messaging subagent", "Messaged subagent"),
        Some("followup_task") => ("Assigning subagent task", "Assigned subagent task"),
        Some("interrupt_agent") => ("Interrupting subagent", "Interrupted subagent"),
        _ => ("Subagents", "Subagents"),
    }
}

pub(super) fn summarize_subagent_json(tool_name: &str, raw: &str) -> Option<(String, Option<String>)> {
    let data: Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = data.as_object()?;
    let suffix = subagent_suffix(tool_name);
    let summary = match suffix.as_deref() {
        Some("list_agents") => {
            let returned = obj.get("agents").and_then(Value::as_array).map_or(0, Vec::len);
            let total = obj.get("total").and_then(Value::as_u64).unwrap_or(returned as u64);
            let matched = obj.get("matched").and_then(Value::as_u64);
            if let Some(m) = matched
                && m != total
            {
                format!("{returned} returned · {m} matches · {total} total subagents")
            } else {
                format!("{returned} returned · {total} total subagents")
            }
        }
        Some("wait_agent") => {
            let states: Vec<String> = obj
                .get("runs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .map(|r| {
                    let who = r
                        .get("name")
                        .or_else(|| r.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("run");
                    let st = r.get("state").and_then(Value::as_str).unwrap_or("returned");
                    format!("{who}: {st}")
                })
                .collect();
            if states.is_empty() {
                obj.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("No runs returned")
                    .to_string()
            } else {
                states.join("; ")
            }
        }
        Some("inspect_agent" | "agent_result" | "view") => {
            let agent = obj.get("agent").and_then(Value::as_object);
            let run = obj.get("run").and_then(Value::as_object);
            let who = agent
                .and_then(|a| a.get("name").or_else(|| a.get("id")))
                .or_else(|| run.and_then(|r| r.get("name").or_else(|| r.get("id"))))
                .and_then(Value::as_str)
                .unwrap_or("Subagent");
            let st = agent
                .and_then(|a| a.get("state"))
                .or_else(|| run.and_then(|r| r.get("state")))
                .and_then(Value::as_str)
                .unwrap_or("result available");
            format!("{who} · {st}")
        }
        Some("answer_agent") => {
            if obj.get("sent").and_then(Value::as_bool).unwrap_or(false) {
                "Answer sent".to_string()
            } else {
                "Answer not sent".to_string()
            }
        }
        Some("interrupt_agent") => {
            let prev = obj.get("previous_status").and_then(Value::as_str).unwrap_or("unknown");
            if obj.get("forced").and_then(Value::as_bool).unwrap_or(false) {
                format!("Previous state: {prev} · forced")
            } else {
                format!("Previous state: {prev}")
            }
        }
        _ => {
            let mut parts = Vec::new();
            if let Some(who) = obj
                .get("name")
                .or_else(|| obj.get("agent_id"))
                .and_then(Value::as_str)
            {
                parts.push(who.to_string());
            }
            let st = obj
                .get("state")
                .or_else(|| obj.get("delivery"))
                .and_then(Value::as_str)
                .unwrap_or("Accepted");
            parts.push(st.to_string());
            parts.join(" · ")
        }
    };
    let mut warnings = Vec::new();
    if obj.get("timed_out").and_then(Value::as_bool).unwrap_or(false) {
        warnings.push("Wait timed out".to_string());
    }
    let failed = obj
        .get("runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("state").and_then(Value::as_str) == Some("failed"))
        .count();
    if failed > 0 {
        warnings.push(format!("{failed} subagent(s) failed"));
    }
    let questions = obj.get("questions").and_then(Value::as_array).map_or(0, Vec::len);
    if questions > 0 {
        warnings.push(format!("{questions} question(s) awaiting an answer"));
    }
    let warning = (!warnings.is_empty()).then(|| warnings.join(" · "));
    Some((summary, warning))
}

pub(super) fn split_exec_command_output(raw: &str) -> (Option<&str>, &str) {
    if let Some(rest) = raw.strip_prefix("Command: ") {
        if let Some(out_pos) = rest.find("\nOutput:\n") {
            let cmd_block = rest[..out_pos].trim_end();
            let cmd = cmd_block
                .split("\nChunk ID:")
                .next()
                .unwrap_or(cmd_block)
                .split("\nWall time:")
                .next()
                .unwrap_or(cmd_block)
                .split("\nProcess exited with code ")
                .next()
                .unwrap_or(cmd_block)
                .trim();
            let body = &rest[out_pos + "\nOutput:\n".len()..];
            return ((!cmd.is_empty()).then_some(cmd), body);
        }
        for marker in ["\nWall time:", "\nProcess exited with code ", "\nChunk ID:"] {
            if let Some(pos) = rest.find(marker) {
                let cmd = rest[..pos].trim();
                return ((!cmd.is_empty()).then_some(cmd), "");
            }
        }
        return (None, raw);
    }
    if (raw.starts_with("Chunk ID:") || raw.starts_with("Wall time:") || raw.starts_with("Process exited"))
        && let Some(out_pos) = raw.find("\nOutput:\n")
    {
        return (None, &raw[out_pos + "\nOutput:\n".len()..]);
    }
    if let Some(body) = raw.strip_prefix("Output:\n") {
        return (None, body);
    }
    (None, raw)
}
