use base64::Engine as _;
use metis_tui_protocol::HistoryItem;
use metis_tui_visual::KittyIdAllocator;
use metis_tui_widgets::{
    BashExecutionCard, CodemodeGroupStatus, CodemodeSummaryGroup, CompactToolCard, ToolCardStatus,
    ToolDiffPayload, parse_codemode_wall_time_ms,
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
        let mut preview = extract_preview_text_from_item(item);
        let msg = item.body.as_ref().and_then(|v| v.get("message"));
        let details = msg.and_then(|m| m.get("details"));
        let tool_name = msg
            .and_then(|m| str_field(m, &["toolName"]))
            .unwrap_or_else(|| "tool".into());
        let is_codemode = tool_name.eq_ignore_ascii_case("codemode");
        let fusion = details.and_then(|d| d.get("metisActionFusion"));
        let mut is_error = msg.and_then(|m| bool_field(m, &["isError"])).unwrap_or(false);
        if let Some(m_status) = fusion.and_then(|f| str_field(f, &["mutationStatus"])) {
            is_error = m_status != "success";
        }
        let args_summary = if is_codemode {
            None
        } else {
            details.and_then(|d| str_field(d, &["path", "command", "summary"]))
        };
        let language = args_summary.as_deref().and_then(infer_language_from_summary);
        let diff = extract_tool_diff(details, language.clone());
        let exit_code = details.and_then(|d| i32_field(d, &["exitCode", "exit_code"]));
        let is_legacy_exec = matches!(
            tool_name.to_ascii_lowercase().as_str(),
            "exec_command" | "exec-command" | "write_stdin"
        );
        let terminated = details.and_then(|d| bool_field(d, &["terminated"])).unwrap_or(false);
        let has_session_id = details
            .and_then(|d| d.get("session_id").or_else(|| d.get("sessionId")))
            .is_some();
        let background = !is_error
            && (details.and_then(|d| bool_field(d, &["running"])).unwrap_or(false)
                || (is_legacy_exec && has_session_id && exit_code.is_none() && !terminated));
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
        let mut codemode_groups = Vec::new();
        if is_codemode {
            hydrate_codemode_nested_calls(
                msg,
                details,
                &tool_call_id,
                &mut body.child_tools,
                &mut codemode_groups,
            );
            if let Some(summary) = details.and_then(|d| d.get("callSummary")) {
                let omitted = summary.get("omitted").and_then(Value::as_u64).unwrap_or(0);
                let total = summary.get("total").and_then(Value::as_u64).unwrap_or(0);
                let failed = summary.get("error").and_then(Value::as_u64).unwrap_or(0);
                if omitted > 0 {
                    if !preview.is_empty() && !preview.ends_with('\n') {
                        preview.push('\n');
                    }
                    preview.push_str(&format!(
                        "… {omitted} earlier call previews not retained ({total} total, {failed} failed)"
                    ));
                }
                let unfinished = summary.get("unfinished").and_then(Value::as_u64).unwrap_or(0);
                if unfinished > 0 {
                    if !preview.is_empty() && !preview.ends_with('\n') {
                        preview.push('\n');
                    }
                    preview.push_str(&format!("{unfinished} unfinished calls; external results unknown"));
                }
            }
            if let Some(full_path) = details.and_then(|d| str_field(d, &["fullOutputPath"]))
                && !preview.contains(&full_path)
            {
                if !preview.is_empty() && !preview.ends_with('\n') {
                    preview.push('\n');
                }
                preview.push_str(&format!("Full output: {full_path}"));
            }
        } else if let Some(fusion_val) = fusion
            && let Some((sliced_preview, fused_card)) = hydrate_action_fusion_command(msg, fusion_val, &tool_call_id)
        {
            preview = sliced_preview;
            body.child_tools.push(fused_card);
        }
        let custom_rendered_lines = extract_metis_rendered_lines(item.body.as_ref());
        body.tool_card = Some(ToolCardData {
            card: CompactToolCard {
                tool_call_id,
                parent_tool_call_id: item.parent_tool_call_id.clone(),
                group_id: None,
                call_sequence: None,
                tool_name,
                args_summary,
                tool_summary: None,
                codemode_script: None,
                codemode_groups,
                status,
                background,
                output_preview: preview,
                diff,
                language,
                truncated: item.truncated,
                total_lines: None,
                expanded_override: None,
                history_missing_result: false,
                custom_rendered_lines,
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
                        let tool_summary = block.get("arguments").and_then(extract_tool_summary);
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
                                group_id: None,
                                call_sequence: None,
                                tool_name: name,
                                args_summary,
                                tool_summary,
                                codemode_script,
                                codemode_groups: Vec::new(),
                                status: ToolCardStatus::Pending,
                                background: false,
                                output_preview: String::new(),
                                diff: None,
                                language,
                                truncated: false,
                                total_lines: None,
                                expanded_override: None,
                                history_missing_result: false,
                                custom_rendered_lines: None,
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
        body.custom_rendered_lines = extract_metis_rendered_lines(item.body.as_ref());
        body.custom_payload = item.body.clone();
    }

    body.recompute_bytes();
    Some(body)
}

fn extract_metis_rendered_lines(body: Option<&Value>) -> Option<Vec<String>> {
    let arr = body?.get("__metisRenderedLines")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let lines: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect();
    (!lines.is_empty()).then_some(lines)
}

fn hydrate_image_block(block: &Value, image_ids: &mut KittyIdAllocator) -> Option<EntryImage> {
    if block.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let mime = str_field(block, &["mimeType", "mime_type"]).unwrap_or_else(|| "image/png".into());
    let path = str_field(block, &["path"]);
    let raw = block
        .get("data")
        .and_then(|d| {
            if let Some(b64) = d.as_str() {
                base64::engine::general_purpose::STANDARD.decode(b64).ok()
            } else if let Some(obj) = d.as_object() {
                let hex = obj.get("$metis_bin").and_then(Value::as_str)?;
                let db_path = obj.get("$metis_db").and_then(Value::as_str)?;
                let opts = metis_session_store::StoreOptions {
                    read_only: true,
                    skip_quick_check: true,
                    ..Default::default()
                };
                let mut store =
                    metis_session_store::SessionStore::open_or_create(std::path::Path::new(db_path), opts, false)
                        .ok()?;
                store.read_attachment_by_hex(hex).ok()
            } else {
                None
            }
        });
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

fn extract_tool_summary(args: &Value) -> Option<String> {
    let raw = str_field(args, &["toolSummary"])?;
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

fn hydrate_codemode_nested_calls(
    msg: Option<&Value>,
    details: Option<&Value>,
    parent_id: &str,
    out: &mut Vec<ToolCardData>,
    groups_out: &mut Vec<CodemodeSummaryGroup>,
) {
    if let Some(raw_groups) = details.and_then(|d| d.get("groups")).and_then(Value::as_array) {
        for (idx, g) in raw_groups.iter().enumerate() {
            let Some(id) = str_field(g, &["id"]) else {
                continue;
            };
            let Some(summary) = str_field(g, &["summary"]) else {
                continue;
            };
            let parent_group_id = str_field(g, &["parentGroupId"]);
            let status = str_field(g, &["status"])
                .as_deref()
                .map_or(CodemodeGroupStatus::Succeeded, CodemodeGroupStatus::from_wire);
            let sequence = g.get("sequence").and_then(Value::as_u64).unwrap_or(idx as u64);
            let error = str_field(g, &["error"]);
            groups_out.push(CodemodeSummaryGroup {
                id,
                summary,
                parent_group_id,
                status,
                sequence,
                error,
            });
        }
    }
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
    let recorded = details
        .and_then(|d| d.get("calls"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for (idx, call) in recorded.iter().enumerate() {
        let Some(name) = str_field(call, &["name"]) else {
            continue;
        };
        let id = str_field(call, &["id"]).unwrap_or_else(|| format!("{parent_id}/{name}/{}", idx + 1));
        let parsed_args: Option<Value> = if historical_args.contains_key(&id) {
            None
        } else {
            call.get("args").and_then(Value::as_str).and_then(|s| {
                serde_json::from_str::<Value>(s)
                    .ok()
                    .or_else(|| parse_truncated_json_object(s))
            })
        };
        let args_val = historical_args.get(&id).copied().or(parsed_args.as_ref());
        let args_summary = args_val
            .and_then(|a| format_tool_args_summary(&name, a))
            .or_else(|| str_field(call, &["args"]));
        let tool_summary = args_val
            .and_then(extract_tool_summary)
            .or_else(|| str_field(call, &["toolSummary"]));
        let group_id = str_field(call, &["groupId"]);
        let call_sequence = call.get("sequence").and_then(Value::as_u64);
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
                group_id,
                call_sequence,
                tool_name: name,
                args_summary,
                tool_summary,
                codemode_script: None,
                codemode_groups: Vec::new(),
                status,
                background: false,
                output_preview,
                diff: None,
                language,
                truncated: false,
                total_lines: None,
                expanded_override: None,
                history_missing_result,
                custom_rendered_lines: None,
            },
            body_ref: None,
            fetched_text: None,
        });
    }
    if let Some(helper_calls) = details
        .and_then(|d| d.get("codemodeActions"))
        .and_then(|a| a.get("calls"))
        .and_then(Value::as_array)
    {
        for (idx, action) in helper_calls.iter().enumerate() {
            let Some(name) = str_field(action, &["name"]) else {
                continue;
            };
            let id = str_field(action, &["id"]).unwrap_or_else(|| format!("{parent_id}/action/{}", idx + 1));
            let args_summary = action
                .get("arguments")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|s| !s.is_empty());
            let status = match str_field(action, &["status"]).as_deref() {
                Some("running") => ToolCardStatus::Running,
                Some("error" | "cancelled") => ToolCardStatus::Failed {
                    duration_ms: None,
                    exit_code: None,
                },
                _ => ToolCardStatus::Succeeded { duration_ms: None },
            };
            let output_preview = str_field(action, &["error"]).unwrap_or_else(|| {
                action
                    .get("discovery")
                    .and_then(|disc| {
                        let count = disc.get("count").and_then(Value::as_u64)?;
                        let names: Vec<&str> = disc
                            .get("names")
                            .and_then(Value::as_array)
                            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        if names.is_empty() {
                            Some(format!("{count} tools"))
                        } else {
                            Some(format!("{count} tools: {}", names.join(", ")))
                        }
                    })
                    .unwrap_or_default()
            });
            out.push(ToolCardData {
                card: CompactToolCard {
                    tool_call_id: id,
                    parent_tool_call_id: Some(parent_id.to_string()),
                    group_id: None,
                    call_sequence: None,
                    tool_name: name,
                    args_summary,
                    tool_summary: None,
                    codemode_script: None,
                    codemode_groups: Vec::new(),
                    status,
                    background: false,
                    output_preview,
                    diff: None,
                    language: None,
                    truncated: false,
                    total_lines: None,
                    expanded_override: None,
                    history_missing_result: false,
                    custom_rendered_lines: None,
                },
                body_ref: None,
                fetched_text: None,
            });
        }
    }
    if let Some(stored) = details
        .and_then(|d| d.get("metisStoredChanges"))
        .and_then(Value::as_array)
    {
        for (idx, change) in stored.iter().enumerate() {
            let Some(path) = str_field(change, &["path"]) else {
                continue;
            };
            let language = infer_language_from_summary(&path);
            let is_added = matches!(str_field(change, &["kind"]).as_deref(), Some("add" | "added"));
            let diff = change
                .get("rows")
                .and_then(Value::as_array)
                .and_then(|rows| build_unified_from_metis_write_rows(rows, is_added))
                .map(|unified| ToolDiffPayload::Unified {
                    diff: unified,
                    language: language.clone(),
                });
            out.push(ToolCardData {
                card: CompactToolCard {
                    tool_call_id: format!("{parent_id}/stored/{}", idx + 1),
                    parent_tool_call_id: Some(parent_id.to_string()),
                    group_id: None,
                    call_sequence: None,
                    tool_name: "write".into(),
                    args_summary: Some(path),
                    tool_summary: None,
                    codemode_script: None,
                    codemode_groups: Vec::new(),
                    status: ToolCardStatus::Succeeded { duration_ms: None },
                    background: false,
                    output_preview: String::new(),
                    diff,
                    language,
                    truncated: false,
                    total_lines: None,
                    expanded_override: None,
                    history_missing_result: false,
                    custom_rendered_lines: None,
                },
                body_ref: None,
                fetched_text: None,
            });
        }
    }
}

fn hydrate_action_fusion_command(
    msg: Option<&Value>,
    fusion: &Value,
    parent_id: &str,
) -> Option<(String, ToolCardData)> {
    let cmd = fusion.get("command")?;
    let command_text = str_field(cmd, &["command"])?;
    let output_block = cmd.get("outputBlock").and_then(Value::as_u64).map(|n| n as usize);
    let content_blocks = msg.and_then(|m| m.get("content")).and_then(Value::as_array);
    let mut mutation_preview = String::new();
    let mut cmd_output = String::new();
    if let (Some(blocks), Some(idx)) = (content_blocks, output_block) {
        let mut_end = idx.saturating_sub(1).min(blocks.len());
        if let Some(text) = join_text_json_array(&blocks[..mut_end]) {
            mutation_preview = text;
        }
        if let Some(text) = blocks.get(idx).and_then(|b| b.get("text")).and_then(Value::as_str) {
            cmd_output = text.to_string();
        }
    }
    if cmd_output.is_empty()
        && let Some(err) = str_field(cmd, &["error"])
    {
        cmd_output = err;
    }
    if let Some(full_path) = str_field(cmd, &["fullOutputPath"])
        && !cmd_output.contains(&full_path)
    {
        if !cmd_output.is_empty() && !cmd_output.ends_with('\n') {
            cmd_output.push('\n');
        }
        cmd_output.push_str(&format!("Full output: {full_path}"));
    }
    let exit_code = i32_field(cmd, &["exitCode"]);
    let status_str = str_field(cmd, &["status"]);
    let status = match status_str.as_deref() {
        Some("ok" | "success" | "succeeded") => ToolCardStatus::Succeeded { duration_ms: None },
        _ => ToolCardStatus::Failed {
            duration_ms: None,
            exit_code,
        },
    };
    let card = ToolCardData {
        card: CompactToolCard {
            tool_call_id: format!("{parent_id}::fusion"),
            parent_tool_call_id: None,
            group_id: None,
            call_sequence: None,
            tool_name: "bash".into(),
            args_summary: Some(command_text),
            tool_summary: None,
            codemode_script: None,
            codemode_groups: Vec::new(),
            status,
            background: false,
            output_preview: cmd_output,
            diff: None,
            language: None,
            truncated: cmd.get("truncated").and_then(Value::as_bool).unwrap_or(false),
            total_lines: None,
            expanded_override: None,
            history_missing_result: false,
            custom_rendered_lines: None,
        },
        body_ref: None,
        fetched_text: None,
    };
    Some((mutation_preview, card))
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
    if lower == "bash" || lower == "powershell" || lower == "exec_command" || lower == "exec-command" {
        if let Some(raw_cmd) = str_field(args, &["command", "cmd"]) {
            let cmd = raw_cmd.replace("\r\n", "\n").replace('\r', "\n");
            let trimmed = cmd.trim();
            if !trimmed.is_empty() {
                return Some(if args.get("tty").and_then(Value::as_bool) == Some(true) {
                    format!("[tty] {trimmed}")
                } else {
                    trimmed.to_string()
                });
            }
        }
        let sid = args
            .get("session_id")
            .or_else(|| args.get("sessionId"))
            .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(ToString::to_string)));
        if let Some(id) = sid {
            if args.get("kill").and_then(Value::as_bool) == Some(true) {
                return Some(format!("#{id} (kill)"));
            }
            let has_input = args
                .get("stdin")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            return Some(if has_input { format!("#{id} (input)") } else { format!("#{id} (poll)") });
        }
        return None;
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
    if lower == "neural_search" || lower == "neural-search" {
        let action = str_field(args, &["action"]).unwrap_or_default();
        let params = args.get("params").unwrap_or(args);
        let target = str_field(params, &["query", "pattern", "path", "symbol"])
            .or_else(|| {
                params
                    .get("patterns")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .take(3)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| str_field(args, &["query", "pattern", "path"]));
        return match (action.is_empty(), target) {
            (false, Some(t)) => Some(format!("{action} {t}")),
            (false, None) => Some(action),
            (true, Some(t)) => Some(t),
            (true, None) => None,
        };
    }
    if lower == "tool_search" || lower == "tool-search" {
        return str_field(args, &["query", "name", "server", "namespace"]);
    }
    if matches!(
        lower.as_str(),
        "web_access" | "web-access" | "web_search" | "fetch_content" | "get_search_content" | "source_check"
    ) {
        let action = str_field(args, &["action"]);
        let target = str_field(args, &["query", "url", "searchId"])
            .or_else(|| {
                args.get("queries")
                    .or_else(|| args.get("urls"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
        return match (action, target) {
            (Some(a), Some(t)) => Some(format!("{a} {t}")),
            (Some(a), None) => Some(a),
            (None, Some(t)) => Some(t),
            (None, None) => None,
        };
    }
    if matches!(lower.as_str(), "session_recall" | "session-recall" | "session_search" | "session_query") {
        let action = str_field(args, &["action"]);
        let target = str_field(args, &["query", "sessionId", "session_id", "path"]);
        return match (action, target) {
            (Some(a), Some(t)) => Some(format!("{a} {t}")),
            (Some(a), None) => Some(a),
            (None, Some(t)) => Some(t),
            (None, None) => None,
        };
    }
    str_field(args, &["path", "file_path", "command", "cmd", "pattern", "query", "url"])
}

const TRUNCATED_ARG_KEYS: &[&str] = &[
    "path",
    "file_path",
    "command",
    "cmd",
    "stdin",
    "pattern",
    "query",
    "url",
    "toolSummary",
    "tool_summary",
];

fn skip_json_ws(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn unescape_partial_json_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn scan_json_string(s: &str, start: usize) -> Option<(String, usize, bool)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        if escaped {
            escaped = false;
        } else if bytes[i] == b'\\' {
            escaped = true;
        } else if bytes[i] == b'"' {
            let val = serde_json::from_str::<String>(&s[start..=i]).ok()?;
            return Some((val, i + 1, true));
        }
        i += 1;
    }
    let mut end = s.len().min(start + 2048);
    while end > start + 1 && !s.is_char_boundary(end) {
        end -= 1;
    }
    Some((unescape_partial_json_str(&s[start + 1..end]), s.len(), false))
}

fn scan_json_balanced(s: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    let (mut depth, mut in_str, mut escaped, mut i) = (0usize, false, false, start);
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == open {
            depth += 1;
        } else if b == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn parse_truncated_json_object(raw: &str) -> Option<Value> {
    let s = raw.trim_start();
    if !s.starts_with('{') {
        return None;
    }
    let mut map = serde_json::Map::new();
    let bytes = s.as_bytes();
    let mut i = 1usize;
    while i < bytes.len() {
        i = skip_json_ws(s, i);
        if i >= bytes.len() || bytes[i] == b'}' {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let (key, after_key, key_closed) = scan_json_string(s, i)?;
        if !key_closed {
            break;
        }
        i = skip_json_ws(s, after_key);
        if bytes.get(i) != Some(&b':') {
            break;
        }
        i = skip_json_ws(s, i + 1);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'"' => {
                let Some((val, next_i, closed)) = scan_json_string(s, i) else {
                    break;
                };
                if closed || TRUNCATED_ARG_KEYS.contains(&key.as_str()) {
                    map.insert(key, Value::String(val));
                }
                if !closed {
                    break;
                }
                i = next_i;
            }
            b'{' | b'[' => {
                let close = if bytes[i] == b'{' { b'}' } else { b']' };
                let Some(next_i) = scan_json_balanced(s, i, bytes[i], close) else {
                    break;
                };
                if let Ok(val) = serde_json::from_str::<Value>(&s[i..next_i]) {
                    map.insert(key, val);
                }
                i = next_i;
            }
            _ => {
                let mut end = i;
                while end < bytes.len() && !matches!(bytes[end], b',' | b'}') && !bytes[end].is_ascii_whitespace() {
                    end += 1;
                }
                if let Ok(val) = serde_json::from_str::<Value>(&s[i..end]) {
                    map.insert(key, val);
                }
                i = end;
            }
        }
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

pub(super) fn infer_language_from_summary(summary: &str) -> Option<String> {
    let raw_token = summary.split_whitespace().next()?;
    let token = strip_line_range_suffix(raw_token);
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
    if let Some(write_diff) = details.get("metisWriteDiff")
        && let Some(rows) = write_diff.get("rows").and_then(Value::as_array)
    {
        let is_added = matches!(str_field(write_diff, &["kind"]).as_deref(), Some("add" | "added"));
        if let Some(unified) = build_unified_from_metis_write_rows(rows, is_added) {
            return Some(ToolDiffPayload::Unified {
                diff: unified,
                language,
            });
        }
    }
    if let (Some(old), Some(new)) = (
        str_field(details, &["oldText", "old"]),
        str_field(details, &["newText", "new"]),
    ) {
        return Some(ToolDiffPayload::BeforeAfter { old, new, language });
    }
    None
}

fn strip_line_range_suffix(token: &str) -> &str {
    let Some((head, tail)) = token.rsplit_once(':') else {
        return token;
    };
    if tail.is_empty() {
        return token;
    }
    let valid_range = if let Some((a, b)) = tail.split_once('-') {
        !a.is_empty() && !b.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && b.bytes().all(|c| c.is_ascii_digit())
    } else {
        tail.bytes().all(|c| c.is_ascii_digit())
    };
    if valid_range { head } else { token }
}

fn build_unified_from_metis_write_rows(rows: &[Value], is_added_file: bool) -> Option<String> {
    let mut hunks: Vec<String> = Vec::new();
    let mut cur_lines: Vec<String> = Vec::new();
    let mut old_start: Option<u64> = None;
    let mut new_start: Option<u64> = None;
    let mut old_count = 0usize;
    let mut new_count = 0usize;
    let flush = |hunks: &mut Vec<String>,
                 cur_lines: &mut Vec<String>,
                 old_start: &mut Option<u64>,
                 new_start: &mut Option<u64>,
                 old_count: &mut usize,
                 new_count: &mut usize| {
        if cur_lines.is_empty() {
            return;
        }
        let os = if is_added_file && *old_count == 0 {
            0
        } else {
            old_start.unwrap_or(u64::from(*old_count > 0))
        };
        let ns = new_start.unwrap_or(u64::from(*new_count > 0));
        hunks.push(format!(
            "@@ -{os},{} +{ns},{} @@\n{}",
            *old_count,
            *new_count,
            cur_lines.join("\n")
        ));
        cur_lines.clear();
        *old_start = None;
        *new_start = None;
        *old_count = 0;
        *new_count = 0;
    };
    for row in rows {
        let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "separator" {
            flush(
                &mut hunks,
                &mut cur_lines,
                &mut old_start,
                &mut new_start,
                &mut old_count,
                &mut new_count,
            );
            continue;
        }
        let content = row.get("content").and_then(Value::as_str).unwrap_or("");
        let old_num = row
            .get("oldNumber")
            .or_else(|| row.get("lineNumber"))
            .and_then(Value::as_u64);
        let new_num = row
            .get("newNumber")
            .or_else(|| row.get("lineNumber"))
            .and_then(Value::as_u64);
        match kind {
            "add" => {
                if new_start.is_none() {
                    new_start = new_num;
                }
                new_count += 1;
                cur_lines.push(format!("+{content}"));
            }
            "remove" => {
                if old_start.is_none() {
                    old_start = old_num;
                }
                old_count += 1;
                cur_lines.push(format!("-{content}"));
            }
            "context" => {
                if old_start.is_none() {
                    old_start = old_num;
                }
                if new_start.is_none() {
                    new_start = new_num;
                }
                old_count += 1;
                new_count += 1;
                cur_lines.push(format!(" {content}"));
            }
            _ => {}
        }
    }
    flush(
        &mut hunks,
        &mut cur_lines,
        &mut old_start,
        &mut new_start,
        &mut old_count,
        &mut new_count,
    );
    (!hunks.is_empty()).then(|| hunks.join("\n"))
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

    #[test]
    fn hydrates_truncated_codemode_nested_json_args_without_raw_json_fallback() {
        let mut ids = KittyIdAllocator::default();
        let item = HistoryItem {
            entry_id: "cm-trunc".into(),
            parent_id: None,
            entry_type: "message".into(),
            role: Some("toolResult".into()),
            timestamp: "2026-12-11T15:00:00Z".into(),
            custom_type: None,
            tool_call_id: Some("call_cm".into()),
            parent_tool_call_id: None,
            group_key: None,
            preview_text: Some("Script completed".into()),
            truncated: false,
            oversized: false,
            raw_bytes: 1024,
            body_ref: None,
            body: Some(json!({
                "type": "message",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call_cm",
                    "toolName": "codemode",
                    "content": [{ "type": "text", "text": "Script completed\nWall time 0.2 seconds\nOutput:\n{}" }],
                    "nestedCalls": {
                        "calls": [
                            { "id": "call_cm/1", "name": "write", "status": "ok", "argumentsBytes": 14876 },
                            { "id": "call_cm/2", "name": "edit", "status": "ok", "argumentsBytes": 9200 },
                            { "id": "call_cm/3", "name": "bash", "status": "ok", "argumentsBytes": 3000 }
                        ],
                        "complete": true
                    },
                    "details": {
                        "calls": [
                            {
                                "id": "call_cm/1",
                                "name": "write",
                                "args": concat!(
                                    "{\"path\":\"santa-voxel-town/src/engine/voxelBuilder.js\",",
                                    "\"content\":\"import * as THREE from 'three';\\n/**\\n * truncated"
                                ),
                                "status": "ok",
                                "sequence": 1
                            },
                            {
                                "id": "call_cm/2",
                                "name": "edit",
                                "args": "{\"path\":\"santa-voxel-town/src/world/props.js\",\"edits\":[{\"oldText\":\"abc",
                                "status": "ok",
                                "sequence": 2
                            },
                            {
                                "id": "call_cm/3",
                                "name": "bash",
                                "args": "{\"command\":\"node --check santa-voxel-town/src/world/props.js && echo ok",
                                "status": "ok",
                                "sequence": 3
                            }
                        ]
                    }
                }
            })),
        };
        let body = hydrate_from_history_item(&item, &EntryKind::ToolResult, &mut ids).unwrap();
        assert_eq!(body.child_tools.len(), 3);
        assert_eq!(
            body.child_tools[0].card.args_summary.as_deref(),
            Some("santa-voxel-town/src/engine/voxelBuilder.js")
        );
        assert_eq!(body.child_tools[0].card.language.as_deref(), Some("js"));
        assert_eq!(
            body.child_tools[1].card.args_summary.as_deref(),
            Some("santa-voxel-town/src/world/props.js")
        );
        assert_eq!(
            body.child_tools[2].card.args_summary.as_deref(),
            Some("node --check santa-voxel-town/src/world/props.js && echo ok")
        );
    }

    #[test]
    fn format_tool_args_summary_handles_tty_whitespace_and_background_ops() {
        assert_eq!(
            format_tool_args_summary("bash", &json!({ "command": "\r\npython3 -i\r\n", "tty": true })).as_deref(),
            Some("[tty] python3 -i")
        );
        assert_eq!(
            format_tool_args_summary("bash", &json!({ "command": "   ", "session_id": 7 })).as_deref(),
            Some("#7 (poll)")
        );
        assert_eq!(
            format_tool_args_summary("powershell", &json!({ "session_id": 9, "stdin": "y\n" })).as_deref(),
            Some("#9 (input)")
        );
        assert_eq!(
            format_tool_args_summary("bash", &json!({ "session_id": 9, "kill": true })).as_deref(),
            Some("#9 (kill)")
        );
        let trunc = parse_truncated_json_object(r#"{"session_id":7,"stdin":"long input truncated"#).unwrap();
        assert_eq!(format_tool_args_summary("bash", &trunc).as_deref(), Some("#7 (input)"));

        let mut ids = KittyIdAllocator::default();
        let legacy_bg = make_history_item(
            "e-legacy-bg",
            "message",
            None,
            Some("running...".into()),
            Some(json!({
                "type": "message",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "tc-legacy-bg",
                    "toolName": "exec_command",
                    "isError": false,
                    "content": [{ "type": "text", "text": "running..." }],
                    "details": { "session_id": 7, "chunk_id": "c1", "wall_time_seconds": 1.0 }
                }
            })),
        );
        let hydrated = hydrate_from_history_item(&legacy_bg, &EntryKind::ToolResult, &mut ids).unwrap();
        assert!(hydrated.tool_card.unwrap().card.background, "legacy running exec_command must hydrate background=true");
    }
}
