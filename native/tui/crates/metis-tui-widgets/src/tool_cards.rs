use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use metis_tui_render::{
    CellBuffer, ColorCapability, CopySpanKind, DiffMode, DiffRenderOptions, Rect, RowBreakKind,
    SanitizeMode, Style, StyledRow, StyledSpan, Theme, ThemeToken, WrapInputSpan, WrapOptions,
    clip_styled_spans, highlight_lines_coherent, render_diff, render_unified_diff,
    sanitize_untrusted, truncate_to_width, wrap_spans,
};

use crate::input::KeyEvent;
use crate::ui::{format_duration_ms, paint_rows_clamped};

pub const COLLAPSED_PREVIEW_LINES: usize = 5;
pub const GENERIC_FALLBACK_MAX_LINES: usize = 40;
pub const EXPANDED_MAX_LINES: usize = 200;
pub const THINKING_PEEK_LINES: usize = 2;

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
        {
            Self::SessionRecall
        } else if name.eq_ignore_ascii_case("web-access") || name.eq_ignore_ascii_case("web_access") {
            Self::WebAccess
        } else if name.eq_ignore_ascii_case("condense") || name.eq_ignore_ascii_case("context_prune") {
            Self::Condense
        } else if name.eq_ignore_ascii_case("subagents")
            || name.eq_ignore_ascii_case("subagent")
            || name.eq_ignore_ascii_case("pi_spawn")
            || name.eq_ignore_ascii_case("pi_view")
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
    pub status: ToolCardStatus,
    pub output_preview: String,
    pub diff: Option<ToolDiffPayload>,
    pub language: Option<String>,
    pub truncated: bool,
    pub total_lines: Option<usize>,
    pub expanded_override: Option<bool>,
}

impl CompactToolCard {
    pub fn new(tool_call_id: impl Into<String>, tool_name: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            parent_tool_call_id: None,
            tool_name: tool_name.into(),
            args_summary: None,
            status: ToolCardStatus::Running,
            output_preview: String::new(),
            diff: None,
            language: None,
            truncated: false,
            total_lines: None,
            expanded_override: None,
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
        let kind = self.kind();
        let expanded = self.is_expanded(ctx.global_expanded);
        let running = matches!(self.status, ToolCardStatus::Pending | ToolCardStatus::Running);
        let is_err = self.status.is_error();

        let dim = theme.fg(ThemeToken::Dim);
        let muted = theme.fg(ThemeToken::Muted);
        let title_style = theme.fg(ThemeToken::ToolTitle).bold();
        let bullet_style = match self.status {
            ToolCardStatus::Pending | ToolCardStatus::Running => theme.fg(ThemeToken::Accent),
            ToolCardStatus::Succeeded { .. } => theme.fg(ThemeToken::Success),
            ToolCardStatus::Failed { .. } => theme.fg(ThemeToken::Error),
        };
        let bullet = match self.status {
            ToolCardStatus::Pending => "◦",
            ToolCardStatus::Running => "•",
            ToolCardStatus::Succeeded { .. } => "✓",
            ToolCardStatus::Failed { .. } => "✗",
        };

        let verb = kind.verb(running, &self.tool_name);
        let mut header_spans: Vec<StyledSpan> = Vec::new();
        if !header_prefix.is_empty() {
            header_spans.push(StyledSpan::new(header_prefix, dim));
        }
        header_spans.push(StyledSpan::new(format!("{bullet} "), bullet_style));
        header_spans.push(StyledSpan::new(verb, title_style));

        if let Some(summary) = self.args_summary.as_deref().filter(|s| !s.trim().is_empty()) {
            let clean = sanitize_untrusted(summary.trim(), SanitizeMode::SingleLine);
            header_spans.push(StyledSpan::new(format!(" {clean}"), theme.fg(ThemeToken::Text)));
        }

        let mut meta = Vec::new();
        if let ToolCardStatus::Failed { exit_code: Some(code), .. } = self.status {
            meta.push(format!("exit {code}"));
        }
        if let Some(ms) = self.status.duration_ms()
            && ms >= 100
        {
            meta.push(format_duration_ms(ms));
        }
        if kind == KnownToolKind::Generic {
            meta.push("ext".to_string());
        }
        if !meta.is_empty() {
            header_spans.push(StyledSpan::new(format!(" · {}", meta.join(" · ")), dim));
        }

        let mut rows = vec![StyledRow::decoration(
            clip_styled_spans(&header_spans, width),
            RowBreakKind::HardNewline,
        )];

        let prefix_w = metis_tui_render::display_width(body_prefix);
        let rail_str = format!("{body_prefix}  │ ");
        let rail_w = metis_tui_render::display_width(&rail_str);
        let inner_w = width.saturating_sub(rail_w).max(1);

        if let Some(diff_payload) = &self.diff {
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
            };
            let mut diff_rows = match diff_payload {
                ToolDiffPayload::BeforeAfter { old, new, .. } => render_diff(old, new, &diff_opts, theme),
                ToolDiffPayload::Unified { diff, .. } => render_unified_diff(diff, &diff_opts, theme),
            };
            let max_lines = if expanded { EXPANDED_MAX_LINES } else { COLLAPSED_PREVIEW_LINES + 3 };
            let hidden = diff_rows.len().saturating_sub(max_lines);
            diff_rows.truncate(max_lines);
            for mut r in diff_rows {
                r.prepend(&[(StyledSpan::new(rail_str.clone(), dim), CopySpanKind::Decoration)]);
                rows.push(r);
            }
            if hidden > 0 {
                rows.push(rail_notice_row(
                    body_prefix,
                    "  ⎿ ",
                    format!("… {hidden} more diff lines (Ctrl+O to expand)"),
                    width,
                    dim,
                    muted,
                ));
            }
            return rows;
        }

        let clean_body = sanitize_untrusted(&self.output_preview, SanitizeMode::Multiline);
        let all_lines: Vec<&str> = clean_body.lines().collect();
        if all_lines.is_empty() {
            if is_err {
                rows.push(rail_notice_row(
                    body_prefix,
                    "  ⎿ ",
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

        let show_tail = matches!(kind, KnownToolKind::Bash | KnownToolKind::ExecCommand) && !expanded;
        let (shown_slice, hidden_count) = if all_lines.len() > cap {
            if show_tail {
                (&all_lines[all_lines.len() - cap..], all_lines.len() - cap)
            } else {
                (&all_lines[..cap], all_lines.len() - cap)
            }
        } else {
            (&all_lines[..], 0)
        };

        if show_tail && hidden_count > 0 {
            rows.push(rail_notice_row(
                body_prefix,
                "  │ ",
                format!("… {hidden_count} earlier lines (Ctrl+O to expand)"),
                width,
                dim,
                muted,
            ));
        }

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
        let preserve_ws = use_highlight
            || matches!(
                kind,
                KnownToolKind::Bash | KnownToolKind::ExecCommand | KnownToolKind::Read
            );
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
        let remaining = if show_tail { extra_truncated } else { hidden_count + extra_truncated };
        if remaining > 0 || self.truncated {
            let hint = if remaining > 0 {
                format!("… {remaining} more lines (Ctrl+O to expand)")
            } else {
                "… output truncated (Ctrl+O to expand)".to_string()
            };
            rows.push(rail_notice_row(body_prefix, "  ⎿ ", hint, width, dim, muted));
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
        let count = self.children.len();
        for (idx, child) in self.children.iter().enumerate() {
            let is_last = idx + 1 == count;
            let child_header = format!("{body_prefix}{}", if is_last { "└─ " } else { "├─ " });
            let child_body = format!("{body_prefix}{}", if is_last { "   " } else { "│  " });
            child.render_recursive(ctx, &child_header, &child_body, out, depth + 1);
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
        cached_rows_or_build(key, || self.render_rows_uncached(width, theme, mode))
    }

    fn render_rows_uncached(
        &self,
        width: usize,
        theme: &Theme,
        mode: ThinkingDisplayMode,
    ) -> Vec<StyledRow> {
        if width == 0 {
            return Vec::new();
        }
        let dim = theme.fg(ThemeToken::Dim);
        let thinking_style = theme.fg(ThemeToken::ThinkingText).italic();
        let dur = self
            .duration_ms
            .map(|ms| format!(" ({})", format_duration_ms(ms)))
            .unwrap_or_default();

        match mode {
            ThinkingDisplayMode::Hidden => {
                let label = format!("▸ Thinking{dur} · Ctrl+T to peek");
                vec![StyledRow::decoration(
                    vec![StyledSpan::new(truncate_to_width(&label, width, "…"), dim)],
                    RowBreakKind::HardNewline,
                )]
            }
            ThinkingDisplayMode::Peek => {
                let mut rows = vec![StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(&format!("▾ Thinking{dur} (peek · Ctrl+T to expand)"), width, "…"),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                )];
                let clean = sanitize_untrusted(&self.text, SanitizeMode::Multiline);
                let avail = width.saturating_sub(4).max(1);
                for line in clean.lines().filter(|l| !l.trim().is_empty()).take(THINKING_PEEK_LINES) {
                    rows.push(StyledRow::decoration(
                        vec![
                            StyledSpan::new("  ▏ ", dim),
                            StyledSpan::new(truncate_to_width(line.trim(), avail, "…"), thinking_style),
                        ],
                        RowBreakKind::HardNewline,
                    ));
                }
                rows
            }
            ThinkingDisplayMode::Expanded => {
                let mut rows = vec![StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(&format!("▾ Thinking{dur} (Ctrl+T to collapse)"), width, "…"),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                )];
                let clean = sanitize_untrusted(&self.text, SanitizeMode::Multiline);
                let opts = WrapOptions {
                    first_prefix: vec![(StyledSpan::new("  ▏ ", dim), CopySpanKind::Decoration)],
                    continuation_prefix: vec![(StyledSpan::new("  ▏ ", dim), CopySpanKind::Decoration)],
                    final_break: RowBreakKind::HardNewline,
                    preserve_whitespace: false,
                };
                let mut single = [WrapInputSpan::content("", thinking_style)];
                for line in clean.lines().take(EXPANDED_MAX_LINES) {
                    single[0].span.text.clear();
                    single[0].span.text.push_str(line);
                    rows.extend(wrap_spans(&single, width.max(5), &opts));
                }
                rows
            }
        }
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
        let bash_style = theme.fg(ThemeToken::BashMode).bold();
        let dim = theme.fg(ThemeToken::Dim);
        let out_style = theme.fg(ThemeToken::ToolOutput);
        let err_style = theme.fg(ThemeToken::Error);
        let ok_style = theme.fg(ThemeToken::Success);

        let prefix = if self.exclude_from_context { "!!" } else { "!" };
        let status_span = if self.running {
            StyledSpan::new(" running", theme.fg(ThemeToken::Warning))
        } else if self.exit_code == Some(0) {
            StyledSpan::new(" ok", ok_style)
        } else {
            let code = self.exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
            StyledSpan::new(format!(" exit {code}"), err_style)
        };
        let dur = self
            .duration_ms
            .map(|ms| format!(" · {}", format_duration_ms(ms)))
            .unwrap_or_default();
        let ctx_tag = if self.exclude_from_context { " · no-context" } else { "" };
        let clean_cmd = sanitize_untrusted(&self.command, SanitizeMode::SingleLine);

        let header = StyledRow::decoration(
            vec![
                StyledSpan::new(format!("{prefix} "), bash_style),
                StyledSpan::new(
                    truncate_to_width(&clean_cmd, width.saturating_sub(24).max(4), "…"),
                    theme.fg(ThemeToken::Text),
                ),
                status_span,
                StyledSpan::new(format!("{dur}{ctx_tag}"), dim),
            ],
            RowBreakKind::HardNewline,
        );

        let mut rows = vec![header];
        let clean_out = sanitize_untrusted(&self.output, SanitizeMode::Multiline);
        let lines: Vec<&str> = clean_out.lines().collect();
        let limit = if self.expanded { 200 } else { 6 };
        let skipped = lines.len().saturating_sub(limit);
        let slice = if skipped > 0 && !self.expanded {
            &lines[lines.len() - limit..]
        } else {
            &lines[..lines.len().min(limit)]
        };

        if skipped > 0 && !self.expanded {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(
                    format!("  │ … {skipped} earlier lines (Ctrl+O to expand)"),
                    dim,
                )],
                RowBreakKind::HardNewline,
            ));
        }

        let opts = WrapOptions {
            first_prefix: vec![(StyledSpan::new("  │ ", dim), CopySpanKind::Decoration)],
            continuation_prefix: vec![(StyledSpan::new("  │ ", dim), CopySpanKind::Decoration)],
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: true,
        };
        let mut single = [WrapInputSpan::content("", out_style)];
        for line in slice {
            single[0].span.text.clear();
            single[0].span.text.push_str(line);
            rows.extend(wrap_spans(&single, width.max(6), &opts));
        }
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
        if self.map.contains_key(&key) {
            self.map.insert(key, rows);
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
        self.write_u64(card.total_lines.unwrap_or(usize::MAX) as u64);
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
