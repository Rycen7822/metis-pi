use std::collections::HashMap;
use std::sync::Arc;

use metis_tui_render::{
    CellBuffer, ColorCapability, CopySpanKind, DiffMode, DiffRenderOptions, Rect, RowBreakKind,
    SanitizeMode, Style, StyledRow, StyledSpan, Theme, ThemeToken, WrapInputSpan, WrapOptions,
    clip_styled_spans, diff_stats_from_before_after, diff_stats_from_unified, display_width,
    highlight_lines_coherent, parse_ansi_lines, render_codex_before_after_window,
    render_codex_unified_window, sanitize_untrusted, truncate_to_width, wrap_spans,
};

use crate::ui::{format_duration_ms, paint_rows_clamped};

use super::cache::{cache_key_compact, cached_rows_or_build};
use super::summarize::{
    split_exec_command_output, subagent_tool_titles, summarize_session_recall,
    summarize_subagent_json, summarize_tool_search_json, summarize_web_access,
};
use super::{
    CODEMODE_ORANGE, CODEMODE_SCRIPT_PREVIEW_ROWS, CODEX_CYAN, COLLAPSED_PREVIEW_LINES,
    CardRenderCtx, CompactToolCard, EXPANDED_MAX_LINES, ExplorationGroupCard,
    GENERIC_FALLBACK_MAX_LINES, KnownToolKind, ToolCardClickRegion, ToolCardClickTarget,
    ToolCardStatus, ToolDiffPayload, WRITE_PREVIEW_DEFAULT_ROWS, append_rail_output_rows,
    append_wrapped_highlighted_lines, append_wrapped_plain_lines, build_mixed_row,
    header_row_with_decor, parse_safe_sgr_spans, rail_notice_row, wrapped_header_rows,
};

pub fn is_exploration_tool_name(name: &str, args_summary: Option<&str>) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "read" | "grep" | "find" | "ls" | "ffgrep" | "fffind") {
        return true;
    }
    if lower == "neural_search" || lower == "neural-search" {
        let act = args_summary
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or("")
            .to_ascii_lowercase();
        return act.is_empty() || matches!(act.as_str(), "find" | "grep" | "multi_grep");
    }
    if lower == "bash"
        && let Some(cmd) = args_summary
    {
        return is_readonly_bash_command(cmd);
    }
    false
}

fn is_readonly_bash_segment(seg: &str) -> bool {
    let trimmed = seg.trim();
    if trimmed.is_empty()
        || trimmed.contains('>')
        || trimmed.contains(';')
        || trimmed.contains("$(")
        || trimmed.contains('`')
    {
        return false;
    }
    let first = trimmed.split_whitespace().next().unwrap_or("");
    if matches!(
        first,
        "ls" | "cat" | "head" | "tail" | "rg" | "grep" | "fd" | "find" | "wc" | "stat" | "file"
            | "tree" | "pwd" | "which" | "bat"
    ) {
        return true;
    }
    if first == "git" {
        let sub = trimmed.split_whitespace().nth(1).unwrap_or("");
        return matches!(sub, "status" | "log" | "diff" | "show" | "branch" | "rev-parse");
    }
    false
}

fn is_readonly_bash_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    !trimmed.is_empty() && !trimmed.contains('\n') && trimmed.split("&&").all(is_readonly_bash_segment)
}

fn exploration_verb(name: &str, args_summary: Option<&str>) -> &'static str {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "read" => "Read",
        "neural_search" | "neural-search" => {
            let first = args_summary
                .and_then(|s| s.split_whitespace().next())
                .unwrap_or("");
            if first.eq_ignore_ascii_case("find") { "Find" } else { "Search" }
        }
        "grep" | "ffgrep" => "Search",
        "find" | "fffind" => "Find",
        "ls" => "List",
        "bash" | "powershell" => "Run",
        _ => "Read",
    }
}

impl ExplorationGroupCard {
    pub fn render_rows(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        color_cap: ColorCapability,
    ) -> Vec<StyledRow> {
        self.render_rows_with_regions(width, theme, global_expanded, None, color_cap).0
    }

    pub fn render_rows_with_regions(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        member_overrides: Option<&HashMap<String, bool>>,
        color_cap: ColorCapability,
    ) -> (Vec<StyledRow>, Vec<ToolCardClickRegion>) {
        if width == 0 || self.members.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let dim = theme.fg(ThemeToken::Dim);
        let cyan = Style::new().fg(CODEX_CYAN.downgrade(color_cap));
        let any_err = self.members.iter().any(|m| m.status.is_error());
        let any_running = self.members.iter().any(|m| m.status.is_running());
        let (bullet_tok, title) = if any_err {
            (ThemeToken::Error, "Exploration failed")
        } else if any_running {
            (ThemeToken::Dim, "Exploring")
        } else {
            (ThemeToken::Success, "Explored")
        };

        let mut rows = vec![build_mixed_row(
            vec![
                (StyledSpan::new("• ", theme.fg(bullet_tok)), CopySpanKind::Decoration),
                (
                    StyledSpan::new(title, theme.fg(ThemeToken::ToolTitle).bold()),
                    CopySpanKind::Literal(title.to_string()),
                ),
            ],
            width,
            RowBreakKind::HardNewline,
        )];
        let mut regions = Vec::with_capacity(self.members.len());

        let mut total_images = 0usize;
        for (idx, member) in self.members.iter().enumerate() {
            let member_start = if idx == 0 { 0 } else { rows.len() };
            let member_expanded = member_overrides
                .and_then(|m| m.get(&member.tool_call_id).copied())
                .unwrap_or(global_expanded);
            total_images = total_images.saturating_add(member.image_count);
            let gutter = if idx == 0 { "  └ " } else { "    " };
            let verb = exploration_verb(&member.tool_name, member.args_summary.as_deref());
            let target = member
                .args_summary
                .as_deref()
                .map(|s| sanitize_untrusted(s.trim(), SanitizeMode::SingleLine).into_owned())
                .unwrap_or_default();
            let mut parts = vec![
                (StyledSpan::new(gutter, dim), CopySpanKind::Decoration),
                (
                    StyledSpan::new(format!("{verb} "), cyan),
                    CopySpanKind::Literal(format!("{verb} ")),
                ),
            ];
            if let Some((pat, path_part)) = target.split_once(" in ") {
                parts.push((
                    StyledSpan::new(pat.to_string(), theme.fg(ThemeToken::Text)),
                    CopySpanKind::Literal(pat.to_string()),
                ));
                parts.push((
                    StyledSpan::new(" in ", dim),
                    CopySpanKind::Literal(" in ".to_string()),
                ));
                parts.push((
                    StyledSpan::new(path_part.to_string(), theme.fg(ThemeToken::Text)),
                    CopySpanKind::Literal(path_part.to_string()),
                ));
            } else if !target.is_empty() {
                parts.push((
                    StyledSpan::new(target.clone(), theme.fg(ThemeToken::Text)),
                    CopySpanKind::Literal(target),
                ));
            }
            rows.push(build_mixed_row(parts, width, RowBreakKind::HardNewline));

            if (member.status.is_error() || member_expanded) && !member.output_preview.trim().is_empty() {
                let clean = sanitize_untrusted(&member.output_preview, SanitizeMode::Multiline);
                let out_style = if member.status.is_error() {
                    theme.fg(ThemeToken::Error)
                } else {
                    theme.fg(ThemeToken::ToolOutput)
                };
                let cap = if member_expanded { EXPANDED_MAX_LINES } else { COLLAPSED_PREVIEW_LINES };
                let lines: Vec<&str> = clean.lines().take(cap).collect();
                let prefix = vec![(StyledSpan::new("      ", dim), CopySpanKind::Decoration)];
                let opts = WrapOptions {
                    first_prefix: prefix.clone(),
                    continuation_prefix: prefix,
                    final_break: RowBreakKind::HardNewline,
                    preserve_whitespace: true,
                };
                append_wrapped_plain_lines(&lines, out_style, width.max(8), &opts, &mut rows);
            }
            if !matches!(member.status, ToolCardStatus::Pending) || !member.output_preview.trim().is_empty() {
                regions.push(ToolCardClickRegion {
                    start_row: member_start,
                    end_row: rows.len(),
                    target: ToolCardClickTarget::ExplorationMember(member.tool_call_id.clone()),
                });
            }
        }

        if total_images > 0 && !any_running {
            let label = format!("    {total_images} image{}", if total_images == 1 { "" } else { "s" });
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(truncate_to_width(&label, width, "…"), dim)],
                RowBreakKind::HardNewline,
            ));
        }

        (rows, regions)
    }
}

impl CompactToolCard {
    pub fn new(tool_call_id: impl Into<String>, tool_name: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            parent_tool_call_id: None,
            group_id: None,
            call_sequence: None,
            tool_name: tool_name.into(),
            args_summary: None,
            tool_summary: None,
            codemode_script: None,
            codemode_groups: Vec::new(),
            status: ToolCardStatus::Running,
            background: false,
            output_preview: String::new(),
            diff: None,
            language: None,
            truncated: false,
            total_lines: None,
            expanded_override: None,
            history_missing_result: false,
            custom_rendered_lines: None,
        }
    }

    pub fn kind(&self) -> KnownToolKind {
        KnownToolKind::classify(&self.tool_name)
    }

    pub fn is_expanded(&self, global_expanded: bool) -> bool {
        self.expanded_override.unwrap_or(global_expanded)
    }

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
        if width == 0 {
            return Arc::from([]);
        }
        let key = cache_key_compact(self, width, theme, global_expanded, color_cap);
        cached_rows_or_build(key, || {
            let ctx = CardRenderCtx { width, theme, global_expanded, color_cap };
            self.render_rows_prefixed(&ctx, "", "")
        })
    }

    fn clean_tool_summary(&self) -> Option<String> {
        self.tool_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| sanitize_untrusted(s, SanitizeMode::SingleLine).into_owned())
    }

    fn render_summary_header_rows(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        bullet_style: Style,
        summary_text: String,
        include_args: bool,
    ) -> Vec<StyledRow> {
        let dim = ctx.theme.fg(ThemeToken::Dim);
        let mut spans = Vec::new();
        if !header_prefix.is_empty() {
            spans.push(StyledSpan::new(header_prefix, dim));
        }
        spans.push(StyledSpan::new("• ", bullet_style));
        spans.push(StyledSpan::new(
            summary_text.clone(),
            ctx.theme.fg(ThemeToken::MdHeading).bold(),
        ));
        if include_args
            && let Some(args) = self.args_summary.as_deref().filter(|s| !s.trim().is_empty())
        {
            let clean = sanitize_untrusted(args.trim(), SanitizeMode::SingleLine);
            if clean != summary_text {
                spans.push(StyledSpan::new(format!(" ({clean})"), dim));
            }
        }
        let decor_n = usize::from(!header_prefix.is_empty()) + 1;
        wrapped_header_rows(spans, decor_n, body_prefix, dim, ctx.width)
    }

    pub(super) fn render_rows_prefixed(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
    ) -> Vec<StyledRow> {
        let width = ctx.width;
        let theme = ctx.theme;
        if width == 0 {
            return Vec::new();
        }
        let explicit_summary = self.clean_tool_summary();
        let skip_custom_lines =
            self.kind() == KnownToolKind::Codemode && (explicit_summary.is_some() || !self.codemode_groups.is_empty());
        if !skip_custom_lines
            && let Some(custom_lines) = self.custom_rendered_lines.as_deref()
            && !custom_lines.is_empty()
        {
            let prefix_w = display_width(body_prefix).max(display_width(header_prefix));
            let inner_w = width.saturating_sub(prefix_w).max(1);
            let dim = theme.fg(ThemeToken::Dim);
            let mut rows = explicit_summary
                .map(|ts| {
                    self.render_summary_header_rows(
                        ctx,
                        header_prefix,
                        body_prefix,
                        self.status.bullet_style(theme),
                        ts,
                        false,
                    )
                })
                .unwrap_or_default();
            let mut body_rows = parse_ansi_lines(custom_lines, inner_w, theme.fg(ThemeToken::Text), true);
            if !header_prefix.is_empty() || !body_prefix.is_empty() {
                let use_body_for_first = !rows.is_empty();
                for (idx, row) in body_rows.iter_mut().enumerate() {
                    let pfx = if idx == 0 && !use_body_for_first { header_prefix } else { body_prefix };
                    if !pfx.is_empty() {
                        row.prepend(&[(StyledSpan::new(pfx, dim), CopySpanKind::Decoration)]);
                    }
                }
            }
            rows.extend(body_rows);
            return rows;
        }

        let kind = self.kind();
        let expanded = self.is_expanded(ctx.global_expanded);
        let running = self.status.is_running();
        let is_err = self.status.is_error();
        let dim = theme.fg(ThemeToken::Dim);
        let muted = theme.fg(ThemeToken::Muted);
        let title_style = theme.fg(ThemeToken::ToolTitle).bold();
        let bullet_style = self.status.bullet_style(theme);

        match kind {
            KnownToolKind::Bash | KnownToolKind::ExecCommand => {
                return self.render_shell_card(ctx, header_prefix, body_prefix, expanded, running, is_err);
            }
            KnownToolKind::Write if running => {
                return self.render_live_write_card(ctx, header_prefix, body_prefix, expanded);
            }
            KnownToolKind::Codemode => {
                return self.render_codemode_card(ctx, header_prefix, body_prefix, expanded);
            }
            KnownToolKind::Subagents => {
                return self.render_subagent_card(ctx, header_prefix, body_prefix, expanded, running, is_err);
            }
            KnownToolKind::ToolSearch | KnownToolKind::SessionRecall | KnownToolKind::WebAccess
                if !expanded && !is_err && !running =>
            {
                let summary = match kind {
                    KnownToolKind::ToolSearch => summarize_tool_search_json(&self.output_preview),
                    KnownToolKind::SessionRecall => summarize_session_recall(&self.output_preview),
                    _ => summarize_web_access(&self.output_preview),
                };
                return self.render_compact_summary_card(
                    ctx,
                    header_prefix,
                    body_prefix,
                    bullet_style,
                    title_style,
                    summary,
                );
            }
            _ => {}
        }

        let diff_stats = self.diff.as_ref().map(|payload| match payload {
            ToolDiffPayload::BeforeAfter { old, new, .. } => diff_stats_from_before_after(old, new),
            ToolDiffPayload::Unified { diff, .. } => diff_stats_from_unified(diff),
        });

        let verb = match kind {
            KnownToolKind::Edit | KnownToolKind::Write if is_err => "Failed".to_string(),
            KnownToolKind::Write if !running => {
                let is_added_diff = matches!(
                    &self.diff,
                    Some(ToolDiffPayload::Unified { diff, .. }) if diff.starts_with("@@ -0,0 +")
                );
                match diff_stats {
                    Some(s)
                        if is_added_diff
                            || (s.added > 0
                                && s.removed == 0
                                && self.output_preview.contains("Successfully wrote")) =>
                    {
                        "Added".to_string()
                    }
                    Some(s) if s.added > 0 || s.removed > 0 => "Edited".to_string(),
                    _ => "Wrote".to_string(),
                }
            }
            _ => kind.verb(running, &self.tool_name),
        };

        let mut header_spans: Vec<StyledSpan> = Vec::new();
        if !header_prefix.is_empty() {
            header_spans.push(StyledSpan::new(header_prefix, dim));
        }
        header_spans.push(StyledSpan::new("• ", bullet_style));
        let has_explicit_summary = explicit_summary.is_some();
        if let Some(clean_ts) = explicit_summary {
            header_spans.push(StyledSpan::new(clean_ts.clone(), theme.fg(ThemeToken::MdHeading).bold()));
            if let Some(summary) = self.args_summary.as_deref().filter(|s| !s.trim().is_empty()) {
                let clean = sanitize_untrusted(summary.trim(), SanitizeMode::SingleLine);
                if clean != clean_ts {
                    header_spans.push(StyledSpan::new(format!(" ({clean})"), dim));
                }
            }
        } else {
            header_spans.push(StyledSpan::new(verb, title_style));
            if let Some(summary) = self.args_summary.as_deref().filter(|s| !s.trim().is_empty()) {
                let clean = sanitize_untrusted(summary.trim(), SanitizeMode::SingleLine);
                header_spans.push(StyledSpan::new(format!(" {clean}"), theme.fg(ThemeToken::ToolTitle)));
            }
        }

        if !is_err
            && let Some(stats) = diff_stats
        {
            if kind == KnownToolKind::Edit {
                header_spans.push(StyledSpan::new(" (", dim));
                header_spans.push(StyledSpan::new(format!("+{}", stats.added), theme.fg(ThemeToken::ToolDiffAdded)));
                header_spans.push(StyledSpan::new(" ", dim));
                header_spans.push(StyledSpan::new(format!("-{}", stats.removed), theme.fg(ThemeToken::ToolDiffRemoved)));
                header_spans.push(StyledSpan::new(")", dim));
            } else if kind == KnownToolKind::Write && !running {
                if stats.added == 0 && stats.removed == 0 {
                    header_spans.push(StyledSpan::new(" (unchanged)", muted));
                } else {
                    header_spans.push(StyledSpan::new(format!(" +{}", stats.added), theme.fg(ThemeToken::ToolDiffAdded)));
                    header_spans.push(StyledSpan::new(format!(" -{}", stats.removed), theme.fg(ThemeToken::ToolDiffRemoved)));
                }
            }
        }

        let mut meta = Vec::new();
        if let ToolCardStatus::Failed { exit_code: Some(code), .. } = self.status {
            meta.push(format!("exit {code}"));
        }
        if kind == KnownToolKind::Generic
            && let Some(ms) = self.status.duration_ms()
            && ms >= 100
        {
            meta.push(format_duration_ms(ms));
        }
        if !meta.is_empty() {
            header_spans.push(StyledSpan::new(format!(" · {}", meta.join(" · ")), dim));
        }

        let decor_count = usize::from(!header_prefix.is_empty()) + 1;
        let mut rows = if has_explicit_summary {
            wrapped_header_rows(header_spans, decor_count, body_prefix, dim, width)
        } else {
            vec![header_row_with_decor(header_spans, decor_count, width)]
        };

        if let Some(diff_payload) = &self.diff {
            self.append_diff_rows(ctx, diff_payload, body_prefix, expanded, &mut rows);
            return rows;
        }

        let prefix_w = display_width(body_prefix);
        let clean_body = sanitize_untrusted(&self.output_preview, SanitizeMode::Multiline);
        let all_lines: Vec<&str> = clean_body.lines().collect();
        if all_lines.is_empty() {
            if is_err {
                rows.push(rail_notice_row(
                    body_prefix,
                    "  └ ",
                    "failed",
                    width,
                    dim,
                    theme.fg(ThemeToken::Error),
                ));
            }
            return rows;
        }

        let cap = if kind == KnownToolKind::Generic {
            if expanded { GENERIC_FALLBACK_MAX_LINES } else { COLLAPSED_PREVIEW_LINES }
        } else if expanded {
            EXPANDED_MAX_LINES
        } else {
            COLLAPSED_PREVIEW_LINES
        };
        let (shown_slice, hidden_count) = if all_lines.len() > cap {
            (&all_lines[..cap], all_lines.len() - cap)
        } else {
            (&all_lines[..], 0)
        };
        let out_style = if is_err {
            theme.fg(ThemeToken::Error)
        } else {
            theme.fg(ThemeToken::ToolOutput)
        };
        let use_highlight = matches!(kind, KnownToolKind::Read | KnownToolKind::Write)
            && self.language.is_some()
            && !is_err;
        let wrap_w = width.max(prefix_w + 5);
        let rail_prefix = vec![(StyledSpan::new(format!("{body_prefix}  │ "), dim), CopySpanKind::Decoration)];
        let opts = WrapOptions {
            first_prefix: rail_prefix.clone(),
            continuation_prefix: rail_prefix,
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: use_highlight || matches!(kind, KnownToolKind::Read),
        };

        if use_highlight && let Some(lang) = self.language.as_deref() {
            append_wrapped_highlighted_lines(shown_slice, lang, theme, out_style, wrap_w, &opts, &mut rows);
        } else {
            append_wrapped_plain_lines(shown_slice, out_style, wrap_w, &opts, &mut rows);
        }

        let extra_truncated = self.total_lines.map_or(0, |t| t.saturating_sub(all_lines.len()));
        let remaining = hidden_count + extra_truncated;
        if remaining > 0 || self.truncated {
            let hint = if remaining > 0 {
                format!("… +{remaining} lines (Ctrl+O to expand)")
            } else {
                "… output truncated (Ctrl+O to expand)".to_string()
            };
            rows.push(rail_notice_row(body_prefix, "  └ ", hint, width, dim, muted));
        }

        rows
    }

    fn append_diff_rows(
        &self,
        ctx: &CardRenderCtx<'_>,
        diff_payload: &ToolDiffPayload,
        body_prefix: &str,
        expanded: bool,
        rows: &mut Vec<StyledRow>,
    ) {
        let dim = ctx.theme.fg(ThemeToken::Dim);
        let prefix_w = display_width(body_prefix);
        let inner_w = ctx.width.saturating_sub(prefix_w).max(1);
        let diff_opts = DiffRenderOptions {
            width: inner_w,
            mode: DiffMode::Unified,
            context_lines: 2,
            language: match diff_payload {
                ToolDiffPayload::BeforeAfter { language, .. }
                | ToolDiffPayload::Unified { language, .. } => {
                    language.clone().or_else(|| self.language.clone())
                }
            },
            color_cap: ctx.color_cap,
            show_backgrounds: ctx.color_cap != ColorCapability::Ansi16
                && ctx.color_cap != ColorCapability::Mono,
            codex_style: true,
        };
        let max_lines = if expanded { EXPANDED_MAX_LINES } else { COLLAPSED_PREVIEW_LINES };
        let (diff_rows, has_more) = match diff_payload {
            ToolDiffPayload::BeforeAfter { old, new, .. } => {
                render_codex_before_after_window(old, new, &diff_opts, ctx.theme, expanded, max_lines)
            }
            ToolDiffPayload::Unified { diff, .. } => {
                render_codex_unified_window(diff, &diff_opts, ctx.theme, expanded, max_lines)
            }
        };
        for mut r in diff_rows {
            if !body_prefix.is_empty() {
                r.prepend(&[(StyledSpan::new(body_prefix, dim), CopySpanKind::Decoration)]);
            }
            rows.push(r);
        }
        if has_more && !expanded {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    truncate_to_width(&format!("{body_prefix}  … (click to expand)"), ctx.width, "…"),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
        }
    }

    fn render_codemode_card(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        expanded: bool,
    ) -> Vec<StyledRow> {
        let width = ctx.width;
        let theme = ctx.theme;
        let dim = theme.fg(ThemeToken::Dim);
        let orange = Style::new().fg(CODEMODE_ORANGE.downgrade(ctx.color_cap));
        let mut header_spans: Vec<StyledSpan> = Vec::new();
        if !header_prefix.is_empty() {
            header_spans.push(StyledSpan::new(header_prefix, dim));
        }
        header_spans.push(StyledSpan::new("codemode", orange.bold()));
        let mut rows = if let Some(clean_ts) = self.clean_tool_summary() {
            let decor_n = usize::from(!header_prefix.is_empty()) + 2;
            header_spans.push(StyledSpan::new("  ", dim));
            header_spans.push(StyledSpan::new(clean_ts, theme.fg(ThemeToken::MdHeading).bold()));
            wrapped_header_rows(header_spans, decor_n, body_prefix, dim, width)
        } else {
            vec![StyledRow::decoration(
                clip_styled_spans(&header_spans, width),
                RowBreakKind::HardNewline,
            )]
        };

        let generating = matches!(self.status, ToolCardStatus::Pending);
        if (generating || expanded)
            && let Some(raw_script) = self.codemode_script.as_deref().filter(|s| !s.is_empty())
        {
            let clean = sanitize_untrusted(raw_script, SanitizeMode::Multiline);
            let lines: Vec<&str> = clean.lines().collect();
            let prefix_w = display_width(body_prefix);
            let cm_prefix = vec![(StyledSpan::new(format!("{body_prefix}│ "), orange), CopySpanKind::Decoration)];
            let opts = WrapOptions {
                first_prefix: cm_prefix.clone(),
                continuation_prefix: cm_prefix,
                final_break: RowBreakKind::HardNewline,
                preserve_whitespace: true,
            };
            let wrap_w = width.max(prefix_w + 4);
            if generating && !expanded {
                let start = lines.len().saturating_sub(CODEMODE_SCRIPT_PREVIEW_ROWS);
                append_wrapped_plain_lines(&lines[start..], theme.fg(ThemeToken::Muted), wrap_w, &opts, &mut rows);
            } else {
                let slice = &lines[..lines.len().min(EXPANDED_MAX_LINES)];
                append_wrapped_highlighted_lines(
                    slice,
                    "js",
                    theme,
                    theme.fg(ThemeToken::ToolOutput),
                    wrap_w,
                    &opts,
                    &mut rows,
                );
            }
        }
        if generating {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    truncate_to_width(
                        &format!("{body_prefix}• Receiving script from model (not running)"),
                        width,
                        "…",
                    ),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
        }
        rows
    }

    fn render_live_write_card(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        expanded: bool,
    ) -> Vec<StyledRow> {
        let width = ctx.width;
        let theme = ctx.theme;
        let dim = theme.fg(ThemeToken::Dim);
        let title_style = theme.fg(ThemeToken::ToolTitle).bold();
        let path_text = self
            .args_summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| sanitize_untrusted(s.trim(), SanitizeMode::SingleLine).into_owned());
        let mut rows = if let Some(clean_ts) = self.clean_tool_summary() {
            self.render_summary_header_rows(ctx, header_prefix, body_prefix, dim, clean_ts, true)
        } else {
            let mut header = Vec::new();
            if !header_prefix.is_empty() {
                header.push(StyledSpan::new(header_prefix, dim));
            }
            header.push(StyledSpan::new("• ", dim));
            header.push(StyledSpan::new("Writing ", title_style));
            match path_text {
                Some(p) => header.push(StyledSpan::new(p, theme.fg(ThemeToken::ToolTitle))),
                None => header.push(StyledSpan::new("(path pending…)", dim)),
            }
            vec![StyledRow::decoration(
                clip_styled_spans(&header, width),
                RowBreakKind::HardNewline,
            )]
        };

        let stage_msg = match self.status {
            ToolCardStatus::Pending if self.output_preview.is_empty() => "Receiving arguments…",
            ToolCardStatus::Pending => "Receiving content · preview, not yet committed",
            _ => "Writing file…",
        };
        let gutter = format!("{body_prefix}  │ ");
        rows.push(StyledRow::decoration(
            vec![StyledSpan::new(
                truncate_to_width(&format!("{gutter}{stage_msg}"), width, "…"),
                dim,
            )],
            RowBreakKind::HardNewline,
        ));

        let clean = sanitize_untrusted(&self.output_preview, SanitizeMode::Multiline);
        let all_lines: Vec<&str> = clean.lines().collect();
        if all_lines.is_empty() {
            return rows;
        }
        let budget = if expanded {
            EXPANDED_MAX_LINES
        } else {
            WRITE_PREVIEW_DEFAULT_ROWS.saturating_sub(1).max(1)
        };
        let start_idx = all_lines.len().saturating_sub(budget);
        let num_w = all_lines.len().to_string().len().max(1);
        let out_style = theme.fg(ThemeToken::ToolOutput);
        let gutter_style = theme.fg(ThemeToken::ToolTitle);
        for (i, line) in all_lines[start_idx..].iter().enumerate() {
            let ln = start_idx + i + 1;
            let first_pref = format!("{gutter}{ln:>num_w$} ");
            let cont_pref = format!("{gutter}{:>num_w$} ", "");
            let opts = WrapOptions {
                first_prefix: vec![(StyledSpan::new(first_pref, gutter_style), CopySpanKind::Decoration)],
                continuation_prefix: vec![(StyledSpan::new(cont_pref, gutter_style), CopySpanKind::Decoration)],
                final_break: RowBreakKind::HardNewline,
                preserve_whitespace: true,
            };
            rows.extend(wrap_spans(&[WrapInputSpan::content(*line, out_style)], width.max(8), &opts));
        }
        if start_idx > 0 && !expanded {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    truncate_to_width(
                        &format!("{gutter}… earlier output ({start_idx} lines elided)"),
                        width,
                        "…",
                    ),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
        }
        rows
    }

    fn render_shell_card(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        expanded: bool,
        running: bool,
        is_err: bool,
    ) -> Vec<StyledRow> {
        let width = ctx.width;
        let theme = ctx.theme;
        let dim = theme.fg(ThemeToken::Dim);
        let bullet_style = if self.background && !is_err && !running {
            dim
        } else {
            self.status.bullet_style(theme)
        };
        let decor_n = usize::from(!header_prefix.is_empty()) + 1;

        let summary_raw = self.args_summary.as_deref().unwrap_or("").trim();
        let is_bg_session_op = self.tool_name.eq_ignore_ascii_case("write_stdin")
            || (self.kind() == KnownToolKind::Bash
                && summary_raw.starts_with('#')
                && (summary_raw.ends_with("(poll)")
                    || summary_raw.ends_with("(input)")
                    || summary_raw.ends_with("(kill)")));
        if is_bg_session_op {
            let (marker, title, subject) = if let Some(s) = summary_raw.strip_suffix("(kill)") {
                ("• ", if running { "Stopping background shell" } else { "Stopped background shell" }, s.trim())
            } else if let Some(s) = summary_raw.strip_suffix("(input)") {
                ("↳ ", if running { "Interacting with background shell" } else { "Interacted with background shell" }, s.trim())
            } else {
                let s = summary_raw.strip_suffix("(poll)").unwrap_or(summary_raw).trim();
                ("• ", if running { "Waiting for background shell" } else { "Waited for background shell" }, s)
            };
            let mut header_spans: Vec<StyledSpan> = Vec::new();
            if !header_prefix.is_empty() {
                header_spans.push(StyledSpan::new(header_prefix, dim));
            }
            header_spans.push(StyledSpan::new(marker, bullet_style));
            let has_summary = if let Some(clean_ts) = self.clean_tool_summary() {
                header_spans.push(StyledSpan::new(clean_ts, theme.fg(ThemeToken::MdHeading).bold()));
                true
            } else {
                header_spans.push(StyledSpan::new(title, theme.fg(ThemeToken::ToolTitle).bold()));
                false
            };
            if !subject.is_empty() {
                header_spans.push(StyledSpan::new(format!(" {subject}"), theme.fg(ThemeToken::Muted)));
            }
            let mut rows = if has_summary {
                wrapped_header_rows(header_spans, decor_n, body_prefix, dim, width)
            } else {
                vec![header_row_with_decor(header_spans, decor_n, width)]
            };
            let (_, body_out) = split_exec_command_output(&self.output_preview);
            if !body_out.trim().is_empty() {
                let style = if is_err {
                    theme.fg(ThemeToken::Error)
                } else {
                    theme.fg(ThemeToken::ToolOutput).dim()
                };
                append_rail_output_rows(
                    body_out,
                    body_prefix,
                    width,
                    theme,
                    style,
                    if expanded { EXPANDED_MAX_LINES } else { COLLAPSED_PREVIEW_LINES },
                    &mut rows,
                );
            }
            return rows;
        }

        let verb = if is_err { "Failed" } else if running { "Running" } else { "Ran" };
        let (parsed_cmd, stripped_out) = if self.kind() == KnownToolKind::ExecCommand {
            split_exec_command_output(&self.output_preview)
        } else {
            (None, self.output_preview.as_str())
        };
        let raw_cmd = self
            .args_summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(parsed_cmd)
            .unwrap_or("")
            .trim();
        let clean_cmd = sanitize_untrusted(raw_cmd, SanitizeMode::Multiline);
        let cmd_lines: Vec<&str> = clean_cmd.lines().collect();
        let highlighted_cmd = if !cmd_lines.is_empty() {
            highlight_lines_coherent(&cmd_lines, Some("sh"), theme, theme.fg(ThemeToken::Text))
        } else {
            Vec::new()
        };

        let explicit_summary = self.clean_tool_summary();

        let mut header_spans: Vec<StyledSpan> = Vec::new();
        if !header_prefix.is_empty() {
            header_spans.push(StyledSpan::new(header_prefix, dim));
        }
        header_spans.push(StyledSpan::new("• ", bullet_style));
        if let Some(summary_text) = &explicit_summary {
            header_spans.push(StyledSpan::new(
                summary_text.clone(),
                theme.fg(ThemeToken::MdHeading).bold(),
            ));
        } else {
            header_spans.push(StyledSpan::new(verb, theme.fg(ThemeToken::ToolTitle).bold()));
            if let Some(first_spans) = highlighted_cmd.first() {
                header_spans.push(StyledSpan::new(" ", theme.fg(ThemeToken::Text)));
                header_spans.extend(first_spans.iter().cloned());
            }
        }
        if let ToolCardStatus::Failed { exit_code: Some(code), .. } = self.status {
            header_spans.push(StyledSpan::new(format!(" · exit {code}"), dim));
        }
        let mut rows = if explicit_summary.is_some() {
            wrapped_header_rows(header_spans, decor_n, body_prefix, dim, width)
        } else {
            vec![header_row_with_decor(header_spans, decor_n, width)]
        };

        let (skip_cmd, cont_cap) = if explicit_summary.is_some() {
            (0usize, if expanded { cmd_lines.len() } else { 3 })
        } else {
            (1usize, if expanded { cmd_lines.len() } else { 2 })
        };
        let cont_prefix = format!("{body_prefix}  │ ");
        for spans in highlighted_cmd.iter().skip(skip_cmd).take(cont_cap) {
            let mut parts = vec![(StyledSpan::new(cont_prefix.clone(), dim), CopySpanKind::Decoration)];
            for sp in spans {
                parts.push((sp.clone(), CopySpanKind::Literal(sp.text.clone())));
            }
            rows.push(build_mixed_row(parts, width, RowBreakKind::HardNewline));
        }
        if !expanded && highlighted_cmd.len() > skip_cmd + cont_cap {
            let hidden = highlighted_cmd.len() - (skip_cmd + cont_cap);
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    truncate_to_width(
                        &format!("{cont_prefix}… +{hidden} more command line{}", if hidden == 1 { "" } else { "s" }),
                        width,
                        "…",
                    ),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
        }

        if stripped_out.trim().is_empty() {
            if is_err {
                rows.push(rail_notice_row(
                    body_prefix,
                    "  └ ",
                    "Tool failed (no text output)",
                    width,
                    dim,
                    theme.fg(ThemeToken::Error),
                ));
            } else if !running && !self.history_missing_result {
                rows.push(rail_notice_row(body_prefix, "  └ ", "(no output)", width, dim, dim));
            }
            return rows;
        }

        let base_out = if is_err {
            theme.fg(ThemeToken::Error)
        } else {
            theme.fg(ThemeToken::ToolOutput).dim()
        };
        let first_pref = format!("{body_prefix}  └ ");
        let next_pref = format!("{body_prefix}    ");
        let wrap_w = width.max(display_width(&first_pref) + 4);
        let cont_pfx = vec![(StyledSpan::new(next_pref.clone(), dim), CopySpanKind::Decoration)];

        let mut physical: Vec<StyledRow> = Vec::new();
        for (line_idx, raw_line) in stripped_out.lines().enumerate() {
            let parsed = parse_safe_sgr_spans(raw_line, base_out, ctx.color_cap);
            let inputs: Vec<WrapInputSpan> = parsed
                .into_iter()
                .map(|s| WrapInputSpan::content(s.text, s.style))
                .collect();
            let pref = if line_idx == 0 { first_pref.clone() } else { next_pref.clone() };
            let opts = WrapOptions {
                first_prefix: vec![(StyledSpan::new(pref, dim), CopySpanKind::Decoration)],
                continuation_prefix: cont_pfx.clone(),
                final_break: RowBreakKind::HardNewline,
                preserve_whitespace: true,
            };
            physical.extend(wrap_spans(&inputs, wrap_w, &opts));
            if expanded && physical.len() >= EXPANDED_MAX_LINES {
                break;
            }
        }

        if expanded {
            physical.truncate(EXPANDED_MAX_LINES);
            rows.extend(physical);
            return rows;
        }

        let budget = COLLAPSED_PREVIEW_LINES;
        if physical.len() <= budget {
            rows.extend(physical);
        } else if running {
            let omitted = physical.len() - budget;
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    truncate_to_width(&format!("{first_pref}… +{omitted} earlier lines"), width, "…"),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
            rows.extend(physical.drain(physical.len() - budget..));
        } else {
            let head_n = (budget.saturating_sub(1)) / 2;
            let tail_n = budget.saturating_sub(1).saturating_sub(head_n);
            let omitted = physical.len().saturating_sub(head_n + tail_n);
            rows.extend(physical[..head_n].iter().cloned());
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    truncate_to_width(
                        &format!("{next_pref}… +{omitted} lines (Ctrl+O to expand)"),
                        width,
                        "…",
                    ),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
            rows.extend(physical[physical.len() - tail_n..].iter().cloned());
        }
        rows
    }

    fn render_compact_summary_card(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        bullet_style: Style,
        title_style: Style,
        summary: Option<String>,
    ) -> Vec<StyledRow> {
        let width = ctx.width;
        let theme = ctx.theme;
        let dim = theme.fg(ThemeToken::Dim);
        let verb = self.kind().verb(false, &self.tool_name);
        let mut rows = if let Some(clean_ts) = self.clean_tool_summary() {
            self.render_summary_header_rows(ctx, header_prefix, body_prefix, bullet_style, clean_ts, true)
        } else {
            let mut header_spans: Vec<StyledSpan> = Vec::new();
            if !header_prefix.is_empty() {
                header_spans.push(StyledSpan::new(header_prefix, dim));
            }
            header_spans.push(StyledSpan::new("• ", bullet_style));
            header_spans.push(StyledSpan::new(verb, title_style));
            if let Some(args) = self.args_summary.as_deref().filter(|s| !s.trim().is_empty()) {
                let clean = sanitize_untrusted(args.trim(), SanitizeMode::SingleLine);
                header_spans.push(StyledSpan::new(format!(" {clean}"), theme.fg(ThemeToken::ToolTitle)));
            }
            vec![StyledRow::decoration(
                clip_styled_spans(&header_spans, width),
                RowBreakKind::HardNewline,
            )]
        };
        if let Some(line) = summary.filter(|s| !s.trim().is_empty()) {
            rows.push(rail_notice_row(
                body_prefix,
                "  └ ",
                line,
                width,
                dim,
                theme.fg(ThemeToken::Muted),
            ));
        }
        rows
    }

    fn render_subagent_card(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        expanded: bool,
        running: bool,
        is_err: bool,
    ) -> Vec<StyledRow> {
        let width = ctx.width;
        let theme = ctx.theme;
        let dim = theme.fg(ThemeToken::Dim);
        let bullet_style = if self.background && !is_err && !running {
            dim
        } else {
            self.status.bullet_style(theme)
        };
        let (active, complete) = subagent_tool_titles(&self.tool_name);
        let title_text = if is_err {
            format!("{active} failed")
        } else if running {
            active.to_string()
        } else {
            complete.to_string()
        };
        let title_style = if is_err {
            theme.fg(ThemeToken::Error).bold()
        } else {
            theme.fg(ThemeToken::ToolTitle).bold()
        };
        let mut rows = if let Some(clean_ts) = self.clean_tool_summary() {
            self.render_summary_header_rows(ctx, header_prefix, body_prefix, bullet_style, clean_ts, true)
        } else {
            let mut header_spans: Vec<StyledSpan> = Vec::new();
            if !header_prefix.is_empty() {
                header_spans.push(StyledSpan::new(header_prefix, dim));
            }
            header_spans.push(StyledSpan::new("• ", bullet_style));
            header_spans.push(StyledSpan::new(title_text, title_style));
            if let Some(target) = self.args_summary.as_deref().filter(|s| !s.trim().is_empty()) {
                let clean = sanitize_untrusted(target.trim(), SanitizeMode::SingleLine);
                header_spans.push(StyledSpan::new(format!(" {clean}"), theme.fg(ThemeToken::Accent)));
            }
            vec![StyledRow::decoration(
                clip_styled_spans(&header_spans, width),
                RowBreakKind::HardNewline,
            )]
        };
        if running || self.output_preview.trim().is_empty() {
            return rows;
        }
        if is_err || expanded {
            let style = if is_err {
                theme.fg(ThemeToken::Error)
            } else {
                theme.fg(ThemeToken::ToolOutput).dim()
            };
            append_rail_output_rows(
                &self.output_preview,
                body_prefix,
                width,
                theme,
                style,
                if expanded { EXPANDED_MAX_LINES } else { COLLAPSED_PREVIEW_LINES },
                &mut rows,
            );
            return rows;
        }
        if let Some((summary_line, warning_line)) = summarize_subagent_json(&self.tool_name, &self.output_preview) {
            let has_summary = !summary_line.is_empty();
            if has_summary {
                rows.push(rail_notice_row(
                    body_prefix,
                    "  └ ",
                    summary_line,
                    width,
                    dim,
                    theme.fg(ThemeToken::Muted),
                ));
            }
            if let Some(warn) = warning_line {
                let conn = if has_summary { "    " } else { "  └ " };
                rows.push(rail_notice_row(
                    body_prefix,
                    conn,
                    warn,
                    width,
                    dim,
                    theme.fg(ThemeToken::Warning),
                ));
            }
        } else {
            append_rail_output_rows(
                &self.output_preview,
                body_prefix,
                width,
                theme,
                theme.fg(ThemeToken::ToolOutput).dim(),
                COLLAPSED_PREVIEW_LINES,
                &mut rows,
            );
        }
        rows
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
