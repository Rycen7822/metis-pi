mod bash;
mod cache;
mod codemode;
mod compact;
mod summarize;
mod thinking;

use std::collections::{HashMap, HashSet};

use metis_tui_render::{
    Color, ColorCapability, CopySpanKind, Modifiers, RowBreakKind, SanitizeMode, Style, StyledRow,
    StyledSpan, Theme, ThemeToken, WrapInputSpan, WrapOptions, clip_styled_spans, display_width,
    highlight_lines_coherent, parse_ansi_line, sanitize_untrusted, truncate_to_width, wrap_spans,
};

use crate::input::KeyEvent;

pub use codemode::parse_codemode_wall_time_ms;
pub use compact::is_exploration_tool_name;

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

    fn is_running(&self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }

    fn bullet_style(&self, theme: &Theme) -> Style {
        match self {
            Self::Pending | Self::Running => theme.fg(ThemeToken::Dim),
            Self::Succeeded { .. } => theme.fg(ThemeToken::Success),
            Self::Failed { .. } => theme.fg(ThemeToken::Error),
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
        let lower = tool_name.trim().to_ascii_lowercase();
        match lower.as_str() {
            "read" => Self::Read,
            "edit" | "apply_patch" => Self::Edit,
            "write" => Self::Write,
            "bash" | "powershell" => Self::Bash,
            "find" | "fffind" => Self::Find,
            "grep" | "ffgrep" => Self::Grep,
            "ls" => Self::Ls,
            "codemode" => Self::Codemode,
            "tool_search" | "tool-search" => Self::ToolSearch,
            "exec_command" | "exec-command" | "write_stdin" => Self::ExecCommand,
            "neural-search" | "neural_search" => Self::NeuralSearch,
            "session_recall" | "session-recall" | "session_search" | "session_query" => {
                Self::SessionRecall
            }
            "web-access" | "web_access" | "web_search" | "fetch_content" | "get_search_content"
            | "source_check" => Self::WebAccess,
            "condense" | "context_prune" => Self::Condense,
            "subagents" | "subagent" => Self::Subagents,
            _ if summarize::is_subagent_tool_name(&lower) => Self::Subagents,
            _ => Self::Generic,
        }
    }

    pub fn verb(self, running: bool, raw_name: &str) -> String {
        let label = match self {
            Self::Read => if running { "Reading" } else { "Read" },
            Self::Edit => if running { "Editing" } else { "Edited" },
            Self::Write => if running { "Writing" } else { "Wrote" },
            Self::Bash => if running { "Running" } else { "Ran" },
            Self::Find => if running { "Finding" } else { "Found" },
            Self::Grep => if running { "Searching" } else { "Searched" },
            Self::Ls => if running { "Listing" } else { "Listed" },
            Self::Codemode => if running { "Running codemode" } else { "Codemode" },
            Self::ToolSearch => if running { "Searching tools" } else { "Tool search" },
            Self::ExecCommand => if running { "Executing" } else { "Executed" },
            Self::NeuralSearch => if running { "Searching (neural)" } else { "Neural search" },
            Self::SessionRecall => if running { "Recalling session" } else { "Recalled" },
            Self::WebAccess => if running { "Fetching web" } else { "Web" },
            Self::Condense => if running { "Condensing" } else { "Condensed" },
            Self::Subagents => "Subagents",
            Self::Generic => {
                let clean = sanitize_untrusted(raw_name, SanitizeMode::SingleLine);
                if let Some(rest) = clean.strip_prefix("mcp__")
                    && let Some((server, tool)) = rest.split_once("__")
                    && !server.is_empty()
                    && !tool.is_empty()
                {
                    return format!("{server}/{tool}");
                }
                return if clean.is_empty() { "Tool".to_string() } else { clean.into_owned() };
            }
        };
        label.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodemodeGroupStatus {
    Running,
    Succeeded,
    Failed,
}

impl CodemodeGroupStatus {
    pub fn from_wire(raw: &str) -> Self {
        match raw {
            "running" => Self::Running,
            "error" | "cancelled" => Self::Failed,
            _ => Self::Succeeded,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodemodeSummaryGroup {
    pub id: String,
    pub summary: String,
    pub parent_group_id: Option<String>,
    pub status: CodemodeGroupStatus,
    pub sequence: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodemodeExpansionState {
    pub script: Option<bool>,
    pub output: Option<bool>,
    pub all_calls: Option<bool>,
    pub children: HashMap<String, bool>,
}

impl CodemodeExpansionState {
    pub fn is_empty(&self) -> bool {
        self.script.is_none()
            && self.output.is_none()
            && self.all_calls.is_none()
            && self.children.is_empty()
    }

    pub fn script_expanded(&self, default: bool) -> bool {
        self.script.unwrap_or(default)
    }

    pub fn output_expanded(&self, default: bool) -> bool {
        self.output.unwrap_or(default)
    }

    pub fn all_calls_expanded(&self, default: bool) -> bool {
        self.all_calls.unwrap_or(default)
    }

    pub fn child_expanded(&self, child_id: &str, default: bool) -> bool {
        self.children.get(child_id).copied().unwrap_or(default)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCardClickTarget {
    ToggleCard,
    ExplorationMember(String),
    CodemodeScript,
    CodemodeOutput,
    CodemodeEarlierCalls,
    CodemodeChild(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCardClickRegion {
    pub start_row: usize,
    pub end_row: usize,
    pub target: ToolCardClickTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactToolCard {
    pub tool_call_id: String,
    pub parent_tool_call_id: Option<String>,
    pub group_id: Option<String>,
    pub call_sequence: Option<u64>,
    pub tool_name: String,
    pub args_summary: Option<String>,
    pub tool_summary: Option<String>,
    pub codemode_script: Option<String>,
    pub codemode_groups: Vec<CodemodeSummaryGroup>,
    pub status: ToolCardStatus,
    pub background: bool,
    pub output_preview: String,
    pub diff: Option<ToolDiffPayload>,
    pub language: Option<String>,
    pub truncated: bool,
    pub total_lines: Option<usize>,
    pub expanded_override: Option<bool>,
    pub history_missing_result: bool,
    pub custom_rendered_lines: Option<Vec<String>>,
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
        let valid_ids: HashSet<String> = calls.iter().map(|c| c.tool_call_id.clone()).collect();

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
            if is_root
                && let Some(tree) = build_tree_node(id, &mut by_id, &children_map, &mut visited)
            {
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
    let children = children_map
        .get(id)
        .map(|ids| {
            ids.iter()
                .filter_map(|cid| build_tree_node(cid, by_id, children_map, visited))
                .collect()
        })
        .unwrap_or_default();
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

struct CardRenderCtx<'a> {
    pub width: usize,
    pub theme: &'a Theme,
    pub global_expanded: bool,
    pub color_cap: ColorCapability,
}

fn header_row_with_decor(
    spans: Vec<StyledSpan>,
    decor_count: usize,
    width: usize,
) -> StyledRow {
    let parts = spans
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
    build_mixed_row(parts, width, RowBreakKind::HardNewline)
}

fn wrapped_header_rows(
    spans: Vec<StyledSpan>,
    decor_count: usize,
    body_prefix: &str,
    dim: Style,
    width: usize,
) -> Vec<StyledRow> {
    if width == 0 {
        return Vec::new();
    }
    let total_w: usize = spans.iter().map(StyledSpan::display_width).sum();
    if total_w <= width {
        return vec![header_row_with_decor(spans, decor_count, width)];
    }
    let split_at = decor_count.min(spans.len());
    let mut iter = spans.into_iter();
    let first_prefix: Vec<(StyledSpan, CopySpanKind)> = iter
        .by_ref()
        .take(split_at)
        .map(|s| (s, CopySpanKind::Decoration))
        .collect();
    let content: Vec<WrapInputSpan> = iter
        .map(|s| WrapInputSpan::content(s.text, s.style))
        .collect();
    if content.is_empty() {
        let decor_spans = first_prefix.into_iter().map(|(s, _)| s).collect();
        return vec![header_row_with_decor(decor_spans, split_at, width)];
    }
    let first_pref_w: usize = first_prefix.iter().map(|(s, _)| s.display_width()).sum();
    let cont_text = format!("{body_prefix}  ");
    if first_pref_w >= width || display_width(&cont_text) >= width {
        let mut all: Vec<StyledSpan> = first_prefix.into_iter().map(|(s, _)| s).collect();
        all.extend(content.into_iter().map(|c| c.span));
        return vec![header_row_with_decor(all, split_at, width)];
    }
    let opts = WrapOptions {
        first_prefix,
        continuation_prefix: vec![(StyledSpan::new(cont_text, dim), CopySpanKind::Decoration)],
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: false,
    };
    wrap_spans(&content, width, &opts)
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

fn parse_safe_sgr_spans(line: &str, base: Style, cap: ColorCapability) -> Vec<StyledSpan> {
    let unsafe_mods = Modifiers::UNDERLINE
        .union(Modifiers::BLINK)
        .union(Modifiers::REVERSE)
        .union(Modifiers::HIDDEN)
        .union(Modifiers::STRIKETHROUGH);
    let safe_mods = Modifiers::BOLD.union(Modifiers::DIM).union(Modifiers::ITALIC);
    let base_preserved = base.modifiers.difference(safe_mods);

    let row = parse_ansi_line(line, base);
    let mut out = Vec::with_capacity(row.cells.len().max(1));
    for mut span in row.cells {
        span.text
            .retain(|ch| !(0x202a..=0x202e).contains(&(ch as u32)));
        if span.text.is_empty() {
            continue;
        }
        span.style = Style {
            fg: span.style.fg.downgrade(cap),
            bg: base.bg,
            modifiers: span.style.modifiers.difference(unsafe_mods).union(base_preserved),
        };
        span.hyperlink = None;
        out.push(span);
    }
    if out.is_empty() {
        out.push(StyledSpan::new(String::new(), base));
    }
    out
}

fn append_wrapped_plain_lines(
    lines: &[&str],
    style: Style,
    wrap_w: usize,
    opts: &WrapOptions,
    rows: &mut Vec<StyledRow>,
) {
    let mut single = [WrapInputSpan::content("", style)];
    for line in lines {
        single[0].span.text.clear();
        single[0].span.text.push_str(line);
        rows.extend(wrap_spans(&single, wrap_w, opts));
    }
}

fn append_wrapped_highlighted_lines(
    lines: &[&str],
    lang: &str,
    theme: &Theme,
    fallback_style: Style,
    wrap_w: usize,
    opts: &WrapOptions,
    rows: &mut Vec<StyledRow>,
) {
    let highlighted = highlight_lines_coherent(lines, Some(lang), theme, fallback_style);
    let mut inputs: Vec<WrapInputSpan> = Vec::new();
    for spans in highlighted {
        inputs.clear();
        inputs.extend(spans.into_iter().map(|s| WrapInputSpan::content(s.text, s.style)));
        rows.extend(wrap_spans(&inputs, wrap_w, opts));
    }
}

fn append_rail_output_rows(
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
    let wrap_w = width.max(display_width(&first_pref) + 4);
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
