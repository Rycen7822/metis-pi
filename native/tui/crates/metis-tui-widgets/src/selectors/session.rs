use std::collections::HashSet;

use metis_tui_render::{CellBuffer, Rect, Theme, ThemeToken};

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, TextField};
use crate::ui::{
    SelectorOutcome, centered_rect, draw_panel_box, move_list_selection, paint_clipped,
    paint_selectable_row, scroll_window, shorten_home,
};

use super::fuzzy::fuzzy_filter_indices_into;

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
    Navigate { entry_id: String, summarize: bool },
    SetLabel { entry_id: String, label: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeMode {
    Browse,
    EditLabel { entry_id: String },
    SummarizePrompt { entry_id: String, choice: usize },
}

#[derive(Debug, Clone)]
pub struct TreeSelector {
    pub nodes: Vec<TreeNode>,
    pub filter: TreeFilterMode,
    pub show_timestamps: bool,
    pub folded: HashSet<String>,
    pub selected: usize,
    pub scroll: usize,
    label_input: TextField,
    mode: TreeMode,
}

impl TreeSelector {
    pub fn new(nodes: Vec<TreeNode>) -> Self {
        Self {
            nodes,
            filter: TreeFilterMode::Default,
            show_timestamps: false,
            folded: HashSet::new(),
            selected: 0,
            scroll: 0,
            label_input: TextField::single_line(),
            mode: TreeMode::Browse,
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(96), area.height.min(26))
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
        match self.filter {
            TreeFilterMode::All => true,
            TreeFilterMode::Default => node.entry_type != "custom_metadata",
            TreeFilterMode::NoTools => {
                !matches!(node.role.as_deref(), Some("toolResult" | "tool"))
                    && node.entry_type != "tool_result"
            }
            TreeFilterMode::UserOnly => node.role.as_deref() == Some("user"),
            TreeFilterMode::LabeledOnly => node.label.as_deref().is_some_and(|l| !l.is_empty()),
            TreeFilterMode::ActiveBranch => node.is_active_branch,
        }
    }

    pub fn is_prompting_summarize(&self) -> bool {
        matches!(self.mode, TreeMode::SummarizePrompt { .. })
    }

    pub fn is_editing_label(&self) -> bool {
        matches!(self.mode, TreeMode::EditLabel { .. })
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if matches!(self.mode, TreeMode::EditLabel { .. }) {
            self.label_input.insert_str_nonempty(text)
        } else {
            false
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
            TreeMode::SummarizePrompt { entry_id, choice } => {
                if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                    self.mode = TreeMode::Browse;
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Up || key.code == KeyCode::Left {
                    *choice = choice.saturating_sub(1);
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Down || key.code == KeyCode::Right {
                    *choice = (*choice + 1).min(2);
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let target_id = entry_id.clone();
                    let picked = *choice;
                    self.mode = TreeMode::Browse;
                    return match picked {
                        0 => SelectorOutcome::Action(TreeSelectorAction::Navigate {
                            entry_id: target_id,
                            summarize: true,
                        }),
                        1 => SelectorOutcome::Action(TreeSelectorAction::Navigate {
                            entry_id: target_id,
                            summarize: false,
                        }),
                        _ => SelectorOutcome::Handled,
                    };
                }
                return SelectorOutcome::Handled;
            }
            TreeMode::Browse => {}
        }

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        let new_filter = if key.is_ctrl('d') {
            Some(TreeFilterMode::Default)
        } else if key.is_ctrl('t') {
            Some(TreeFilterMode::NoTools)
        } else if key.is_ctrl('u') {
            Some(TreeFilterMode::UserOnly)
        } else if key.is_ctrl('l') {
            Some(TreeFilterMode::LabeledOnly)
        } else if key.is_ctrl('a') {
            Some(TreeFilterMode::All)
        } else if key.is_ctrl('o') {
            Some(TreeFilterMode::ActiveBranch)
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
        if key.is_shift_char('L') {
            if let Some(&idx) = vis.get(self.selected) {
                let node = &self.nodes[idx];
                self.label_input.set_text(node.label.clone().unwrap_or_default());
                self.mode = TreeMode::EditLabel { entry_id: node.entry_id.clone() };
            }
            return SelectorOutcome::Handled;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Left => {
                    if let Some(&idx) = vis.get(self.selected)
                        && self.nodes[idx].has_children
                    {
                        self.folded.insert(self.nodes[idx].entry_id.clone());
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Right => {
                    if let Some(&idx) = vis.get(self.selected) {
                        self.folded.remove(&self.nodes[idx].entry_id);
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Char(' ') => {
                    if let Some(&idx) = vis.get(self.selected)
                        && self.nodes[idx].has_children
                    {
                        let id = self.nodes[idx].entry_id.clone();
                        if !self.folded.remove(&id) {
                            self.folded.insert(id);
                        }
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
                _ => {}
            }
        }
        if move_list_selection(key, vis.len(), &mut self.selected, 10) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = self.modal_rect(area);
        let badge = format!("filter: {}", self.filter.label());
        let inner = draw_panel_box(buf, modal, "Session Tree", Some(&badge), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let accent = theme.fg(ThemeToken::Accent);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let vis = self.visible_indices();
        let footer_h = if matches!(self.mode, TreeMode::Browse) { 1 } else { 2 };
        let list_h = usize::from(inner.height.saturating_sub(footer_h).max(1));
        self.scroll = scroll_window(vis.len(), self.selected, list_h, self.scroll);

        for dy in 0..list_h {
            let v_idx = self.scroll + dy;
            let Some(&node_idx) = vis.get(v_idx) else {
                break;
            };
            let node = &self.nodes[node_idx];
            let y = inner.y + dy as u16;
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
            let role = node.role.as_deref().unwrap_or(&node.entry_type);
            let line = format!("{indent}{branch}{fold}{ts}{lbl}{role}: {}", node.preview);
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
                    "Ctrl+D/T/U/L/A/O filter · ←/→ fold · Shift+L label · Shift+T time · Enter jump",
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
            TreeMode::SummarizePrompt { choice, .. } => {
                let opts = ["[Summarize branch]", "[Jump without summary]", "[Cancel]"];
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
    Recent,
    Name,
    Messages,
}

impl ResumeSort {
    pub const fn next(self) -> Self {
        match self {
            Self::Recent => Self::Name,
            Self::Name => Self::Messages,
            Self::Messages => Self::Recent,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Name => "name",
            Self::Messages => "messages",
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
    pub local_loaded: bool,
    pub global_loaded: bool,
    pub list_gen: u64,
    pub selected: usize,
    pub scroll: usize,
}

impl ResumeSelector {
    pub fn new(sessions: Vec<ResumeSessionItem>) -> Self {
        Self {
            sessions,
            scope: ResumeScope::Local,
            sort: ResumeSort::Recent,
            named_only: false,
            show_paths: false,
            query: TextField::single_line(),
            rename_input: TextField::single_line(),
            mode: ResumeMode::Browse,
            mutations_enabled: true,
            local_loaded: false,
            global_loaded: false,
            list_gen: 1,
            selected: 0,
            scroll: 0,
        }
    }

    pub fn with_mutations_enabled(mut self, enabled: bool) -> Self {
        self.mutations_enabled = enabled;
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
        centered_rect(area, area.width.min(96), area.height.min(24))
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        let mut base: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                (self.scope == ResumeScope::Global || s.is_local)
                    && (!self.named_only || s.name.as_deref().is_some_and(|n| !n.trim().is_empty()))
            })
            .map(|(i, _)| i)
            .collect();

        match self.sort {
            ResumeSort::Recent => base.sort_by(|&a, &b| {
                self.sessions[b].updated_at_ms.cmp(&self.sessions[a].updated_at_ms)
            }),
            ResumeSort::Name => base.sort_by(|&a, &b| {
                let na = self.sessions[a].name.as_deref().unwrap_or(&self.sessions[a].session_id);
                let nb = self.sessions[b].name.as_deref().unwrap_or(&self.sessions[b].session_id);
                na.to_lowercase().cmp(&nb.to_lowercase())
            }),
            ResumeSort::Messages => base.sort_by(|&a, &b| {
                self.sessions[b].message_count.cmp(&self.sessions[a].message_count)
            }),
        }

        let q = self.query.text().trim();
        if q.is_empty() {
            return base;
        }
        let filtered = fuzzy_filter_indices_into(&base, q, |&idx, buf| {
            let s = &self.sessions[idx];
            if let Some(name) = s.name.as_deref() {
                buf.push_str(name);
            }
            buf.push(' ');
            buf.push_str(&s.preview);
            buf.push(' ');
            buf.push_str(&s.cwd);
            buf.push(' ');
            buf.push_str(&s.session_id);
        });
        filtered.into_iter().map(|pos| base[pos]).collect()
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
                if key.code == KeyCode::Esc || key.is_plain_char('n') || key.is_plain_char('N') {
                    self.mode = ResumeMode::Browse;
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Enter || key.is_plain_char('y') || key.is_plain_char('Y') {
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

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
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
        if self.mutations_enabled && key.is_ctrl('r') {
            if let Some(&idx) = vis.get(self.selected) {
                let s = &self.sessions[idx];
                self.rename_input.set_text(s.name.clone().unwrap_or_default());
                self.mode = ResumeMode::Rename { session_id: s.session_id.clone() };
            }
            return SelectorOutcome::Handled;
        }
        if self.mutations_enabled && key.is_ctrl('d') {
            if let Some(&idx) = vis.get(self.selected) {
                self.mode = ResumeMode::DeleteConfirm {
                    session_id: self.sessions[idx].session_id.clone(),
                };
            }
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
        if move_list_selection(key, vis.len(), &mut self.selected, 10) {
            return SelectorOutcome::Handled;
        }
        if self.query.handle_key(key) {
            self.selected = 0;
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = self.modal_rect(area);
        let scope_lbl = if self.scope == ResumeScope::Local { "local" } else { "global" };
        let badge = format!(
            "{scope_lbl} · sort:{}{}",
            self.sort.label(),
            if self.named_only { " · named" } else { "" }
        );
        let inner = draw_panel_box(buf, modal, "Resume Session", Some(&badge), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let warn = theme.fg(ThemeToken::Warning).bold();
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("> {}", self.query.display_text()), text_s);
        if inner.height < 2 {
            return;
        }
        let vis = self.visible_indices();
        let list_y = inner.y + 1;
        let list_h = usize::from(inner.height.saturating_sub(2).max(1));
        self.scroll = scroll_window(vis.len(), self.selected, list_h, self.scroll);

        for dy in 0..list_h {
            let v_idx = self.scroll + dy;
            let Some(&idx) = vis.get(v_idx) else {
                break;
            };
            let s = &self.sessions[idx];
            let y = list_y + dy as u16;
            let title = s.name.as_deref().unwrap_or(&s.preview);
            let extra = if self.show_paths {
                format!(" · {}", shorten_home(&s.path))
            } else {
                String::new()
            };
            let line = format!("{title} ({} msgs){extra}", s.message_count);
            paint_selectable_row(
                buf,
                Rect::new(inner.x, y, inner.width, 1),
                &line,
                v_idx == self.selected,
                text_s,
                sel_bg,
            );
        }

        if inner.height >= 3 {
            let fy = inner.bottom() - 1;
            match &self.mode {
                ResumeMode::Browse => {
                    let footer = if self.mutations_enabled {
                        "Tab scope · Ctrl+S sort · Ctrl+N named · Ctrl+P path · Ctrl+R rename · Ctrl+D delete"
                    } else {
                        "Tab scope · Ctrl+S sort · Ctrl+N named · Ctrl+P path · Enter resume"
                    };
                    paint_clipped(buf, inner.x, fy, inner.width, footer, dim);
                }
                ResumeMode::Rename { .. } => {
                    paint_clipped(
                        buf,
                        inner.x,
                        fy,
                        inner.width,
                        &format!("Rename: {} (Enter save · Esc cancel)", self.rename_input.display_text()),
                        warn,
                    );
                }
                ResumeMode::DeleteConfirm { session_id } => {
                    paint_clipped(
                        buf,
                        inner.x,
                        fy,
                        inner.width,
                        &format!("Delete session {session_id}? [y/Enter] confirm · [n/Esc] cancel"),
                        warn,
                    );
                }
            }
        }
    }
}
