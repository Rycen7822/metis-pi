use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use metis_tui_render::{
    CellBuffer, Color, ColorCapability, CopySpanKind, DiffMode, DiffRenderOptions, MarkdownOptions,
    Modifiers, NoopMarkdownHooks, Rect, RowBreakKind, SanitizeMode, Style, StyledRow, StyledSpan,
    Theme, ThemeToken, WrapInputSpan, WrapOptions, clip_styled_spans, diff_stats_from_before_after,
    diff_stats_from_unified, display_width, highlight_lines_coherent, parse_ansi_lines,
    render_codex_before_after_window, render_codex_unified_window, render_markdown,
    sanitize_untrusted, truncate_to_width, wrap_spans,
};

use crate::input::KeyEvent;
use crate::ui::{format_duration_ms, paint_rows_clamped};

pub const COLLAPSED_PREVIEW_LINES: usize = 5;
pub const GENERIC_FALLBACK_MAX_LINES: usize = 40;
pub const EXPANDED_MAX_LINES: usize = 200;
pub const THINKING_PEEK_LINES: usize = 6;
pub const WRITE_PREVIEW_DEFAULT_ROWS: usize = 8;
pub const BASH_USER_PREVIEW_LINES: usize = 20;
pub const CODEMODE_SCRIPT_PREVIEW_ROWS: usize = 12;
pub const CODEMODE_NESTED_CAP: usize = 8;

const CODEX_CYAN: Color = Color::Rgb(58, 150, 221);
const CODEMODE_ORANGE: Color = Color::Rgb(217, 119, 6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingRenderOptions {
    pub peek_lines: usize,
    pub show_rail: bool,
    pub is_streaming: bool,
    pub peek_scroll_top: Option<usize>,
    pub color_cap: ColorCapability,
}

impl Default for ThinkingRenderOptions {
    fn default() -> Self {
        Self {
            peek_lines: THINKING_PEEK_LINES,
            show_rail: true,
            is_streaming: false,
            peek_scroll_top: None,
            color_cap: ColorCapability::TrueColor,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplorationMember {
    pub tool_call_id: String,
    pub tool_name: String,
    pub args_summary: Option<String>,
    pub status: ToolCardStatus,
    pub output_preview: String,
    pub image_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplorationGroupCard {
    pub members: Vec<ExplorationMember>,
}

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
    if trimmed.is_empty() || trimmed.contains('\n') {
        return false;
    }
    trimmed.split("&&").all(is_readonly_bash_segment)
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
        if width == 0 || self.members.is_empty() {
            return Vec::new();
        }
        let dim = theme.fg(ThemeToken::Dim);
        let cyan = Style::new().fg(CODEX_CYAN.downgrade(color_cap));
        let any_err = self.members.iter().any(|m| m.status.is_error());
        let any_running = self
            .members
            .iter()
            .any(|m| matches!(m.status, ToolCardStatus::Pending | ToolCardStatus::Running));
        let bullet_tok = if any_err {
            ThemeToken::Error
        } else if any_running {
            ThemeToken::Dim
        } else {
            ThemeToken::Success
        };
        let title = if any_err {
            "Exploration failed"
        } else if any_running {
            "Exploring"
        } else {
            "Explored"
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

        let mut total_images = 0usize;
        for (idx, member) in self.members.iter().enumerate() {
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

            let show_body = (member.status.is_error() || global_expanded) && !member.output_preview.trim().is_empty();
            if show_body {
                let clean = sanitize_untrusted(&member.output_preview, SanitizeMode::Multiline);
                let out_style = if member.status.is_error() {
                    theme.fg(ThemeToken::Error)
                } else {
                    theme.fg(ThemeToken::ToolOutput)
                };
                let cap = if global_expanded { EXPANDED_MAX_LINES } else { COLLAPSED_PREVIEW_LINES };
                let lines: Vec<&str> = clean.lines().collect();
                let prefix = vec![(StyledSpan::new("      ", dim), CopySpanKind::Decoration)];
                let opts = WrapOptions {
                    first_prefix: prefix.clone(),
                    continuation_prefix: prefix,
                    final_break: RowBreakKind::HardNewline,
                    preserve_whitespace: true,
                };
                let mut single = [WrapInputSpan::content("", out_style)];
                for line in lines.iter().take(cap) {
                    single[0].span.text.clear();
                    single[0].span.text.push_str(line);
                    rows.extend(wrap_spans(&single, width.max(8), &opts));
                }
            }
        }

        if total_images > 0 && !any_running {
            let label = format!("    {total_images} image{}", if total_images == 1 { "" } else { "s" });
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(truncate_to_width(&label, width, "…"), dim)],
                RowBreakKind::HardNewline,
            ));
        }

        rows
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCardStatus {
    Pending,
    Running,
    Succeeded { duration_ms: Option<u64> },
    Failed { duration_ms: Option<u64>, exit_code: Option<i32> },
}

impl ToolCardStatus {
    pub fn is_error(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    pub fn duration_ms(&self) -> Option<u64> {
        match self {
            Self::Succeeded { duration_ms } | Self::Failed { duration_ms, .. } => *duration_ms,
            Self::Pending | Self::Running => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolDiffPayload {
    BeforeAfter {
        old: String,
        new: String,
        language: Option<String>,
    },
    Unified {
        diff: String,
        language: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KnownToolKind {
    Read,
    Edit,
    Write,
    Bash,
    Find,
    Grep,
    Ls,
    Codemode,
    ToolSearch,
    ExecCommand,
    NeuralSearch,
    SessionRecall,
    WebAccess,
    Condense,
    Subagents,
    Generic,
}

impl KnownToolKind {
    pub fn classify(tool_name: &str) -> Self {
        let name = tool_name.trim();
        if name.eq_ignore_ascii_case("read") {
            Self::Read
        } else if name.eq_ignore_ascii_case("edit") || name.eq_ignore_ascii_case("apply_patch") {
            Self::Edit
        } else if name.eq_ignore_ascii_case("write") {
            Self::Write
        } else if name.eq_ignore_ascii_case("bash") || name.eq_ignore_ascii_case("powershell") {
            Self::Bash
        } else if name.eq_ignore_ascii_case("find") || name.eq_ignore_ascii_case("fffind") {
            Self::Find
        } else if name.eq_ignore_ascii_case("grep") || name.eq_ignore_ascii_case("ffgrep") {
            Self::Grep
        } else if name.eq_ignore_ascii_case("ls") {
            Self::Ls
        } else if name.eq_ignore_ascii_case("codemode") {
            Self::Codemode
        } else if name.eq_ignore_ascii_case("tool_search") || name.eq_ignore_ascii_case("tool-search") {
            Self::ToolSearch
        } else if name.eq_ignore_ascii_case("exec_command")
            || name.eq_ignore_ascii_case("exec-command")
            || name.eq_ignore_ascii_case("write_stdin")
        {
            Self::ExecCommand
        } else if name.eq_ignore_ascii_case("neural-search")
            || name.eq_ignore_ascii_case("neural_search")
        {
            Self::NeuralSearch
        } else if name.eq_ignore_ascii_case("session_recall")
            || name.eq_ignore_ascii_case("session-recall")
            || name.eq_ignore_ascii_case("session_search")
            || name.eq_ignore_ascii_case("session_query")
        {
            Self::SessionRecall
        } else if name.eq_ignore_ascii_case("web-access")
            || name.eq_ignore_ascii_case("web_access")
            || name.eq_ignore_ascii_case("web_search")
            || name.eq_ignore_ascii_case("fetch_content")
            || name.eq_ignore_ascii_case("get_search_content")
            || name.eq_ignore_ascii_case("source_check")
        {
            Self::WebAccess
        } else if name.eq_ignore_ascii_case("condense") || name.eq_ignore_ascii_case("context_prune") {
            Self::Condense
        } else if name.eq_ignore_ascii_case("subagents")
            || name.eq_ignore_ascii_case("subagent")
            || is_subagent_tool_name(name)
        {
            Self::Subagents
        } else {
            Self::Generic
        }
    }

    pub fn verb(self, running: bool, raw_name: &str) -> String {
        match self {
            Self::Read => if running { "Reading" } else { "Read" }.to_string(),
            Self::Edit => if running { "Editing" } else { "Edited" }.to_string(),
            Self::Write => if running { "Writing" } else { "Wrote" }.to_string(),
            Self::Bash => if running { "Running" } else { "Ran" }.to_string(),
            Self::Find => if running { "Finding" } else { "Found" }.to_string(),
            Self::Grep => if running { "Searching" } else { "Searched" }.to_string(),
            Self::Ls => if running { "Listing" } else { "Listed" }.to_string(),
            Self::Codemode => if running { "Running codemode" } else { "Codemode" }.to_string(),
            Self::ToolSearch => if running { "Searching tools" } else { "Tool search" }.to_string(),
            Self::ExecCommand => if running { "Executing" } else { "Executed" }.to_string(),
            Self::NeuralSearch => if running { "Searching (neural)" } else { "Neural search" }.to_string(),
            Self::SessionRecall => if running { "Recalling session" } else { "Recalled" }.to_string(),
            Self::WebAccess => if running { "Fetching web" } else { "Web" }.to_string(),
            Self::Condense => if running { "Condensing" } else { "Condensed" }.to_string(),
            Self::Subagents => "Subagents".to_string(),
            Self::Generic => {
                let clean = sanitize_untrusted(raw_name, SanitizeMode::SingleLine);
                if let Some(rest) = clean.strip_prefix("mcp__")
                    && let Some((server, tool)) = rest.split_once("__")
                    && !server.is_empty()
                    && !tool.is_empty()
                {
                    return format!("{server}/{tool}");
                }
                if clean.is_empty() { "Tool".to_string() } else { clean.into_owned() }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactToolCard {
    pub tool_call_id: String,
    pub parent_tool_call_id: Option<String>,
    pub tool_name: String,
    pub args_summary: Option<String>,
    pub codemode_script: Option<String>,
    pub status: ToolCardStatus,
    pub output_preview: String,
    pub diff: Option<ToolDiffPayload>,
    pub language: Option<String>,
    pub truncated: bool,
    pub total_lines: Option<usize>,
    pub expanded_override: Option<bool>,
    pub history_missing_result: bool,
    pub custom_rendered_lines: Option<Vec<String>>,
}

impl CompactToolCard {
    pub fn new(tool_call_id: impl Into<String>, tool_name: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            parent_tool_call_id: None,
            tool_name: tool_name.into(),
            args_summary: None,
            codemode_script: None,
            status: ToolCardStatus::Running,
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

    fn render_rows_prefixed(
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
        if let Some(custom_lines) = self.custom_rendered_lines.as_deref()
            && !custom_lines.is_empty()
        {
            let prefix_w = display_width(body_prefix).max(display_width(header_prefix));
            let inner_w = width.saturating_sub(prefix_w).max(1);
            let mut rows = parse_ansi_lines(custom_lines, inner_w, theme.fg(ThemeToken::Text), true);
            if !header_prefix.is_empty() || !body_prefix.is_empty() {
                let dim = theme.fg(ThemeToken::Dim);
                for (idx, row) in rows.iter_mut().enumerate() {
                    let pfx = if idx == 0 { header_prefix } else { body_prefix };
                    if !pfx.is_empty() {
                        row.prepend(&[(StyledSpan::new(pfx, dim), CopySpanKind::Decoration)]);
                    }
                }
            }
            return rows;
        }
        let kind = self.kind();
        let expanded = self.is_expanded(ctx.global_expanded);
        let running = matches!(self.status, ToolCardStatus::Pending | ToolCardStatus::Running);
        let is_err = self.status.is_error();

        let dim = theme.fg(ThemeToken::Dim);
        let muted = theme.fg(ThemeToken::Muted);
        let title_style = theme.fg(ThemeToken::ToolTitle).bold();
        let bullet_style = match self.status {
            ToolCardStatus::Pending | ToolCardStatus::Running => dim,
            ToolCardStatus::Succeeded { .. } => theme.fg(ThemeToken::Success),
            ToolCardStatus::Failed { .. } => theme.fg(ThemeToken::Error),
        };
        let bullet = "•";

        if kind == KnownToolKind::Bash || kind == KnownToolKind::ExecCommand {
            return self.render_shell_card(ctx, header_prefix, body_prefix, expanded, running, is_err);
        }
        if kind == KnownToolKind::Write && running {
            return self.render_live_write_card(ctx, header_prefix, body_prefix, expanded);
        }
        if kind == KnownToolKind::Codemode {
            return self.render_codemode_card(ctx, header_prefix, body_prefix, expanded);
        }
        if kind == KnownToolKind::Subagents {
            return self.render_subagent_card(ctx, header_prefix, body_prefix, expanded, running, is_err);
        }
        if kind == KnownToolKind::ToolSearch && !expanded && !is_err && !running {
            return self.render_compact_summary_card(
                ctx,
                header_prefix,
                body_prefix,
                bullet_style,
                title_style,
                summarize_tool_search_json(&self.output_preview),
            );
        }
        if kind == KnownToolKind::SessionRecall && !expanded && !is_err && !running {
            return self.render_compact_summary_card(
                ctx,
                header_prefix,
                body_prefix,
                bullet_style,
                title_style,
                summarize_session_recall(&self.output_preview),
            );
        }
        if kind == KnownToolKind::WebAccess && !expanded && !is_err && !running {
            return self.render_compact_summary_card(
                ctx,
                header_prefix,
                body_prefix,
                bullet_style,
                title_style,
                summarize_web_access(&self.output_preview),
            );
        }

        let diff_stats = self.diff.as_ref().map(|payload| match payload {
            ToolDiffPayload::BeforeAfter { old, new, .. } => diff_stats_from_before_after(old, new),
            ToolDiffPayload::Unified { diff, .. } => diff_stats_from_unified(diff),
        });

        let verb = match kind {
            KnownToolKind::Edit if is_err => "Failed".to_string(),
            KnownToolKind::Write if is_err => "Failed".to_string(),
            KnownToolKind::Write if !running => {
                let is_added_diff = matches!(
                    &self.diff,
                    Some(ToolDiffPayload::Unified { diff, .. }) if diff.starts_with("@@ -0,0 +")
                );
                match diff_stats {
                    Some(s) if is_added_diff || (s.added > 0 && s.removed == 0 && self.output_preview.contains("Successfully wrote")) => {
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
        header_spans.push(StyledSpan::new(format!("{bullet} "), bullet_style));
        header_spans.push(StyledSpan::new(verb, title_style));

        if let Some(summary) = self.args_summary.as_deref().filter(|s| !s.trim().is_empty()) {
            let clean = sanitize_untrusted(summary.trim(), SanitizeMode::SingleLine);
            header_spans.push(StyledSpan::new(format!(" {clean}"), theme.fg(ThemeToken::ToolTitle)));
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
        let header_parts: Vec<(StyledSpan, CopySpanKind)> = header_spans
            .into_iter()
            .enumerate()
            .map(|(i, span)| {
                let kind = if i < decor_count {
                    CopySpanKind::Decoration
                } else {
                    CopySpanKind::Literal(span.text.clone())
                };
                (span, kind)
            })
            .collect();
        let mut rows = vec![build_mixed_row(header_parts, width, RowBreakKind::HardNewline)];

        if let Some(diff_payload) = &self.diff {
            let prefix_w = metis_tui_render::display_width(body_prefix);
            let inner_w = width.saturating_sub(prefix_w).max(1);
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
                    render_codex_before_after_window(old, new, &diff_opts, theme, expanded, max_lines)
                }
                ToolDiffPayload::Unified { diff, .. } => {
                    render_codex_unified_window(diff, &diff_opts, theme, expanded, max_lines)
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
                        truncate_to_width(&format!("{body_prefix}  … (click to expand)"), width, "…"),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
            }
            return rows;
        }

        let prefix_w = metis_tui_render::display_width(body_prefix);
        let rail_str = format!("{body_prefix}  │ ");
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
        let rail_prefix = vec![(StyledSpan::new(rail_str, dim), CopySpanKind::Decoration)];
        let preserve_ws = use_highlight || matches!(kind, KnownToolKind::Read);
        let opts = WrapOptions {
            first_prefix: rail_prefix.clone(),
            continuation_prefix: rail_prefix,
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: preserve_ws,
        };

        if use_highlight && let Some(lang) = self.language.as_deref() {
            let highlighted = highlight_lines_coherent(shown_slice, Some(lang), theme, out_style);
            let mut inputs: Vec<WrapInputSpan> = Vec::new();
            for spans in highlighted {
                inputs.clear();
                for s in spans {
                    inputs.push(WrapInputSpan::content(s.text, s.style));
                }
                rows.extend(wrap_spans(&inputs, wrap_w, &opts));
            }
        } else {
            let mut single = [WrapInputSpan::content("", out_style)];
            for line in shown_slice {
                single[0].span.text.clear();
                single[0].span.text.push_str(line);
                rows.extend(wrap_spans(&single, wrap_w, &opts));
            }
        }

        let extra_truncated = self
            .total_lines
            .map_or(0, |t| t.saturating_sub(all_lines.len()));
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
        let mut rows = vec![StyledRow::decoration(
            clip_styled_spans(&header_spans, width),
            RowBreakKind::HardNewline,
        )];

        let generating = matches!(self.status, ToolCardStatus::Pending);
        if (generating || expanded)
            && let Some(raw_script) = self.codemode_script.as_deref().filter(|s| !s.is_empty())
        {
            let clean = sanitize_untrusted(raw_script, SanitizeMode::Multiline);
            let lines: Vec<&str> = clean.lines().collect();
            let prefix_w = metis_tui_render::display_width(body_prefix);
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
                let mut single = [WrapInputSpan::content("", theme.fg(ThemeToken::Muted))];
                for line in &lines[start..] {
                    single[0].span.text.clear();
                    single[0].span.text.push_str(line);
                    rows.extend(wrap_spans(&single, wrap_w, &opts));
                }
            } else {
                let slice = &lines[..lines.len().min(EXPANDED_MAX_LINES)];
                let highlighted = highlight_lines_coherent(slice, Some("js"), theme, theme.fg(ThemeToken::ToolOutput));
                let mut inputs: Vec<WrapInputSpan> = Vec::new();
                for spans in highlighted {
                    inputs.clear();
                    for s in spans {
                        inputs.push(WrapInputSpan::content(s.text, s.style));
                    }
                    rows.extend(wrap_spans(&inputs, wrap_w, &opts));
                }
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
        let mut rows = vec![StyledRow::decoration(
            clip_styled_spans(&header, width),
            RowBreakKind::HardNewline,
        )];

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
        let budget = if expanded { EXPANDED_MAX_LINES } else { WRITE_PREVIEW_DEFAULT_ROWS.saturating_sub(1).max(1) };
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
        let bullet_style = match self.status {
            ToolCardStatus::Pending | ToolCardStatus::Running => dim,
            ToolCardStatus::Succeeded { .. } => theme.fg(ThemeToken::Success),
            ToolCardStatus::Failed { .. } => theme.fg(ThemeToken::Error),
        };
        let verb = if is_err {
            "Failed"
        } else if running {
            "Running"
        } else {
            "Ran"
        };

        let is_write_stdin = self.tool_name.eq_ignore_ascii_case("write_stdin");
        if is_write_stdin {
            let summary_raw = self.args_summary.as_deref().unwrap_or("").trim();
            let interacted = summary_raw.ends_with("(input)");
            let subject = summary_raw.strip_suffix("(input)").unwrap_or(summary_raw).trim();
            let marker = if interacted { "↳ " } else { "• " };
            let title = if interacted {
                "Interacted with background terminal"
            } else {
                "Waited for background terminal"
            };
            let mut header_spans: Vec<StyledSpan> = Vec::new();
            if !header_prefix.is_empty() {
                header_spans.push(StyledSpan::new(header_prefix, dim));
            }
            header_spans.push(StyledSpan::new(marker, bullet_style));
            header_spans.push(StyledSpan::new(title, theme.fg(ThemeToken::ToolTitle).bold()));
            if !subject.is_empty() {
                header_spans.push(StyledSpan::new(format!(" {subject}"), theme.fg(ThemeToken::Muted)));
            }
            let decor_n = usize::from(!header_prefix.is_empty()) + 1;
            let header_parts: Vec<(StyledSpan, CopySpanKind)> = header_spans
                .into_iter()
                .enumerate()
                .map(|(i, span)| {
                    let kind = if i < decor_n {
                        CopySpanKind::Decoration
                    } else {
                        CopySpanKind::Literal(span.text.clone())
                    };
                    (span, kind)
                })
                .collect();
            let mut rows = vec![build_mixed_row(header_parts, width, RowBreakKind::HardNewline)];
            let (_, body_out) = split_exec_command_output(&self.output_preview);
            if !body_out.trim().is_empty() {
                append_codemode_output_rows(
                    body_out,
                    body_prefix,
                    width,
                    theme,
                    if is_err { theme.fg(ThemeToken::Error) } else { theme.fg(ThemeToken::ToolOutput).dim() },
                    if expanded { EXPANDED_MAX_LINES } else { COLLAPSED_PREVIEW_LINES },
                    &mut rows,
                );
            }
            return rows;
        }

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

        let mut header_spans: Vec<StyledSpan> = Vec::new();
        if !header_prefix.is_empty() {
            header_spans.push(StyledSpan::new(header_prefix, dim));
        }
        header_spans.push(StyledSpan::new("• ", bullet_style));
        header_spans.push(StyledSpan::new(verb, theme.fg(ThemeToken::ToolTitle).bold()));
        if let Some(first_spans) = highlighted_cmd.first() {
            header_spans.push(StyledSpan::new(" ", theme.fg(ThemeToken::Text)));
            header_spans.extend(first_spans.iter().cloned());
        }
        if let ToolCardStatus::Failed { exit_code: Some(code), .. } = self.status {
            header_spans.push(StyledSpan::new(format!(" · exit {code}"), dim));
        }
        let decor_n = usize::from(!header_prefix.is_empty()) + 1;
        let header_parts: Vec<(StyledSpan, CopySpanKind)> = header_spans
            .into_iter()
            .enumerate()
            .map(|(i, span)| {
                let kind = if i < decor_n {
                    CopySpanKind::Decoration
                } else {
                    CopySpanKind::Literal(span.text.clone())
                };
                (span, kind)
            })
            .collect();
        let mut rows = vec![build_mixed_row(header_parts, width, RowBreakKind::HardNewline)];

        let cont_cap = if expanded { cmd_lines.len() } else { 2 };
        let cont_prefix = format!("{body_prefix}  │ ");
        for spans in highlighted_cmd.iter().skip(1).take(cont_cap) {
            let mut parts = vec![(StyledSpan::new(cont_prefix.clone(), dim), CopySpanKind::Decoration)];
            for sp in spans {
                parts.push((sp.clone(), CopySpanKind::Literal(sp.text.clone())));
            }
            rows.push(build_mixed_row(parts, width, RowBreakKind::HardNewline));
        }
        if !expanded && highlighted_cmd.len() > cont_cap + 1 {
            let hidden = highlighted_cmd.len() - (cont_cap + 1);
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

        let raw_out = stripped_out;
        if raw_out.trim().is_empty() {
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
        let wrap_w = width.max(metis_tui_render::display_width(&first_pref) + 4);

        let mut physical: Vec<StyledRow> = Vec::new();
        for (line_idx, raw_line) in raw_out.lines().enumerate() {
            let parsed = parse_safe_sgr_spans(raw_line, base_out, ctx.color_cap);
            let inputs: Vec<WrapInputSpan> = parsed
                .into_iter()
                .map(|s| WrapInputSpan::content(s.text, s.style))
                .collect();
            let pref = if line_idx == 0 { first_pref.clone() } else { next_pref.clone() };
            let opts = WrapOptions {
                first_prefix: vec![(StyledSpan::new(pref, dim), CopySpanKind::Decoration)],
                continuation_prefix: vec![(StyledSpan::new(next_pref.clone(), dim), CopySpanKind::Decoration)],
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
        let mut rows = vec![StyledRow::decoration(
            clip_styled_spans(&header_spans, width),
            RowBreakKind::HardNewline,
        )];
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
        let bullet_style = match self.status {
            ToolCardStatus::Pending | ToolCardStatus::Running => dim,
            ToolCardStatus::Succeeded { .. } => theme.fg(ThemeToken::Success),
            ToolCardStatus::Failed { .. } => theme.fg(ThemeToken::Error),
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
        let mut rows = vec![StyledRow::decoration(
            clip_styled_spans(&header_spans, width),
            RowBreakKind::HardNewline,
        )];
        if running || self.output_preview.trim().is_empty() {
            return rows;
        }
        if is_err || expanded {
            append_codemode_output_rows(
                &self.output_preview,
                body_prefix,
                width,
                theme,
                if is_err { theme.fg(ThemeToken::Error) } else { theme.fg(ThemeToken::ToolOutput).dim() },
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
            append_codemode_output_rows(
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodemodeTreeCard {
    pub root: CompactToolCard,
    pub children: Vec<CodemodeTreeCard>,
}

impl CodemodeTreeCard {
    pub fn new(root: CompactToolCard) -> Self {
        Self { root, children: Vec::new() }
    }

    /// Build a forest of nested `CodemodeTreeCard`s from a flat list of tool calls using `parent_tool_call_id`.
    /// Safely breaks cycles and keeps orphan children as top-level cards.
    pub fn from_flat_calls(calls: Vec<CompactToolCard>) -> Vec<Self> {
        let mut by_id: HashMap<String, CompactToolCard> = HashMap::new();
        let mut order: Vec<String> = Vec::with_capacity(calls.len());
        let mut children_map: HashMap<String, Vec<String>> = HashMap::new();
        let mut valid_ids: HashSet<String> = HashSet::with_capacity(calls.len());

        for call in &calls {
            valid_ids.insert(call.tool_call_id.clone());
        }
        for call in calls {
            let id = call.tool_call_id.clone();
            if let Some(pid) = &call.parent_tool_call_id
                && pid != &id
                && valid_ids.contains(pid)
            {
                children_map.entry(pid.clone()).or_default().push(id.clone());
            }
            order.push(id.clone());
            by_id.insert(id, call);
        }

        let mut visited: HashSet<String> = HashSet::new();
        let mut roots = Vec::new();

        for id in &order {
            let is_root = by_id.get(id).is_some_and(|c| {
                c.parent_tool_call_id
                    .as_ref()
                    .is_none_or(|p| p == id || !valid_ids.contains(p))
            });
            if is_root && let Some(tree) = build_tree_node(id, &mut by_id, &children_map, &mut visited) {
                roots.push(tree);
            }
        }
        for id in &order {
            if !visited.contains(id)
                && let Some(tree) = build_tree_node(id, &mut by_id, &children_map, &mut visited)
            {
                roots.push(tree);
            }
        }
        roots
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
        let key = cache_key_tree(self, width, theme, global_expanded, color_cap);
        cached_rows_or_build(key, || {
            let ctx = CardRenderCtx { width, theme, global_expanded, color_cap };
            let mut out = Vec::new();
            self.render_recursive(&ctx, "", "", &mut out, 0);
            out
        })
    }

    fn render_recursive(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        out: &mut Vec<StyledRow>,
        depth: usize,
    ) {
        if ctx.width == 0 || depth > 16 {
            return;
        }
        out.extend(self.root.render_rows_prefixed(ctx, header_prefix, body_prefix));
        let is_codemode = self.root.kind() == KnownToolKind::Codemode;
        if !is_codemode {
            let count = self.children.len();
            for (idx, child) in self.children.iter().enumerate() {
                let is_last = idx + 1 == count;
                let child_header = format!("{body_prefix}{}", if is_last { "└─ " } else { "├─ " });
                let child_body = format!("{body_prefix}{}", if is_last { "   " } else { "│  " });
                child.render_recursive(ctx, &child_header, &child_body, out, depth + 1);
            }
            return;
        }

        let expanded = self.root.is_expanded(ctx.global_expanded);
        let running = matches!(self.root.status, ToolCardStatus::Pending | ToolCardStatus::Running);
        let is_err = self.root.status.is_error();
        let dim = ctx.theme.fg(ThemeToken::Dim);
        let count = self.children.len();

        if count == 0 {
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
            if !expanded && count > CODEMODE_NESTED_CAP {
                let hidden = count - CODEMODE_NESTED_CAP;
                out.push(StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(
                            &format!("{body_prefix}… {hidden} earlier calls (Ctrl+O to expand)"),
                            ctx.width,
                            "…",
                        ),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
            }
            let start = if !expanded && count > CODEMODE_NESTED_CAP {
                count - CODEMODE_NESTED_CAP
            } else {
                0
            };
            let visible = &self.children[start..];
            let mut i = 0;
            while i < visible.len() {
                if is_codemode_exploration_leaf(&visible[i]) {
                    let mut members = Vec::new();
                    while i < visible.len() && is_codemode_exploration_leaf(&visible[i]) {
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
                    let prefix_w = metis_tui_render::display_width(body_prefix);
                    let inner_w = ctx.width.saturating_sub(prefix_w).max(1);
                    let group = ExplorationGroupCard { members };
                    let mut group_rows = group.render_rows(inner_w, ctx.theme, expanded, ctx.color_cap);
                    if !body_prefix.is_empty() {
                        for r in &mut group_rows {
                            r.prepend(&[(StyledSpan::new(body_prefix, dim), CopySpanKind::Decoration)]);
                        }
                    }
                    out.extend(group_rows);
                } else {
                    visible[i].render_recursive(ctx, body_prefix, body_prefix, out, depth + 1);
                    i += 1;
                }
            }
            if visible.iter().any(|c| c.root.history_missing_result) {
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

        if !running && !self.root.output_preview.trim().is_empty() {
            let stripped = strip_codemode_output_header(&self.root.output_preview);
            if expanded && !stripped.trim().is_empty() {
                out.push(StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(&format!("{body_prefix}Script output"), ctx.width, "…"),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
                append_codemode_output_rows(
                    stripped,
                    body_prefix,
                    ctx.width,
                    ctx.theme,
                    if is_err { ctx.theme.fg(ThemeToken::Error) } else { ctx.theme.fg(ThemeToken::ToolOutput).dim() },
                    EXPANDED_MAX_LINES,
                    out,
                );
            } else if !expanded && is_err && !self.children.iter().any(|c| c.root.status.is_error()) {
                let err_snippet = extract_codemode_error_snippet(stripped);
                if !err_snippet.is_empty() {
                    append_codemode_output_rows(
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
        }

        let effective_ms = self
            .root
            .status
            .duration_ms()
            .or_else(|| parse_codemode_wall_time_ms(&self.root.output_preview));
        if !running || effective_ms.is_some() {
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
        }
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

fn summarize_tool_search_json(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = v.as_object()?;
    if let Some(matches) = obj.get("matches").and_then(|m| m.as_array()) {
        let count = matches.len();
        let activated = obj.get("activated").and_then(|a| a.as_array()).map_or(0, Vec::len);
        return Some(if activated > 0 {
            format!("{count} match{}, activated {activated}", if count == 1 { "" } else { "es" })
        } else {
            format!("{count} match{}", if count == 1 { "" } else { "es" })
        });
    }
    if let Some(tools) = obj.get("tools").and_then(|t| t.as_array()) {
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|item| item.get("name").and_then(|n| n.as_str()).or_else(|| item.as_str()))
            .take(5)
            .collect();
        let count = tools.len();
        return Some(if names.is_empty() {
            format!("{count} tool{}", if count == 1 { "" } else { "s" })
        } else {
            format!("{count} tool{}: {}", if count == 1 { "" } else { "s" }, names.join(", "))
        });
    }
    if let Some(name) = obj.get("name").and_then(|n| n.as_str()) {
        let desc = obj.get("description").and_then(|d| d.as_str()).unwrap_or("described");
        let first = desc.lines().next().unwrap_or(desc).trim();
        return Some(format!("{name}: {first}"));
    }
    None
}

fn summarize_session_recall(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((_, after)) = trimmed.split_once("\n---\n") {
        let first = after
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))?;
        return Some(first.to_string());
    }
    trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn summarize_web_access(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(obj) = v.as_object()
    {
        if let Some(s) = obj.get("summary").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
            return Some(s.lines().next().unwrap_or(s).trim().to_string());
        }
        if let Some(urls) = obj.get("urls").and_then(|u| u.as_array()) {
            return Some(format!("{} URL(s) fetched", urls.len()));
        }
    }
    trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn subagent_suffix(name: &str) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    lower
        .strip_prefix("subagents_")
        .or_else(|| lower.strip_prefix("pi_"))
        .map(str::to_string)
}

fn is_subagent_tool_name(name: &str) -> bool {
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

fn subagent_tool_titles(name: &str) -> (&'static str, &'static str) {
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

fn summarize_subagent_json(tool_name: &str, raw: &str) -> Option<(String, Option<String>)> {
    let data: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = data.as_object()?;
    let suffix = subagent_suffix(tool_name);
    let summary = match suffix.as_deref() {
        Some("list_agents") => {
            let returned = obj.get("agents").and_then(|v| v.as_array()).map_or(0, Vec::len);
            let total = obj.get("total").and_then(|v| v.as_u64()).unwrap_or(returned as u64);
            let matched = obj.get("matched").and_then(|v| v.as_u64());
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
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|r| r.as_object())
                .map(|r| {
                    let who = r
                        .get("name")
                        .or_else(|| r.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("run");
                    let st = r.get("state").and_then(|v| v.as_str()).unwrap_or("returned");
                    format!("{who}: {st}")
                })
                .collect();
            if states.is_empty() {
                obj.get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("No runs returned")
                    .to_string()
            } else {
                states.join("; ")
            }
        }
        Some("inspect_agent" | "agent_result" | "view") => {
            let agent = obj.get("agent").and_then(|v| v.as_object());
            let run = obj.get("run").and_then(|v| v.as_object());
            let who = agent
                .and_then(|a| a.get("name").or_else(|| a.get("id")))
                .or_else(|| run.and_then(|r| r.get("name").or_else(|| r.get("id"))))
                .and_then(|v| v.as_str())
                .unwrap_or("Subagent");
            let st = agent
                .and_then(|a| a.get("state"))
                .or_else(|| run.and_then(|r| r.get("state")))
                .and_then(|v| v.as_str())
                .unwrap_or("result available");
            format!("{who} · {st}")
        }
        Some("answer_agent") => {
            if obj.get("sent").and_then(|v| v.as_bool()).unwrap_or(false) {
                "Answer sent".to_string()
            } else {
                "Answer not sent".to_string()
            }
        }
        Some("interrupt_agent") => {
            let prev = obj
                .get("previous_status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let forced = obj.get("forced").and_then(|v| v.as_bool()).unwrap_or(false);
            if forced {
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
                .and_then(|v| v.as_str())
            {
                parts.push(who.to_string());
            }
            let st = obj
                .get("state")
                .or_else(|| obj.get("delivery"))
                .and_then(|v| v.as_str())
                .unwrap_or("Accepted");
            parts.push(st.to_string());
            parts.join(" · ")
        }
    };
    let mut warnings = Vec::new();
    if obj.get("timed_out").and_then(|v| v.as_bool()).unwrap_or(false) {
        warnings.push("Wait timed out".to_string());
    }
    let failed = obj
        .get("runs")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter(|r| r.get("state").and_then(|v| v.as_str()) == Some("failed"))
        .count();
    if failed > 0 {
        warnings.push(format!("{failed} subagent(s) failed"));
    }
    let questions = obj.get("questions").and_then(|v| v.as_array()).map_or(0, Vec::len);
    if questions > 0 {
        warnings.push(format!("{questions} question(s) awaiting an answer"));
    }
    let warning = (!warnings.is_empty()).then(|| warnings.join(" · "));
    Some((summary, warning))
}

fn split_exec_command_output(raw: &str) -> (Option<&str>, &str) {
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

fn extract_codemode_error_snippet(stripped: &str) -> &str {
    if let Some(pos) = stripped.find("Script error:") {
        return stripped[pos..].trim();
    }
    stripped.trim()
}

fn append_codemode_output_rows(
    text: &str,
    body_prefix: &str,
    width: usize,
    theme: &Theme,
    out_style: Style,
    cap: usize,
    out: &mut Vec<StyledRow>,
) {
    let dim = theme.fg(ThemeToken::Dim);
    let clean = sanitize_untrusted(text, SanitizeMode::Multiline);
    let first_pref = format!("{body_prefix}  └ ");
    let next_pref = format!("{body_prefix}    ");
    let wrap_w = width.max(metis_tui_render::display_width(&first_pref) + 4);
    let cont_prefix = vec![(StyledSpan::new(next_pref, dim), CopySpanKind::Decoration)];
    let first_opts = WrapOptions {
        first_prefix: vec![(StyledSpan::new(first_pref, dim), CopySpanKind::Decoration)],
        continuation_prefix: cont_prefix.clone(),
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: true,
    };
    let next_opts = WrapOptions {
        first_prefix: cont_prefix.clone(),
        continuation_prefix: cont_prefix,
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: true,
    };
    let mut emitted = 0usize;
    let mut single = [WrapInputSpan::content("", out_style)];
    for (idx, line) in clean.lines().enumerate() {
        if emitted >= cap {
            break;
        }
        let opts = if idx == 0 { &first_opts } else { &next_opts };
        single[0].span.text.clear();
        single[0].span.text.push_str(line);
        for row in wrap_spans(&single, wrap_w, opts) {
            if emitted >= cap {
                break;
            }
            out.push(row);
            emitted += 1;
        }
    }
}

struct CardRenderCtx<'a> {
    width: usize,
    theme: &'a Theme,
    global_expanded: bool,
    color_cap: ColorCapability,
}

fn rail_notice_row(
    body_prefix: &str,
    connector: &str,
    text: impl Into<String>,
    width: usize,
    dim: Style,
    text_style: Style,
) -> StyledRow {
    StyledRow::decoration(
        clip_styled_spans(
            &[
                StyledSpan::new(format!("{body_prefix}{connector}"), dim),
                StyledSpan::new(text, text_style),
            ],
            width,
        ),
        RowBreakKind::HardNewline,
    )
}

fn build_tree_node(
    id: &str,
    by_id: &mut HashMap<String, CompactToolCard>,
    children_map: &HashMap<String, Vec<String>>,
    visited: &mut HashSet<String>,
) -> Option<CodemodeTreeCard> {
    if !visited.insert(id.to_string()) {
        return None;
    }
    let root = by_id.remove(id)?;
    let mut children = Vec::new();
    if let Some(child_ids) = children_map.get(id) {
        for cid in child_ids {
            if let Some(child) = build_tree_node(cid, by_id, children_map, visited) {
                children.push(child);
            }
        }
    }
    Some(CodemodeTreeCard { root, children })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThinkingDisplayMode {
    /// Collapsed: only a decorative summary header is rendered; hidden text NEVER enters `copy_spans`.
    #[default]
    Hidden,
    /// Brief 2-line decorative peek; still tagged `Decoration` so accidental drag skips reasoning.
    Peek,
    /// Fully expanded reasoning text; body lines are copyable, header/rails remain `Decoration`.
    Expanded,
}

impl ThinkingDisplayMode {
    pub const fn cycle(self) -> Self {
        match self {
            Self::Hidden => Self::Peek,
            Self::Peek => Self::Expanded,
            Self::Expanded => Self::Hidden,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CardDisplayState {
    pub tools_expanded: bool,
    pub thinking_mode: ThinkingDisplayMode,
}

impl CardDisplayState {
    /// Handle `Ctrl+O` (toggle tool expand/collapse) and `Ctrl+T` (cycle thinking peek/collapse).
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.is_ctrl('o') {
            self.tools_expanded = !self.tools_expanded;
            return true;
        }
        if key.is_ctrl('t') {
            self.thinking_mode = self.thinking_mode.cycle();
            return true;
        }
        false
    }
}

/// Renderable thinking/reasoning block enforcing zero leak into `copy_spans` when hidden/peeking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingBlockCard {
    pub text: String,
    pub duration_ms: Option<u64>,
}

impl ThinkingBlockCard {
    pub fn new(text: impl Into<String>, duration_ms: Option<u64>) -> Self {
        Self { text: text.into(), duration_ms }
    }

    pub fn render_rows(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
    ) -> Vec<StyledRow> {
        self.render_rows_arc(width, theme, mode).to_vec()
    }

    pub fn render_rows_with_options(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
        opts: ThinkingRenderOptions,
    ) -> (Vec<StyledRow>, usize) {
        self.render_rows_uncached(width, theme, mode, opts)
    }

    pub fn render_rows_arc(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
    ) -> Arc<[StyledRow]> {
        if width == 0 {
            return Arc::from([]);
        }
        let key = cache_key_thinking(self, width, theme, mode);
        cached_rows_or_build(key, || {
            self.render_rows_uncached(width, theme, mode, ThinkingRenderOptions::default()).0
        })
    }

    fn render_rows_uncached(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
        opts: ThinkingRenderOptions,
    ) -> (Vec<StyledRow>, usize) {
        if width == 0 {
            return (Vec::new(), 0);
        }
        let dim = theme.fg(ThemeToken::Dim);
        let thinking_style = theme.fg(ThemeToken::ThinkingText).italic();
        let rail_style = Style::new().fg(CODEX_CYAN.downgrade(opts.color_cap));
        let rail_w = if opts.show_rail { 2usize } else { 0usize };
        let body_w = width.saturating_sub(rail_w).max(1);

        let thought_label = match self.duration_ms {
            Some(ms) => format!("Thought for {}", format_thinking_duration(ms)),
            None => "Thought".to_string(),
        };
        let streaming_label = match self.duration_ms {
            Some(ms) => format!("thinking {}", format_thinking_duration(ms)),
            None => "thinking".to_string(),
        };
        let collapsed_label = if opts.is_streaming {
            match self.duration_ms {
                Some(ms) => format!("Thinking… {}", format_thinking_duration(ms)),
                None => "Thinking...".to_string(),
            }
        } else {
            thought_label.clone()
        };

        match mode {
            ThinkingDisplayMode::Hidden => {
                let row = StyledRow::decoration(
                    vec![StyledSpan::new(truncate_to_width(&collapsed_label, width, "…"), thinking_style)],
                    RowBreakKind::HardNewline,
                );
                (vec![row], 0)
            }
            ThinkingDisplayMode::Peek => {
                let mut rows = Vec::new();
                if opts.is_streaming {
                    rows.push(StyledRow::decoration(
                        vec![StyledSpan::new(truncate_to_width(&streaming_label, width, "…"), dim)],
                        RowBreakKind::HardNewline,
                    ));
                }
                let md_opts = MarkdownOptions {
                    base_style: thinking_style,
                    ..MarkdownOptions::default()
                };
                let body_rows = render_markdown(&self.text, body_w, theme, &md_opts, &NoopMarkdownHooks);
                let total = body_rows.len();
                let window = opts.peek_lines.max(1);
                let max_top = total.saturating_sub(window);
                let top = opts.peek_scroll_top.map_or(max_top, |t| t.min(max_top));
                let end = (top + window).min(total);
                let above = top;
                let below = total.saturating_sub(end);
                if above > 0 || below > 0 {
                    let mut hidden = Vec::new();
                    if above > 0 {
                        hidden.push(format!("{above} above"));
                    }
                    if below > 0 {
                        hidden.push(format!("{below} below"));
                    }
                    let hint = format!("… {} of {total} lines (scroll · right-click for all)", hidden.join(", "));
                    let mut hint_spans = Vec::with_capacity(2);
                    if opts.show_rail {
                        hint_spans.push(StyledSpan::new("│ ", rail_style));
                    }
                    hint_spans.push(StyledSpan::new(truncate_to_width(&hint, body_w, "…"), dim));
                    rows.push(StyledRow::decoration(
                        clip_styled_spans(&hint_spans, width),
                        RowBreakKind::HardNewline,
                    ));
                }
                for body_row in &body_rows[top..end] {
                    let mut parts = Vec::with_capacity(body_row.cells.len() + 1);
                    if opts.show_rail {
                        parts.push((StyledSpan::new("│ ", rail_style), CopySpanKind::Decoration));
                    }
                    for sp in &body_row.cells {
                        parts.push((sp.clone(), CopySpanKind::Literal(sp.text.clone())));
                    }
                    rows.push(build_mixed_row(parts, width, body_row.line_break));
                }
                if rows.is_empty() {
                    rows.push(StyledRow::decoration(
                        vec![StyledSpan::new(truncate_to_width(&thought_label, width, "…"), thinking_style)],
                        RowBreakKind::HardNewline,
                    ));
                }
                (rows, total)
            }
            ThinkingDisplayMode::Expanded => {
                let mut rows = Vec::new();
                if opts.is_streaming {
                    rows.push(StyledRow::decoration(
                        vec![StyledSpan::new(truncate_to_width(&streaming_label, width, "…"), dim)],
                        RowBreakKind::HardNewline,
                    ));
                }
                let md_opts = MarkdownOptions {
                    base_style: thinking_style,
                    ..MarkdownOptions::default()
                };
                let body_rows = render_markdown(&self.text, body_w, theme, &md_opts, &NoopMarkdownHooks);
                let total = body_rows.len();
                for mut body_row in body_rows {
                    if opts.show_rail {
                        body_row.prepend(&[(StyledSpan::new("│ ", rail_style), CopySpanKind::Decoration)]);
                    }
                    rows.push(body_row);
                }
                (rows, total)
            }
        }
    }
}

fn format_thinking_duration(ms: u64) -> String {
    let total_secs = ms / 1000;
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if mins < 60 {
        return format!("{mins}m {secs:02}s");
    }
    format!("{}h {:02}m {:02}s", mins / 60, mins % 60, secs)
}

fn parse_safe_sgr_spans(line: &str, base: Style, cap: ColorCapability) -> Vec<StyledSpan> {
    let mut out = Vec::new();
    let mut cur_style = base;
    let mut buf = String::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'm' {
                if !buf.is_empty() {
                    out.push(StyledSpan::new(std::mem::take(&mut buf), cur_style));
                }
                let params = &line[i + 2..j];
                apply_sgr_params(params, &mut cur_style, base, cap);
                i = j + 1;
                continue;
            }
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        let code = ch as u32;
        if ch == '\t' {
            buf.push_str("    ");
        } else if code >= 0x20 && !(0x7f..0xa0).contains(&code) && !(0x202a..=0x202e).contains(&code) {
            buf.push(ch);
        }
        i += ch.len_utf8();
    }
    if !buf.is_empty() || out.is_empty() {
        out.push(StyledSpan::new(buf, cur_style));
    }
    out
}

fn apply_sgr_params(params: &str, style: &mut Style, base: Style, cap: ColorCapability) {
    if params.is_empty() || params == "0" {
        *style = base;
        return;
    }
    let nums: Vec<u16> = params.split(';').filter_map(|p| p.parse::<u16>().ok()).collect();
    let mut idx = 0usize;
    while idx < nums.len() {
        match nums[idx] {
            0 => *style = base,
            1 => style.modifiers = style.modifiers.union(Modifiers::BOLD),
            2 => style.modifiers = style.modifiers.union(Modifiers::DIM),
            3 => style.modifiers = style.modifiers.union(Modifiers::ITALIC),
            22 => style.modifiers = style.modifiers.difference(Modifiers::BOLD),
            30..=37 => style.fg = Color::Ansi16((nums[idx] - 30) as u8).downgrade(cap),
            39 => style.fg = base.fg,
            90..=97 => style.fg = Color::Ansi16((nums[idx] - 90 + 8) as u8).downgrade(cap),
            38 => {
                if nums.get(idx + 1) == Some(&5)
                    && let Some(&c) = nums.get(idx + 2)
                {
                    style.fg = Color::Indexed256(c.min(255) as u8).downgrade(cap);
                    idx += 2;
                } else if nums.get(idx + 1) == Some(&2)
                    && let (Some(&r), Some(&g), Some(&b)) = (nums.get(idx + 2), nums.get(idx + 3), nums.get(idx + 4))
                {
                    style.fg = Color::Rgb(r.min(255) as u8, g.min(255) as u8, b.min(255) as u8).downgrade(cap);
                    idx += 4;
                }
            }
            _ => {}
        }
        idx += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashExecutionCard {
    pub command: String,
    /// `false` for `!` (included in LLM context), `true` for `!!` (excluded from context).
    pub exclude_from_context: bool,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub output: String,
    pub expanded: bool,
}

impl BashExecutionCard {
    pub fn new(command: impl Into<String>, exclude_from_context: bool) -> Self {
        Self {
            command: command.into(),
            exclude_from_context,
            running: true,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
            expanded: false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.is_ctrl('o') {
            self.expanded = !self.expanded;
            return true;
        }
        false
    }

    pub fn render_rows(&self, width: usize, theme: &Theme) -> Vec<StyledRow> {
        self.render_rows_arc(width, theme).to_vec()
    }

    pub fn render_rows_arc(&self, width: usize, theme: &Theme) -> Arc<[StyledRow]> {
        if width == 0 {
            return Arc::from([]);
        }
        let key = cache_key_bash(self, width, theme);
        cached_rows_or_build(key, || self.render_rows_uncached(width, theme))
    }

    fn render_rows_uncached(&self, width: usize, theme: &Theme) -> Vec<StyledRow> {
        if width == 0 {
            return Vec::new();
        }
        let dim = theme.fg(ThemeToken::Dim);
        let rule_style = if self.exclude_from_context {
            dim
        } else {
            theme.fg(ThemeToken::BashMode)
        };
        let out_style = theme.fg(ThemeToken::ToolOutput);
        let err_style = theme.fg(ThemeToken::Error);
        let clean_cmd = sanitize_untrusted(&self.command, SanitizeMode::SingleLine);
        let mut header_spans = vec![
            StyledSpan::new(" $ ", rule_style.bold()),
            StyledSpan::new(clean_cmd.into_owned(), theme.fg(ThemeToken::Text).bold()),
        ];
        if self.running {
            header_spans.push(StyledSpan::new(" running", theme.fg(ThemeToken::Warning)));
        }
        if let Some(ms) = self.duration_ms {
            header_spans.push(StyledSpan::new(format!(" · {}", format_duration_ms(ms)), dim));
        }

        let rule_row = StyledRow::decoration(
            vec![StyledSpan::new("─".repeat(width), rule_style)],
            RowBreakKind::HardNewline,
        );
        let header_parts: Vec<(StyledSpan, CopySpanKind)> = header_spans
            .into_iter()
            .enumerate()
            .map(|(i, span)| {
                let kind = if i == 0 {
                    CopySpanKind::Decoration
                } else {
                    CopySpanKind::Literal(span.text.clone())
                };
                (span, kind)
            })
            .collect();
        let header = build_mixed_row(header_parts, width, RowBreakKind::HardNewline);

        let mut rows = vec![rule_row.clone(), header];
        let lines: Vec<&str> = self.output.lines().collect();
        let limit = if self.expanded { EXPANDED_MAX_LINES } else { BASH_USER_PREVIEW_LINES };
        let skipped = lines.len().saturating_sub(limit);
        let slice = if skipped > 0 && !self.expanded {
            &lines[lines.len() - limit..]
        } else {
            &lines[..lines.len().min(limit)]
        };

        let opts = WrapOptions {
            first_prefix: vec![(StyledSpan::new(" ", dim), CopySpanKind::Decoration)],
            continuation_prefix: vec![(StyledSpan::new(" ", dim), CopySpanKind::Decoration)],
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: true,
        };
        for line in slice {
            let parsed = parse_safe_sgr_spans(line, out_style, ColorCapability::TrueColor);
            let inputs: Vec<WrapInputSpan> = parsed
                .into_iter()
                .map(|s| WrapInputSpan::content(s.text, s.style))
                .collect();
            rows.extend(wrap_spans(&inputs, width.max(6), &opts));
        }
        if skipped > 0 && !self.expanded {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    format!(" ... {skipped} more lines (Ctrl+O to expand)"),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
        }
        if !self.running && self.exit_code != Some(0) {
            let code = self.exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(format!(" (exit {code})"), err_style)],
                RowBreakKind::HardNewline,
            ));
        }
        rows.push(rule_row);
        rows
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> u16 {
        if area.is_empty() {
            return 0;
        }
        let rows = self.render_rows_arc(usize::from(area.width), theme);
        paint_rows_clamped(buf, area, &rows)
    }
}

fn build_mixed_row(
    parts: Vec<(StyledSpan, CopySpanKind)>,
    max_width: usize,
    break_kind: RowBreakKind,
) -> StyledRow {
    if max_width == 0 {
        return StyledRow::decoration(Vec::new(), break_kind);
    }
    let mut clipped: Vec<(StyledSpan, CopySpanKind)> = Vec::with_capacity(parts.len());
    let mut used = 0usize;
    for (span, kind) in parts {
        if used >= max_width {
            break;
        }
        let rem = max_width - used;
        let w = span.display_width();
        if w <= rem {
            used += w;
            clipped.push((span, kind));
        } else {
            let cut = truncate_to_width(&span.text, rem, "…");
            let cut_kind = match kind {
                CopySpanKind::Decoration => CopySpanKind::Decoration,
                CopySpanKind::Literal(_) => CopySpanKind::Literal(cut.clone()),
                other => other,
            };
            clipped.push((
                StyledSpan {
                    text: cut,
                    style: span.style,
                    hyperlink: span.hyperlink,
                },
                cut_kind,
            ));
            break;
        }
    }
    StyledRow::from_parts(clipped, break_kind)
}

const TOOL_CARD_CACHE_CAP: usize = 128;
const TOOL_CARD_MAX_CACHED_ROWS: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ToolCardCacheKey {
    hash_a: u64,
    hash_b: u64,
}

#[derive(Default)]
struct ToolCardRowCache {
    map: HashMap<ToolCardCacheKey, Arc<[StyledRow]>>,
    order: VecDeque<ToolCardCacheKey>,
}

impl ToolCardRowCache {
    fn get(&mut self, key: ToolCardCacheKey) -> Option<Arc<[StyledRow]>> {
        self.map.get(&key).cloned()
    }

    fn insert(&mut self, key: ToolCardCacheKey, rows: Arc<[StyledRow]>) {
        if rows.len() > TOOL_CARD_MAX_CACHED_ROWS {
            return;
        }
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = rows;
            return;
        }
        while self.order.len() >= TOOL_CARD_CACHE_CAP {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key);
        self.map.insert(key, rows);
    }
}

thread_local! {
    static TOOL_CARD_CACHE: RefCell<ToolCardRowCache> = RefCell::new(ToolCardRowCache::default());
}

fn cached_rows_or_build(
    key: ToolCardCacheKey,
    build: impl FnOnce() -> Vec<StyledRow>,
) -> Arc<[StyledRow]> {
    if let Some(hit) = TOOL_CARD_CACHE.with(|c| c.borrow_mut().get(key)) {
        return hit;
    }
    let rows: Arc<[StyledRow]> = Arc::from(build());
    TOOL_CARD_CACHE.with(|c| c.borrow_mut().insert(key, Arc::clone(&rows)));
    rows
}

struct DualHasher {
    h1: DefaultHasher,
    h2: u64,
}

impl DualHasher {
    fn new(tag: u8) -> Self {
        let mut s = Self {
            h1: DefaultHasher::new(),
            h2: 0xcbf29ce484222325,
        };
        s.write_u64(u64::from(tag));
        s
    }

    fn write_u64(&mut self, v: u64) {
        v.hash(&mut self.h1);
        self.h2 ^= v;
        self.h2 = self.h2.wrapping_mul(0x100000001b3);
    }

    fn write_str(&mut self, s: &str) {
        s.hash(&mut self.h1);
        self.write_u64(s.len() as u64);
        for &b in s.as_bytes() {
            self.h2 ^= u64::from(b);
            self.h2 = self.h2.wrapping_mul(0x100000001b3);
        }
    }

    fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => {
                self.write_u64(1);
                self.write_str(v);
            }
            None => self.write_u64(0),
        }
    }

    fn write_theme(&mut self, theme: &Theme) {
        self.write_str(&theme.name);
        theme.appearance.hash(&mut self.h1);
        for &(tok, _) in ThemeToken::ALL {
            let st = theme.fg(tok);
            st.hash(&mut self.h1);
            self.write_u64(u64::from(st.modifiers.bits()));
        }
    }

    fn write_compact(&mut self, card: &CompactToolCard) {
        self.write_str(&card.tool_call_id);
        self.write_opt_str(card.parent_tool_call_id.as_deref());
        self.write_str(&card.tool_name);
        self.write_opt_str(card.args_summary.as_deref());
        self.write_opt_str(card.codemode_script.as_deref());
        match card.status {
            ToolCardStatus::Pending => self.write_u64(1),
            ToolCardStatus::Running => self.write_u64(2),
            ToolCardStatus::Succeeded { duration_ms } => {
                self.write_u64(3);
                duration_ms.hash(&mut self.h1);
                self.write_u64(duration_ms.unwrap_or(u64::MAX));
            }
            ToolCardStatus::Failed { duration_ms, exit_code } => {
                self.write_u64(4);
                duration_ms.hash(&mut self.h1);
                exit_code.hash(&mut self.h1);
                self.write_u64(duration_ms.unwrap_or(u64::MAX));
                self.write_u64(exit_code.unwrap_or(-1) as u64);
            }
        }
        self.write_str(&card.output_preview);
        match &card.diff {
            None => self.write_u64(0),
            Some(ToolDiffPayload::BeforeAfter { old, new, language }) => {
                self.write_u64(1);
                self.write_str(old);
                self.write_str(new);
                self.write_opt_str(language.as_deref());
            }
            Some(ToolDiffPayload::Unified { diff, language }) => {
                self.write_u64(2);
                self.write_str(diff);
                self.write_opt_str(language.as_deref());
            }
        }
        self.write_opt_str(card.language.as_deref());
        self.write_u64(u64::from(card.truncated));
        self.write_u64(u64::from(card.history_missing_result));
        self.write_u64(card.total_lines.unwrap_or(usize::MAX) as u64);
        match &card.custom_rendered_lines {
            None => self.write_u64(0),
            Some(lines) => {
                self.write_u64(1);
                self.write_u64(lines.len() as u64);
                for line in lines {
                    self.write_str(line);
                }
            }
        }
        self.write_u64(match card.expanded_override {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        });
    }

    fn write_tree(&mut self, tree: &CodemodeTreeCard, depth: usize) {
        self.write_u64(depth as u64);
        self.write_compact(&tree.root);
        self.write_u64(tree.children.len() as u64);
        if depth <= 16 {
            for child in &tree.children {
                self.write_tree(child, depth + 1);
            }
        }
    }

    fn finish(self) -> ToolCardCacheKey {
        ToolCardCacheKey {
            hash_a: self.h1.finish(),
            hash_b: self.h2,
        }
    }
}

fn cache_key_compact(
    card: &CompactToolCard,
    width: usize,
    theme: &Theme,
    global_expanded: bool,
    color_cap: ColorCapability,
) -> ToolCardCacheKey {
    let mut h = DualHasher::new(1);
    h.write_u64(width as u64);
    h.write_u64(u64::from(global_expanded));
    color_cap.hash(&mut h.h1);
    h.write_u64(color_cap as u64);
    h.write_theme(theme);
    h.write_compact(card);
    h.finish()
}

fn cache_key_tree(
    tree: &CodemodeTreeCard,
    width: usize,
    theme: &Theme,
    global_expanded: bool,
    color_cap: ColorCapability,
) -> ToolCardCacheKey {
    let mut h = DualHasher::new(2);
    h.write_u64(width as u64);
    h.write_u64(u64::from(global_expanded));
    color_cap.hash(&mut h.h1);
    h.write_u64(color_cap as u64);
    h.write_theme(theme);
    h.write_tree(tree, 0);
    h.finish()
}

fn cache_key_thinking(
    card: &ThinkingBlockCard,
    width: usize,
    theme: &Theme,
    mode: ThinkingDisplayMode,
) -> ToolCardCacheKey {
    let mut h = DualHasher::new(3);
    h.write_u64(width as u64);
    h.write_u64(mode as u64);
    h.write_theme(theme);
    h.write_str(&card.text);
    h.write_u64(card.duration_ms.unwrap_or(u64::MAX));
    h.finish()
}

fn cache_key_bash(card: &BashExecutionCard, width: usize, theme: &Theme) -> ToolCardCacheKey {
    let mut h = DualHasher::new(4);
    h.write_u64(width as u64);
    h.write_theme(theme);
    h.write_str(&card.command);
    h.write_u64(u64::from(card.exclude_from_context));
    h.write_u64(u64::from(card.running));
    h.write_u64(card.exit_code.unwrap_or(-1) as u64);
    card.exit_code.hash(&mut h.h1);
    h.write_u64(card.duration_ms.unwrap_or(u64::MAX));
    h.write_str(&card.output);
    h.write_u64(u64::from(card.expanded));
    h.finish()
}
