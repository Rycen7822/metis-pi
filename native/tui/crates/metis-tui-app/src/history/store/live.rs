use std::time::Instant;

use metis_tui_protocol::{
    BlockDeltaPayload, BodyRef, CodemodeGroupWire, Durability, EntryLinkPayload,
    ToolFinishedPayload, ToolPhase, ToolPreviewPayload, ToolStartedPayload,
};
use metis_tui_widgets::{
    BashExecutionCard, CodemodeGroupStatus, CodemodeSummaryGroup, CompactToolCard, KnownToolKind,
    ThinkingDisplayMode, ToolCardStatus, ToolDiffPayload, parse_codemode_wall_time_ms,
};

use super::super::hydrate::infer_language_from_summary;
use super::super::render::join_text_blocks;
use super::super::{
    ContentBlock, DocEntry, EntryImage, EntryKind, HydratedBody, ThinkingRunClock, ToolCardData,
};
use super::thinking::rendered_thinking_run_slots;
use super::{DocStore, find_tool_card_mut};

fn apply_codemode_group_updates(
    body: &mut HydratedBody,
    tool_call_id: &str,
    codemode_groups: Option<&[CodemodeGroupWire]>,
    codemode_call_groups: Option<&std::collections::BTreeMap<String, String>>,
) {
    if let Some(groups) = codemode_groups
        && let Some(data) = find_tool_card_mut(body, tool_call_id)
    {
        data.card.codemode_groups = groups
            .iter()
            .map(|g| CodemodeSummaryGroup {
                id: g.id.clone(),
                summary: g.summary.clone(),
                parent_group_id: g.parent_group_id.clone(),
                status: CodemodeGroupStatus::from_wire(&g.status),
                sequence: g.sequence,
                error: g.error.clone(),
            })
            .collect();
    }
    if let Some(call_groups) = codemode_call_groups {
        for child in &mut body.child_tools {
            if let Some(gid) = call_groups.get(&child.card.tool_call_id) {
                child.card.group_id = Some(gid.clone());
            }
        }
    }
}

fn settle_pending_tools(body: &mut HydratedBody) {
    if let Some(data) = body.tool_card.as_mut() {
        if matches!(data.card.status, ToolCardStatus::Pending | ToolCardStatus::Running) {
            data.card.status = ToolCardStatus::Failed {
                duration_ms: None,
                exit_code: None,
            };
        }
        for group in &mut data.card.codemode_groups {
            if group.status == CodemodeGroupStatus::Running {
                group.status = CodemodeGroupStatus::Failed;
            }
        }
    }
    for child in &mut body.child_tools {
        if matches!(child.card.status, ToolCardStatus::Pending | ToolCardStatus::Running) {
            child.card.status = ToolCardStatus::Failed {
                duration_ms: None,
                exit_code: None,
            };
        }
    }
    if let Some(bash) = body.bash_card.as_mut() {
        bash.running = false;
    }
}

impl DocStore {
    pub fn push_local_entry(&mut self, id: String, kind: EntryKind, text: String, is_live: bool) {
        self.push_local_entry_with_images(id, kind, text, Vec::new(), is_live);
    }

    pub fn upsert_local_entry(&mut self, id: String, kind: EntryKind, text: String) {
        if let Some(&idx) = self.id_to_index.get(&id) {
            self.mutate_entry_body(idx, Some(false), |_, body| {
                body.blocks.clear();
                body.blocks.push(ContentBlock {
                    part_id: "0".into(),
                    block_kind: "text".into(),
                    text,
                    next_byte_offset: 0,
                });
                body.fetched_body = None;
            });
            return;
        }
        self.push_local_entry(id, kind, text, false);
    }

    pub fn push_local_entry_with_images(
        &mut self,
        id: String,
        kind: EntryKind,
        text: String,
        images: Vec<EntryImage>,
        is_live: bool,
    ) {
        let matched_link = if kind == EntryKind::User && id.starts_with("local-") {
            self.unmatched_user_links.remove(&id)
        } else {
            None
        };
        let (effective_id, link_meta, resolved_text) = match matched_link {
            Some((eid, parent_id, durability, user_text)) => (eid, Some((parent_id, durability)), user_text.unwrap_or(text)),
            None => (id, None, text),
        };
        if self.id_to_index.contains_key(&effective_id) {
            return;
        }
        let mut body = HydratedBody::empty();
        body.blocks.push(ContentBlock {
            part_id: "0".into(),
            block_kind: "text".into(),
            text: resolved_text,
            next_byte_offset: 0,
        });
        body.images = images;
        body.recompute_bytes();
        let raw_bytes = body.accounted_bytes as u64;
        let idx = self.push_entry(effective_id, kind, is_live, raw_bytes, body);
        if let Some((parent_id, durability)) = link_meta {
            self.entries[idx].parent_id = parent_id;
            self.entries[idx].durability = Some(durability);
        }
        if !self.follow_tail {
            self.unread_count = self.unread_count.saturating_add(1);
        }
    }

    pub fn attach_image_to_entry(
        &mut self,
        entry_id: &str,
        mime_type: String,
        path: Option<String>,
        raw_bytes: Option<&[u8]>,
    ) -> Option<u32> {
        let idx = self
            .id_to_index
            .get(entry_id)
            .or_else(|| self.live_id_to_index.get(entry_id))
            .copied()?;
        let image_id = self.image_ids.allocate();
        let img = EntryImage::from_raw(image_id, mime_type, path, raw_bytes);
        self.mutate_entry_body(idx, None, |_, body| body.images.push(img));
        Some(image_id)
    }

    pub fn apply_block_delta(&mut self, payload: BlockDeltaPayload) {
        self.apply_block_delta_with_live(payload, true);
    }

    pub fn apply_block_delta_with_live(&mut self, payload: BlockDeltaPayload, is_live: bool) {
        self.apply_block_delta_at(payload, is_live, Instant::now());
    }

    pub fn apply_block_delta_at(&mut self, payload: BlockDeltaPayload, is_live: bool, now: Instant) {
        let idx = if let Some(&i) = self
            .live_id_to_index
            .get(&payload.live_id)
            .or_else(|| self.id_to_index.get(&payload.live_id))
        {
            i
        } else {
            let mut body = HydratedBody::empty();
            body.recompute_bytes();
            let new_idx = self.push_entry(payload.live_id.clone(), EntryKind::Assistant, is_live, 0, body);
            if !self.follow_tail {
                self.unread_count = self.unread_count.saturating_add(1);
            }
            new_idx
        };

        if is_live {
            let live_snapshot = self.live_indices.clone();
            for other_idx in live_snapshot {
                if other_idx != idx {
                    self.close_thinking_runs_for_entry(other_idx, now);
                }
            }
        }

        let entry_id = self.entries[idx].id.clone();
        let is_non_empty_thinking_delta =
            payload.block_kind == "thinking" && !payload.delta.trim().is_empty();
        let mut fold_runs: Vec<usize> = Vec::new();
        self.mutate_entry_body(idx, Some(is_live), |entry, body| {
            let block = if let Some(b) = body
                .blocks
                .iter_mut()
                .find(|b| b.part_id == payload.part_id && b.block_kind == payload.block_kind)
            {
                b
            } else {
                body.blocks.push(ContentBlock {
                    part_id: payload.part_id,
                    block_kind: payload.block_kind,
                    text: String::new(),
                    next_byte_offset: 0,
                });
                body.blocks.last_mut().expect("just pushed block")
            };

            if payload.offset >= block.next_byte_offset || block.text.is_empty() {
                block.text.push_str(&payload.delta);
                block.next_byte_offset = payload.offset.saturating_add(payload.delta.len() as u64);
            }

            if entry.kind == EntryKind::Assistant {
                let slots = rendered_thinking_run_slots(&body.blocks);
                for (run_idx, ended_in_content) in slots {
                    while body.thinking_runs.len() <= run_idx {
                        body.thinking_runs.push(ThinkingRunClock::active(now));
                    }
                    let clock = &mut body.thinking_runs[run_idx];
                    if clock.started_at.is_none() {
                        clock.started_at = Some(now);
                    }
                    if ended_in_content || !is_live {
                        clock.close(now);
                        if !clock.folded_on_end {
                            clock.folded_on_end = true;
                            fold_runs.push(run_idx);
                        }
                    } else if is_non_empty_thinking_delta && clock.ended_at.is_some() {
                        clock.ended_at = None;
                        clock.duration_ms = None;
                        clock.folded_on_end = false;
                    }
                }
            }
        });
        for run_idx in fold_runs {
            let key = (entry_id.clone(), run_idx);
            self.thinking_overrides.remove(&key);
            self.thinking_peek_scroll.remove(&key);
        }
    }

    pub fn push_bash_entry(&mut self, id: String, command: String, exclude_from_context: bool) {
        if self.id_to_index.contains_key(&id) {
            return;
        }
        let mut body = HydratedBody::empty();
        body.bash_card = Some(BashExecutionCard::new(command, exclude_from_context));
        body.recompute_bytes();
        let raw_bytes = body.accounted_bytes as u64;
        self.push_entry(id, EntryKind::Bash, true, raw_bytes, body);
        self.jump_to_bottom();
    }

    pub fn append_bash_chunk(&mut self, id: &str, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let Some(&idx) = self.id_to_index.get(id).or_else(|| self.live_id_to_index.get(id)) else {
            return;
        };
        self.mutate_entry_body(idx, Some(true), |_, body| {
            if let Some(card) = &mut body.bash_card {
                card.output.push_str(chunk);
                if card.output.len() > 64 * 1024 {
                    let mut boundary = card.output.len() - 64 * 1024;
                    while boundary < card.output.len() && !card.output.is_char_boundary(boundary) {
                        boundary += 1;
                    }
                    card.output.drain(..boundary);
                }
            }
        });
    }

    pub fn finish_bash_entry(
        &mut self,
        id: &str,
        output: String,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
    ) {
        let Some(&idx) = self.id_to_index.get(id).or_else(|| self.live_id_to_index.get(id)) else {
            return;
        };
        self.mutate_entry_body(idx, Some(false), |_, body| {
            if let Some(card) = &mut body.bash_card {
                card.running = false;
                card.output = output;
                card.exit_code = exit_code;
                card.duration_ms = duration_ms;
            }
        });
    }

    pub fn latest_assistant_text(&self) -> Option<String> {
        for entry in self.entries.iter().rev() {
            if entry.kind == EntryKind::Assistant
                && let Some(body) = &entry.hydrated
            {
                let text = join_text_blocks(&body.blocks);
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    pub fn apply_tool_started(&mut self, payload: ToolStartedPayload) {
        self.apply_tool_started_with_live(payload, true);
    }

    pub fn apply_tool_started_with_live(&mut self, payload: ToolStartedPayload, is_live: bool) {
        if is_live {
            self.close_active_thinking(Instant::now());
        }
        let args_summary = payload.args_summary.clone();
        let tool_summary = payload.tool_summary.clone();
        let group_id = payload.group_id.clone();
        let status = if !is_live {
            ToolCardStatus::Failed {
                duration_ms: None,
                exit_code: None,
            }
        } else {
            match payload.phase {
                ToolPhase::ArgsReceived => ToolCardStatus::Pending,
                ToolPhase::Executing | ToolPhase::Unknown(_) => ToolCardStatus::Running,
            }
        };
        let language = args_summary.as_deref().and_then(infer_language_from_summary);

        if let Some(parent_id) = &payload.parent_tool_call_id
            && let Some(&parent_idx) = self.tool_id_to_index.get(parent_id)
        {
            let tool_call_id = payload.tool_call_id.clone();
            let parent_id_owned = parent_id.clone();
            self.mutate_entry_body(parent_idx, None, |_, body| {
                if let Some(child) = body
                    .child_tools
                    .iter_mut()
                    .find(|c| c.card.tool_call_id == payload.tool_call_id)
                {
                    child.card.status = status;
                    if args_summary.is_some() {
                        child.card.args_summary = args_summary;
                    }
                    if tool_summary.is_some() {
                        child.card.tool_summary = tool_summary;
                    }
                    if group_id.is_some() {
                        child.card.group_id = group_id;
                    }
                    if language.is_some() {
                        child.card.language = language;
                    }
                    if !payload.tool_name.is_empty() {
                        child.card.tool_name = payload.tool_name;
                    }
                    if payload.rendered_lines.is_some() {
                        child.card.custom_rendered_lines = payload.rendered_lines;
                    }
                } else {
                    let mut card = CompactToolCard::new(payload.tool_call_id, payload.tool_name);
                    card.parent_tool_call_id = Some(parent_id_owned);
                    card.group_id = group_id;
                    card.args_summary = args_summary;
                    card.tool_summary = tool_summary;
                    card.status = status;
                    card.language = language;
                    card.custom_rendered_lines = payload.rendered_lines;
                    body.child_tools.push(ToolCardData {
                        card,
                        body_ref: None,
                        fetched_text: None,
                    });
                }
            });
            self.tool_id_to_index.insert(tool_call_id, parent_idx);
            return;
        }

        if let Some(&idx) = self.tool_id_to_index.get(&payload.tool_call_id) {
            let tc_id = payload.tool_call_id.clone();
            self.mutate_entry_body(idx, Some(is_live), |_, body| {
                if let Some(data) = find_tool_card_mut(body, &tc_id) {
                    data.card.status = status;
                    if args_summary.is_some() {
                        data.card.args_summary = args_summary;
                    }
                    if tool_summary.is_some() {
                        data.card.tool_summary = tool_summary;
                    }
                    if group_id.is_some() {
                        data.card.group_id = group_id;
                    }
                    if language.is_some() {
                        data.card.language = language;
                    }
                    if payload.rendered_lines.is_some() {
                        data.card.custom_rendered_lines = payload.rendered_lines;
                    }
                }
            });
            return;
        }

        let tool_call_id = payload.tool_call_id.clone();
        let mut body = HydratedBody::empty();
        let mut card = CompactToolCard::new(payload.tool_call_id, payload.tool_name);
        card.parent_tool_call_id = payload.parent_tool_call_id;
        card.group_id = group_id;
        card.args_summary = args_summary;
        card.tool_summary = tool_summary;
        card.status = status;
        card.language = language;
        card.custom_rendered_lines = payload.rendered_lines;
        body.tool_card = Some(ToolCardData {
            card,
            body_ref: None,
            fetched_text: None,
        });
        body.recompute_bytes();
        let idx = self.push_entry(payload.live_id, EntryKind::ToolCall, is_live, 0, body);
        self.tool_id_to_index.insert(tool_call_id, idx);
        if !self.follow_tail {
            self.unread_count = self.unread_count.saturating_add(1);
        }
    }

    pub(super) fn apply_tool_preview_impl(&mut self, payload: ToolPreviewPayload) {
        let Some(&idx) = self
            .tool_id_to_index
            .get(&payload.tool_call_id)
            .or_else(|| self.live_id_to_index.get(&payload.live_id))
        else {
            return;
        };
        self.mutate_entry_body(idx, None, |_, body| {
            apply_codemode_group_updates(
                body,
                &payload.tool_call_id,
                payload.codemode_groups.as_deref(),
                payload.codemode_call_groups.as_ref(),
            );
            if let Some(data) = find_tool_card_mut(body, &payload.tool_call_id) {
                if data.card.kind() == KnownToolKind::Codemode {
                    if !payload.preview_text.is_empty()
                        && matches!(data.card.status, ToolCardStatus::Pending | ToolCardStatus::Running)
                        && !payload.preview_text.starts_with("Script completed")
                        && !payload.preview_text.starts_with("Script failed")
                    {
                        data.card.codemode_script = Some(payload.preview_text);
                    }
                    return;
                }
                data.card.output_preview = payload.preview_text;
                data.card.truncated = payload.truncated;
                data.body_ref = payload.body_ref.clone();
                if payload.rendered_lines.is_some() {
                    data.card.custom_rendered_lines = payload.rendered_lines;
                }
            }
        });
    }

    pub fn apply_tool_finished(&mut self, payload: ToolFinishedPayload) {
        if !self.tool_id_to_index.contains_key(&payload.tool_call_id) {
            self.apply_tool_started(ToolStartedPayload {
                run_id: payload.run_id.clone(),
                live_id: payload.live_id.clone(),
                tool_call_id: payload.tool_call_id.clone(),
                parent_tool_call_id: payload.parent_tool_call_id.clone(),
                group_id: None,
                tool_name: payload.tool_name.clone(),
                phase: ToolPhase::Executing,
                args_summary: None,
                tool_summary: None,
                rendered_lines: None,
                rendered_width: None,
            });
        }
        let Some(&idx) = self.tool_id_to_index.get(&payload.tool_call_id) else {
            return;
        };
        let hydrated_images: Vec<EntryImage> = payload
            .images
            .into_iter()
            .map(|img| {
                let raw = img
                    .data
                    .as_deref()
                    .and_then(|b64| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok());
                let id = self.image_ids.allocate();
                EntryImage::from_raw(id, img.mime_type, img.path, raw.as_deref())
            })
            .collect();
        self.mutate_entry_body(idx, None, |entry, body| {
            if let Some(data) = find_tool_card_mut(body, &payload.tool_call_id) {
                let prev_exit = match data.card.status {
                    ToolCardStatus::Failed { exit_code, .. } => exit_code,
                    _ => None,
                };
                let duration_ms = payload.duration_ms.or_else(|| {
                    (data.card.kind() == KnownToolKind::Codemode)
                        .then(|| parse_codemode_wall_time_ms(&payload.preview_text))
                        .flatten()
                });
                data.card.status = if payload.is_error {
                    ToolCardStatus::Failed {
                        duration_ms,
                        exit_code: prev_exit,
                    }
                } else {
                    ToolCardStatus::Succeeded { duration_ms }
                };
                data.card.background = !payload.is_error && payload.background == Some(true);
                if !payload.preview_text.is_empty() || data.card.output_preview.is_empty() {
                    data.card.output_preview = payload.preview_text;
                }
                if let Some(diff_text) = payload.diff.filter(|d| !d.trim().is_empty()) {
                    data.card.diff = Some(ToolDiffPayload::Unified {
                        diff: diff_text,
                        language: data.card.language.clone(),
                    });
                }
                data.card.truncated = payload.truncated;
                data.body_ref = payload.body_ref.clone();
                if payload.rendered_lines.is_some() {
                    data.card.custom_rendered_lines = payload.rendered_lines;
                }
            }
            apply_codemode_group_updates(
                body,
                &payload.tool_call_id,
                payload.codemode_groups.as_deref(),
                payload.codemode_call_groups.as_ref(),
            );
            if !hydrated_images.is_empty() {
                let has_placeholder = hydrated_images.iter().any(|img| img.png_bytes.is_none());
                body.images.extend(hydrated_images);
                if has_placeholder && entry.body_ref.is_none() {
                    entry.body_ref = payload.body_ref.clone().or_else(|| {
                        Some(BodyRef {
                            entry_id: entry.id.clone(),
                            block_id: None,
                            total_bytes: 0,
                            mime_type: None,
                        })
                    });
                }
            }
            let is_settled = |c: &crate::history::ToolCardData| {
                matches!(
                    c.card.status,
                    ToolCardStatus::Succeeded { .. } | ToolCardStatus::Failed { .. }
                )
            };
            let settled = body.tool_card.as_ref().map_or_else(
                || !body.child_tools.is_empty() && body.child_tools.iter().all(is_settled),
                is_settled,
            );
            if settled {
                settle_pending_tools(body);
                entry.is_live = false;
            }
        });
    }

    pub fn apply_entry_link(&mut self, payload: EntryLinkPayload) {
        if let Some(snap) = self.snapshot.as_mut()
            && payload.store_generation > snap.store_generation
        {
            snap.store_generation = payload.store_generation;
        }
        let Some(live_id) = payload.live_id.as_deref() else {
            return;
        };

        if live_id.starts_with("bash-") {
            if let Some(&idx) = self
                .id_to_index
                .get(live_id)
                .or_else(|| self.live_id_to_index.get(live_id))
            {
                self.live_id_to_index.insert(live_id.to_string(), idx);
                self.entries[idx].live_id = Some(live_id.to_string());
                self.rebind_entry_id(idx, payload.entry_id, payload.parent_id, payload.durability);
            }
            return;
        }

        if live_id.starts_with("local-") {
            if let Some(&idx) = self.id_to_index.get(live_id) {
                self.rebind_entry_id(idx, payload.entry_id, payload.parent_id, payload.durability);
                if let Some(user_text) = payload.user_text {
                    self.apply_linked_user_text(idx, user_text);
                }
            } else if let Some((text, images)) = self.pending_queued_users.remove(live_id) {
                let effective_text = payload.user_text.unwrap_or(text);
                self.push_linked_user_entry(payload.entry_id, payload.parent_id, payload.durability, effective_text, images);
            } else if !self.id_to_index.contains_key(&payload.entry_id) {
                self.unmatched_user_links.insert(
                    live_id.to_string(),
                    (payload.entry_id, payload.parent_id, payload.durability, payload.user_text),
                );
            }
            return;
        }

        if live_id.starts_with("external-user") || live_id.starts_with("external-custom:") {
            let kind = if let Some(custom_type) = live_id.strip_prefix("external-custom:") {
                EntryKind::Custom(custom_type.to_string())
            } else {
                EntryKind::User
            };
            if !self.id_to_index.contains_key(&payload.entry_id) {
                let touch = self.next_touch();
                let entry_id = payload.entry_id.clone();
                let idx = self.entries.len();
                self.id_to_index.insert(entry_id.clone(), idx);
                self.entries.push(DocEntry {
                    id: entry_id.clone(),
                    live_id: None,
                    parent_id: payload.parent_id,
                    kind,
                    timestamp: String::new(),
                    durability: Some(payload.durability),
                    raw_bytes: 0,
                    oversized: false,
                    truncated: false,
                    body_ref: Some(BodyRef {
                        entry_id,
                        block_id: None,
                        total_bytes: 0,
                        mime_type: None,
                    }),
                    image_rehydration_exhausted: false,
                    last_touch: touch,
                    estimated_rows: 2,
                    is_live: false,
                    cached_prompt_preview: None,
                    hydrated: None,
                    rendered: None,
                });
                if !self.follow_tail {
                    self.unread_count = self.unread_count.saturating_add(1);
                }
                self.invalidate_row_starts();
            }
            return;
        }

        if let Some(idx) = self
            .live_id_to_index
            .get(live_id)
            .copied()
            .or_else(|| self.id_to_index.get(live_id).copied())
        {
            self.rebind_entry_id(idx, payload.entry_id, payload.parent_id, payload.durability);
            if self.entries[idx].kind == EntryKind::Assistant {
                self.close_thinking_runs_for_entry(idx, Instant::now());
            }
        }
    }

    fn rebind_entry_id(
        &mut self,
        idx: usize,
        entry_id: String,
        parent_id: Option<String>,
        durability: Durability,
    ) {
        let old_id = self.entries[idx].id.clone();
        self.entries[idx].id = entry_id.clone();
        self.entries[idx].parent_id = parent_id;
        self.entries[idx].durability = Some(durability);
        self.id_to_index.remove(&old_id);
        self.id_to_index.insert(entry_id.clone(), idx);
        if old_id != entry_id {
            self.in_flight_body_reloads.remove(&old_id);
            self.in_flight_body_reqs.retain(|_, eid| eid != &old_id);
            self.pending_body_chunks.remove(&old_id);
        }
        let old_overrides: Vec<(usize, ThinkingDisplayMode)> = self
            .thinking_overrides
            .iter()
            .filter_map(|((id, run), &mode)| (id == &old_id).then_some((*run, mode)))
            .collect();
        for (run, mode) in old_overrides {
            self.thinking_overrides.remove(&(old_id.clone(), run));
            self.thinking_overrides.insert((entry_id.clone(), run), mode);
        }
        let old_scrolls: Vec<(usize, Option<usize>)> = self
            .thinking_peek_scroll
            .iter()
            .filter_map(|((id, run), &top)| (id == &old_id).then_some((*run, top)))
            .collect();
        for (run, top) in old_scrolls {
            self.thinking_peek_scroll.remove(&(old_id.clone(), run));
            self.thinking_peek_scroll.insert((entry_id.clone(), run), top);
        }
        if let Some(exp) = self.local_expanded_overrides.remove(&old_id) {
            self.local_expanded_overrides.insert(entry_id.clone(), exp);
        }
        if let Some(cm) = self.codemode_expansions.remove(&old_id) {
            self.codemode_expansions.insert(entry_id.clone(), cm);
        }
        if let Some(em) = self.exploration_member_overrides.remove(&old_id) {
            self.exploration_member_overrides.insert(entry_id.clone(), em);
        }
        if let Some(bref) = &mut self.entries[idx].body_ref {
            bref.entry_id = entry_id.clone();
        }
        if let Some(anchor) = &mut self.anchor
            && anchor.entry_id == old_id
        {
            anchor.entry_id = entry_id;
        }
    }

    fn push_linked_user_entry(
        &mut self,
        entry_id: String,
        parent_id: Option<String>,
        durability: Durability,
        text: String,
        images: Vec<EntryImage>,
    ) {
        if self.id_to_index.contains_key(&entry_id) {
            return;
        }
        let mut body = HydratedBody::empty();
        body.blocks.push(ContentBlock {
            part_id: "0".into(),
            block_kind: "text".into(),
            text: text.clone(),
            next_byte_offset: text.len() as u64,
        });
        body.images = images;
        body.recompute_bytes();
        let raw_bytes = text.len() as u64;
        let idx = self.push_entry(entry_id, EntryKind::User, false, raw_bytes, body);
        self.entries[idx].parent_id = parent_id;
        self.entries[idx].durability = Some(durability);
    }

    fn apply_linked_user_text(&mut self, idx: usize, user_text: String) {
        if self.entries[idx].kind != EntryKind::User {
            return;
        }
        let body = self.entries[idx].hydrated.get_or_insert_with(HydratedBody::empty);
        let byte_len = user_text.len() as u64;
        body.blocks.clear();
        body.blocks.push(ContentBlock {
            part_id: "0".into(),
            block_kind: "text".into(),
            text: user_text,
            next_byte_offset: byte_len,
        });
        body.recompute_bytes();
        let raw_bytes = body.accounted_bytes as u64;
        let preview = super::extract_prompt_preview(body);
        self.entries[idx].raw_bytes = raw_bytes;
        self.entries[idx].cached_prompt_preview = preview;
        self.entries[idx].rendered = None;
        self.invalidate_row_starts();
    }

    pub fn queue_pending_user_prompt(&mut self, local_id: String, text: String, images: Vec<EntryImage>) {
        if let Some((entry_id, parent_id, durability, user_text)) = self.unmatched_user_links.remove(&local_id) {
            self.push_linked_user_entry(entry_id, parent_id, durability, user_text.unwrap_or(text), images);
            return;
        }
        self.pending_queued_users.insert(local_id, (text, images));
    }

    pub fn mark_live_settled_with_outcome(
        &mut self,
        stop_reason: Option<String>,
        error_message: Option<String>,
        thinking_ms: Option<u64>,
    ) {
        let now = Instant::now();
        let mut settled_any = false;
        let last_live_assistant = self
            .entries
            .iter()
            .rposition(|entry| entry.is_live && entry.kind == EntryKind::Assistant);
        let mut fold_keys: Vec<(String, usize)> = Vec::new();
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            if !entry.is_live {
                continue;
            }
            if let Some(body) = entry.hydrated.as_mut() {
                if entry.kind == EntryKind::Assistant {
                    if Some(idx) == last_live_assistant {
                        if let Some(reason) = stop_reason.clone() {
                            body.stop_reason = Some(reason);
                        }
                        if let Some(err) = error_message.clone() {
                            body.error_message = Some(err);
                        }
                    }
                    for (run_idx, clock) in body.thinking_runs.iter_mut().enumerate() {
                        clock.close(now);
                        if !clock.folded_on_end {
                            clock.folded_on_end = true;
                            fold_keys.push((entry.id.clone(), run_idx));
                        }
                    }
                    if Some(idx) == last_live_assistant
                        && let Some(ms) = thinking_ms
                        && body.thinking_runs.is_empty()
                    {
                        for _ in rendered_thinking_run_slots(&body.blocks) {
                            body.thinking_runs.push(ThinkingRunClock {
                                started_at: None,
                                ended_at: Some(now),
                                duration_ms: Some(ms),
                                folded_on_end: true,
                            });
                        }
                    }
                }
                settle_pending_tools(body);
            }
            entry.is_live = false;
            if let Some(rendered) = entry.rendered.take() {
                self.cached_bytes = self.cached_bytes.saturating_sub(rendered.accounted_bytes);
            }
            settled_any = true;
        }
        for key in fold_keys {
            self.thinking_overrides.remove(&key);
            self.thinking_peek_scroll.remove(&key);
        }
        self.live_indices.clear();
        if settled_any {
            self.streaming_md.invalidate();
            self.streaming_md_key = None;
            self.invalidate_row_starts();
        }
    }
}
