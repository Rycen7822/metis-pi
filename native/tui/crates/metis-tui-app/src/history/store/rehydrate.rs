use std::collections::HashSet;
use std::ops::Range;

use metis_tui_protocol::{BodyPartResultPayload, HistoryItem, SnapshotKey};
use metis_tui_widgets::{BashExecutionCard, CompactToolCard, ToolCardStatus};

use super::super::hydrate::hydrate_from_history_item;
use super::super::{
    ContentBlock, DEFAULT_OVERSCAN_ENTRIES, DocEntry, EntryImage, EntryKind, HydratedBody,
    ToolCardData,
};
use super::{DocStore, find_tool_card_mut};

const MAX_REHYDRATE_BUFFER_BYTES: usize = 256 * 1024;
const MAX_IMAGE_REHYDRATE_BUFFER_BYTES: usize = 4 * 1024 * 1024;

impl DocStore {
    pub fn apply_body_part(&mut self, part: BodyPartResultPayload) {
        self.apply_body_part_for_req(None, part);
    }

    pub fn apply_body_part_for_req(&mut self, req_id: Option<&str>, mut part: BodyPartResultPayload) {
        if let Some(rid) = req_id {
            if !self.in_flight_body_reqs.contains_key(rid) {
                return;
            }
            self.in_flight_body_reqs.remove(rid);
            if !self.in_flight_body_reqs.values().any(|eid| eid == &part.entry_id) {
                self.in_flight_body_reloads.remove(&part.entry_id);
            }
        } else {
            self.in_flight_body_reloads.remove(&part.entry_id);
            self.in_flight_body_reqs.retain(|_, eid| eid != &part.entry_id);
        }
        let Some(&idx) = self
            .id_to_index
            .get(&part.entry_id)
            .or_else(|| self.tool_id_to_index.get(&part.entry_id))
        else {
            return;
        };
        let was_dehydrated = self.entries[idx].hydrated.is_none();
        let needs_image_rehydrate = self.entries[idx].has_pending_image_rehydration();
        let max_buf_bytes = if needs_image_rehydrate {
            MAX_IMAGE_REHYDRATE_BUFFER_BYTES
        } else {
            MAX_REHYDRATE_BUFFER_BYTES
        };
        let needs_buffer = was_dehydrated
            || needs_image_rehydrate
            || self.pending_body_chunks.contains_key(&part.entry_id)
            || (part.byte_offset == 0
                && !part.eof
                && part.text.as_deref().is_some_and(|t| t.trim_start().starts_with('{')));
        if needs_buffer
            && let Some(chunk) = part.text.as_deref()
            && (!part.eof || self.pending_body_chunks.contains_key(&part.entry_id))
        {
            let (expected_off, buf) = self
                .pending_body_chunks
                .entry(part.entry_id.clone())
                .or_insert_with(|| (0, String::new()));
            if part.byte_offset == 0 {
                buf.clear();
                *expected_off = 0;
            } else if part.byte_offset != *expected_off {
                return;
            }
            let progressed = !chunk.is_empty();
            if progressed {
                buf.push_str(chunk);
                *expected_off = part.byte_offset.saturating_add(chunk.len() as u64);
            }
            if !part.eof && progressed && buf.len() < max_buf_bytes {
                return;
            }
            let (_, assembled) = self
                .pending_body_chunks
                .remove(&part.entry_id)
                .unwrap_or((0, String::new()));
            part.text = Some(assembled);
            part.byte_offset = 0;
        }
        if (was_dehydrated || needs_image_rehydrate)
            && part.byte_offset == 0
            && part.eof
            && let Some(raw) = part.text.as_deref()
            && let Some(val) = parse_json_object(raw)
        {
            let synthetic = synthetic_history_item(&self.entries[idx], val, part.truncated);
            let kind = self.entries[idx].kind.clone();
            if let Some(rehydrated) = hydrate_from_history_item(&synthetic, &kind, &mut self.image_ids) {
                let touch = self.next_touch();
                let entry = &mut self.entries[idx];
                let old_bytes = entry.cached_bytes();
                entry.last_touch = touch;
                entry.truncated = part.truncated;
                if was_dehydrated {
                    entry.hydrated = Some(rehydrated);
                } else if let Some(existing) = &mut entry.hydrated {
                    if !rehydrated.images.is_empty() {
                        existing.images = rehydrated.images;
                    }
                    existing.recompute_bytes();
                    entry.image_rehydration_exhausted = true;
                }
                entry.rendered = None;
                let new_bytes = entry.cached_bytes();
                self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
                if was_dehydrated {
                    self.index_hydrated_tools(idx);
                    self.reconcile_tool_results_for_slice(idx..idx + 1);
                }
                self.invalidate_row_starts();
                return;
            }
        }
        if needs_image_rehydrate && !was_dehydrated {
            self.entries[idx].image_rehydration_exhausted = true;
            return;
        }
        if was_dehydrated
            && part.byte_offset == 0
            && !part.eof
            && let Some(raw) = part.text.as_deref()
            && let Some(fallback_body) = hydrate_truncated_json_entry(&self.entries[idx], raw, part.total_bytes)
        {
            let touch = self.next_touch();
            let entry = &mut self.entries[idx];
            let old_bytes = entry.cached_bytes();
            entry.last_touch = touch;
            entry.truncated = true;
            entry.hydrated = Some(fallback_body);
            entry.rendered = None;
            let new_bytes = entry.cached_bytes();
            self.cached_bytes = self.cached_bytes.saturating_sub(old_bytes) + new_bytes;
            if matches!(self.entries[idx].kind, EntryKind::ToolResult | EntryKind::ToolCall) {
                self.reconcile_tool_result_with_assistant_call(idx);
            }
            self.invalidate_row_starts();
            return;
        }
        self.mutate_entry_body(idx, None, |entry, body| {
            let Some(text) = part.text else {
                return;
            };
            if was_dehydrated {
                if matches!(entry.kind, EntryKind::ToolCall | EntryKind::ToolResult) {
                    let mut card = CompactToolCard::new(entry.id.clone(), "tool");
                    card.status = ToolCardStatus::Succeeded { duration_ms: None };
                    card.output_preview = text;
                    card.truncated = part.truncated;
                    body.tool_card = Some(ToolCardData {
                        card,
                        body_ref: entry.body_ref.clone(),
                        fetched_text: None,
                    });
                } else {
                    let next_byte_offset = text.len() as u64;
                    body.blocks.push(ContentBlock {
                        part_id: "0".into(),
                        block_kind: "text".into(),
                        text,
                        next_byte_offset,
                    });
                }
                entry.truncated = part.truncated;
                return;
            }
            let matched_tool = find_tool_card_mut(body, &part.entry_id).is_some();
            let tool_target = if matched_tool {
                find_tool_card_mut(body, &part.entry_id)
            } else if matches!(entry.kind, EntryKind::ToolCall | EntryKind::ToolResult) {
                body.tool_card.as_mut()
            } else {
                None
            };
            if let Some(data) = tool_target {
                let extracted = extract_tool_expansion_text(&text, part.byte_offset, part.eof, part.total_bytes);
                let target = data.fetched_text.get_or_insert_with(String::new);
                if part.byte_offset == 0 {
                    target.clear();
                }
                target.push_str(&extracted);
                data.card.truncated = part.truncated || !part.eof;
            } else if part.byte_offset > 0
                && body.fetched_body.is_none()
                && body.blocks.len() == 1
                && body.blocks[0].part_id == "0"
            {
                body.blocks[0].text.push_str(&text);
                body.blocks[0].next_byte_offset = body.blocks[0].text.len() as u64;
                entry.truncated = part.truncated;
            } else {
                let target = body.fetched_body.get_or_insert_with(String::new);
                if part.byte_offset == 0 {
                    target.clear();
                }
                target.push_str(&text);
                entry.truncated = part.truncated;
            }
        });
    }

    pub fn apply_loaded_turn_images(&mut self, local_id: &str, loaded: Vec<EntryImage>) -> bool {
        if loaded.is_empty() {
            return false;
        }
        if let Some((_, queued_images)) = self.pending_queued_users.get_mut(local_id) {
            let mut updated = false;
            for img in loaded {
                if let Some(slot) = queued_images.iter_mut().find(|q| q.image_id == img.image_id) {
                    *slot = img;
                    updated = true;
                }
            }
            return updated;
        }
        let target_idx = self.id_to_index.get(local_id).copied().or_else(|| {
            let ids: Vec<u32> = loaded.iter().map(|i| i.image_id).collect();
            self.entries.iter().position(|e| {
                e.hydrated
                    .as_ref()
                    .is_some_and(|h| h.images.iter().any(|img| ids.contains(&img.image_id)))
            })
        });
        let Some(idx) = target_idx else {
            return false;
        };
        if self.entries[idx].hydrated.is_none() {
            return false;
        }
        let mut updated = false;
        self.mutate_entry_body(idx, None, |_, body| {
            for img in loaded {
                if let Some(slot) = body.images.iter_mut().find(|i| i.image_id == img.image_id) {
                    let prev_gen = slot.generation;
                    *slot = img;
                    slot.generation = prev_gen.saturating_add(1);
                    updated = true;
                }
            }
        });
        updated
    }

    pub fn dehydrated_entries_in_range(&self, range: Range<usize>) -> Vec<String> {
        let start = range.start.min(self.entries.len());
        let end = range.end.min(self.entries.len());
        self.entries[start..end]
            .iter()
            .filter(|e| e.body_ref.is_some() && (e.is_dehydrated() || e.has_pending_image_rehydration()))
            .map(|e| e.id.clone())
            .collect()
    }

    pub fn take_needed_rehydrations(
        &mut self,
        viewport_height: usize,
        max_in_flight: usize,
    ) -> (Vec<(SnapshotKey, String)>, Vec<String>) {
        if self.entries.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return (Vec::new(), Vec::new());
        };
        let (_, _, _, vis_start, vis_end) = self.visible_window_snapshot(viewport_height);
        let scan_start = vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let scan_end = (vis_end + DEFAULT_OVERSCAN_ENTRIES).min(self.entries.len());
        let visible_ids: HashSet<&str> = self.entries[scan_start..scan_end]
            .iter()
            .map(|e| e.id.as_str())
            .collect();

        let mut cancelled_reqs = Vec::new();
        self.in_flight_body_reqs.retain(|req_id, eid| {
            if visible_ids.contains(eid.as_str()) {
                true
            } else {
                cancelled_reqs.push(req_id.clone());
                false
            }
        });
        self.in_flight_body_reloads
            .retain(|eid| visible_ids.contains(eid.as_str()));
        self.pending_body_chunks
            .retain(|eid, _| visible_ids.contains(eid.as_str()));

        let mut ordered = self.dehydrated_entries_in_range(vis_start..vis_end);
        let mut above = self.dehydrated_entries_in_range(scan_start..vis_start);
        above.reverse();
        ordered.extend(above);
        ordered.extend(self.dehydrated_entries_in_range(vis_end..scan_end));

        let mut needed = Vec::new();
        for entry_id in ordered {
            if self.in_flight_body_reloads.len() >= max_in_flight {
                break;
            }
            if self.in_flight_body_reloads.insert(entry_id.clone()) {
                needed.push((snapshot.clone(), entry_id));
            }
        }
        (needed, cancelled_reqs)
    }

    pub fn take_needed_tool_expansions_in_viewport(
        &mut self,
        viewport_height: usize,
        max_in_flight: usize,
    ) -> Vec<(SnapshotKey, String)> {
        if self.entries.is_empty() || self.in_flight_body_reloads.len() >= max_in_flight {
            return Vec::new();
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return Vec::new();
        };
        let (_, _, _, vis_start, vis_end) = self.visible_window_snapshot(viewport_height);
        let start = vis_start.saturating_sub(DEFAULT_OVERSCAN_ENTRIES);
        let end = (vis_end + DEFAULT_OVERSCAN_ENTRIES).min(self.entries.len());
        let mut needed = Vec::new();
        for entry in self.entries[start..end].iter().rev() {
            if self.in_flight_body_reloads.len() >= max_in_flight {
                break;
            }
            if entry.durability.is_none() {
                continue;
            }
            let Some(body) = &entry.hydrated else {
                continue;
            };
            let needs_fetch = body
                .tool_card
                .as_ref()
                .is_some_and(|d| d.card.truncated && d.fetched_text.is_none())
                || body
                    .child_tools
                    .iter()
                    .any(|d| d.card.truncated && d.fetched_text.is_none());
            if needs_fetch && self.in_flight_body_reloads.insert(entry.id.clone()) {
                needed.push((snapshot.clone(), entry.id.clone()));
            }
        }
        needed
    }

    pub fn register_body_request(&mut self, req_id: String, entry_id: String) {
        self.in_flight_body_reloads.insert(entry_id.clone());
        self.in_flight_body_reqs.insert(req_id, entry_id);
    }

    pub fn pending_body_chunk_offset(&self, entry_id: &str) -> Option<u64> {
        self.pending_body_chunks.get(entry_id).map(|(off, _)| *off)
    }

    pub fn fail_body_request(&mut self, req_id: &str) {
        if let Some(entry_id) = self.in_flight_body_reqs.remove(req_id) {
            self.in_flight_body_reloads.remove(&entry_id);
            self.pending_body_chunks.remove(&entry_id);
            if let Some(&idx) = self
                .id_to_index
                .get(&entry_id)
                .or_else(|| self.tool_id_to_index.get(&entry_id))
                && self.entries[idx].has_pending_image_rehydration()
            {
                self.entries[idx].image_rehydration_exhausted = true;
            }
        }
    }
}

fn parse_json_object(raw: &str) -> Option<serde_json::Value> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    val.is_object().then_some(val)
}

fn extract_json_string_field_values(raw: &str, key: &str, max_items: usize) -> Vec<String> {
    let needle = format!("\"{key}\"");
    let mut out = Vec::new();
    let mut rest = raw;
    while out.len() < max_items
        && let Some(pos) = rest.find(&needle)
    {
        rest = &rest[pos + needle.len()..];
        let Some(after_colon) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let after_colon = after_colon.trim_start();
        if !after_colon.starts_with('"') {
            continue;
        }
        let bytes = after_colon.as_bytes();
        let mut end = 1usize;
        let mut escaped = false;
        let mut closed = false;
        while end < bytes.len() {
            if escaped {
                escaped = false;
            } else if bytes[end] == b'\\' {
                escaped = true;
            } else if bytes[end] == b'"' {
                closed = true;
                break;
            }
            end += 1;
        }
        if closed {
            if let Ok(decoded) = serde_json::from_str::<String>(&after_colon[..=end])
                && !decoded.trim().is_empty()
            {
                out.push(decoded);
            }
            rest = &after_colon[end + 1..];
        } else {
            let mut end_idx = after_colon.len().min(4096);
            while end_idx > 1 && !after_colon.is_char_boundary(end_idx) {
                end_idx -= 1;
            }
            let cleaned = after_colon[1..end_idx]
                .replace("\\n", "\n")
                .replace("\\t", "\t")
                .replace("\\\"", "\"");
            if !cleaned.trim().is_empty() {
                out.push(cleaned);
            }
            break;
        }
    }
    out
}

fn extract_tool_expansion_text(raw: &str, byte_offset: u64, eof: bool, total_bytes: u64) -> String {
    if byte_offset != 0 {
        return raw.to_string();
    }
    if eof {
        return parse_json_object(raw)
            .and_then(|v| extract_tool_output_text(&v))
            .unwrap_or_else(|| raw.to_string());
    }
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return raw.to_string();
    }
    let total_kib = total_bytes.max(raw.len() as u64).div_ceil(1024);
    let notice = format!("[output truncated — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]");
    let texts = extract_json_string_field_values(trimmed, "text", 16);
    if texts.is_empty() {
        notice
    } else {
        format!("{}\n{notice}", texts.join("\n"))
    }
}

fn hydrate_truncated_json_entry(entry: &DocEntry, raw: &str, total_bytes: u64) -> Option<HydratedBody> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let total_kib = total_bytes.max(raw.len() as u64).div_ceil(1024);
    let has_image = trimmed.contains("\"type\":\"image\"")
        || trimmed.contains("\"type\": \"image\"")
        || trimmed.contains("\"mimeType\":\"image/")
        || trimmed.contains("\"mimeType\": \"image/");
    let texts = extract_json_string_field_values(trimmed, "text", 8);
    let mut body = HydratedBody::empty();

    if matches!(entry.kind, EntryKind::Bash) {
        let command = extract_json_string_field_values(trimmed, "command", 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        let output = extract_json_string_field_values(trimmed, "output", 1)
            .into_iter()
            .next()
            .unwrap_or_else(|| {
                format!("[output truncated — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]")
            });
        let exclude = trimmed.contains("\"excludeFromContext\":true")
            || trimmed.contains("\"excludeFromContext\": true");
        let mut card = BashExecutionCard::new(command, exclude);
        card.running = false;
        card.output = output;
        body.bash_card = Some(card);
        body.recompute_bytes();
        return Some(body);
    }

    if matches!(entry.kind, EntryKind::ToolCall | EntryKind::ToolResult) {
        let tool_name = extract_json_string_field_values(trimmed, "toolName", 1)
            .into_iter()
            .next()
            .unwrap_or_else(|| "tool".into());
        let is_error = trimmed.contains("\"isError\":true") || trimmed.contains("\"isError\": true");
        let preview = if !texts.is_empty() {
            texts.join("\n")
        } else {
            format!("[output truncated — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]")
        };
        let tool_call_id = extract_json_string_field_values(trimmed, "toolCallId", 1)
            .into_iter()
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| entry.id.clone());
        let mut card = CompactToolCard::new(tool_call_id, tool_name);
        card.status = if is_error {
            ToolCardStatus::Failed {
                duration_ms: None,
                exit_code: None,
            }
        } else {
            ToolCardStatus::Succeeded { duration_ms: None }
        };
        card.output_preview = preview;
        card.truncated = true;
        body.tool_card = Some(ToolCardData {
            card,
            body_ref: entry.body_ref.clone(),
            fetched_text: None,
        });
        body.recompute_bytes();
        return Some(body);
    }

    let mut parts = texts;
    if has_image {
        parts.push(format!(
            "[image attachment omitted — entry exceeds 256 KiB inline preview ({total_kib} KiB total)]"
        ));
    }
    let combined = if parts.is_empty() {
        format!("[entry truncated — exceeds 256 KiB inline preview ({total_kib} KiB total)]")
    } else {
        parts.join("\n")
    };
    let next_byte_offset = combined.len() as u64;
    body.blocks.push(ContentBlock {
        part_id: "0".into(),
        block_kind: "text".into(),
        text: combined,
        next_byte_offset,
    });
    body.recompute_bytes();
    Some(body)
}

fn synthetic_history_item(entry: &DocEntry, body: serde_json::Value, truncated: bool) -> HistoryItem {
    let msg = body.get("message");
    let role = msg
        .and_then(|m| m.get("role"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string)
        .or_else(|| match entry.kind {
            EntryKind::User => Some("user".into()),
            EntryKind::Assistant => Some("assistant".into()),
            EntryKind::ToolResult => Some("toolResult".into()),
            _ => None,
        });
    let tool_call_id = msg
        .and_then(|m| m.get("toolCallId"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    let parent_tool_call_id = msg
        .and_then(|m| m.get("parentToolCallId"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    let entry_type = body
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(match &entry.kind {
            EntryKind::Compaction => "compaction",
            EntryKind::BranchSummary => "branch_summary",
            EntryKind::Custom(_) => "custom",
            _ => "message",
        })
        .to_string();
    let custom_type = match &entry.kind {
        EntryKind::Custom(name) => Some(name.clone()),
        _ => body
            .get("customType")
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string),
    };
    HistoryItem {
        entry_id: entry.id.clone(),
        parent_id: entry.parent_id.clone(),
        entry_type,
        role,
        timestamp: entry.timestamp.clone(),
        custom_type,
        tool_call_id,
        parent_tool_call_id,
        group_key: None,
        preview_text: None,
        body: Some(body),
        truncated,
        oversized: entry.oversized,
        raw_bytes: entry.raw_bytes,
        body_ref: entry.body_ref.clone(),
    }
}

fn extract_tool_output_text(val: &serde_json::Value) -> Option<String> {
    let content = val.get("message")?.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let arr = content.as_array()?;
    let parts: Vec<&str> = arr
        .iter()
        .filter_map(|b| b.get("text").and_then(serde_json::Value::as_str))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}
