use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use metis_tui_render::{CellBuffer, Rect, Style, Theme, ThemeToken, display_width, truncate_to_width};

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, MouseButton, MouseEvent, MouseKind, TextField};
use crate::ui::{
    FilterListKey, SelectorOutcome, draw_inline_panel, handle_filterable_list_key,
    handle_wheel_scroll, move_list_selection, paint_clipped, paint_selectable_row, scroll_window,
    shorten_home,
};

use super::fuzzy::fuzzy_match;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TreeFilterMode {
    #[default]
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
    ActiveBranch,
}

impl TreeFilterMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::NoTools => "no-tools",
            Self::UserOnly => "user-only",
            Self::LabeledOnly => "labeled",
            Self::All => "all",
            Self::ActiveBranch => "active-branch",
        }
    }

    pub const fn cycle(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::Default, true) => Self::NoTools,
            (Self::NoTools, true) => Self::UserOnly,
            (Self::UserOnly, true) => Self::LabeledOnly,
            (Self::LabeledOnly, true) => Self::All,
            (Self::All | Self::ActiveBranch, true) => Self::Default,
            (Self::Default, false) => Self::All,
            (Self::NoTools, false) => Self::Default,
            (Self::UserOnly, false) => Self::NoTools,
            (Self::LabeledOnly, false) => Self::UserOnly,
            (Self::All | Self::ActiveBranch, false) => Self::LabeledOnly,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub entry_id: String,
    pub parent_id: Option<String>,
    pub depth: usize,
    pub entry_type: String,
    pub role: Option<String>,
    pub timestamp: String,
    pub label: Option<String>,
    pub preview: String,
    pub is_active_branch: bool,
    pub has_children: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeSelectorAction {
    Navigate {
        entry_id: String,
        summarize: bool,
        custom_instructions: Option<String>,
    },
    SetLabel {
        entry_id: String,
        label: Option<String>,
    },
    CopyText(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeMode {
    Browse,
    EditLabel { entry_id: String },
    SummarizePrompt { entry_id: String, choice: usize },
    CustomSummarize { entry_id: String },
}

#[derive(Debug, Clone)]
pub struct TreeSelector {
    pub nodes: Vec<TreeNode>,
    pub filter: TreeFilterMode,
    pub show_timestamps: bool,
    pub folded: HashSet<String>,
    pub query: TextField,
    pub selected: usize,
    pub scroll: usize,
    label_input: TextField,
    custom_prompt_input: TextField,
    mode: TreeMode,
}

impl TreeSelector {
    pub fn new(nodes: Vec<TreeNode>) -> Self {
        Self {
            nodes,
            filter: TreeFilterMode::Default,
            show_timestamps: false,
            folded: HashSet::new(),
            query: TextField::single_line(),
            selected: 0,
            scroll: 0,
            label_input: TextField::single_line(),
            custom_prompt_input: TextField::single_line(),
            mode: TreeMode::Browse,
        }
    }

    pub fn desired_inline_height(&self, max_height: u16) -> u16 {
        (self.visible_indices().len().max(1) as u16 + 5)
            .clamp(7, 22)
            .min(max_height.max(1))
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        Rect::new(area.x, area.y, area.width, self.desired_inline_height(area.height))
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut skip_above_depth: Option<usize> = None;

        for (idx, node) in self.nodes.iter().enumerate() {
            if let Some(fold_depth) = skip_above_depth {
                if node.depth > fold_depth {
                    continue;
                }
                skip_above_depth = None;
            }
            if self.folded.contains(&node.entry_id) {
                skip_above_depth = Some(node.depth);
            }
            if self.matches_filter(node) {
                out.push(idx);
            }
        }
        out
    }

    fn matches_filter(&self, node: &TreeNode) -> bool {
        let passes_mode = match self.filter {
            TreeFilterMode::All => true,
            TreeFilterMode::Default => !matches!(
                node.entry_type.as_str(),
                "custom_metadata"
                    | "thinking_level_change"
                    | "model_change"
                    | "custom"
                    | "session"
                    | "label"
                    | "context_edit"
            ),
            TreeFilterMode::NoTools => {
                !matches!(
                    node.entry_type.as_str(),
                    "custom_metadata"
                        | "thinking_level_change"
                        | "model_change"
                        | "custom"
                        | "session"
                        | "label"
                        | "context_edit"
                        | "tool_result"
                ) && !matches!(node.role.as_deref(), Some("toolResult" | "tool"))
            }
            TreeFilterMode::UserOnly => node.role.as_deref() == Some("user"),
            TreeFilterMode::LabeledOnly => node.label.as_deref().is_some_and(|l| !l.is_empty()),
            TreeFilterMode::ActiveBranch => node.is_active_branch,
        };
        if !passes_mode {
            return false;
        }
        let q = self.query.text().trim();
        if q.is_empty() {
            return true;
        }
        let mut hay = String::new();
        if let Some(role) = node.role.as_deref() {
            hay.push_str(role);
            hay.push(' ');
        }
        if let Some(lbl) = node.label.as_deref() {
            hay.push_str(lbl);
            hay.push(' ');
        }
        hay.push_str(&node.preview);
        fuzzy_match(q, &hay).matches
    }

    pub fn is_browsing(&self) -> bool {
        matches!(self.mode, TreeMode::Browse)
    }

    pub fn is_prompting_summarize(&self) -> bool {
        matches!(self.mode, TreeMode::SummarizePrompt { .. } | TreeMode::CustomSummarize { .. })
    }

    pub fn is_editing_label(&self) -> bool {
        matches!(self.mode, TreeMode::EditLabel { .. })
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        match &self.mode {
            TreeMode::EditLabel { .. } => self.label_input.insert_str_nonempty(text),
            TreeMode::CustomSummarize { .. } => self.custom_prompt_input.insert_str_nonempty(text),
            TreeMode::Browse => {
                let changed = self.query.insert_str_nonempty(text);
                if changed {
                    self.selected = 0;
                }
                changed
            }
            TreeMode::SummarizePrompt { .. } => false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<TreeSelectorAction> {
        match &mut self.mode {
            TreeMode::EditLabel { entry_id } => {
                match self.label_input.handle_inline_edit_key(key) {
                    InlineEditEvent::Cancelled => self.mode = TreeMode::Browse,
                    InlineEditEvent::Submitted(raw) => {
                        let target_id = entry_id.clone();
                        let label = (!raw.is_empty()).then_some(raw);
                        if let Some(node) = self.nodes.iter_mut().find(|n| n.entry_id == target_id) {
                            node.label = label.clone();
                        }
                        self.mode = TreeMode::Browse;
                        return SelectorOutcome::Action(TreeSelectorAction::SetLabel {
                            entry_id: target_id,
                            label,
                        });
                    }
                    InlineEditEvent::Continue => {}
                }
                return SelectorOutcome::Handled;
            }
            TreeMode::CustomSummarize { entry_id } => {
                match self.custom_prompt_input.handle_inline_edit_key(key) {
                    InlineEditEvent::Cancelled => self.mode = TreeMode::Browse,
                    InlineEditEvent::Submitted(raw) => {
                        let target_id = entry_id.clone();
                        let custom = (!raw.trim().is_empty()).then(|| raw.trim().to_string());
                        self.mode = TreeMode::Browse;
                        return SelectorOutcome::Action(TreeSelectorAction::Navigate {
                            entry_id: target_id,
                            summarize: true,
                            custom_instructions: custom,
                        });
                    }
                    InlineEditEvent::Continue => {}
                }
                return SelectorOutcome::Handled;
            }
            TreeMode::SummarizePrompt { entry_id, choice } => {
                if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
                    self.mode = TreeMode::Browse;
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Up || key.code == KeyCode::Left {
                    *choice = choice.saturating_sub(1);
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Down || key.code == KeyCode::Right {
                    *choice = (*choice + 1).min(3);
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let target_id = entry_id.clone();
                    let picked = *choice;
                    match picked {
                        0 => {
                            self.mode = TreeMode::Browse;
                            return SelectorOutcome::Action(TreeSelectorAction::Navigate {
                                entry_id: target_id,
                                summarize: false,
                                custom_instructions: None,
                            });
                        }
                        1 => {
                            self.mode = TreeMode::Browse;
                            return SelectorOutcome::Action(TreeSelectorAction::Navigate {
                                entry_id: target_id,
                                summarize: true,
                                custom_instructions: None,
                            });
                        }
                        2 => {
                            self.custom_prompt_input.clear();
                            self.mode = TreeMode::CustomSummarize { entry_id: target_id };
                            return SelectorOutcome::Handled;
                        }
                        _ => {
                            self.mode = TreeMode::Browse;
                            return SelectorOutcome::Handled;
                        }
                    }
                }
                return SelectorOutcome::Handled;
            }
            TreeMode::Browse => {}
        }

        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            if !self.query.text().is_empty() {
                self.query.clear();
                let vis = self.visible_indices();
                self.selected = self.selected.min(vis.len().saturating_sub(1));
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Closed;
        }
        let toggle_filter = |current: TreeFilterMode, target: TreeFilterMode| {
            if current == target { TreeFilterMode::Default } else { target }
        };
        let new_filter = if key.is_ctrl('d') {
            Some(TreeFilterMode::Default)
        } else if key.is_ctrl('t') {
            Some(toggle_filter(self.filter, TreeFilterMode::NoTools))
        } else if key.is_ctrl('u') {
            Some(toggle_filter(self.filter, TreeFilterMode::UserOnly))
        } else if key.is_ctrl('l') {
            Some(toggle_filter(self.filter, TreeFilterMode::LabeledOnly))
        } else if key.is_ctrl('a') {
            Some(toggle_filter(self.filter, TreeFilterMode::All))
        } else if key.modifiers.ctrl && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O')) {
            Some(self.filter.cycle(!key.modifiers.shift))
        } else {
            None
        };
        if let Some(f) = new_filter {
            self.filter = f;
            let vis = self.visible_indices();
            self.selected = self.selected.min(vis.len().saturating_sub(1));
            return SelectorOutcome::Handled;
        }
        if key.is_shift_char('T') {
            self.show_timestamps = !self.show_timestamps;
            return SelectorOutcome::Handled;
        }
        let vis = self.visible_indices();
        if key.is_ctrl('x') {
            if let Some(&idx) = vis.get(self.selected) {
                return SelectorOutcome::Action(TreeSelectorAction::CopyText(
                    self.nodes[idx].preview.clone(),
                ));
            }
            return SelectorOutcome::Handled;
        }
        if key.is_shift_char('L') {
            if let Some(&idx) = vis.get(self.selected) {
                let node = &self.nodes[idx];
                self.label_input.set_text(node.label.clone().unwrap_or_default());
                self.mode = TreeMode::EditLabel { entry_id: node.entry_id.clone() };
            }
            return SelectorOutcome::Handled;
        }
        if (key.modifiers.ctrl || key.modifiers.alt) && key.code == KeyCode::Left {
            if let Some(&idx) = vis.get(self.selected)
                && self.nodes[idx].has_children
            {
                self.folded.insert(self.nodes[idx].entry_id.clone());
            }
            return SelectorOutcome::Handled;
        }
        if (key.modifiers.ctrl || key.modifiers.alt) && key.code == KeyCode::Right {
            if let Some(&idx) = vis.get(self.selected) {
                self.folded.remove(&self.nodes[idx].entry_id);
            }
            return SelectorOutcome::Handled;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Left if self.query.text().is_empty() => {
                    self.selected = self.selected.saturating_sub(10);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Right if self.query.text().is_empty() => {
                    if !vis.is_empty() {
                        self.selected = (self.selected + 10).min(vis.len() - 1);
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter => {
                    if let Some(&idx) = vis.get(self.selected) {
                        self.mode = TreeMode::SummarizePrompt {
                            entry_id: self.nodes[idx].entry_id.clone(),
                            choice: 0,
                        };
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Home | KeyCode::End if !self.query.text().is_empty() => {
                    let _ = self.query.handle_key(key);
                    return SelectorOutcome::Handled;
                }
                _ => {}
            }
        }
        if move_list_selection(key, vis.len(), &mut self.selected, 10) {
            return SelectorOutcome::Handled;
        }
        if self.query.handle_key(key) {
            let new_vis = self.visible_indices();
            self.selected = self.selected.min(new_vis.len().saturating_sub(1));
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let badge = format!("filter: {}", self.filter.label());
        let inner = draw_inline_panel(buf, area, "Session Tree", Some(&badge), ThemeToken::BorderAccent, theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let accent = theme.fg(ThemeToken::Accent);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let vis = self.visible_indices();
        let search_line = format!("Type to search: {}", self.query.display_text());
        paint_clipped(buf, inner.x, inner.y, inner.width, &search_line, text_s);
        let list_top = inner.y.saturating_add(1);
        let footer_h = if matches!(self.mode, TreeMode::Browse) { 1 } else { 2 };
        let list_h = usize::from(inner.height.saturating_sub(footer_h + 1).max(1));
        self.scroll = scroll_window(vis.len(), self.selected, list_h, self.scroll);

        for dy in 0..list_h {
            let v_idx = self.scroll + dy;
            let Some(&node_idx) = vis.get(v_idx) else {
                break;
            };
            let node = &self.nodes[node_idx];
            let y = list_top + dy as u16;
            let indent = "  ".repeat(node.depth.min(8));
            let branch = if node.depth > 0 { "├─ " } else { "" };
            let fold = if node.has_children {
                if self.folded.contains(&node.entry_id) { "▸ " } else { "▾ " }
            } else {
                "  "
            };
            let ts = if self.show_timestamps {
                format!("[{}] ", node.timestamp)
            } else {
                String::new()
            };
            let lbl = node
                .label
                .as_deref()
                .filter(|l| !l.is_empty())
                .map(|l| format!("[{l}] "))
                .unwrap_or_default();
            let active_dot = if node.is_active_branch { "• " } else { "  " };
            let role = node.role.as_deref().unwrap_or(&node.entry_type);
            let line = format!("{active_dot}{indent}{branch}{fold}{ts}{lbl}{role}: {}", node.preview);
            paint_selectable_row(
                buf,
                Rect::new(inner.x, y, inner.width, 1),
                &line,
                v_idx == self.selected,
                text_s,
                sel_bg,
            );
        }

        let fy = inner.bottom().saturating_sub(footer_h);
        match &self.mode {
            TreeMode::Browse => {
                paint_clipped(
                    buf,
                    inner.x,
                    fy,
                    inner.width,
                    "Ctrl+O cycle · Ctrl+D/T/U/L/A filter · Ctrl+←/→ fold · Ctrl+X copy · Enter jump",
                    dim,
                );
            }
            TreeMode::EditLabel { .. } => {
                paint_clipped(
                    buf,
                    inner.x,
                    fy,
                    inner.width,
                    &format!("Label: {} (Enter save · Esc cancel)", self.label_input.display_text()),
                    accent,
                );
            }
            TreeMode::CustomSummarize { .. } => {
                paint_clipped(
                    buf,
                    inner.x,
                    fy,
                    inner.width,
                    &format!(
                        "Custom instructions: {} (Enter run · Esc cancel)",
                        self.custom_prompt_input.display_text()
                    ),
                    accent,
                );
            }
            TreeMode::SummarizePrompt { choice, .. } => {
                let opts = ["[No summary]", "[Summarize]", "[Summarize with custom prompt]", "[Cancel]"];
                let rendered: Vec<String> = opts
                    .iter()
                    .enumerate()
                    .map(|(i, o)| if i == *choice { format!("▶ {o}") } else { (*o).to_string() })
                    .collect();
                paint_clipped(buf, inner.x, fy, inner.width, &rendered.join("  "), accent);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResumeScope {
    #[default]
    Local,
    Global,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResumeSort {
    #[default]
    Threaded,
    Recent,
    Fuzzy,
}

impl ResumeSort {
    pub const fn next(self) -> Self {
        match self {
            Self::Threaded => Self::Recent,
            Self::Recent => Self::Fuzzy,
            Self::Fuzzy => Self::Threaded,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Threaded => "Threaded",
            Self::Recent => "Recent",
            Self::Fuzzy => "Fuzzy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeSessionItem {
    pub session_id: String,
    pub name: Option<String>,
    pub cwd: String,
    pub path: String,
    pub updated_at_ms: u64,
    pub message_count: u32,
    pub preview: String,
    pub is_local: bool,
    pub parent_session_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeSelectorAction {
    Resume { session_id: String },
    Rename { session_id: String, name: String },
    Delete { session_id: String },
    ScopeChanged(ResumeScope),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResumeMode {
    Browse,
    Rename { session_id: String },
    DeleteConfirm { session_id: String },
}

#[derive(Debug, Clone)]
struct DisplaySessionRow {
    idx: usize,
    depth: usize,
    is_last: bool,
    ancestor_continues: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct ResumeSelector {
    pub sessions: Vec<ResumeSessionItem>,
    pub scope: ResumeScope,
    pub sort: ResumeSort,
    pub named_only: bool,
    pub show_paths: bool,
    pub query: TextField,
    rename_input: TextField,
    mode: ResumeMode,
    pub mutations_enabled: bool,
    pub rename_enabled: bool,
    pub delete_enabled: bool,
    pub current_session_path: Option<String>,
    pub loading: bool,
    pub status_message: Option<(String, bool)>,
    pub local_loaded: bool,
    pub global_loaded: bool,
    pub list_gen: u64,
    pub selected: usize,
    pub scroll: usize,
    last_list_area: Rect,
    last_start_index: usize,
    last_end_index: usize,
}

impl ResumeSelector {
    pub fn new(sessions: Vec<ResumeSessionItem>) -> Self {
        Self {
            sessions,
            scope: ResumeScope::Local,
            sort: ResumeSort::Threaded,
            named_only: false,
            show_paths: false,
            query: TextField::single_line(),
            rename_input: TextField::single_line(),
            mode: ResumeMode::Browse,
            mutations_enabled: true,
            rename_enabled: true,
            delete_enabled: true,
            current_session_path: None,
            loading: false,
            status_message: None,
            local_loaded: false,
            global_loaded: false,
            list_gen: 1,
            selected: 0,
            scroll: 0,
            last_list_area: Rect::default(),
            last_start_index: 0,
            last_end_index: 0,
        }
    }

    pub fn with_capabilities(mut self, rename: bool, delete: bool) -> Self {
        self.rename_enabled = rename;
        self.delete_enabled = delete;
        self.mutations_enabled = rename || delete;
        self
    }

    pub fn append_sessions(&mut self, more: Vec<ResumeSessionItem>) {
        for item in more {
            if !self.sessions.iter().any(|s| s.session_id == item.session_id) {
                self.sessions.push(item);
            }
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        let h = area.height.min(22).max(12.min(area.height));
        Rect::new(area.x, area.y, area.width, h)
    }

    fn display_rows(&self) -> Vec<DisplaySessionRow> {
        let base: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                (self.scope == ResumeScope::Global || s.is_local)
                    && (!self.named_only || s.name.as_deref().is_some_and(|n| !n.trim().is_empty()))
            })
            .map(|(i, _)| i)
            .collect();

        let q = self.query.text().trim();
        if q.is_empty() {
            if self.sort == ResumeSort::Threaded {
                return build_flattened_session_tree(&self.sessions, &base);
            }
            let mut sorted = base;
            sorted.sort_by(|&a, &b| {
                self.sessions[b].updated_at_ms.cmp(&self.sessions[a].updated_at_ms)
            });
            return sorted
                .into_iter()
                .map(|idx| DisplaySessionRow {
                    idx,
                    depth: 0,
                    is_last: true,
                    ancestor_continues: Vec::new(),
                })
                .collect();
        }

        let mut scored: Vec<(usize, i32)> = base
            .iter()
            .filter_map(|&idx| match_resume_query(&self.sessions[idx], q).map(|score| (idx, score)))
            .collect();
        match self.sort {
            ResumeSort::Fuzzy => scored.sort_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| self.sessions[b.0].updated_at_ms.cmp(&self.sessions[a.0].updated_at_ms))
            }),
            ResumeSort::Threaded | ResumeSort::Recent => scored.sort_by(|a, b| {
                self.sessions[b.0]
                    .updated_at_ms
                    .cmp(&self.sessions[a.0].updated_at_ms)
                    .then_with(|| a.1.cmp(&b.1))
            }),
        }
        scored
            .into_iter()
            .map(|(idx, _)| DisplaySessionRow {
                idx,
                depth: 0,
                is_last: true,
                ancestor_continues: Vec::new(),
            })
            .collect()
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        self.display_rows().into_iter().map(|r| r.idx).collect()
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        match &self.mode {
            ResumeMode::Rename { .. } => self.rename_input.insert_str_nonempty(text),
            ResumeMode::DeleteConfirm { .. } => false,
            ResumeMode::Browse => {
                if self.query.insert_str_nonempty(text) {
                    self.selected = 0;
                    self.scroll = 0;
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn is_confirming_delete(&self) -> bool {
        matches!(self.mode, ResumeMode::DeleteConfirm { .. })
    }

    fn is_current_session(&self, item: &ResumeSessionItem) -> bool {
        self.current_session_path
            .as_deref()
            .is_some_and(|cur| !cur.is_empty() && cur == item.path)
    }

    fn start_delete_confirm(&mut self, vis: &[usize]) {
        let Some(&idx) = vis.get(self.selected) else {
            return;
        };
        let item = &self.sessions[idx];
        if self.is_current_session(item) {
            self.status_message = Some(("Cannot delete the currently active session".to_string(), true));
            return;
        }
        self.status_message = None;
        self.mode = ResumeMode::DeleteConfirm {
            session_id: item.session_id.clone(),
        };
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ResumeSelectorAction> {
        match &self.mode {
            ResumeMode::Rename { session_id } => {
                let sid = session_id.clone();
                match self.rename_input.handle_inline_edit_key(key) {
                    InlineEditEvent::Cancelled => self.mode = ResumeMode::Browse,
                    InlineEditEvent::Submitted(name) => {
                        self.mode = ResumeMode::Browse;
                        return SelectorOutcome::Action(ResumeSelectorAction::Rename {
                            session_id: sid,
                            name,
                        });
                    }
                    InlineEditEvent::Continue => {}
                }
                return SelectorOutcome::Handled;
            }
            ResumeMode::DeleteConfirm { session_id } => {
                if key.code == KeyCode::Esc
                    || key.is_ctrl('c')
                    || key.is_plain_char('n')
                    || key.is_shift_char('N')
                {
                    self.mode = ResumeMode::Browse;
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Enter || key.is_plain_char('y') || key.is_shift_char('Y') {
                    let sid = session_id.clone();
                    self.mode = ResumeMode::Browse;
                    return SelectorOutcome::Action(ResumeSelectorAction::Delete {
                        session_id: sid,
                    });
                }
                return SelectorOutcome::Handled;
            }
            ResumeMode::Browse => {}
        }

        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            return SelectorOutcome::Closed;
        }
        self.status_message = None;
        if key.code == KeyCode::Tab || key.is_ctrl('g') {
            self.scope = match self.scope {
                ResumeScope::Local => ResumeScope::Global,
                ResumeScope::Global => ResumeScope::Local,
            };
            self.selected = 0;
            return SelectorOutcome::Action(ResumeSelectorAction::ScopeChanged(self.scope));
        }
        if key.is_ctrl('s') {
            self.sort = self.sort.next();
            self.selected = 0;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('n') {
            self.named_only = !self.named_only;
            self.selected = 0;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('p') {
            self.show_paths = !self.show_paths;
            return SelectorOutcome::Handled;
        }
        let vis = self.visible_indices();
        if self.rename_enabled && key.is_ctrl('r') {
            if let Some(&idx) = vis.get(self.selected) {
                let s = &self.sessions[idx];
                self.rename_input.set_text(s.name.clone().unwrap_or_default());
                self.mode = ResumeMode::Rename { session_id: s.session_id.clone() };
            }
            return SelectorOutcome::Handled;
        }
        if self.delete_enabled && key.is_ctrl('d') {
            self.start_delete_confirm(&vis);
            return SelectorOutcome::Handled;
        }
        if self.delete_enabled
            && key.code == KeyCode::Backspace
            && key.modifiers.ctrl
            && self.query.text().is_empty()
        {
            self.start_delete_confirm(&vis);
            return SelectorOutcome::Handled;
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            if let Some(&idx) = vis.get(self.selected) {
                return SelectorOutcome::Action(ResumeSelectorAction::Resume {
                    session_id: self.sessions[idx].session_id.clone(),
                });
            }
            return SelectorOutcome::Handled;
        }
        match handle_filterable_list_key(key, &mut self.query, vis.len(), &mut self.selected, 10) {
            FilterListKey::Navigated => SelectorOutcome::Handled,
            FilterListKey::QueryChanged => {
                self.selected = 0;
                SelectorOutcome::Handled
            }
            FilterListKey::Ignored => SelectorOutcome::Ignored,
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<ResumeSelectorAction> {
        if !matches!(self.mode, ResumeMode::Browse) {
            return SelectorOutcome::Handled;
        }
        let vis = self.visible_indices();
        if handle_wheel_scroll(event, &mut self.selected, vis.len().saturating_sub(1), 1) {
            return SelectorOutcome::Handled;
        }
        match event.kind {
            MouseKind::Press if event.button == MouseButton::Left => {
                if self.last_list_area.contains(event.x, event.y) {
                    let row = self.last_start_index + usize::from(event.y - self.last_list_area.y);
                    if row < self.last_end_index && row < vis.len() {
                        self.selected = row;
                    }
                }
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.button == MouseButton::Left => {
                if self.last_list_area.contains(event.x, event.y) {
                    let row = self.last_start_index + usize::from(event.y - self.last_list_area.y);
                    if row < self.last_end_index && let Some(&idx) = vis.get(row) {
                        self.selected = row;
                        return SelectorOutcome::Action(ResumeSelectorAction::Resume {
                            session_id: self.sessions[idx].session_id.clone(),
                        });
                    }
                }
                SelectorOutcome::Handled
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = self.modal_rect(area);
        self.render_in_rect(buf, modal, theme);
    }

    pub fn render_fullscreen(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        buf.fill_rect(area, ' ', Style::default());
        let start_y = area.y.saturating_add(u16::from(area.height > 16));
        let rect = Rect::new(area.x, start_y, area.width, area.height.saturating_sub(start_y - area.y));
        self.render_in_rect(buf, rect, theme);
    }

    fn render_in_rect(&mut self, buf: &mut CellBuffer, rect: Rect, theme: &Theme) {
        if rect.is_empty() || rect.height < 4 {
            return;
        }
        buf.fill_rect(rect, ' ', Style::default());

        let width = usize::from(rect.width);
        let accent = theme.fg(ThemeToken::Accent);
        let accent_bold = accent.bold();
        let text_s = theme.fg(ThemeToken::Text);
        let text_bold = text_s.bold();
        let muted = theme.fg(ThemeToken::Muted);
        let dim = theme.fg(ThemeToken::Dim);
        let warn = theme.fg(ThemeToken::Warning);
        let err = theme.fg(ThemeToken::Error);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let rule = "─".repeat(width);
        let mut y = rect.y;
        buf.write_str(rect.x, y, rect.right(), &rule, accent, None);
        y += 1;
        if y >= rect.bottom().saturating_sub(1) {
            return;
        }
        y += 1;

        if y < rect.bottom().saturating_sub(1) {
            let title = if self.scope == ResumeScope::Local {
                "Resume Session (Current Folder)"
            } else {
                "Resume Session (All)"
            };
            let scope_parts: Vec<(String, Style)> = if self.loading {
                vec![
                    ("○ Current Folder | ".to_string(), muted),
                    ("Loading ...".to_string(), accent),
                ]
            } else if self.scope == ResumeScope::Local {
                vec![
                    ("◉ Current Folder".to_string(), accent),
                    (" | ○ All".to_string(), muted),
                ]
            } else {
                vec![
                    ("○ Current Folder | ".to_string(), muted),
                    ("◉ All".to_string(), accent),
                ]
            };
            let name_lbl = if self.named_only { "Named" } else { "All" };
            let mut right_parts = scope_parts;
            right_parts.push(("  Name: ".to_string(), muted));
            right_parts.push((name_lbl.to_string(), accent));
            right_parts.push(("  Sort: ".to_string(), muted));
            right_parts.push((self.sort.label().to_string(), accent));
            let right_w: usize = right_parts.iter().map(|(s, _)| display_width(s)).sum();

            let avail_left = width.saturating_sub(right_w + 1);
            let left_clipped = truncate_to_width(title, avail_left, "");
            let mut x = buf.write_str(rect.x, y, rect.right(), &left_clipped, text_bold, None);
            let target_rx = rect.x + width.saturating_sub(right_w) as u16;
            if target_rx > x {
                x = target_rx;
            }
            for (seg, st) in &right_parts {
                x = buf.write_str(x, y, rect.right(), seg, *st, None);
            }
            y += 1;
        }

        if y < rect.bottom().saturating_sub(1) {
            match &self.mode {
                ResumeMode::DeleteConfirm { .. } => {
                    let msg = "Delete session? enter confirm · esc cancel";
                    buf.write_str(rect.x, y, rect.right(), &truncate_to_width(msg, width, "…"), err, None);
                    y += 2;
                }
                ResumeMode::Rename { .. } => {
                    let msg = format!("Rename: {}  (enter save · esc cancel)", self.rename_input.display_text());
                    buf.write_str(rect.x, y, rect.right(), &truncate_to_width(&msg, width, "…"), accent, None);
                    y += 2;
                }
                ResumeMode::Browse => {
                    if let Some((msg, is_err)) = &self.status_message {
                        let st = if *is_err { err } else { accent };
                        buf.write_str(rect.x, y, rect.right(), &truncate_to_width(msg, width, "…"), st, None);
                        y += 2;
                    } else {
                        let h1 = "tab scope · re:<pattern> regex · \"phrase\" exact";
                        buf.write_str(rect.x, y, rect.right(), &truncate_to_width(h1, width, "…"), muted, None);
                        y += 1;
                        if y < rect.bottom().saturating_sub(1) {
                            let path_state = if self.show_paths { "(on)" } else { "(off)" };
                            let mut parts = vec!["ctrl+s sort", "ctrl+n named"];
                            if self.delete_enabled {
                                parts.push("ctrl+d delete");
                            }
                            let path_part = format!("ctrl+p path {path_state}");
                            parts.push(&path_part);
                            if self.rename_enabled {
                                parts.push("ctrl+r rename");
                            }
                            let h2 = parts.join(" · ");
                            buf.write_str(rect.x, y, rect.right(), &truncate_to_width(&h2, width, "…"), muted, None);
                            y += 1;
                        }
                    }
                }
            }
        }

        if y < rect.bottom().saturating_sub(1) {
            y += 1;
        }
        if y < rect.bottom().saturating_sub(1) {
            let search_line = format!("> {}", self.query.display_text());
            buf.write_str(rect.x, y, rect.right(), &truncate_to_width(&search_line, width, "…"), text_s, None);
            y += 1;
        }
        if y < rect.bottom().saturating_sub(1) {
            y += 1;
        }

        let rows = self.display_rows();
        let total = rows.len();
        if total > 0 && self.selected >= total {
            self.selected = total - 1;
        }

        let remaining_rows = usize::from(rect.bottom().saturating_sub(y).saturating_sub(2));
        let max_vis = remaining_rows.clamp(1, 10);
        let now_ms = current_epoch_ms();
        let confirming_id = match &self.mode {
            ResumeMode::DeleteConfirm { session_id } => Some(session_id.as_str()),
            _ => None,
        };

        if total == 0 {
            self.last_list_area = Rect::default();
            self.last_start_index = 0;
            self.last_end_index = 0;
            if y < rect.bottom().saturating_sub(1) {
                let empty_msg = if self.loading {
                    "  Waiting for the session list…"
                } else if self.named_only {
                    if self.scope == ResumeScope::Global {
                        "  No named sessions found. Press ctrl+n to show all."
                    } else {
                        "  No named sessions in current folder. Press ctrl+n to show all, or tab to view all."
                    }
                } else if self.scope == ResumeScope::Global {
                    "  No sessions found"
                } else {
                    "  No sessions in current folder. Press tab to view all."
                };
                buf.write_str(rect.x, y, rect.right(), &truncate_to_width(empty_msg, width, "…"), muted, None);
                y += 1;
            }
        } else {
            let start = if total <= max_vis {
                0
            } else {
                self.selected.saturating_sub(max_vis / 2).min(total - max_vis)
            };
            let end = (start + max_vis).min(total);
            self.scroll = start;
            self.last_list_area = Rect::new(rect.x, y, rect.width, (end - start) as u16);
            self.last_start_index = start;
            self.last_end_index = end;

            for (row_idx, disp) in rows[start..end].iter().enumerate() {
                if y >= rect.bottom().saturating_sub(1) {
                    break;
                }
                let s = &self.sessions[disp.idx];
                let is_sel = start + row_idx == self.selected;
                let is_del = confirming_id.is_some_and(|cid| cid == s.session_id);
                let is_cur = self.is_current_session(s);
                let has_name = s.name.as_deref().is_some_and(|n| !n.trim().is_empty());

                let apply_sel = |st: Style| if is_sel { st.bg(sel_bg) } else { st };
                if is_sel {
                    buf.fill_rect(Rect::new(rect.x, y, rect.width, 1), ' ', Style::default().bg(sel_bg));
                }

                let tree_prefix = build_tree_prefix(disp);
                let raw_text = s.name.as_deref().filter(|n| !n.trim().is_empty()).unwrap_or(&s.preview);
                let norm_msg = normalize_session_text(raw_text);

                let age = format_session_age(s.updated_at_ms, now_ms);
                let mut right_part = format!("{} {age}", s.message_count);
                if self.scope == ResumeScope::Global && !s.cwd.is_empty() {
                    right_part = format!("{} {right_part}", shorten_home(&s.cwd));
                }
                if self.show_paths && !s.path.is_empty() {
                    right_part = format!("{} {right_part}", shorten_home(&s.path));
                }

                let prefix_w = display_width(&tree_prefix);
                let right_w = display_width(&right_part);
                let avail_msg = width.saturating_sub(2 + prefix_w + right_w + 2).max(10);
                let trunc_msg = truncate_to_width(&norm_msg, avail_msg, "…");

                let msg_base = if is_del {
                    err
                } else if is_cur {
                    accent
                } else if has_name {
                    warn
                } else {
                    text_s
                };
                let msg_style = apply_sel(if is_sel { msg_base.bold() } else { msg_base });

                let mut x = if is_sel {
                    buf.write_str(rect.x, y, rect.right(), "› ", apply_sel(accent_bold), None)
                } else {
                    buf.write_str(rect.x, y, rect.right(), "  ", apply_sel(text_s), None)
                };
                if !tree_prefix.is_empty() {
                    x = buf.write_str(x, y, rect.right(), &tree_prefix, apply_sel(dim), None);
                }
                let after_msg_x = buf.write_str(x, y, rect.right(), &trunc_msg, msg_style, None);
                let right_start = rect.x + width.saturating_sub(right_w) as u16;
                if right_start > after_msg_x {
                    let right_st = apply_sel(if is_del { err } else { dim });
                    buf.write_str(right_start, y, rect.right(), &right_part, right_st, None);
                }
                y += 1;
            }

            if (start > 0 || end < total) && y < rect.bottom().saturating_sub(1) {
                let scroll_text = format!("  ({}/{})", self.selected + 1, total);
                buf.write_str(rect.x, y, rect.right(), &truncate_to_width(&scroll_text, width, ""), muted, None);
                y += 1;
            }
        }

        let bottom_y = (y + 1).min(rect.bottom().saturating_sub(1));
        buf.write_str(rect.x, bottom_y, rect.right(), &rule, accent, None);
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn format_session_age(updated_at_ms: u64, now_ms: u64) -> String {
    if updated_at_ms == 0 || now_ms <= updated_at_ms {
        return "now".to_string();
    }
    let diff_ms = now_ms.saturating_sub(updated_at_ms);
    let mins = diff_ms / 60_000;
    let hours = diff_ms / 3_600_000;
    let days = diff_ms / 86_400_000;
    if mins < 1 {
        "now".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else if hours < 24 {
        format!("{hours}h")
    } else if days < 7 {
        format!("{days}d")
    } else if days < 30 {
        format!("{}w", days / 7)
    } else if days < 365 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

fn normalize_session_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn build_tree_prefix(row: &DisplaySessionRow) -> String {
    if row.depth == 0 {
        return String::new();
    }
    let mut out = String::new();
    for &cont in &row.ancestor_continues {
        out.push_str(if cont { "│  " } else { "   " });
    }
    out.push_str(if row.is_last { "└─ " } else { "├─ " });
    out
}

fn build_flattened_session_tree(sessions: &[ResumeSessionItem], indices: &[usize]) -> Vec<DisplaySessionRow> {
    let mut path_to_pos: HashMap<&str, usize> = HashMap::with_capacity(indices.len());
    for (pos, &idx) in indices.iter().enumerate() {
        let p = sessions[idx].path.as_str();
        if !p.is_empty() {
            path_to_pos.insert(p, pos);
        }
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); indices.len()];
    let mut roots: Vec<usize> = Vec::new();
    for (pos, &idx) in indices.iter().enumerate() {
        if let Some(parent_path) = sessions[idx].parent_session_path.as_deref()
            && let Some(&parent_pos) = path_to_pos.get(parent_path)
            && parent_pos != pos
        {
            children[parent_pos].push(pos);
        } else {
            roots.push(pos);
        }
    }
    let mut latest = vec![0u64; indices.len()];
    let mut visited = vec![false; indices.len()];
    fn compute_latest(
        pos: usize,
        indices: &[usize],
        sessions: &[ResumeSessionItem],
        children: &[Vec<usize>],
        latest: &mut [u64],
        visited: &mut [bool],
    ) -> u64 {
        if visited[pos] {
            return latest[pos];
        }
        visited[pos] = true;
        let mut best = sessions[indices[pos]].updated_at_ms;
        for &c in &children[pos] {
            best = best.max(compute_latest(c, indices, sessions, children, latest, visited));
        }
        latest[pos] = best;
        best
    }
    for &r in &roots {
        compute_latest(r, indices, sessions, &children, &mut latest, &mut visited);
    }
    for pos in 0..indices.len() {
        if !visited[pos] {
            roots.push(pos);
            compute_latest(pos, indices, sessions, &children, &mut latest, &mut visited);
        }
    }
    roots.sort_by(|&a, &b| latest[b].cmp(&latest[a]));
    for list in &mut children {
        list.sort_by(|&a, &b| latest[b].cmp(&latest[a]));
    }
    struct TreeWalkState {
        emitted: Vec<bool>,
        out: Vec<DisplaySessionRow>,
    }
    fn walk(
        indices: &[usize],
        children: &[Vec<usize>],
        state: &mut TreeWalkState,
        pos: usize,
        depth: usize,
        is_last: bool,
        ancestors: &[bool],
    ) {
        if state.emitted[pos] {
            return;
        }
        state.emitted[pos] = true;
        state.out.push(DisplaySessionRow {
            idx: indices[pos],
            depth,
            is_last,
            ancestor_continues: ancestors.to_vec(),
        });
        let kids = &children[pos];
        for (i, &kid) in kids.iter().enumerate() {
            let mut next_anc = ancestors.to_vec();
            if depth > 0 {
                next_anc.push(!is_last);
            }
            walk(indices, children, state, kid, depth + 1, i + 1 == kids.len(), &next_anc);
        }
    }
    let mut state = TreeWalkState {
        emitted: vec![false; indices.len()],
        out: Vec::with_capacity(indices.len()),
    };
    for (i, &r) in roots.iter().enumerate() {
        walk(indices, &children, &mut state, r, 0, i + 1 == roots.len(), &[]);
    }
    state.out
}

fn match_resume_query(session: &ResumeSessionItem, query: &str) -> Option<i32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    let name_lower = session.name.as_deref().unwrap_or("").to_lowercase();
    let preview_lower = session.preview.to_lowercase();
    let cwd_lower = session.cwd.to_lowercase();
    let id_lower = session.session_id.to_lowercase();

    if let Some(pat) = trimmed.strip_prefix("re:") {
        let pat_trimmed = pat.trim().to_lowercase();
        if pat_trimmed.is_empty() {
            return None;
        }
        if simple_regex_match(&pat_trimmed, &name_lower) {
            return Some(0);
        }
        if simple_regex_match(&pat_trimmed, &id_lower)
            || simple_regex_match(&pat_trimmed, &preview_lower)
            || simple_regex_match(&pat_trimmed, &cwd_lower)
        {
            return Some(1_000_000);
        }
        return None;
    }

    let tokens = tokenize_resume_query(trimmed);
    let mut total = 0i32;
    for (is_phrase, tok) in tokens {
        let tok_lower = tok.to_lowercase();
        let score = if name_lower.contains(&tok_lower) {
            let m = fuzzy_match(&tok_lower, &name_lower);
            if m.matches { (m.score * 10.0) as i32 } else { 0 }
        } else if id_lower.contains(&tok_lower)
            || preview_lower.contains(&tok_lower)
            || cwd_lower.contains(&tok_lower)
        {
            1_000_000
        } else if !is_phrase {
            let best_fuzzy = [name_lower.as_str(), cwd_lower.as_str()]
                .into_iter()
                .filter_map(|field| {
                    let m = fuzzy_match(&tok_lower, field);
                    m.matches.then_some((m.score * 10.0) as i32)
                })
                .min()?;
            2_000_000 + best_fuzzy
        } else {
            return None;
        };
        total = total.saturating_add(score);
    }
    Some(total)
}

fn tokenize_resume_query(query: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut in_quote = false;
    for ch in query.chars() {
        if ch == '"' {
            let trimmed = buf.trim().to_string();
            buf.clear();
            if !trimmed.is_empty() {
                out.push((in_quote, trimmed));
            }
            in_quote = !in_quote;
        } else if !in_quote && ch.is_whitespace() {
            let trimmed = buf.trim().to_string();
            buf.clear();
            if !trimmed.is_empty() {
                out.push((false, trimmed));
            }
        } else {
            buf.push(ch);
        }
    }
    if in_quote {
        return query
            .split_whitespace()
            .map(|s| (false, s.to_string()))
            .collect();
    }
    let trimmed = buf.trim().to_string();
    if !trimmed.is_empty() {
        out.push((false, trimmed));
    }
    out
}

const MAX_REGEX_STEPS: usize = 10_000;

fn simple_regex_match(pattern: &str, text: &str) -> bool {
    pattern.split('|').any(|branch| simple_regex_branch(branch, text))
}

fn simple_regex_branch(branch: &str, text: &str) -> bool {
    let anchored_start = branch.starts_with('^');
    let body = branch.strip_prefix('^').unwrap_or(branch);
    let anchored_end = body.ends_with('$');
    let core = body.strip_suffix('$').unwrap_or(body);
    let pat: Vec<char> = core.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let mut budget = MAX_REGEX_STEPS;
    if anchored_start {
        match_here(&pat, &txt, anchored_end, &mut budget)
    } else {
        (0..=txt.len()).any(|start| budget > 0 && match_here(&pat, &txt[start..], anchored_end, &mut budget))
    }
}

fn match_here(pat: &[char], txt: &[char], anchored_end: bool, budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    if pat.is_empty() {
        return !anchored_end || txt.is_empty();
    }
    if pat.len() >= 2 && matches!(pat[1], '*' | '+' | '?') {
        let ch = pat[0];
        let quant = pat[1];
        let rest = &pat[2..];
        if quant == '?' {
            if !txt.is_empty()
                && (ch == '.' || txt[0] == ch)
                && match_here(rest, &txt[1..], anchored_end, budget)
            {
                return true;
            }
            return match_here(rest, txt, anchored_end, budget);
        }
        let min = usize::from(quant == '+');
        let mut count = 0usize;
        while count < txt.len() && (ch == '.' || txt[count] == ch) {
            count += 1;
        }
        for n in (min..=count).rev() {
            if *budget == 0 {
                return false;
            }
            if match_here(rest, &txt[n..], anchored_end, budget) {
                return true;
            }
        }
        return false;
    }
    if !txt.is_empty() && (pat[0] == '.' || pat[0] == txt[0]) {
        return match_here(&pat[1..], &txt[1..], anchored_end, budget);
    }
    false
}
