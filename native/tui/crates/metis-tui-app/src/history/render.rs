use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use metis_tui_render::{
    Color, ColorCapability, CopySpan, CopySpanKind, MarkdownHooks, MarkdownOptions,
    NoopMarkdownHooks, RowBreakKind, StreamingMarkdown, Style, StyledRow, StyledSpan, Theme,
    ThemeToken, WrapInputSpan, WrapOptions, parse_ansi_lines, render_markdown, wrap_spans,
};
use metis_tui_visual::{
    CellDimensions, VisualMarkdownHooks, calculate_image_cell_size, image_fallback_row,
};
use metis_tui_widgets::{
    CodemodeExpansionState, CodemodeTreeCard, CompactToolCard, ExplorationGroupCard,
    ExplorationMember, ThinkingBlockCard, ThinkingDisplayMode, ThinkingRenderOptions,
    ToolCardClickTarget,
};
use serde_json::Value;

use super::{
    ContentBlock, DocEntry, EntryImage, EntryKind, HydratedBody, LocalClickRegion,
    RenderedImagePlacement, ThinkingRunRenderMeta, ToolCardData, TranscriptClickTarget,
};

const OUTPUT_PAD: usize = 1;

#[derive(Debug, Clone, Copy)]
pub(super) struct ThinkingRunRenderInput {
    pub mode: ThinkingDisplayMode,
    pub duration_ms: Option<u64>,
    pub is_active: bool,
    pub peek_scroll_top: Option<usize>,
}

pub(super) struct EntryRenderCtx<'a> {
    pub width: usize,
    pub theme: &'a Theme,
    pub effective_expanded: bool,
    pub thinking_mode: ThinkingDisplayMode,
    pub thinking_rail: bool,
    pub thinking_peek_lines: usize,
    pub thinking_run_inputs: &'a [ThinkingRunRenderInput],
    pub color_cap: ColorCapability,
    pub kitty_graphics: bool,
    pub cell_dims: CellDimensions,
    pub home_dir: Option<&'a str>,
    pub separator_before: bool,
    pub exploration_members: Option<Vec<ExplorationMember>>,
    pub exploration_overrides: Option<&'a HashMap<String, bool>>,
    pub codemode_expansion: Option<&'a CodemodeExpansionState>,
    pub absorbed_by_exploration: bool,
}

pub(super) fn now_utc_iso_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = unix_secs_to_civil(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

pub(super) fn format_beijing_timestamp(raw: &str) -> Option<String> {
    let secs = parse_timestamp_to_unix_secs(raw)?;
    let (y, m, d, hh, mm, ss) = unix_secs_to_civil(secs + 8 * 3600);
    Some(format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}"))
}

fn format_beijing_epoch_ms(ms: i64) -> String {
    let (y, m, d, hh, mm, ss) = unix_secs_to_civil(ms.div_euclid(1000) + 8 * 3600);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

fn parse_timestamp_to_unix_secs(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        return Some(if num > 10_000_000_000 { num / 1000 } else { num });
    }
    if trimmed.len() < 19 {
        return None;
    }
    let y: i64 = trimmed.get(0..4)?.parse().ok()?;
    let m: u32 = trimmed.get(5..7)?.parse().ok()?;
    let d: u32 = trimmed.get(8..10)?.parse().ok()?;
    let hh: i64 = trimmed.get(11..13)?.parse().ok()?;
    let mm: i64 = trimmed.get(14..16)?.parse().ok()?;
    let ss: i64 = trimmed.get(17..19)?.parse().ok()?;
    let days = days_from_civil(y, m, d)?;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

fn unix_secs_to_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hh = rem / 3_600;
    let mm = (rem % 3_600) / 60;
    let ss = rem % 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = y + i64::from(m <= 2);
    (y, m, d, hh, mm, ss)
}

pub(super) fn parse_skill_blocks(text: &str) -> Option<(String, String, String)> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with("<skill ") {
        return None;
    }
    let end_tag = "</skill>";
    let close_pos = trimmed.rfind(end_tag)?;
    let skill_block = &trimmed[..close_pos + end_tag.len()];
    let remainder = trimmed[close_pos + end_tag.len()..].trim().to_string();
    let mut names: Vec<String> = Vec::new();
    let mut search = skill_block;
    while let Some(pos) = search.find("<skill ") {
        let rest = &search[pos + "<skill ".len()..];
        let Some(tag_end) = rest.find('>') else {
            break;
        };
        let attrs = &rest[..tag_end];
        if let Some(n_pos) = attrs.find("name=\"") {
            let n_rest = &attrs[n_pos + "name=\"".len()..];
            if let Some(q_end) = n_rest.find('"') {
                let name = n_rest[..q_end].trim();
                if !name.is_empty() && !names.iter().any(|existing| existing == name) {
                    names.push(name.to_string());
                }
            }
        }
        search = &rest[tag_end + 1..];
    }
    if names.is_empty() {
        return None;
    }
    let body_start = skill_block.find('>').map_or(0, |p| p + 1);
    let body_end = skill_block.len() - end_tag.len();
    if body_start > body_end {
        return None;
    }
    let body = skill_block[body_start..body_end].trim().to_string();
    Some((names.join(" + "), body, remainder))
}

fn summarize_subagent_attention(text: &str) -> String {
    let json_slice = text.split_once('\n').map_or(text.trim(), |(_, rest)| rest.trim());
    if let Ok(val) = serde_json::from_str::<Value>(json_slice) {
        if let Some(summary) = val.get("summary").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return summary.trim().to_string();
        }
        if let Some(events) = val.get("events").and_then(Value::as_array)
            && !events.is_empty()
        {
            return format!("{} subagent update(s)", events.len());
        }
        if let Some(st) = val.get("status").and_then(Value::as_str) {
            return st.to_string();
        }
    }
    text.lines().next().unwrap_or("attention update").trim().to_string()
}

fn pad_row_left(row: &mut StyledRow, pad: usize, bg: Option<Color>) {
    if pad == 0 {
        return;
    }
    let style = match bg {
        Some(c) => Style::default().bg(c),
        None => Style::default(),
    };
    let prefix = vec![(StyledSpan::new(" ".repeat(pad), style), CopySpanKind::Decoration)];
    row.prepend(&prefix);
}

fn pad_row_full_bg(row: &mut StyledRow, width: usize, bg: Color) {
    for span in &mut row.cells {
        if span.style.bg == Color::Default {
            span.style = span.style.bg(bg);
        }
    }
    let used = row.display_width();
    if used < width {
        let pad_len = width - used;
        row.cells.push(StyledSpan::new(" ".repeat(pad_len), Style::default().bg(bg)));
        row.copy_spans.push(CopySpan {
            col_start: used,
            col_end: width,
            kind: CopySpanKind::Decoration,
        });
    }
}

fn full_bg_blank_row(width: usize, bg: Color) -> StyledRow {
    StyledRow::decoration(
        vec![StyledSpan::new(" ".repeat(width), Style::default().bg(bg))],
        RowBreakKind::HardNewline,
    )
}

fn json_ms(v: &Value, key: &str) -> Option<u64> {
    let n = v.get(key)?;
    if let Some(u) = n.as_u64() {
        return Some(u);
    }
    n.as_f64()
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| f.round() as u64)
}

fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn render_turn_summary_rows(
    payload: Option<&Value>,
    fallback_timestamp: &str,
    theme: &Theme,
) -> Vec<StyledRow> {
    let data = payload
        .and_then(|v| v.get("data").or_else(|| v.get("details")))
        .or(payload);
    let elapsed_ms = data.and_then(|d| json_ms(d, "elapsedMs")).unwrap_or(0);
    let thinking_ms = data.and_then(|d| json_ms(d, "thinkingMs")).unwrap_or(0);
    let schema_ver = data
        .and_then(|d| d.get("schemaVersion"))
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let outcome = data
        .and_then(|d| d.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let dur = metis_tui_widgets::format_duration_ms(elapsed_ms);
    let mut parts = Vec::new();
    if schema_ver == 1 && outcome == "failed" {
        parts.push(format!("Ended after {dur}"));
        parts.push("legacy status unverified".to_string());
    } else {
        let head = match outcome {
            "failed" | "error" => format!("Failed after {dur}"),
            "interrupted" | "aborted" => format!("Interrupted after {dur}"),
            "incomplete" | "length" => format!("Ended after {dur} · output limit"),
            "unknown" => format!("Ended after {dur}"),
            _ => format!("Worked for {dur}"),
        };
        parts.push(head);
    }
    if thinking_ms > 0 {
        parts.push(format!("thought for {}", metis_tui_widgets::format_duration_ms(thinking_ms)));
    }
    let usage = data.and_then(|d| d.get("usage"));
    let out_tok = usage.and_then(|u| u.get("output")).and_then(Value::as_u64).unwrap_or(0);
    let in_tok = usage.and_then(|u| u.get("input")).and_then(Value::as_u64).unwrap_or(0);
    if out_tok > 0 {
        parts.push(format!("↓{}", metis_tui_widgets::format_tokens_compact(out_tok)));
    }
    if in_tok > 0 {
        parts.push(format!("↑{}", metis_tui_widgets::format_tokens_compact(in_tok)));
    }
    let dim = theme.fg(ThemeToken::Dim);
    let mut rows = vec![StyledRow::decoration(
        vec![StyledSpan::new(format!(" {}", parts.join(" · ")), dim)],
        RowBreakKind::HardNewline,
    )];
    let ts_label = data
        .and_then(|d| d.get("replyEndedAt").or_else(|| d.get("settledAt")))
        .and_then(Value::as_i64)
        .map(format_beijing_epoch_ms)
        .or_else(|| format_beijing_timestamp(fallback_timestamp));
    if let Some(ts) = ts_label {
        rows.push(StyledRow::decoration(
            vec![StyledSpan::new(format!(" {ts}"), dim)],
            RowBreakKind::BlockBoundary,
        ));
    }
    rows
}

fn render_markdown_padded(
    text: &str,
    width: usize,
    theme: &Theme,
    opts: &MarkdownOptions,
    hooks: &dyn MarkdownHooks,
    pad: usize,
    bg: Option<Color>,
) -> Vec<StyledRow> {
    let inner_w = width.saturating_sub(pad * 2).max(1);
    let mut out = render_markdown(text, inner_w, theme, opts, hooks);
    for row in &mut out {
        pad_row_left(row, pad, bg);
        if let Some(c) = bg {
            pad_row_full_bg(row, width, c);
        }
    }
    out
}

fn render_compaction_divider(width: usize, theme: &Theme) -> StyledRow {
    const PREFIX: &str = "<Context compacted>";
    let text = if width <= PREFIX.len() {
        PREFIX[..width].to_string()
    } else {
        format!("{PREFIX}{}", "─".repeat(width - PREFIX.len()))
    };
    StyledRow::decoration(
        vec![StyledSpan::new(text, theme.fg(ThemeToken::Dim))],
        RowBreakKind::HardNewline,
    )
}

fn push_expanded_compaction_details(rows: &mut Vec<StyledRow>, body: &HydratedBody, width: usize, theme: &Theme) {
    let tokens_before = body
        .custom_payload
        .as_ref()
        .and_then(|v| v.get("tokensBefore"))
        .and_then(Value::as_u64);
    let summary_title = match tokens_before {
        Some(tok) => format!("Compacted · estimated context: {} tokens", format_with_commas(tok)),
        None => "Compacted summary".to_string(),
    };
    rows.push(StyledRow::from_parts(
        vec![(
            StyledSpan::new(format!(" {summary_title}"), theme.fg(ThemeToken::Muted)),
            CopySpanKind::Literal(summary_title),
        )],
        RowBreakKind::HardNewline,
    ));
    if let Some(usage) = body
        .custom_payload
        .as_ref()
        .and_then(|v| v.get("usage").or_else(|| v.get("details").and_then(|d| d.get("usage"))))
    {
        let total_in = usage.get("input").and_then(Value::as_u64).unwrap_or(0)
            + usage.get("cacheRead").and_then(Value::as_u64).unwrap_or(0)
            + usage.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
        if total_in > 0 {
            let sub = format!(" Summary request input (provider-reported): {} tokens", format_with_commas(total_in));
            rows.push(StyledRow::from_parts(
                vec![(
                    StyledSpan::new(sub.clone(), theme.fg(ThemeToken::Dim)),
                    CopySpanKind::Literal(sub.trim().to_string()),
                )],
                RowBreakKind::HardNewline,
            ));
        }
    }
    let text = join_text_blocks(&body.blocks);
    if !text.is_empty() {
        rows.extend(render_markdown_padded(&text, width, theme, &MarkdownOptions::default(), &NoopMarkdownHooks, OUTPUT_PAD, None));
    }
}

pub(super) fn render_doc_entry(
    entry: &DocEntry,
    ctx: &EntryRenderCtx<'_>,
    streaming_md: &mut StreamingMarkdown,
    streaming_md_key: &mut Option<(String, String)>,
) -> (
    Vec<StyledRow>,
    Vec<RenderedImagePlacement>,
    Vec<ThinkingRunRenderMeta>,
    Vec<LocalClickRegion>,
) {
    let width = ctx.width.max(8);
    let theme = ctx.theme;
    let mut rows = Vec::new();
    let mut images = Vec::new();
    let mut thinking_runs = Vec::new();
    let mut click_regions = Vec::new();

    if ctx.absorbed_by_exploration {
        return (rows, images, thinking_runs, click_regions);
    }

    if let Some(members) = &ctx.exploration_members {
        let group = ExplorationGroupCard { members: members.clone() };
        let (group_rows, group_regions) = group.render_rows_with_regions(
            width,
            theme,
            ctx.effective_expanded,
            ctx.exploration_overrides,
            ctx.color_cap,
        );
        rows.extend(group_rows);
        push_widget_click_regions(0, group_regions, &mut click_regions);
        if ctx.kitty_graphics
            && let Some(body) = &entry.hydrated
        {
            for img in &body.images {
                append_kitty_image_placement(img, width, ctx.cell_dims, &mut rows, &mut images);
            }
        }
        if !rows.is_empty() {
            rows.push(StyledRow::empty_logical(RowBreakKind::BlockBoundary));
        }
        return (rows, images, thinking_runs, click_regions);
    }

    let Some(body) = &entry.hydrated else {
        let is_compaction = entry.kind == EntryKind::Compaction;
        if is_compaction {
            rows.push(render_compaction_divider(width, theme));
        }
        if !is_compaction || ctx.effective_expanded {
            let label = format!("⋯ [{} dehydrated, {} bytes]", entry.id, entry.raw_bytes);
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(label, theme.fg(ThemeToken::Dim))],
                if is_compaction { RowBreakKind::HardNewline } else { RowBreakKind::BlockBoundary },
            ));
        }
        if is_compaction {
            click_regions.push(LocalClickRegion {
                local_start_row: 0,
                local_end_row: rows.len(),
                target: TranscriptClickTarget::ToggleEntry,
            });
            rows.push(StyledRow::empty_logical(RowBreakKind::BlockBoundary));
        }
        return (rows, images, thinking_runs, click_regions);
    };

    let effective_expanded = ctx.effective_expanded;

    match &entry.kind {
        EntryKind::User => {
            let text = join_text_blocks(&body.blocks);
            let user_text = if let Some((skill_title, skill_body, remainder)) = parse_skill_blocks(&text) {
                let skill_start = rows.len();
                let hint = if effective_expanded {
                    format!("{skill_title} (Ctrl+O to collapse)")
                } else {
                    format!("{skill_title} (Ctrl+O to expand)")
                };
                rows.push(StyledRow::from_parts(
                    vec![
                        (
                            StyledSpan::new(" [skill] ", theme.fg(ThemeToken::CustomMessageLabel).bold()),
                            CopySpanKind::Literal("[skill] ".into()),
                        ),
                        (
                            StyledSpan::new(hint, theme.fg(ThemeToken::Muted)),
                            CopySpanKind::Literal(skill_title.clone()),
                        ),
                    ],
                    RowBreakKind::HardNewline,
                ));
                if effective_expanded && !skill_body.is_empty() {
                    let md_opts = MarkdownOptions::default();
                    let hooks = NoopMarkdownHooks;
                    rows.extend(render_markdown_padded(
                        &skill_body,
                        width,
                        theme,
                        &md_opts,
                        &hooks,
                        OUTPUT_PAD,
                        None,
                    ));
                }
                if rows.len() > skill_start {
                    click_regions.push(LocalClickRegion {
                        local_start_row: skill_start,
                        local_end_row: rows.len(),
                        target: TranscriptClickTarget::ToggleEntry,
                    });
                }
                remainder
            } else {
                text
            };
            if !user_text.trim().is_empty() || rows.is_empty() {
                let bg = theme.color(ThemeToken::UserMessageBg);
                let md_opts = MarkdownOptions {
                    base_style: theme.fg(ThemeToken::UserMessageText).bg(bg),
                    ..MarkdownOptions::default()
                };
                let hooks = NoopMarkdownHooks;
                let mut body_rows =
                    render_markdown_padded(&user_text, width, theme, &md_opts, &hooks, OUTPUT_PAD, Some(bg));
                if body_rows.is_empty() {
                    let mut empty_row = StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline);
                    pad_row_full_bg(&mut empty_row, width, bg);
                    body_rows.push(empty_row);
                }
                rows.push(full_bg_blank_row(width, bg));
                rows.extend(body_rows);
                rows.push(full_bg_blank_row(width, bg));
            }
            if let Some(ts) = format_beijing_timestamp(&entry.timestamp) {
                rows.push(StyledRow::decoration(
                    vec![StyledSpan::new(format!(" {ts}"), theme.fg(ThemeToken::Dim))],
                    RowBreakKind::BlockBoundary,
                ));
            }
        }
        EntryKind::Assistant => {
            let has_text = body.blocks.iter().any(|b| b.block_kind != "thinking" && !b.text.is_empty());
            let has_thinking = body.blocks.iter().any(|b| b.block_kind == "thinking" && !b.text.is_empty());
            let has_stop_notice = matches!(
                body.stop_reason.as_deref(),
                Some("length" | "aborted" | "error")
            );
            if !has_text
                && !has_thinking
                && body.child_tools.is_empty()
                && body.images.is_empty()
                && body.fetched_body.as_deref().is_none_or(str::is_empty)
                && !has_stop_notice
            {
                return (rows, images, thinking_runs, click_regions);
            }

            let md_opts = MarkdownOptions::default();
            let inner_w = width.saturating_sub(OUTPUT_PAD * 2).max(1);
            let mut sep_emitted = false;
            let mut prev_was_thinking = false;
            let mut thinking_ordinal = 0usize;
            let mut b_idx = 0usize;
            while b_idx < body.blocks.len() {
                let block = &body.blocks[b_idx];
                if block.block_kind == "thinking" {
                    let mut combined = String::new();
                    while b_idx < body.blocks.len() && body.blocks[b_idx].block_kind == "thinking" {
                        let t = body.blocks[b_idx].text.trim();
                        if !t.is_empty() {
                            if !combined.is_empty() {
                                combined.push_str("\n\n");
                            }
                            combined.push_str(t);
                        }
                        b_idx += 1;
                    }
                    if !combined.is_empty() {
                        let run_index = thinking_ordinal;
                        thinking_ordinal += 1;
                        let run_input = ctx.thinking_run_inputs.get(run_index).copied().unwrap_or(
                            ThinkingRunRenderInput {
                                mode: ctx.thinking_mode,
                                duration_ms: None,
                                is_active: false,
                                peek_scroll_top: None,
                            },
                        );
                        let card = ThinkingBlockCard::new(&combined, run_input.duration_ms);
                        let t_opts = ThinkingRenderOptions {
                            peek_lines: ctx.thinking_peek_lines,
                            show_rail: ctx.thinking_rail,
                            is_streaming: run_input.is_active,
                            peek_scroll_top: run_input.peek_scroll_top,
                            color_cap: ctx.color_cap,
                        };
                        let render_w = if run_input.mode == ThinkingDisplayMode::Hidden {
                            width.saturating_sub(OUTPUT_PAD).max(1)
                        } else {
                            width
                        };
                        let (mut t_rows, total_body) =
                            card.render_rows_with_options(render_w, theme, run_input.mode, t_opts);
                        if run_input.mode == ThinkingDisplayMode::Hidden {
                            for row in &mut t_rows {
                                pad_row_left(row, OUTPUT_PAD, None);
                            }
                        }
                        if !t_rows.is_empty() {
                            let local_start_row = rows.len();
                            rows.extend(t_rows);
                            let local_end_row = rows.len();
                            thinking_runs.push(ThinkingRunRenderMeta {
                                run_index,
                                local_start_row,
                                local_end_row,
                                mode: run_input.mode,
                                body_rows: total_body,
                                is_active: run_input.is_active,
                                displayed_secs: run_input.duration_ms.map(|ms| ms / 1000),
                            });
                            click_regions.push(LocalClickRegion {
                                local_start_row,
                                local_end_row,
                                target: TranscriptClickTarget::Thinking { run_index },
                            });
                            prev_was_thinking = true;
                        }
                    }
                    continue;
                }
                b_idx += 1;
                if !block.text.is_empty() {
                    if ctx.separator_before && !sep_emitted {
                        sep_emitted = true;
                        rows.push(StyledRow::decoration(
                            vec![StyledSpan::new("─".repeat(width), theme.fg(ThemeToken::Dim))],
                            RowBreakKind::HardNewline,
                        ));
                    } else if prev_was_thinking {
                        rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
                    }
                    prev_was_thinking = false;
                    let hooks = VisualMarkdownHooks::enabled().with_streaming(entry.is_live);
                    let mut md_rows = if entry.is_live {
                        let key = (entry.id.clone(), block.part_id.clone());
                        if streaming_md_key.as_ref() != Some(&key) {
                            streaming_md.invalidate();
                            *streaming_md_key = Some(key);
                        }
                        streaming_md.render(&block.text, inner_w, theme, &hooks, false)
                    } else {
                        render_markdown(&block.text, inner_w, theme, &md_opts, &hooks)
                    };
                    for row in &mut md_rows {
                        pad_row_left(row, OUTPUT_PAD, None);
                    }
                    rows.extend(md_rows);
                }
            }
            if has_stop_notice {
                let notice = match body.stop_reason.as_deref() {
                    Some("length") => "Response was truncated before completion.".to_string(),
                    Some("aborted") => body
                        .error_message
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "Operation aborted".to_string()),
                    Some("error") => {
                        let msg = body.error_message.as_deref().unwrap_or("Unknown error");
                        format!("Error: {msg}")
                    }
                    _ => String::new(),
                };
                if !notice.is_empty() {
                    if !rows.is_empty() {
                        rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
                    }
                    rows.push(StyledRow::decoration(
                        vec![StyledSpan::new(format!(" {notice}"), theme.fg(ThemeToken::Error))],
                        RowBreakKind::BlockBoundary,
                    ));
                }
            }
            if !body.child_tools.is_empty() {
                let offset = rows.len();
                let (tool_rows, tool_regions) = render_tool_tree_with_regions(
                    &body.child_tools,
                    width,
                    theme,
                    effective_expanded,
                    ctx.codemode_expansion,
                    ctx.color_cap,
                );
                rows.extend(tool_rows);
                push_widget_click_regions(offset, tool_regions, &mut click_regions);
            }
        }
        EntryKind::ToolCall | EntryKind::ToolResult => {
            let mut flat = Vec::with_capacity(1 + body.child_tools.len());
            if let Some(card) = &body.tool_card {
                flat.push(card.clone());
            }
            flat.extend(body.child_tools.iter().cloned());
            let offset = rows.len();
            let (tool_rows, tool_regions) = render_tool_tree_with_regions(
                &flat,
                width,
                theme,
                effective_expanded,
                ctx.codemode_expansion,
                ctx.color_cap,
            );
            rows.extend(tool_rows);
            push_widget_click_regions(offset, tool_regions, &mut click_regions);
        }
        EntryKind::Bash => {
            if let Some(card) = &body.bash_card {
                let start = rows.len();
                let mut view_card = card.clone();
                if effective_expanded {
                    view_card.expanded = true;
                }
                rows.extend(view_card.render_rows(width, theme));
                if rows.len() > start {
                    click_regions.push(LocalClickRegion {
                        local_start_row: start,
                        local_end_row: rows.len(),
                        target: TranscriptClickTarget::ToggleEntry,
                    });
                }
            }
        }
        EntryKind::Compaction => {
            let start = rows.len();
            rows.push(render_compaction_divider(width, theme));
            if effective_expanded {
                push_expanded_compaction_details(&mut rows, body, width, theme);
            }
            click_regions.push(LocalClickRegion {
                local_start_row: start,
                local_end_row: rows.len(),
                target: TranscriptClickTarget::ToggleEntry,
            });
        }
        EntryKind::BranchSummary => {
            let start = rows.len();
            let custom_bg = {
                let c = theme.color(ThemeToken::CustomMessageBg);
                (c != Color::Default).then_some(c)
            };
            let summary_title = "Branch summary".to_string();
            let summary_line = if effective_expanded {
                summary_title.clone()
            } else {
                format!("{summary_title} (Ctrl+O to expand)")
            };
            let mut card_rows = vec![StyledRow::from_parts(
                vec![
                    (
                        StyledSpan::new(" [branch] ", theme.fg(ThemeToken::CustomMessageLabel).bold()),
                        CopySpanKind::Literal("[branch] ".into()),
                    ),
                    (
                        StyledSpan::new(summary_line, theme.fg(ThemeToken::Muted)),
                        CopySpanKind::Literal(summary_title),
                    ),
                ],
                RowBreakKind::HardNewline,
            )];
            if effective_expanded {
                let text = join_text_blocks(&body.blocks);
                if !text.is_empty() {
                    let md_opts = MarkdownOptions::default();
                    let hooks = NoopMarkdownHooks;
                    card_rows.extend(render_markdown_padded(&text, width, theme, &md_opts, &hooks, OUTPUT_PAD, custom_bg));
                }
            }
            if let Some(bg) = custom_bg {
                for r in &mut card_rows {
                    for cell in &mut r.cells {
                        if cell.style.bg == Color::Default {
                            cell.style = cell.style.bg(bg);
                        }
                    }
                }
            }
            rows.extend(card_rows);
            click_regions.push(LocalClickRegion {
                local_start_row: start,
                local_end_row: rows.len(),
                target: TranscriptClickTarget::ToggleEntry,
            });
        }
        EntryKind::Custom(label) if label == "metis-pi:interaction-summary:v1" || label == "metis-turn-summary" => {
            rows.extend(render_turn_summary_rows(body.custom_payload.as_ref(), &entry.timestamp, theme));
        }
        EntryKind::Custom(label)
            if body
                .custom_rendered_lines
                .as_deref()
                .is_some_and(|l| !l.is_empty()) =>
        {
            let start = rows.len();
            if let Some(lines) = body.custom_rendered_lines.as_deref() {
                rows.extend(parse_ansi_lines(lines, width, theme.fg(ThemeToken::Text), true));
            }
            if rows.len() > start {
                let target = if label == "goal-judge-summary" {
                    TranscriptClickTarget::GoalJudgeSummary
                } else {
                    TranscriptClickTarget::ToggleEntry
                };
                click_regions.push(LocalClickRegion {
                    local_start_row: start,
                    local_end_row: rows.len(),
                    target,
                });
            }
        }
        EntryKind::Custom(label) if label == "context-prune-summary" => {
            let start = rows.len();
            let details = body.custom_payload.as_ref().and_then(|v| v.get("details"));
            let summary = details
                .and_then(|d| d.get("summaryLine"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let turn = details
                        .and_then(|d| d.get("turnIndex"))
                        .and_then(Value::as_u64)
                        .map_or_else(|| "?".to_string(), |n| n.to_string());
                    let count = details
                        .and_then(|d| d.get("toolCallRefs").or_else(|| d.get("toolCallIds")))
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    format!(
                        "Turn {turn} summary ({count} tool{})",
                        if count == 1 { "" } else { "s" }
                    )
                });
            rows.push(StyledRow::from_parts(
                vec![
                    (
                        StyledSpan::new(" [pruner] ", theme.fg(ThemeToken::Accent).bold()),
                        CopySpanKind::Literal("[pruner] ".into()),
                    ),
                    (
                        StyledSpan::new(summary.clone(), theme.fg(ThemeToken::Accent)),
                        CopySpanKind::Literal(summary),
                    ),
                ],
                RowBreakKind::HardNewline,
            ));
            if effective_expanded {
                let text = body
                    .fetched_body
                    .clone()
                    .unwrap_or_else(|| join_text_blocks(&body.blocks));
                if !text.is_empty() {
                    let md_opts = MarkdownOptions::default();
                    let hooks = NoopMarkdownHooks;
                    rows.extend(render_markdown_padded(&text, width, theme, &md_opts, &hooks, OUTPUT_PAD, None));
                }
            }
            click_regions.push(LocalClickRegion {
                local_start_row: start,
                local_end_row: rows.len(),
                target: TranscriptClickTarget::ToggleEntry,
            });
        }
        EntryKind::Custom(label)
            if matches!(
                label.as_str(),
                "goal-continuation" | "goal-agent-edit" | "goal-agent-resume" | "goal-openai-safety-recovery"
            ) =>
        {
            let start = rows.len();
            let (summary, tok) = match label.as_str() {
                "goal-continuation" => ("Goal continuation prompt injected", ThemeToken::Muted),
                "goal-agent-edit" => ("Goal updated", ThemeToken::Muted),
                "goal-agent-resume" => ("Goal resumed", ThemeToken::Muted),
                _ => ("Goal safety recovery triggered", ThemeToken::Warning),
            };
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(format!(" {summary}"), theme.fg(tok))],
                RowBreakKind::HardNewline,
            ));
            if effective_expanded {
                let text = body.fetched_body.clone().unwrap_or_else(|| join_text_blocks(&body.blocks));
                if !text.is_empty() {
                    let md_opts = MarkdownOptions::default();
                    let hooks = NoopMarkdownHooks;
                    rows.extend(render_markdown_padded(&text, width, theme, &md_opts, &hooks, OUTPUT_PAD, None));
                }
            }
            click_regions.push(LocalClickRegion {
                local_start_row: start,
                local_end_row: rows.len(),
                target: TranscriptClickTarget::ToggleEntry,
            });
        }
        EntryKind::Custom(label) if label == "metis-subagent-attention" => {
            let start = rows.len();
            let text = body.fetched_body.clone().unwrap_or_else(|| join_text_blocks(&body.blocks));
            let status = summarize_subagent_attention(&text);
            let attn_hint = if effective_expanded {
                format!("{status} (Ctrl+O to collapse)")
            } else {
                format!("{status} (Ctrl+O to expand)")
            };
            rows.push(StyledRow::from_parts(
                vec![
                    (
                        StyledSpan::new(" Subagents · ", theme.fg(ThemeToken::Accent).bold()),
                        CopySpanKind::Literal("Subagents · ".into()),
                    ),
                    (
                        StyledSpan::new(attn_hint, theme.fg(ThemeToken::Muted)),
                        CopySpanKind::Literal(status),
                    ),
                ],
                RowBreakKind::HardNewline,
            ));
            if effective_expanded && !text.is_empty() {
                let md_opts = MarkdownOptions::default();
                let hooks = NoopMarkdownHooks;
                rows.extend(render_markdown_padded(&text, width, theme, &md_opts, &hooks, OUTPUT_PAD, None));
            }
            click_regions.push(LocalClickRegion {
                local_start_row: start,
                local_end_row: rows.len(),
                target: TranscriptClickTarget::ToggleEntry,
            });
        }
        EntryKind::Custom(label) if label == "goal-judge-summary" => {
            let start = rows.len();
            let details = body.custom_payload.as_ref().and_then(|v| v.get("details"));
            let verdict = details.and_then(|d| d.get("verdict")).and_then(Value::as_str).unwrap_or("");
            let tok = match verdict {
                "done" | "pass" | "passed" | "completed" => ThemeToken::Success,
                "blocked" | "paused" => ThemeToken::Warning,
                "fail" | "failed" => ThemeToken::Error,
                _ => ThemeToken::Muted,
            };
            let title = details
                .and_then(|d| d.get("summaryLine"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(" ▸ {s} (click to inspect)"))
                .unwrap_or_else(|| " ▸ Goal Judge Summary (click to inspect)".to_string());
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(title, theme.fg(tok).bold())],
                RowBreakKind::BlockBoundary,
            ));
            if effective_expanded {
                let text = body.fetched_body.clone().unwrap_or_else(|| join_text_blocks(&body.blocks));
                if !text.is_empty() {
                    let md_opts = MarkdownOptions::default();
                    let hooks = NoopMarkdownHooks;
                    rows.extend(render_markdown_padded(&text, width, theme, &md_opts, &hooks, OUTPUT_PAD, None));
                }
            }
            click_regions.push(LocalClickRegion {
                local_start_row: start,
                local_end_row: rows.len(),
                target: TranscriptClickTarget::GoalJudgeSummary,
            });
        }
        EntryKind::Custom(label) => {
            let custom_bg = {
                let c = theme.color(ThemeToken::CustomMessageBg);
                (c != Color::Default).then_some(c)
            };
            let mut custom_rows = vec![
                StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline),
                StyledRow::decoration(
                    vec![StyledSpan::new(
                        format!(" [{label}]"),
                        theme.fg(ThemeToken::CustomMessageLabel).bold(),
                    )],
                    RowBreakKind::HardNewline,
                ),
            ];
            let text = body
                .fetched_body
                .clone()
                .unwrap_or_else(|| join_text_blocks(&body.blocks));
            if !text.is_empty() {
                custom_rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
                let md_opts = MarkdownOptions::default();
                let hooks = NoopMarkdownHooks;
                let mut body_rows = render_markdown_padded(
                    &text,
                    width,
                    theme,
                    &md_opts,
                    &hooks,
                    OUTPUT_PAD,
                    custom_bg,
                );
                let default_fg = theme.color(ThemeToken::Text);
                let custom_fg = theme.color(ThemeToken::CustomMessageText);
                if custom_fg != Color::Default {
                    for row in &mut body_rows {
                        for span in &mut row.cells {
                            if span.style.fg == Color::Default || span.style.fg == default_fg {
                                span.style.fg = custom_fg;
                            }
                        }
                    }
                }
                custom_rows.extend(body_rows);
            }
            custom_rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::BlockBoundary));
            if let Some(bg) = custom_bg {
                for row in &mut custom_rows {
                    pad_row_full_bg(row, width, bg);
                }
            }
            rows.extend(custom_rows);
        }
        EntryKind::Notice => {
            let text = join_text_blocks(&body.blocks);
            let style = if text.starts_with("Error:") {
                theme.fg(ThemeToken::Error)
            } else if text.starts_with("Warning:") {
                theme.fg(ThemeToken::Warning)
            } else {
                theme.fg(ThemeToken::Muted)
            };
            let opts = WrapOptions {
                first_prefix: vec![(StyledSpan::new(" ", style), CopySpanKind::Decoration)],
                continuation_prefix: vec![(StyledSpan::new(" ", style), CopySpanKind::Decoration)],
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: false,
            };
            rows.extend(wrap_spans(&[WrapInputSpan::content(text, style)], width, &opts));
        }
    }

    if let Some(extra) = &body.fetched_body
        && !extra.is_empty()
        && !matches!(entry.kind, EntryKind::Custom(_))
    {
        rows.extend(wrap_spans(
            &[WrapInputSpan::content(extra.clone(), theme.fg(ThemeToken::ToolOutput))],
            width,
            &WrapOptions {
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: true,
                ..WrapOptions::default()
            },
        ));
    }

    for img in &body.images {
        if !(ctx.kitty_graphics
            && append_kitty_image_placement(img, width, ctx.cell_dims, &mut rows, &mut images))
        {
            rows.push(image_fallback_row(
                &img.mime_type,
                img.dims,
                img.path.as_deref(),
                true,
                ctx.home_dir,
                theme,
            ));
        }
    }

    if !rows.is_empty() {
        rows.push(StyledRow::empty_logical(RowBreakKind::BlockBoundary));
    }
    (rows, images, thinking_runs, click_regions)
}

fn push_widget_click_regions(
    offset: usize,
    widget_regions: Vec<metis_tui_widgets::ToolCardClickRegion>,
    out: &mut Vec<LocalClickRegion>,
) {
    for reg in widget_regions {
        if reg.end_row <= reg.start_row {
            continue;
        }
        let target = match reg.target {
            ToolCardClickTarget::ToggleCard => TranscriptClickTarget::ToggleEntry,
            ToolCardClickTarget::ExplorationMember(id) => TranscriptClickTarget::ExplorationMember(id),
            ToolCardClickTarget::CodemodeScript => TranscriptClickTarget::CodemodeScript,
            ToolCardClickTarget::CodemodeOutput => TranscriptClickTarget::CodemodeOutput,
            ToolCardClickTarget::CodemodeEarlierCalls => TranscriptClickTarget::CodemodeEarlierCalls,
            ToolCardClickTarget::CodemodeChild(id) => TranscriptClickTarget::CodemodeChild(id),
        };
        out.push(LocalClickRegion {
            local_start_row: offset + reg.start_row,
            local_end_row: offset + reg.end_row,
            target,
        });
    }
}

fn render_tool_tree_with_regions(
    cards: &[ToolCardData],
    width: usize,
    theme: &Theme,
    expanded: bool,
    codemode_expansion: Option<&CodemodeExpansionState>,
    color_cap: ColorCapability,
) -> (Vec<StyledRow>, Vec<metis_tui_widgets::ToolCardClickRegion>) {
    if cards.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let compact: Vec<CompactToolCard> = cards.iter().map(ToolCardData::to_render_card).collect();
    let trees = CodemodeTreeCard::from_flat_calls(compact);
    let mut rows = Vec::new();
    let mut regions = Vec::new();
    for tree in trees {
        let base = rows.len();
        let (t_rows, t_regions) =
            tree.render_rows_with_regions(width, theme, expanded, codemode_expansion, color_cap);
        rows.extend(t_rows);
        for mut reg in t_regions {
            reg.start_row += base;
            reg.end_row += base;
            regions.push(reg);
        }
    }
    (rows, regions)
}

pub(super) fn join_text_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if block.block_kind == "thinking" {
            continue;
        }
        if !out.is_empty() && !block.text.is_empty() {
            out.push('\n');
        }
        out.push_str(&block.text);
    }
    out
}

fn append_kitty_image_placement(
    img: &EntryImage,
    width: usize,
    cell_dims: CellDimensions,
    rows: &mut Vec<StyledRow>,
    images: &mut Vec<RenderedImagePlacement>,
) -> bool {
    let (Some(png), Some(dims)) = (&img.png_bytes, img.dims) else {
        return false;
    };
    let cell_size = calculate_image_cell_size(
        dims,
        width.min(u16::MAX as usize) as u16,
        Some(24),
        cell_dims,
        true,
    );
    let local_start_row = rows.len();
    images.push(RenderedImagePlacement {
        image_id: img.image_id,
        generation: img.generation,
        local_start_row,
        cell_size,
        dims,
        png_bytes: Arc::clone(png),
    });
    for _ in 0..usize::from(cell_size.rows.max(1)) {
        rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
    }
    true
}

pub(super) fn estimate_rows_bytes(rows: &[StyledRow]) -> usize {
    let mut total = std::mem::size_of_val(rows);
    for row in rows {
        total += row.soft_wrap_bridge.capacity();
        total += row.cells.capacity() * std::mem::size_of::<StyledSpan>();
        for span in &row.cells {
            total += span.text.capacity();
            if let Some(url) = &span.hyperlink {
                total += url.capacity();
            }
        }
        total += row.copy_spans.capacity() * std::mem::size_of::<CopySpan>();
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beijing_timestamp_converts_utc_iso_to_utc_plus_8() {
        assert_eq!(
            format_beijing_timestamp("2026-12-06T06:00:01.000Z").as_deref(),
            Some("2026-12-06 14:00:01")
        );
        assert_eq!(
            format_beijing_timestamp("2026-12-06T18:30:05.000Z").as_deref(),
            Some("2026-12-07 02:30:05")
        );
    }
}
