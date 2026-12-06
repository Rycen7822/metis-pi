use base64::Engine as _;
use metis_tui_protocol::HistoryItem;
use metis_tui_visual::KittyIdAllocator;
use metis_tui_widgets::{
    BashExecutionCard, CompactToolCard, ToolCardStatus, ToolDiffPayload, parse_codemode_wall_time_ms,
};
use serde_json::Value;

use crate::json_util::{bool_field, i32_field, str_field};

use super::{ContentBlock, EntryImage, EntryKind, HydratedBody, ToolCardData};

pub(super) fn classify_entry_kind(item: &HistoryItem) -> EntryKind {
    match item.entry_type.as_str() {
        "compaction" => EntryKind::Compaction,
        "branch_summary" => EntryKind::BranchSummary,
        "custom" | "custom_message" => {
            EntryKind::Custom(item.custom_type.clone().unwrap_or_else(|| "custom".into()))
        }
        "message" => match item.role.as_deref() {
            Some("user") => EntryKind::User,
            Some("toolResult") => EntryKind::ToolResult,
            Some("bashExecution") => EntryKind::Bash,
            _ => EntryKind::Assistant,
        },
        other => EntryKind::Custom(other.to_string()),
    }
}

pub(super) fn hydrate_from_history_item(
    item: &HistoryItem,
    kind: &EntryKind,
    image_ids: &mut KittyIdAllocator,
) -> Option<HydratedBody> {
    if item.body.is_none()
        && item.preview_text.as_deref().is_none_or(str::is_empty)
        && item.body_ref.is_some()
    {
        return None;
    }
    let mut body = HydratedBody::empty();

    if matches!(kind, EntryKind::Bash) {
        let msg = item.body.as_ref().and_then(|v| v.get("message"));
        let command = msg.and_then(|m| str_field(m, &["command"])).unwrap_or_default();
        let mut output = msg
            .and_then(|m| str_field(m, &["output"]))
            .unwrap_or_else(|| extract_preview_text_from_item(item));
        let exit_code = msg.and_then(|m| i32_field(m, &["exitCode"]));
        let exclude_from_context = msg
            .and_then(|m| bool_field(m, &["excludeFromContext"]))
            .unwrap_or(false);
        let cancelled = msg.and_then(|m| bool_field(m, &["cancelled"])).unwrap_or(false);
        let truncated = msg.and_then(|m| bool_field(m, &["truncated"])).unwrap_or(false);
        if cancelled {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("(cancelled)");
        } else if truncated {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            if let Some(full_path) = msg.and_then(|m| str_field(m, &["fullOutputPath"])) {
                output.push_str(&format!("(output truncated; full output: {full_path})"));
            } else {
                output.push_str("(output truncated)");
            }
        }
        let mut card = BashExecutionCard::new(command, exclude_from_context);
        card.running = false;
        card.exit_code = exit_code;
        card.output = output;
        body.bash_card = Some(card);
        body.recompute_bytes();
        return Some(body);
    }

    if matches!(kind, EntryKind::ToolResult | EntryKind::ToolCall) {
        let preview = extract_preview_text_from_item(item);
        let msg = item.body.as_ref().and_then(|v| v.get("message"));
        let details = msg.and_then(|m| m.get("details"));
        let tool_name = msg
            .and_then(|m| str_field(m, &["toolName"]))
            .unwrap_or_else(|| "tool".into());
        let is_codemode = tool_name.eq_ignore_ascii_case("codemode");
        let is_error = msg.and_then(|m| bool_field(m, &["isError"])).unwrap_or(false);
        let args_summary = if is_codemode {
            None
        } else {
            details.and_then(|d| str_field(d, &["path", "command", "summary"]))
        };
        let language = args_summary.as_deref().and_then(infer_language_from_summary);
        let diff = extract_tool_diff(details, language.clone());
        let exit_code = details.and_then(|d| i32_field(d, &["exitCode"]));
        let duration_ms = if is_codemode {
            details
                .and_then(|d| d.get("wallTimeMs").or_else(|| d.get("durationMs")).and_then(Value::as_u64))
                .or_else(|| parse_codemode_wall_time_ms(&preview))
        } else {
            None
        };
        let status = if is_error {
            ToolCardStatus::Failed {
                duration_ms,
                exit_code,
            }
        } else {
            ToolCardStatus::Succeeded { duration_ms }
        };
        let tool_call_id = item.tool_call_id.clone().unwrap_or_else(|| item.entry_id.clone());
        if is_codemode {
            hydrate_codemode_nested_calls(msg, details, &tool_call_id, &mut body.child_tools);
        }
        body.tool_card = Some(ToolCardData {
            card: CompactToolCard {
                tool_call_id,
                parent_tool_call_id: item.parent_tool_call_id.clone(),
                tool_name,
                args_summary,
                codemode_script: None,
                status,
                output_preview: preview,
                diff,
                language,
                truncated: item.truncated,
                total_lines: None,
                expanded_override: None,
                history_missing_result: false,
            },
            body_ref: item.body_ref.clone(),
            fetched_text: None,
        });
        hydrate_image_blocks(msg.and_then(|m| m.get("content")), image_ids, &mut body.images);
        body.recompute_bytes();
        return Some(body);
    }

    if let Some(content) = item
        .body
        .as_ref()
        .and_then(|v| v.get("message"))
        .and_then(|m| m.get("content"))
    {
        if let Some(s) = content.as_str() {
            body.blocks.push(ContentBlock {
                part_id: "0".into(),
                block_kind: "text".into(),
                text: s.to_string(),
                next_byte_offset: s.len() as u64,
            });
        } else if let Some(arr) = content.as_array() {
            for (i, block) in arr.iter().enumerate() {
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("text");
                match btype {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            body.blocks.push(ContentBlock {
                                part_id: i.to_string(),
                                block_kind: "text".into(),
                                text: t.to_string(),
                                next_byte_offset: t.len() as u64,
                            });
                        }
                    }
                    "thinking" => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                            body.blocks.push(ContentBlock {
                                part_id: i.to_string(),
                                block_kind: "thinking".into(),
                                text: t.to_string(),
                                next_byte_offset: t.len() as u64,
                            });
                        }
                    }
                    "toolCall" => {
                        let name = str_field(block, &["name"]).unwrap_or_else(|| "tool".into());
                        let id = str_field(block, &["id"]).unwrap_or_default();
                        let is_codemode = name.eq_ignore_ascii_case("codemode");
                        let args_summary = if is_codemode {
                            None
                        } else {
                            block
                                .get("arguments")
                                .and_then(|a| format_tool_args_summary(&name, a))
                        };
                        let codemode_script = if is_codemode {
                            block
                                .get("arguments")
                                .and_then(|a| str_field(a, &["code"]))
                        } else {
                            None
                        };
                        let language = args_summary.as_deref().and_then(infer_language_from_summary);
                        body.child_tools.push(ToolCardData {
                            card: CompactToolCard {
                                tool_call_id: id,
                                parent_tool_call_id: None,
                                tool_name: name,
                                args_summary,
                                codemode_script,
                                status: ToolCardStatus::Pending,
                                output_preview: String::new(),
                                diff: None,
                                language,
                                truncated: false,
                                total_lines: None,
                                expanded_override: None,
                                history_missing_result: false,
                            },
                            body_ref: None,
                            fetched_text: None,
                        });
                    }
                    "image" => {
                        if let Some(img) = hydrate_image_block(block, image_ids) {
                            body.images.push(img);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(msg) = item.body.as_ref().and_then(|v| v.get("message")) {
        body.stop_reason = str_field(msg, &["stopReason"]);
        body.error_message = str_field(msg, &["errorMessage"]);
    }

    if body.blocks.is_empty() && body.tool_card.is_none() && body.child_tools.is_empty() {
        let text = extract_body_or_preview_text(item);
        if !text.is_empty() {
            body.blocks.push(ContentBlock {
                part_id: "0".into(),
                block_kind: "text".into(),
                text: text.clone(),
                next_byte_offset: text.len() as u64,
            });
        }
    }

    if matches!(kind, EntryKind::Custom(_) | EntryKind::Compaction | EntryKind::BranchSummary) {
        body.custom_payload = item.body.clone();
    }

    body.recompute_bytes();
    Some(body)
}

fn hydrate_image_block(block: &Value, image_ids: &mut KittyIdAllocator) -> Option<EntryImage> {
    if block.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let mime = str_field(block, &["mimeType", "mime_type"]).unwrap_or_else(|| "image/png".into());
    let path = str_field(block, &["path"]);
    let raw = block
        .get("data")
        .and_then(Value::as_str)
        .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok());
    let id = image_ids.allocate();
    Some(EntryImage::from_raw(id, mime, path, raw.as_deref()))
}

fn hydrate_image_blocks(content: Option<&Value>, image_ids: &mut KittyIdAllocator, out: &mut Vec<EntryImage>) {
    let Some(arr) = content.and_then(Value::as_array) else {
        return;
    };
    for block in arr {
        if let Some(img) = hydrate_image_block(block, image_ids) {
            out.push(img);
        }
    }
}

fn hydrate_codemode_nested_calls(
    msg: Option<&Value>,
    details: Option<&Value>,
    parent_id: &str,
    out: &mut Vec<ToolCardData>,
) {
    let mut historical_args: std::collections::HashMap<String, &Value> = std::collections::HashMap::new();
    if let Some(arr) = msg
        .and_then(|m| m.get("nestedCalls"))
        .and_then(|n| n.get("calls"))
        .and_then(Value::as_array)
    {
        for call in arr {
            if let Some(id) = str_field(call, &["id"])
                && let Some(args) = call.get("arguments")
            {
                historical_args.insert(id, args);
            }
        }
    }
    let Some(recorded) = details.and_then(|d| d.get("calls")).and_then(Value::as_array) else {
        return;
    };
    for (idx, call) in recorded.iter().enumerate() {
        let Some(name) = str_field(call, &["name"]) else {
            continue;
        };
        let id = str_field(call, &["id"]).unwrap_or_else(|| format!("{parent_id}/{name}/{}", idx + 1));
        let parsed_args: Option<Value> = if historical_args.contains_key(&id) {
            None
        } else {
            call.get("args")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
        };
        let args_val = historical_args.get(&id).copied().or(parsed_args.as_ref());
        let args_summary = args_val
            .and_then(|a| format_tool_args_summary(&name, a))
            .or_else(|| str_field(call, &["args"]));
        let language = args_summary.as_deref().and_then(infer_language_from_summary);
        let duration_ms = call.get("durationMs").and_then(Value::as_u64);
        let status_str = str_field(call, &["status"]);
        let status = match status_str.as_deref() {
            Some("running") => ToolCardStatus::Running,
            Some("error" | "cancelled" | "unfinished") => ToolCardStatus::Failed {
                duration_ms,
                exit_code: None,
            },
            _ => ToolCardStatus::Succeeded { duration_ms },
        };
        let output_preview = str_field(call, &["error"]).unwrap_or_default();
        let history_missing_result = output_preview.is_empty() && !matches!(status, ToolCardStatus::Running);
        out.push(ToolCardData {
            card: CompactToolCard {
                tool_call_id: id,
                parent_tool_call_id: Some(parent_id.to_string()),
                tool_name: name,
                args_summary,
                codemode_script: None,
                status,
                output_preview,
                diff: None,
                language,
                truncated: false,
                total_lines: None,
                expanded_override: None,
                history_missing_result,
            },
            body_ref: None,
            fetched_text: None,
        });
    }
}

fn format_tool_args_summary(tool_name: &str, args: &Value) -> Option<String> {
    let lower = tool_name.trim().to_ascii_lowercase();
    if lower == "read"
        && let Some(p) = str_field(args, &["path", "file_path"])
    {
        let offset = args.get("offset").and_then(Value::as_u64).filter(|&n| n > 0);
        let limit = args.get("limit").and_then(Value::as_u64).filter(|&n| n > 0);
        let suffix = match (offset, limit) {
            (Some(s), Some(l)) => format!(":{s}-{}", s + l - 1),
            (Some(s), None) => format!(":{s}"),
            (None, Some(l)) => format!(":1-{l}"),
            (None, None) => String::new(),
        };
        return Some(format!("{p}{suffix}"));
    }
    if lower == "exec_command" || lower == "exec-command" {
        return str_field(args, &["cmd", "command"]);
    }
    if lower == "write_stdin" {
        let sid = args
            .get("session_id")
            .or_else(|| args.get("sessionId"))
            .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(ToString::to_string)));
        let has_input = args
            .get("chars")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if let Some(id) = sid {
            return Some(if has_input { format!("#{id} (input)") } else { format!("#{id}") });
        }
        return None;
    }
    if lower.starts_with("subagents_") || lower.starts_with("pi_") {
        if let Some(s) = str_field(args, &["name", "agent_id", "run_id"]) {
            return Some(s);
        }
        if (lower == "subagents_list_agents" || lower == "pi_list_agents")
            && let Some(q) = str_field(args, &["query"])
        {
            return Some(q);
        }
        if let Some(arr) = args.get("agent_ids").and_then(Value::as_array) {
            let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if !joined.is_empty() {
                return Some(joined.join(", "));
            }
        }
        if let Some(arr) = args.get("run_ids").and_then(Value::as_array)
            && !arr.is_empty()
        {
            return Some(format!("{} run(s)", arr.len()));
        }
        return None;
    }
    if lower == "grep" || lower == "ffgrep" {
        let pat = str_field(args, &["pattern"]);
        let path = str_field(args, &["path"]);
        if let (Some(pat), Some(p)) = (&pat, &path) {
            return Some(format!("\"{pat}\" in {p}"));
        }
        if let Some(pat) = pat {
            return Some(format!("\"{pat}\""));
        }
    }
    str_field(args, &["path", "file_path", "command", "cmd", "pattern"])
}

pub(super) fn infer_language_from_summary(summary: &str) -> Option<String> {
    let token = summary.split_whitespace().next()?;
    let ext = token.rsplit('.').next()?;
    if ext == token {
        return None;
    }
    let lang = match ext.to_ascii_lowercase().as_str() {
        "rs" => "rs",
        "ts" | "mts" | "cts" | "tsx" => "ts",
        "js" | "mjs" | "cjs" | "jsx" => "js",
        "py" => "py",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" => "md",
        "sh" | "bash" => "sh",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "hpp" => "cpp",
        _ => return None,
    };
    Some(lang.to_string())
}

fn extract_tool_diff(details: Option<&Value>, language: Option<String>) -> Option<ToolDiffPayload> {
    let details = details?;
    if let Some(unified) = details.get("diff").and_then(Value::as_str)
        && !unified.trim().is_empty()
    {
        return Some(ToolDiffPayload::Unified {
            diff: unified.to_string(),
            language,
        });
    }
    if let Some(rows) = details
        .get("metisWriteDiff")
        .and_then(|w| w.get("rows"))
        .and_then(Value::as_array)
        && let Some(unified) = build_unified_from_metis_write_rows(rows)
    {
        return Some(ToolDiffPayload::Unified {
            diff: unified,
            language,
        });
    }
    if let (Some(old), Some(new)) = (
        str_field(details, &["oldText", "old"]),
        str_field(details, &["newText", "new"]),
    ) {
        return Some(ToolDiffPayload::BeforeAfter { old, new, language });
    }
    None
}

fn build_unified_from_metis_write_rows(rows: &[Value]) -> Option<String> {
    let mut old_count = 0usize;
    let mut new_count = 0usize;
    let mut lines = Vec::with_capacity(rows.len());
    for row in rows {
        let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
        let content = row.get("content").and_then(Value::as_str).unwrap_or("");
        match kind {
            "add" => {
                new_count += 1;
                lines.push(format!("+{content}"));
            }
            "remove" => {
                old_count += 1;
                lines.push(format!("-{content}"));
            }
            "context" => {
                old_count += 1;
                new_count += 1;
                lines.push(format!(" {content}"));
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        return None;
    }
    let old_start = usize::from(old_count > 0);
    let new_start = usize::from(new_count > 0);
    Some(format!(
        "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n{}",
        lines.join("\n")
    ))
}

fn join_text_json_array(arr: &[Value]) -> Option<String> {
    let parts: Vec<&str> = arr
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn extract_body_text(val: &Value) -> Option<String> {
    if let Some(content) = val.get("message").and_then(|m| m.get("content")) {
        if let Some(s) = content.as_str()
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
        if let Some(arr) = content.as_array()
            && let Some(joined) = join_text_json_array(arr)
        {
            return Some(joined);
        }
    }
    if let Some(text) = str_field(val, &["summary", "content"]).filter(|s| !s.is_empty()) {
        return Some(text);
    }
    val.get("content")
        .and_then(Value::as_array)
        .and_then(|arr| join_text_json_array(arr))
}

fn oversized_placeholder(item: &HistoryItem) -> String {
    if item.oversized {
        format!(
            "[oversized entry {} ({} bytes) — press Ctrl+O or load body]",
            item.entry_id, item.raw_bytes
        )
    } else {
        String::new()
    }
}

fn extract_preview_text_from_item(item: &HistoryItem) -> String {
    if let Some(preview) = &item.preview_text {
        return preview.clone();
    }
    if let Some(text) = item.body.as_ref().and_then(extract_body_text) {
        return text;
    }
    oversized_placeholder(item)
}

fn extract_body_or_preview_text(item: &HistoryItem) -> String {
    if let Some(text) = item.body.as_ref().and_then(extract_body_text) {
        return text;
    }
    if let Some(preview) = &item.preview_text {
        return preview.clone();
    }
    oversized_placeholder(item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_history_item(
        entry_id: &str,
        entry_type: &str,
        custom_type: Option<&str>,
        preview_text: Option<String>,
        body: Option<Value>,
    ) -> HistoryItem {
        HistoryItem {
            entry_id: entry_id.into(),
            parent_id: None,
            entry_type: entry_type.into(),
            role: None,
            timestamp: "2026-12-05T00:00:00Z".into(),
            custom_type: custom_type.map(ToString::to_string),
            tool_call_id: None,
            parent_tool_call_id: None,
            group_key: None,
            preview_text,
            truncated: true,
            oversized: false,
            raw_bytes: 4096,
            body_ref: None,
            body,
        }
    }

    #[test]
    fn hydrates_complete_body_for_long_compaction_branch_summary_and_custom_messages() {
        let full_text = format!("{}TAIL_MARKER", "x".repeat(3000));
        let truncated_preview = full_text[..2048].to_string();
        let mut ids = KittyIdAllocator::default();

        let compaction = make_history_item(
            "c1",
            "compaction",
            None,
            Some(truncated_preview.clone()),
            Some(json!({ "type": "compaction", "summary": full_text })),
        );
        let c_body = hydrate_from_history_item(&compaction, &EntryKind::Compaction, &mut ids).unwrap();
        assert_eq!(c_body.blocks[0].text, full_text);

        let branch = make_history_item(
            "b1",
            "branch_summary",
            None,
            Some(truncated_preview.clone()),
            Some(json!({ "type": "branch_summary", "summary": full_text })),
        );
        let b_body = hydrate_from_history_item(&branch, &EntryKind::BranchSummary, &mut ids).unwrap();
        assert_eq!(b_body.blocks[0].text, full_text);

        let custom = make_history_item(
            "m1",
            "custom_message",
            Some("note"),
            Some(truncated_preview.clone()),
            Some(json!({ "type": "custom_message", "customType": "note", "content": full_text })),
        );
        let m_body =
            hydrate_from_history_item(&custom, &EntryKind::Custom("note".into()), &mut ids).unwrap();
        assert_eq!(m_body.blocks[0].text, full_text);

        let fallback = make_history_item(
            "c2",
            "compaction",
            None,
            Some(truncated_preview.clone()),
            None,
        );
        let f_body = hydrate_from_history_item(&fallback, &EntryKind::Compaction, &mut ids).unwrap();
        assert_eq!(f_body.blocks[0].text, truncated_preview);
    }
}
