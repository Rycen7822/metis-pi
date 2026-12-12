use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use metis_tui_render::{
    CellBuffer, ColorCapability, CopySpanKind, Rect, RowBreakKind, SanitizeMode, Style, StyledRow,
    StyledSpan, Theme, ThemeToken, clip_styled_spans, display_width, sanitize_untrusted,
    truncate_to_width,
};

use crate::ui::paint_rows_clamped;

use super::cache::{cache_key_tree, cached_rows_and_regions_or_build};
use super::compact::is_exploration_tool_name;
use super::{
    CODEMODE_NESTED_CAP, CODEMODE_ORANGE, COLLAPSED_PREVIEW_LINES, CardRenderCtx,
    CodemodeExpansionState, CodemodeGroupStatus, CodemodeSummaryGroup, CodemodeTreeCard,
    EXPANDED_MAX_LINES, ExplorationGroupCard, ExplorationMember, KnownToolKind,
    ToolCardClickRegion, ToolCardClickTarget, ToolCardStatus, append_rail_output_rows,
    rail_notice_row, wrapped_header_rows,
};

impl CodemodeTreeCard {
    pub fn render_rows(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        color_cap: ColorCapability,
    ) -> Vec<StyledRow> {
        self.render_rows_arc(width, theme, global_expanded, color_cap).to_vec()
    }

    pub fn render_rows_arc(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        color_cap: ColorCapability,
    ) -> Arc<[StyledRow]> {
        self.render_rows_arc_with_regions(width, theme, global_expanded, None, color_cap).0
    }

    pub fn render_rows_with_regions(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        expansion: Option<&CodemodeExpansionState>,
        color_cap: ColorCapability,
    ) -> (Vec<StyledRow>, Vec<ToolCardClickRegion>) {
        let (rows, regions) =
            self.render_rows_arc_with_regions(width, theme, global_expanded, expansion, color_cap);
        (rows.to_vec(), regions.to_vec())
    }

    pub fn render_rows_arc_with_regions(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        expansion: Option<&CodemodeExpansionState>,
        color_cap: ColorCapability,
    ) -> (Arc<[StyledRow]>, Arc<[ToolCardClickRegion]>) {
        if width == 0 {
            return (Arc::from([]), Arc::from([]));
        }
        let key = cache_key_tree(self, width, theme, global_expanded, expansion, color_cap);
        cached_rows_and_regions_or_build(key, || {
            let ctx = CardRenderCtx { width, theme, global_expanded, color_cap };
            let mut out = Vec::new();
            let mut regions = Vec::new();
            self.render_recursive(&ctx, "", "", expansion, &mut out, &mut regions, 0);
            (out, regions)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_recursive(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        expansion: Option<&CodemodeExpansionState>,
        out: &mut Vec<StyledRow>,
        regions: &mut Vec<ToolCardClickRegion>,
        depth: usize,
    ) {
        if ctx.width == 0 || depth > 16 {
            return;
        }
        if self.root.kind() != KnownToolKind::Codemode {
            let start = out.len();
            out.extend(self.root.render_rows_prefixed(ctx, header_prefix, body_prefix));
            let has_toggleable_body = !matches!(self.root.status, ToolCardStatus::Pending)
                || !self.root.output_preview.trim().is_empty()
                || self.root.diff.is_some();
            if has_toggleable_body && out.len() > start {
                regions.push(ToolCardClickRegion {
                    start_row: start,
                    end_row: out.len(),
                    target: ToolCardClickTarget::ToggleCard,
                });
            }
            let count = self.children.len();
            for (idx, child) in self.children.iter().enumerate() {
                let is_last = idx + 1 == count;
                let child_header = format!("{body_prefix}{}", if is_last { "└─ " } else { "├─ " });
                let child_body = format!("{body_prefix}{}", if is_last { "   " } else { "│  " });
                child.render_recursive(ctx, &child_header, &child_body, None, out, regions, depth + 1);
            }
            return;
        }

        let base_expanded = self.root.is_expanded(ctx.global_expanded);
        let script_expanded = expansion.map_or(base_expanded, |e| e.script_expanded(base_expanded));
        let output_expanded = expansion.map_or(base_expanded, |e| e.output_expanded(base_expanded));
        let all_calls = expansion.map_or(base_expanded, |e| e.all_calls_expanded(base_expanded));
        let script_start = out.len();
        let script_ctx = CardRenderCtx { global_expanded: script_expanded, ..*ctx };
        out.extend(self.root.render_rows_prefixed(&script_ctx, header_prefix, body_prefix));
        if out.len() > script_start {
            regions.push(ToolCardClickRegion {
                start_row: script_start,
                end_row: out.len(),
                target: ToolCardClickTarget::CodemodeScript,
            });
        }

        let running = self.root.status.is_running();
        let is_err = self.root.status.is_error();
        let dim = ctx.theme.fg(ThemeToken::Dim);
        let count = self.children.len();
        let has_groups = !self.root.codemode_groups.is_empty();

        if count == 0 && !has_groups {
            if !matches!(self.root.status, ToolCardStatus::Pending) {
                let title = if is_err {
                    "Script failed"
                } else if running {
                    "Running script"
                } else {
                    "Ran script"
                };
                let mut spans = Vec::new();
                if !body_prefix.is_empty() {
                    spans.push(StyledSpan::new(body_prefix, dim));
                }
                spans.push(StyledSpan::new("• ", dim));
                spans.push(StyledSpan::new(title, ctx.theme.fg(ThemeToken::ToolTitle).bold()));
                out.push(StyledRow::decoration(
                    clip_styled_spans(&spans, ctx.width),
                    RowBreakKind::HardNewline,
                ));
            }
        } else {
            let shown_missing = if has_groups {
                self.render_grouped_children(
                    ctx,
                    body_prefix,
                    base_expanded,
                    all_calls,
                    expansion,
                    out,
                    regions,
                    depth,
                );
                self.children.iter().any(|c| c.root.history_missing_result)
            } else {
                let all_refs: Vec<&CodemodeTreeCard> = self.children.iter().collect();
                let visible = select_visible_calls(
                    &all_refs,
                    body_prefix,
                    all_calls,
                    expansion,
                    ctx,
                    out,
                    regions,
                );
                render_children_refs(
                    &visible,
                    ctx,
                    body_prefix,
                    base_expanded,
                    expansion,
                    out,
                    regions,
                    depth,
                );
                visible.iter().any(|c| c.root.history_missing_result)
            };
            if shown_missing {
                out.push(StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(
                            &format!("{body_prefix}Nested results unavailable (history or display cache limit)"),
                            ctx.width,
                            "…",
                        ),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
            }
        }

        let stripped_output = if !running && !self.root.output_preview.trim().is_empty() {
            let s = strip_codemode_output_header(&self.root.output_preview);
            (!s.trim().is_empty()).then_some(s)
        } else {
            None
        };
        if let Some(stripped) = stripped_output {
            let output_start = out.len();
            if output_expanded {
                out.push(StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(&format!("{body_prefix}Script output"), ctx.width, "…"),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
                let style = if is_err {
                    ctx.theme.fg(ThemeToken::Error)
                } else {
                    ctx.theme.fg(ThemeToken::ToolOutput).dim()
                };
                append_rail_output_rows(stripped, body_prefix, ctx.width, ctx.theme, style, EXPANDED_MAX_LINES, out);
            } else if is_err && !self.children.iter().any(|c| c.root.status.is_error()) {
                let err_snippet = extract_codemode_error_snippet(stripped);
                if !err_snippet.is_empty() {
                    append_rail_output_rows(
                        err_snippet,
                        body_prefix,
                        ctx.width,
                        ctx.theme,
                        ctx.theme.fg(ThemeToken::Error),
                        COLLAPSED_PREVIEW_LINES,
                        out,
                    );
                }
            }
            if out.len() > output_start {
                regions.push(ToolCardClickRegion {
                    start_row: output_start,
                    end_row: out.len(),
                    target: ToolCardClickTarget::CodemodeOutput,
                });
            }
        }

        let effective_ms = self
            .root
            .status
            .duration_ms()
            .or_else(|| parse_codemode_wall_time_ms(&self.root.output_preview));
        if !running || effective_ms.is_some() {
            let footer_start = out.len();
            let orange = Style::new().fg(CODEMODE_ORANGE.downgrade(ctx.color_cap));
            let time_text = match effective_ms {
                Some(ms) if running => format!("Elapsed {}", format_codemode_duration(ms)),
                Some(ms) => format!("Took {}", format_codemode_duration(ms)),
                None => "Took —".to_string(),
            };
            let mut footer_spans = Vec::new();
            if !body_prefix.is_empty() {
                footer_spans.push(StyledSpan::new(body_prefix, dim));
            }
            footer_spans.push(StyledSpan::new(time_text, orange));
            if is_err {
                footer_spans.push(StyledSpan::new(" [error]", ctx.theme.fg(ThemeToken::Error)));
            }
            out.push(StyledRow::decoration(
                clip_styled_spans(&footer_spans, ctx.width),
                RowBreakKind::HardNewline,
            ));
            if stripped_output.is_some() {
                regions.push(ToolCardClickRegion {
                    start_row: footer_start,
                    end_row: out.len(),
                    target: ToolCardClickTarget::CodemodeOutput,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_grouped_children(
        &self,
        ctx: &CardRenderCtx<'_>,
        body_prefix: &str,
        base_expanded: bool,
        all_calls: bool,
        expansion: Option<&CodemodeExpansionState>,
        out: &mut Vec<StyledRow>,
        regions: &mut Vec<ToolCardClickRegion>,
        depth: usize,
    ) {
        let mut group_by_id: HashMap<&str, &CodemodeSummaryGroup> = HashMap::new();
        let mut ordered_ids: Vec<&str> = Vec::new();
        for g in &self.root.codemode_groups {
            if group_by_id.insert(g.id.as_str(), g).is_none() {
                ordered_ids.push(g.id.as_str());
            }
        }
        let deduped_groups: Vec<&CodemodeSummaryGroup> =
            ordered_ids.iter().filter_map(|id| group_by_id.get(id).copied()).collect();

        let mut child_groups: HashMap<&str, Vec<&CodemodeSummaryGroup>> = HashMap::new();
        let mut top_groups: Vec<&CodemodeSummaryGroup> = Vec::new();
        for &g in &deduped_groups {
            if let Some(pid) = g.parent_group_id.as_deref()
                && pid != g.id
                && group_by_id.contains_key(pid)
            {
                child_groups.entry(pid).or_default().push(g);
            } else {
                top_groups.push(g);
            }
        }
        top_groups.sort_by_key(|g| g.sequence);
        for sub in child_groups.values_mut() {
            sub.sort_by_key(|g| g.sequence);
        }

        let mut reachable: HashSet<&str> = HashSet::new();
        mark_reachable_groups(
            top_groups.iter().map(|g| g.id.as_str()).collect(),
            &child_groups,
            &mut reachable,
        );
        if reachable.len() < deduped_groups.len() {
            let mut cycle_candidates: Vec<&CodemodeSummaryGroup> = deduped_groups
                .iter()
                .copied()
                .filter(|g| !reachable.contains(g.id.as_str()))
                .collect();
            cycle_candidates.sort_by_key(|g| g.sequence);
            for g in cycle_candidates {
                if reachable.contains(g.id.as_str()) {
                    continue;
                }
                if let Some(pid) = g.parent_group_id.as_deref()
                    && let Some(subs) = child_groups.get_mut(pid)
                {
                    subs.retain(|s| s.id != g.id);
                }
                top_groups.push(g);
                mark_reachable_groups(vec![g.id.as_str()], &child_groups, &mut reachable);
            }
            top_groups.sort_by_key(|g| g.sequence);
        }

        let mut direct_calls: HashMap<&str, Vec<(usize, &CodemodeTreeCard)>> = HashMap::new();
        let mut first_child_idx_by_group: HashMap<&str, usize> = HashMap::new();
        let mut ungrouped_indexed: Vec<(usize, &CodemodeTreeCard)> = Vec::new();
        for (idx, child) in self.children.iter().enumerate() {
            if let Some(gid) = child.root.group_id.as_deref()
                && group_by_id.contains_key(gid)
            {
                direct_calls.entry(gid).or_default().push((idx, child));
                let mut cur = gid;
                let mut hops = 0usize;
                while hops < 16 {
                    first_child_idx_by_group
                        .entry(cur)
                        .and_modify(|prev| *prev = (*prev).min(idx))
                        .or_insert(idx);
                    let Some(g) = group_by_id.get(cur) else {
                        break;
                    };
                    let Some(pid) = g.parent_group_id.as_deref() else {
                        break;
                    };
                    if pid == cur || !group_by_id.contains_key(pid) {
                        break;
                    }
                    cur = pid;
                    hops += 1;
                }
            } else {
                ungrouped_indexed.push((idx, child));
            }
        }

        let index = SummaryGroupIndex {
            direct_calls,
            child_groups,
            first_child_idx: first_child_idx_by_group,
        };
        let has_call_sequences =
            !ungrouped_indexed.is_empty() && ungrouped_indexed.iter().all(|(_, c)| c.root.call_sequence.is_some());
        let mut ungrouped_pos = 0usize;
        let flush_ungrouped = |limit_idx: Option<usize>,
                                   limit_seq: Option<u64>,
                                   pos: &mut usize,
                                   out: &mut Vec<StyledRow>,
                                   regions: &mut Vec<ToolCardClickRegion>| {
            let start = *pos;
            while *pos < ungrouped_indexed.len() {
                let (child_idx, child) = ungrouped_indexed[*pos];
                let within_idx = limit_idx.is_none_or(|lim| child_idx < lim);
                let within_seq = limit_seq.is_none_or(|lim| child.root.call_sequence.is_some_and(|s| s < lim));
                if within_idx && within_seq {
                    *pos += 1;
                } else {
                    break;
                }
            }
            if *pos > start {
                let run: Vec<&CodemodeTreeCard> = ungrouped_indexed[start..*pos].iter().map(|(_, c)| *c).collect();
                let visible = select_visible_calls(&run, body_prefix, all_calls, expansion, ctx, out, regions);
                render_children_refs(&visible, ctx, body_prefix, base_expanded, expansion, out, regions, depth);
            }
        };

        for group in top_groups {
            let gid = group.id.as_str();
            if has_call_sequences {
                flush_ungrouped(None, Some(group.sequence), &mut ungrouped_pos, out, regions);
            } else if let Some(&first_idx) = index.first_child_idx.get(gid) {
                flush_ungrouped(Some(first_idx), None, &mut ungrouped_pos, out, regions);
            }
            index.render_group(
                group,
                ctx,
                body_prefix,
                base_expanded,
                all_calls,
                expansion,
                out,
                regions,
                depth,
            );
        }
        flush_ungrouped(None, None, &mut ungrouped_pos, out, regions);
    }

    pub fn render(
        &self,
        buf: &mut CellBuffer,
        area: Rect,
        theme: &Theme,
        global_expanded: bool,
        color_cap: ColorCapability,
    ) -> u16 {
        if area.is_empty() {
            return 0;
        }
        let rows = self.render_rows_arc(usize::from(area.width), theme, global_expanded, color_cap);
        paint_rows_clamped(buf, area, &rows)
    }
}

fn select_visible_calls<'a>(
    run: &[&'a CodemodeTreeCard],
    prefix: &str,
    all_calls: bool,
    expansion: Option<&CodemodeExpansionState>,
    ctx: &CardRenderCtx<'_>,
    out: &mut Vec<StyledRow>,
    regions: &mut Vec<ToolCardClickRegion>,
) -> Vec<&'a CodemodeTreeCard> {
    if run.len() <= CODEMODE_NESTED_CAP {
        return run.to_vec();
    }
    if all_calls {
        let notice_row = out.len();
        out.push(StyledRow::decoration(
            vec![StyledSpan::new(
                truncate_to_width(&format!("{prefix}Show fewer calls"), ctx.width, "…"),
                ctx.theme.fg(ThemeToken::Dim),
            )],
            RowBreakKind::HardNewline,
        ));
        regions.push(ToolCardClickRegion {
            start_row: notice_row,
            end_row: notice_row + 1,
            target: ToolCardClickTarget::CodemodeEarlierCalls,
        });
        return run.to_vec();
    }
    let tail_start = run.len() - CODEMODE_NESTED_CAP;
    let shown: Vec<&'a CodemodeTreeCard> = run
        .iter()
        .enumerate()
        .filter(|&(idx, c)| {
            idx >= tail_start
                || expansion.is_some_and(|e| e.children.get(&c.root.tool_call_id) == Some(&true))
        })
        .map(|(_, &c)| c)
        .collect();
    let hidden = run.len().saturating_sub(shown.len());
    if hidden > 0 {
        let notice_row = out.len();
        out.push(StyledRow::decoration(
            vec![StyledSpan::new(
                truncate_to_width(
                    &format!("{prefix}… {hidden} earlier calls (Ctrl+O to expand)"),
                    ctx.width,
                    "…",
                ),
                ctx.theme.fg(ThemeToken::Dim),
            )],
            RowBreakKind::HardNewline,
        ));
        regions.push(ToolCardClickRegion {
            start_row: notice_row,
            end_row: notice_row + 1,
            target: ToolCardClickTarget::CodemodeEarlierCalls,
        });
    }
    shown
}

#[allow(clippy::too_many_arguments)]
fn render_children_refs(
    visible: &[&CodemodeTreeCard],
    ctx: &CardRenderCtx<'_>,
    body_prefix: &str,
    base_expanded: bool,
    expansion: Option<&CodemodeExpansionState>,
    out: &mut Vec<StyledRow>,
    regions: &mut Vec<ToolCardClickRegion>,
    depth: usize,
) {
    let dim = ctx.theme.fg(ThemeToken::Dim);
    let mut i = 0;
    while i < visible.len() {
        if is_codemode_exploration_leaf(visible[i]) {
            let mut members = Vec::new();
            while i < visible.len() && is_codemode_exploration_leaf(visible[i]) {
                let c = &visible[i].root;
                members.push(ExplorationMember {
                    tool_call_id: c.tool_call_id.clone(),
                    tool_name: c.tool_name.clone(),
                    args_summary: c.args_summary.clone(),
                    status: c.status.clone(),
                    output_preview: c.output_preview.clone(),
                    image_count: 0,
                });
                i += 1;
            }
            let inner_w = ctx.width.saturating_sub(display_width(body_prefix)).max(1);
            let row_offset = out.len();
            let (mut group_rows, group_regions) = ExplorationGroupCard { members }.render_rows_with_regions(
                inner_w,
                ctx.theme,
                base_expanded,
                expansion.map(|e| &e.children),
                ctx.color_cap,
            );
            if !body_prefix.is_empty() {
                for r in &mut group_rows {
                    r.prepend(&[(StyledSpan::new(body_prefix, dim), CopySpanKind::Decoration)]);
                }
            }
            out.extend(group_rows);
            for reg in group_regions {
                if let ToolCardClickTarget::ExplorationMember(id) = reg.target
                    && !id.ends_with("/?")
                {
                    regions.push(ToolCardClickRegion {
                        start_row: row_offset + reg.start_row,
                        end_row: row_offset + reg.end_row,
                        target: ToolCardClickTarget::CodemodeChild(id),
                    });
                }
            }
        } else {
            let child = visible[i];
            let is_preview = child.root.tool_call_id.ends_with("/?");
            let child_expanded = if is_preview {
                base_expanded
            } else {
                expansion.map_or(base_expanded, |e| {
                    e.child_expanded(&child.root.tool_call_id, base_expanded)
                })
            };
            let child_ctx = CardRenderCtx { global_expanded: child_expanded, ..*ctx };
            let child_start = out.len();
            let mut sub_regions = Vec::new();
            child.render_recursive(&child_ctx, body_prefix, body_prefix, None, out, &mut sub_regions, depth + 1);
            if !is_preview && out.len() > child_start {
                regions.push(ToolCardClickRegion {
                    start_row: child_start,
                    end_row: out.len(),
                    target: ToolCardClickTarget::CodemodeChild(child.root.tool_call_id.clone()),
                });
            }
            i += 1;
        }
    }
}

struct SummaryGroupIndex<'a> {
    direct_calls: HashMap<&'a str, Vec<(usize, &'a CodemodeTreeCard)>>,
    child_groups: HashMap<&'a str, Vec<&'a CodemodeSummaryGroup>>,
    first_child_idx: HashMap<&'a str, usize>,
}

impl SummaryGroupIndex<'_> {
    fn tally_outcomes(&self, group: &CodemodeSummaryGroup, depth: usize) -> (usize, usize, bool, bool) {
        if depth > 16 {
            return (0, 0, false, false);
        }
        let mut ok = 0usize;
        let mut failed = 0usize;
        let mut any_running = group.status == CodemodeGroupStatus::Running;
        let mut any_group_failed = group.status == CodemodeGroupStatus::Failed;
        let mut has_children = false;
        if let Some(calls) = self.direct_calls.get(group.id.as_str()) {
            for (_, call) in calls {
                has_children = true;
                if call.root.status.is_running() {
                    any_running = true;
                } else if call.root.status.is_error() {
                    failed += 1;
                } else {
                    ok += 1;
                }
            }
        }
        if let Some(subs) = self.child_groups.get(group.id.as_str()) {
            for sub in subs {
                has_children = true;
                let (s_ok, s_fail, s_run, s_gfail) = self.tally_outcomes(sub, depth + 1);
                ok += s_ok;
                failed += s_fail;
                any_running |= s_run;
                any_group_failed |= s_gfail;
            }
        }
        if !has_children && !any_running && !any_group_failed {
            ok += 1;
        }
        (ok, failed, any_running, any_group_failed)
    }

    fn diamond_token(&self, group: &CodemodeSummaryGroup) -> ThemeToken {
        let (ok, failed, any_running, any_group_failed) = self.tally_outcomes(group, 0);
        if any_running {
            ThemeToken::Dim
        } else if failed == 0 && !any_group_failed {
            ThemeToken::Success
        } else if ok == 0 {
            ThemeToken::Error
        } else {
            ThemeToken::Dim
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_group(
        &self,
        group: &CodemodeSummaryGroup,
        ctx: &CardRenderCtx<'_>,
        body_prefix: &str,
        base_expanded: bool,
        all_calls: bool,
        expansion: Option<&CodemodeExpansionState>,
        out: &mut Vec<StyledRow>,
        regions: &mut Vec<ToolCardClickRegion>,
        depth: usize,
    ) {
        if ctx.width == 0 || depth > 16 {
            return;
        }
        let dim = ctx.theme.fg(ThemeToken::Dim);
        let diamond_style = ctx.theme.fg(self.diamond_token(group));
        let clean_summary = sanitize_untrusted(group.summary.trim(), SanitizeMode::SingleLine);
        let mut header_spans = Vec::new();
        if !body_prefix.is_empty() {
            header_spans.push(StyledSpan::new(body_prefix, dim));
        }
        header_spans.push(StyledSpan::new("⬩ ", diamond_style));
        header_spans.push(StyledSpan::new(
            clean_summary.into_owned(),
            ctx.theme.fg(ThemeToken::MdHeading).bold(),
        ));
        let decor_n = usize::from(!body_prefix.is_empty()) + 1;
        out.extend(wrapped_header_rows(header_spans, decor_n, body_prefix, dim, ctx.width));

        let rail_prefix = format!("{body_prefix}  │ ");
        let calls = self.direct_calls.get(group.id.as_str()).map(Vec::as_slice).unwrap_or(&[]);
        let subs = self.child_groups.get(group.id.as_str()).map(Vec::as_slice).unwrap_or(&[]);
        let has_call_sequences = !calls.is_empty() && calls.iter().all(|(_, c)| c.root.call_sequence.is_some());
        let mut call_pos = 0usize;
        let flush_calls = |limit_idx: Option<usize>,
                               limit_seq: Option<u64>,
                               pos: &mut usize,
                               out: &mut Vec<StyledRow>,
                               regions: &mut Vec<ToolCardClickRegion>| {
            let start = *pos;
            while *pos < calls.len() {
                let (child_idx, child) = calls[*pos];
                let within_idx = limit_idx.is_none_or(|lim| child_idx < lim);
                let within_seq = limit_seq.is_none_or(|lim| child.root.call_sequence.is_some_and(|s| s < lim));
                if within_idx && within_seq {
                    *pos += 1;
                } else {
                    break;
                }
            }
            if *pos > start {
                let run: Vec<&CodemodeTreeCard> = calls[start..*pos].iter().map(|(_, c)| *c).collect();
                let visible = select_visible_calls(&run, &rail_prefix, all_calls, expansion, ctx, out, regions);
                render_children_refs(
                    &visible,
                    ctx,
                    &rail_prefix,
                    base_expanded,
                    expansion,
                    out,
                    regions,
                    depth + 1,
                );
            }
        };
        for sub in subs {
            if has_call_sequences {
                flush_calls(None, Some(sub.sequence), &mut call_pos, out, regions);
            } else if let Some(&first_idx) = self.first_child_idx.get(sub.id.as_str()) {
                flush_calls(Some(first_idx), None, &mut call_pos, out, regions);
            }
            self.render_group(
                sub,
                ctx,
                &rail_prefix,
                base_expanded,
                all_calls,
                expansion,
                out,
                regions,
                depth + 1,
            );
        }
        flush_calls(None, None, &mut call_pos, out, regions);
        let any_call_errored = calls.iter().any(|(_, c)| c.root.status.is_error());
        if group.status == CodemodeGroupStatus::Failed
            && !any_call_errored
            && let Some(err) = group.error.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            out.push(rail_notice_row(
                body_prefix,
                "  └ ",
                err,
                ctx.width,
                dim,
                ctx.theme.fg(ThemeToken::Error),
            ));
        }
    }
}

fn format_codemode_duration(ms: u64) -> String {
    let seconds = ms as f64 / 1000.0;
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let total_seconds = ms / 1000;
    let minutes = total_seconds / 60;
    let remainder = total_seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remainder}s");
    }
    format!("{}h {}m {}s", minutes / 60, minutes % 60, remainder)
}

fn is_codemode_exploration_leaf(node: &CodemodeTreeCard) -> bool {
    node.children.is_empty()
        && !node.root.background
        && node.root.tool_summary.as_deref().map(str::trim).is_none_or(str::is_empty)
        && is_exploration_tool_name(&node.root.tool_name, node.root.args_summary.as_deref())
}

pub fn parse_codemode_wall_time_ms(text: &str) -> Option<u64> {
    for line in text.lines().take(4) {
        if let Some(rest) = line.trim().strip_prefix("Wall time ")
            && let Some(num) = rest.strip_suffix(" seconds")
            && let Ok(secs) = num.trim().parse::<f64>()
            && secs.is_finite()
            && secs >= 0.0
        {
            return Some((secs * 1000.0).round() as u64);
        }
    }
    None
}

fn strip_codemode_output_header(text: &str) -> &str {
    let mut lines = text.split_inclusive('\n');
    let Some(l1) = lines.next() else {
        return text;
    };
    let t1 = l1.trim_end_matches(['\r', '\n']);
    if t1 != "Script completed" && t1 != "Script failed" {
        return text;
    }
    let Some(l2) = lines.next() else {
        return "";
    };
    let t2 = l2.trim_end_matches(['\r', '\n']);
    if !t2.starts_with("Wall time ") || !t2.ends_with(" seconds") {
        return text;
    }
    let Some(l3) = lines.next() else {
        return "";
    };
    let t3 = l3.trim_end_matches(['\r', '\n']);
    if t3 == "Output:" {
        &text[l1.len() + l2.len() + l3.len()..]
    } else {
        &text[l1.len() + l2.len()..]
    }
}

fn mark_reachable_groups<'a>(
    mut stack: Vec<&'a str>,
    child_groups: &HashMap<&'a str, Vec<&'a CodemodeSummaryGroup>>,
    reachable: &mut HashSet<&'a str>,
) {
    while let Some(id) = stack.pop() {
        if reachable.insert(id)
            && let Some(subs) = child_groups.get(id)
        {
            for sub in subs {
                stack.push(sub.id.as_str());
            }
        }
    }
}

fn extract_codemode_error_snippet(stripped: &str) -> &str {
    if let Some(pos) = stripped.find("Script error:") {
        return stripped[pos..].trim();
    }
    stripped.trim()
}
