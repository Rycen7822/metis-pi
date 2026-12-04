//! Unified Pi fuzzy matcher (`fuzzy.ts` parity), built-in selectors/modals
//! (`/model`, `/thinking`, `/scoped-models`, `/tree`, `/resume`, `/settings`,
//! `/login`, `/logout`, `/hotkeys`, `/session`), `Ctrl+Shift+F` `SearchOverlay`,
//! and `!` / `!!` `BashExecutionCard`.

use std::collections::HashSet;

use metis_tui_render::{
    CellBuffer, CopySpanKind, Rect, RowBreakKind, SanitizeMode, SearchMatch, Style, StyledRow,
    StyledSpan, Theme, ThemeToken, WrapInputSpan, WrapOptions, display_width, sanitize_untrusted,
    truncate_to_width, wrap_spans,
};
use serde_json::{Value, json};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    HitTarget, centered_rect, decoration_row, draw_panel_box, format_duration_ms, format_pct,
    format_tokens_compact, hit_test, paint_clipped, paint_scrollbar, scroll_window, shorten_home,
};

// ---------------------------------------------------------------------------
// Unified Fuzzy Filter (`pi-tui/src/fuzzy.ts` exact scoring & swap parity)
// ---------------------------------------------------------------------------

/// Result of matching a single fuzzy query token against a candidate string.
/// Lower `score` means a better match (exact match gets `-100.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

fn is_word_boundary_prev(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '-' | '_' | '.' | '/' | ':')
}

fn score_positions(text_chars: &[char], positions: &[usize]) -> f64 {
    let mut score = 0.0f64;
    let mut last_idx: Option<usize> = None;
    let mut consecutive = 0usize;

    for &i in positions {
        if last_idx == Some(i.wrapping_sub(1)) && i > 0 {
            consecutive += 1;
            score -= (consecutive as f64) * 5.0;
        } else {
            consecutive = 0;
            if let Some(prev) = last_idx {
                score += ((i - prev - 1) as f64) * 2.0;
            }
        }
        if i == 0 || is_word_boundary_prev(text_chars[i - 1]) {
            score -= 10.0;
        }
        score += (i as f64) * 0.1;
        last_idx = Some(i);
    }
    score
}

fn match_query_chars(query: &[char], text: &[char]) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch { matches: true, score: 0.0 };
    }
    if query.len() > text.len() {
        return FuzzyMatch { matches: false, score: 0.0 };
    }

    let mut positions = Vec::with_capacity(query.len());
    let mut search_from = 0usize;
    for &qc in query {
        let Some(rel) = text[search_from..].iter().position(|&tc| tc == qc) else {
            return FuzzyMatch { matches: false, score: 0.0 };
        };
        let pos = search_from + rel;
        positions.push(pos);
        search_from = pos + 1;
    }

    let mut score = score_positions(text, &positions);

    // Also evaluate every contiguous occurrence so a greedy match across an earlier
    // prefix (e.g. "opus" in "openrouter/anthropic/claude-opus") never loses to a contiguous hit.
    let qlen = query.len();
    for start in 0..=text.len() - qlen {
        if &text[start..start + qlen] == query {
            for (k, slot) in positions.iter_mut().enumerate() {
                *slot = start + k;
            }
            score = score.min(score_positions(text, &positions));
        }
    }

    if query == text {
        score -= 100.0;
    }
    FuzzyMatch { matches: true, score }
}

fn swap_alpha_digits(lower: &str) -> Option<String> {
    let bytes = lower.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes[0].is_ascii_lowercase() {
        let split = bytes.iter().position(|b| !b.is_ascii_lowercase())?;
        if split < bytes.len() && bytes[split..].iter().all(u8::is_ascii_digit) {
            return Some(format!("{}{}", &lower[split..], &lower[..split]));
        }
    } else if bytes[0].is_ascii_digit() {
        let split = bytes.iter().position(|b| !b.is_ascii_digit())?;
        if split < bytes.len() && bytes[split..].iter().all(u8::is_ascii_lowercase) {
            return Some(format!("{}{}", &lower[split..], &lower[..split]));
        }
    }
    None
}

/// Fuzzy-match `query` against `text` with greedy + contiguous + alpha/digit swap (`4o`<->`o4`).
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let q_lower = query.to_lowercase();
    let t_lower = text.to_lowercase();
    let q_chars: Vec<char> = q_lower.chars().collect();
    let t_chars: Vec<char> = t_lower.chars().collect();

    let primary = match_query_chars(&q_chars, &t_chars);
    if primary.matches {
        return primary;
    }
    let Some(swapped) = swap_alpha_digits(&q_lower) else {
        return primary;
    };
    let s_chars: Vec<char> = swapped.chars().collect();
    let swapped_match = match_query_chars(&s_chars, &t_chars);
    if !swapped_match.matches {
        return primary;
    }
    FuzzyMatch {
        matches: true,
        score: swapped_match.score + 5.0,
    }
}

/// Filter and rank item indices by multi-token (whitespace or `/`) fuzzy quality (best first).
pub fn fuzzy_filter_indices<T>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..items.len()).collect();
    }
    let tokens: Vec<&str> = trimmed
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return (0..items.len()).collect();
    }

    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let text = get_text(item);
        let mut total = 0.0f64;
        let mut all_ok = true;
        for token in &tokens {
            let m = fuzzy_match(token, &text);
            if m.matches {
                total += m.score;
            } else {
                all_ok = false;
                break;
            }
        }
        if all_ok {
            scored.push((idx, total));
        }
    }
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}

/// Filter and clone items sorted by fuzzy match quality.
pub fn fuzzy_filter<T: Clone>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<T> {
    fuzzy_filter_indices(items, query, get_text)
        .into_iter()
        .map(|i| items[i].clone())
        .collect()
}

// ---------------------------------------------------------------------------
// Unified Selector Outcome
// ---------------------------------------------------------------------------

/// Standard return envelope for all selectors and overlays.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectorOutcome<A> {
    Ignored,
    Handled,
    Action(A),
    Closed,
}

// ---------------------------------------------------------------------------
// 1. ModelSelector (`/model`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    pub provider: String,
    pub model_id: String,
    pub display_name: String,
    pub context_window: Option<u64>,
    pub input_cost_per_m: Option<f64>,
    pub output_cost_per_m: Option<f64>,
    pub is_subscription: bool,
    pub is_current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSelectorAction {
    Select {
        provider: String,
        model_id: String,
        persist: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ModelSelector {
    pub items: Vec<ModelChoice>,
    pub query: TextField,
    filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    row_targets: Vec<HitTarget<usize>>,
}

impl ModelSelector {
    pub fn new(items: Vec<ModelChoice>) -> Self {
        let selected = items.iter().position(|m| m.is_current).unwrap_or(0);
        let filtered = (0..items.len()).collect();
        Self {
            items,
            query: TextField::single_line(),
            filtered,
            selected,
            scroll: 0,
            row_targets: Vec::new(),
        }
    }

    pub fn filtered_len(&self) -> usize {
        self.filtered.len()
    }

    pub fn selected_choice(&self) -> Option<&ModelChoice> {
        self.filtered.get(self.selected).and_then(|&i| self.items.get(i))
    }

    fn refilter(&mut self) {
        self.filtered = fuzzy_filter_indices(&self.items, self.query.text(), |m| {
            format!("{} {} {}", m.provider, m.model_id, m.display_name)
        });
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
        self.scroll = 0;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ModelSelectorAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        if key.is_ctrl('s') {
            return self.confirm(true);
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            return self.confirm(false);
        }
        if move_list_selection(key, self.filtered.len(), &mut self.selected, 10) {
            return SelectorOutcome::Handled;
        }
        if self.query.handle_key(key) {
            self.refilter();
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<ModelSelectorAction> {
        match event.kind {
            MouseKind::WheelUp => {
                self.selected = self.selected.saturating_sub(3);
                SelectorOutcome::Handled
            }
            MouseKind::WheelDown => {
                if !self.filtered.is_empty() {
                    self.selected = (self.selected + 3).min(self.filtered.len() - 1);
                }
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.is_plain_left() => {
                if let Some(&idx) = hit_test(&self.row_targets, event.x, event.y) {
                    self.selected = idx;
                    return self.confirm(false);
                }
                SelectorOutcome::Ignored
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    fn confirm(&self, persist: bool) -> SelectorOutcome<ModelSelectorAction> {
        let Some(choice) = self.selected_choice() else {
            return SelectorOutcome::Handled;
        };
        SelectorOutcome::Action(ModelSelectorAction::Select {
            provider: choice.provider.clone(),
            model_id: choice.model_id.clone(),
            persist,
        })
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.row_targets.clear();
        let modal = centered_rect(area, area.width.min(92), area.height.min(24));
        let inner = draw_panel_box(
            buf,
            modal,
            "Select Model",
            Some("Enter select · Ctrl+S save default"),
            theme,
        );
        if inner.is_empty() {
            return;
        }
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        let accent = Style::new().fg(theme.color(ThemeToken::Accent));

        // Search input row.
        let search_line = format!("> {}", self.query.display_text());
        paint_clipped(buf, inner.x, inner.y, inner.width, &search_line, text_s);
        if inner.height < 2 {
            return;
        }

        let list_y = inner.y + 1;
        let list_h = usize::from(inner.height.saturating_sub(2).max(1));
        let list_w = inner.width.saturating_sub(1).max(1);
        self.scroll = scroll_window(self.filtered.len(), self.selected, list_h, self.scroll);

        if self.filtered.is_empty() {
            paint_clipped(buf, inner.x, list_y, list_w, "No matching models", dim);
        } else {
            for dy in 0..list_h {
                let idx = self.scroll + dy;
                let Some(&item_idx) = self.filtered.get(idx) else {
                    break;
                };
                let item = &self.items[item_idx];
                let y = list_y + dy as u16;
                let is_sel = idx == self.selected;
                let row_style = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
                if is_sel {
                    buf.fill_rect(Rect::new(inner.x, y, list_w, 1), ' ', row_style);
                }
                let marker = if item.is_current { "● " } else { "  " };
                let mut badges = vec![item.provider.clone()];
                if item.is_subscription {
                    badges.push("sub".to_string());
                }
                if let Some(ctx) = item.context_window {
                    badges.push(format!("ctx {}", format_tokens_compact(ctx)));
                }
                if let (Some(inp), Some(out)) = (item.input_cost_per_m, item.output_cost_per_m) {
                    badges.push(format!("${inp:.2}/${out:.2}"));
                }
                let line = format!("{marker}{}  [{}]", item.model_id, badges.join(" · "));
                paint_clipped(buf, inner.x, y, list_w, &line, row_style);
                self.row_targets.push(HitTarget::new(Rect::new(inner.x, y, list_w, 1), idx));
            }
            paint_scrollbar(
                buf,
                Rect::new(inner.x, list_y, inner.width, list_h as u16),
                self.filtered.len(),
                list_h,
                self.scroll,
                theme,
            );
        }

        if inner.height >= 3 {
            let footer_y = inner.bottom() - 1;
            let count = format!("{}/{} models · Esc close", self.filtered.len(), self.items.len());
            paint_clipped(buf, inner.x, footer_y, inner.width, &count, accent.dim());
        }
    }
}

// ---------------------------------------------------------------------------
// 2. ThinkingSelector (`/thinking`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingLevelChoice {
    pub level: String,
    pub description: String,
    pub is_current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkingSelectorAction {
    Select { level: String, persist: bool },
}

#[derive(Debug, Clone)]
pub struct ThinkingSelector {
    pub items: Vec<ThinkingLevelChoice>,
    pub selected: usize,
    row_targets: Vec<HitTarget<usize>>,
}

impl ThinkingSelector {
    pub fn default_levels(current: &str) -> Self {
        let defs = [
            ("off", "No explicit reasoning"),
            ("minimal", "Minimal reasoning budget"),
            ("low", "Fast reasoning for straightforward tasks"),
            ("medium", "Balanced reasoning depth"),
            ("high", "Deep reasoning for complex work"),
            ("xhigh", "Extended high-depth reasoning"),
            ("max", "Maximum available reasoning budget"),
        ];
        let items = defs
            .into_iter()
            .map(|(lvl, desc)| ThinkingLevelChoice {
                level: lvl.to_string(),
                description: desc.to_string(),
                is_current: lvl.eq_ignore_ascii_case(current),
            })
            .collect();
        Self::new(items)
    }

    pub fn new(items: Vec<ThinkingLevelChoice>) -> Self {
        let selected = items.iter().position(|i| i.is_current).unwrap_or(0);
        Self { items, selected, row_targets: Vec::new() }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ThinkingSelectorAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        if key.is_ctrl('s') {
            return self.confirm(true);
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            return self.confirm(false);
        }
        if move_list_selection(key, self.items.len(), &mut self.selected, 5) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<ThinkingSelectorAction> {
        if event.kind == MouseKind::Click
            && event.is_plain_left()
            && let Some(&idx) = hit_test(&self.row_targets, event.x, event.y)
        {
            self.selected = idx;
            return self.confirm(false);
        }
        SelectorOutcome::Ignored
    }

    fn confirm(&self, persist: bool) -> SelectorOutcome<ThinkingSelectorAction> {
        let Some(item) = self.items.get(self.selected) else {
            return SelectorOutcome::Handled;
        };
        SelectorOutcome::Action(ThinkingSelectorAction::Select {
            level: item.level.clone(),
            persist,
        })
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.row_targets.clear();
        let h = (self.items.len() as u16 + 4).min(area.height);
        let modal = centered_rect(area, area.width.min(64), h);
        let inner = draw_panel_box(
            buf,
            modal,
            "Thinking Level",
            Some("Enter apply · Ctrl+S save"),
            theme,
        );
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        for (idx, item) in self.items.iter().enumerate() {
            let y = inner.y + idx as u16;
            if y >= inner.bottom() {
                break;
            }
            let is_sel = idx == self.selected;
            let st = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
            if is_sel {
                buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
            }
            let mark = if item.is_current { "●" } else { " " };
            let line = format!("{mark} {:<8} {}", item.level, item.description);
            paint_clipped(buf, inner.x, y, inner.width, &line, st);
            self.row_targets.push(HitTarget::new(Rect::new(inner.x, y, inner.width, 1), idx));
        }
    }
}

// ---------------------------------------------------------------------------
// 3. ScopedModelsSelector (`/scoped-models`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedModelEntry {
    pub provider: String,
    pub model_id: String,
    pub enabled: bool,
}

impl ScopedModelEntry {
    pub fn qualified_id(&self) -> String {
        format!("{}/{}", self.provider, self.model_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedModelsAction {
    Save { models: Vec<String> },
}

#[derive(Debug, Clone)]
pub struct ScopedModelsSelector {
    pub items: Vec<ScopedModelEntry>,
    pub query: TextField,
    filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
}

impl ScopedModelsSelector {
    pub fn new(items: Vec<ScopedModelEntry>) -> Self {
        let filtered = (0..items.len()).collect();
        Self {
            items,
            query: TextField::single_line(),
            filtered,
            selected: 0,
            scroll: 0,
        }
    }

    pub fn enabled_models(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|m| m.enabled)
            .map(ScopedModelEntry::qualified_id)
            .collect()
    }

    fn refilter(&mut self) {
        self.filtered = fuzzy_filter_indices(&self.items, self.query.text(), |m| {
            format!("{} {}", m.provider, m.model_id)
        });
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
    }

    pub fn toggle_current(&mut self) -> bool {
        if let Some(&idx) = self.filtered.get(self.selected)
            && let Some(item) = self.items.get_mut(idx)
        {
            item.enabled = !item.enabled;
            return true;
        }
        false
    }

    /// Toggle all models belonging to the selected model's provider group.
    pub fn toggle_provider_group(&mut self) -> bool {
        let Some(&idx) = self.filtered.get(self.selected) else {
            return false;
        };
        let provider = self.items[idx].provider.clone();
        let any_disabled = self
            .items
            .iter()
            .any(|m| m.provider == provider && !m.enabled);
        for item in &mut self.items {
            if item.provider == provider {
                item.enabled = any_disabled;
            }
        }
        true
    }

    /// Reorder the currently selected item up (`delta = -1`) or down (`delta = 1`) when unfiltered.
    pub fn reorder_selected(&mut self, delta: isize) -> bool {
        if !self.query.text().trim().is_empty() || self.items.len() < 2 {
            return false;
        }
        let target = (self.selected as isize + delta).clamp(0, (self.items.len() - 1) as isize) as usize;
        if target == self.selected {
            return false;
        }
        self.items.swap(self.selected, target);
        self.selected = target;
        self.filtered = (0..self.items.len()).collect();
        true
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ScopedModelsAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        if key.is_ctrl('s') || (key.code == KeyCode::Enter && key.modifiers.is_empty()) {
            return SelectorOutcome::Action(ScopedModelsAction::Save {
                models: self.enabled_models(),
            });
        }
        if key.is_ctrl('p') {
            self.toggle_provider_group();
            return SelectorOutcome::Handled;
        }
        if (key.modifiers.alt || key.modifiers.shift) && key.code == KeyCode::Up {
            self.reorder_selected(-1);
            return SelectorOutcome::Handled;
        }
        if (key.modifiers.alt || key.modifiers.shift) && key.code == KeyCode::Down {
            self.reorder_selected(1);
            return SelectorOutcome::Handled;
        }
        if key.is_plain_char(' ') {
            self.toggle_current();
            return SelectorOutcome::Handled;
        }
        if move_list_selection(key, self.filtered.len(), &mut self.selected, 10) {
            return SelectorOutcome::Handled;
        }
        if self.query.handle_key(key) {
            self.refilter();
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = centered_rect(area, area.width.min(84), area.height.min(22));
        let inner = draw_panel_box(
            buf,
            modal,
            "Scoped Models",
            Some("Space toggle · Ctrl+P group · Alt+↑↓ reorder · Ctrl+S save"),
            theme,
        );
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("> {}", self.query.display_text()), text_s);
        if inner.height < 2 {
            return;
        }
        let list_y = inner.y + 1;
        let list_h = usize::from(inner.height.saturating_sub(1));
        self.scroll = scroll_window(self.filtered.len(), self.selected, list_h, self.scroll);
        for dy in 0..list_h {
            let idx = self.scroll + dy;
            let Some(&item_idx) = self.filtered.get(idx) else {
                break;
            };
            let item = &self.items[item_idx];
            let y = list_y + dy as u16;
            let is_sel = idx == self.selected;
            let st = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
            if is_sel {
                buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
            }
            let check = if item.enabled { "[x]" } else { "[ ]" };
            let line = format!("{check} {} / {}", item.provider, item.model_id);
            paint_clipped(buf, inner.x, y, inner.width, &line, st);
        }
    }
}

// ---------------------------------------------------------------------------
// 4. TreeSelector (`/tree`)
// ---------------------------------------------------------------------------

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

    /// Compute currently visible node indices respecting filter mode and folded subtrees.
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

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<TreeSelectorAction> {
        match &mut self.mode {
            TreeMode::EditLabel { entry_id } => {
                if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                    self.mode = TreeMode::Browse;
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let target_id = entry_id.clone();
                    let raw = self.label_input.text().trim().to_string();
                    let label = if raw.is_empty() { None } else { Some(raw) };
                    if let Some(node) = self.nodes.iter_mut().find(|n| n.entry_id == target_id) {
                        node.label = label.clone();
                    }
                    self.mode = TreeMode::Browse;
                    return SelectorOutcome::Action(TreeSelectorAction::SetLabel {
                        entry_id: target_id,
                        label,
                    });
                }
                self.label_input.handle_key(key);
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
        // Filter mode shortcuts: Ctrl+D/T/U/L/A/O.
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
        let modal = centered_rect(area, area.width.min(96), area.height.min(26));
        let badge = format!("filter: {}", self.filter.label());
        let inner = draw_panel_box(buf, modal, "Session Tree", Some(&badge), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let accent = Style::new().fg(theme.color(ThemeToken::Accent));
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
            let is_sel = v_idx == self.selected;
            let st = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
            if is_sel {
                buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
            }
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
            paint_clipped(buf, inner.x, y, inner.width, &line, st);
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

// ---------------------------------------------------------------------------
// 5. ResumeSelector (`/resume`)
// ---------------------------------------------------------------------------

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
            selected: 0,
            scroll: 0,
        }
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
        let filtered = fuzzy_filter_indices(&base, q, |&idx| {
            let s = &self.sessions[idx];
            format!(
                "{} {} {} {}",
                s.name.as_deref().unwrap_or(""),
                s.preview,
                s.cwd,
                s.session_id
            )
        });
        filtered.into_iter().map(|pos| base[pos]).collect()
    }

    pub fn is_confirming_delete(&self) -> bool {
        matches!(self.mode, ResumeMode::DeleteConfirm { .. })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ResumeSelectorAction> {
        match &self.mode {
            ResumeMode::Rename { session_id } => {
                if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                    self.mode = ResumeMode::Browse;
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let sid = session_id.clone();
                    let name = self.rename_input.text().trim().to_string();
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.session_id == sid) {
                        s.name = if name.is_empty() { None } else { Some(name.clone()) };
                    }
                    self.mode = ResumeMode::Browse;
                    return SelectorOutcome::Action(ResumeSelectorAction::Rename {
                        session_id: sid,
                        name,
                    });
                }
                self.rename_input.handle_key(key);
                return SelectorOutcome::Handled;
            }
            ResumeMode::DeleteConfirm { session_id } => {
                if key.code == KeyCode::Esc || key.is_plain_char('n') || key.is_plain_char('N') {
                    self.mode = ResumeMode::Browse;
                    return SelectorOutcome::Handled;
                }
                if key.code == KeyCode::Enter || key.is_plain_char('y') || key.is_plain_char('Y') {
                    let sid = session_id.clone();
                    self.sessions.retain(|s| s.session_id != sid);
                    self.mode = ResumeMode::Browse;
                    let vis = self.visible_indices();
                    self.selected = self.selected.min(vis.len().saturating_sub(1));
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
            return SelectorOutcome::Handled;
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
        if key.is_ctrl('r') {
            if let Some(&idx) = vis.get(self.selected) {
                let s = &self.sessions[idx];
                self.rename_input.set_text(s.name.clone().unwrap_or_default());
                self.mode = ResumeMode::Rename { session_id: s.session_id.clone() };
            }
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('d') {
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
        let modal = centered_rect(area, area.width.min(96), area.height.min(24));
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
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let warn = Style::new().fg(theme.color(ThemeToken::Warning)).bold();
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
            let is_sel = v_idx == self.selected;
            let st = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
            if is_sel {
                buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
            }
            let title = s.name.as_deref().unwrap_or(&s.preview);
            let extra = if self.show_paths {
                format!(" · {}", shorten_home(&s.path))
            } else {
                String::new()
            };
            let line = format!("{title} ({} msgs){extra}", s.message_count);
            paint_clipped(buf, inner.x, y, inner.width, &line, st);
        }

        if inner.height >= 3 {
            let fy = inner.bottom() - 1;
            match &self.mode {
                ResumeMode::Browse => {
                    paint_clipped(
                        buf,
                        inner.x,
                        fy,
                        inner.width,
                        "Tab scope · Ctrl+S sort · Ctrl+N named · Ctrl+P path · Ctrl+R rename · Ctrl+D delete",
                        dim,
                    );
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

// ---------------------------------------------------------------------------
// 6. SettingsSelector (`/settings`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum SettingKind {
    Bool(bool),
    Choice { options: Vec<String>, index: usize },
    Int { value: i64, min: i64, max: i64, step: i64 },
    Submenu(Vec<SettingItem>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingItem {
    pub id: String,
    pub label: String,
    pub description: String,
    pub kind: SettingKind,
}

impl SettingItem {
    pub fn value_display(&self) -> String {
        match &self.kind {
            SettingKind::Bool(b) => if *b { "ON" } else { "OFF" }.to_string(),
            SettingKind::Choice { options, index } => options.get(*index).cloned().unwrap_or_default(),
            SettingKind::Int { value, .. } => value.to_string(),
            SettingKind::Submenu(children) => format!("{} items ▸", children.len()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    Update { id: String, value: Value },
}

#[derive(Debug, Clone)]
pub struct SettingsSelector {
    pub root: Vec<SettingItem>,
    path: Vec<usize>,
    pub query: TextField,
    pub selected: usize,
    pub scroll: usize,
}

impl SettingsSelector {
    pub fn new(root: Vec<SettingItem>) -> Self {
        Self {
            root,
            path: Vec::new(),
            query: TextField::single_line(),
            selected: 0,
            scroll: 0,
        }
    }

    pub fn depth(&self) -> usize {
        self.path.len()
    }

    fn current_items(&self) -> &[SettingItem] {
        let mut slice = self.root.as_slice();
        for &idx in &self.path {
            match slice.get(idx).map(|i| &i.kind) {
                Some(SettingKind::Submenu(children)) => slice = children.as_slice(),
                _ => break,
            }
        }
        slice
    }

    fn current_items_mut(&mut self) -> &mut [SettingItem] {
        fn descend<'a>(slice: &'a mut [SettingItem], path: &[usize]) -> &'a mut [SettingItem] {
            let Some((&first, rest)) = path.split_first() else {
                return slice;
            };
            if first < slice.len() && matches!(slice[first].kind, SettingKind::Submenu(_)) {
                match &mut slice[first].kind {
                    SettingKind::Submenu(children) => descend(children.as_mut_slice(), rest),
                    _ => unreachable!(),
                }
            } else {
                slice
            }
        }
        descend(self.root.as_mut_slice(), &self.path)
    }

    fn filtered_indices(&self) -> Vec<usize> {
        fuzzy_filter_indices(self.current_items(), self.query.text(), |i| {
            format!("{} {} {}", i.id, i.label, i.description)
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<SettingsAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if self.path.pop().is_some() {
                self.query.clear();
                self.selected = 0;
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Closed;
        }
        let filtered = self.filtered_indices();
        if key.modifiers.is_empty()
            && matches!(key.code, KeyCode::Enter | KeyCode::Right | KeyCode::Char(' '))
            && let Some(&item_idx) = filtered.get(self.selected)
        {
            if matches!(self.current_items()[item_idx].kind, SettingKind::Submenu(_)) {
                self.path.push(item_idx);
                self.query.clear();
                self.selected = 0;
                return SelectorOutcome::Handled;
            }
            return self.cycle_item(item_idx, 1);
        }
        if key.code == KeyCode::Left && key.modifiers.is_empty() {
            if let Some(&item_idx) = filtered.get(self.selected)
                && !matches!(self.current_items()[item_idx].kind, SettingKind::Submenu(_))
            {
                return self.cycle_item(item_idx, -1);
            }
            if self.path.pop().is_some() {
                self.query.clear();
                self.selected = 0;
                return SelectorOutcome::Handled;
            }
        }
        if move_list_selection(key, filtered.len(), &mut self.selected, 8) {
            return SelectorOutcome::Handled;
        }
        if self.query.handle_key(key) {
            self.selected = 0;
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    fn cycle_item(&mut self, item_idx: usize, dir: i64) -> SelectorOutcome<SettingsAction> {
        let items = self.current_items_mut();
        let Some(item) = items.get_mut(item_idx) else {
            return SelectorOutcome::Handled;
        };
        let value = match &mut item.kind {
            SettingKind::Bool(b) => {
                *b = !*b;
                json!(*b)
            }
            SettingKind::Choice { options, index } => {
                if options.is_empty() {
                    return SelectorOutcome::Handled;
                }
                let len = options.len() as i64;
                *index = ((*index as i64 + dir).rem_euclid(len)) as usize;
                json!(options[*index])
            }
            SettingKind::Int { value, min, max, step } => {
                let (lo, hi) = ((*min).min(*max), (*min).max(*max));
                let delta = dir.saturating_mul((*step).max(1));
                *value = value.saturating_add(delta).clamp(lo, hi);
                json!(*value)
            }
            SettingKind::Submenu(_) => return SelectorOutcome::Handled,
        };
        SelectorOutcome::Action(SettingsAction::Update {
            id: item.id.clone(),
            value,
        })
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = centered_rect(area, area.width.min(86), area.height.min(22));
        let title = if self.path.is_empty() { "Settings" } else { "Settings ▸ Submenu" };
        let inner = draw_panel_box(buf, modal, title, Some("Enter/←/→ change · Esc back"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("> {}", self.query.display_text()), text_s);
        if inner.height < 2 {
            return;
        }
        let filtered = self.filtered_indices();
        let list_y = inner.y + 1;
        let list_h = usize::from(inner.height.saturating_sub(2).max(1));
        self.scroll = scroll_window(filtered.len(), self.selected, list_h, self.scroll);
        let items = self.current_items();

        for dy in 0..list_h {
            let f_idx = self.scroll + dy;
            let Some(&item_idx) = filtered.get(f_idx) else {
                break;
            };
            let item = &items[item_idx];
            let y = list_y + dy as u16;
            let is_sel = f_idx == self.selected;
            let st = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
            if is_sel {
                buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
            }
            let line = format!("{:<30}  {}", item.label, item.value_display());
            paint_clipped(buf, inner.x, y, inner.width, &line, st);
        }

        if inner.height >= 3
            && let Some(&item_idx) = filtered.get(self.selected)
        {
            paint_clipped(
                buf,
                inner.x,
                inner.bottom() - 1,
                inner.width,
                &items[item_idx].description,
                dim,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 7. AuthLoginModal & LogoutSelector (`/login`, `/logout`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum AuthLoginPhase {
    ApiKey {
        provider: String,
        prompt: String,
        input: TextField,
    },
    OAuth {
        provider: String,
        login_id: String,
        auth_url: String,
        instructions: String,
        manual_code: TextField,
    },
    DeviceCode {
        provider: String,
        login_id: String,
        user_code: String,
        verification_url: String,
        status: String,
    },
    Progress {
        provider: String,
        login_id: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthLoginAction {
    SubmitApiKey { provider: String, api_key: String },
    SubmitOAuthCode { login_id: String, code: String },
    Cancel { login_id: Option<String> },
}

#[derive(Debug, Clone)]
pub struct AuthLoginModal {
    pub phase: AuthLoginPhase,
}

impl AuthLoginModal {
    pub fn api_key(provider: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            phase: AuthLoginPhase::ApiKey {
                provider: provider.into(),
                prompt: prompt.into(),
                input: TextField::secret(),
            },
        }
    }

    pub fn oauth(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        auth_url: impl Into<String>,
        instructions: impl Into<String>,
    ) -> Self {
        Self {
            phase: AuthLoginPhase::OAuth {
                provider: provider.into(),
                login_id: login_id.into(),
                auth_url: auth_url.into(),
                instructions: instructions.into(),
                manual_code: TextField::single_line(),
            },
        }
    }

    pub fn device_code(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        user_code: impl Into<String>,
        verification_url: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self {
            phase: AuthLoginPhase::DeviceCode {
                provider: provider.into(),
                login_id: login_id.into(),
                user_code: user_code.into(),
                verification_url: verification_url.into(),
                status: status.into(),
            },
        }
    }

    pub fn progress(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            phase: AuthLoginPhase::Progress {
                provider: provider.into(),
                login_id: login_id.into(),
                message: message.into(),
            },
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<AuthLoginAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            let login_id = match &self.phase {
                AuthLoginPhase::ApiKey { .. } => None,
                AuthLoginPhase::OAuth { login_id, .. }
                | AuthLoginPhase::DeviceCode { login_id, .. }
                | AuthLoginPhase::Progress { login_id, .. } => Some(login_id.clone()),
            };
            return SelectorOutcome::Action(AuthLoginAction::Cancel { login_id });
        }
        match &mut self.phase {
            AuthLoginPhase::ApiKey { provider, input, .. } => {
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let key_val = input.take();
                    if key_val.trim().is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    return SelectorOutcome::Action(AuthLoginAction::SubmitApiKey {
                        provider: provider.clone(),
                        api_key: key_val,
                    });
                }
                if input.handle_key(key) {
                    return SelectorOutcome::Handled;
                }
            }
            AuthLoginPhase::OAuth { login_id, manual_code, .. } => {
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let code = manual_code.text().trim().to_string();
                    if code.is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    return SelectorOutcome::Action(AuthLoginAction::SubmitOAuthCode {
                        login_id: login_id.clone(),
                        code,
                    });
                }
                if manual_code.handle_key(key) {
                    return SelectorOutcome::Handled;
                }
            }
            AuthLoginPhase::DeviceCode { .. } | AuthLoginPhase::Progress { .. } => {}
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = centered_rect(area, area.width.min(78), area.height.min(11));
        let title = match &self.phase {
            AuthLoginPhase::ApiKey { provider, .. } => format!("Login · {provider}"),
            AuthLoginPhase::OAuth { provider, .. } => format!("OAuth Login · {provider}"),
            AuthLoginPhase::DeviceCode { provider, .. } => format!("Device Login · {provider}"),
            AuthLoginPhase::Progress { provider, .. } => format!("Authenticating · {provider}"),
        };
        let inner = draw_panel_box(buf, modal, &title, Some("Esc cancel"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let accent = Style::new().fg(theme.color(ThemeToken::Accent)).bold();
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));

        match &self.phase {
            AuthLoginPhase::ApiKey { prompt, input, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, prompt, dim);
                if inner.height >= 2 {
                    let masked = format!("> {}", input.display_text());
                    paint_clipped(buf, inner.x, inner.y + 1, inner.width, &masked, text_s);
                }
            }
            AuthLoginPhase::OAuth { auth_url, instructions, manual_code, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, instructions, dim);
                if inner.height >= 2 {
                    paint_clipped(buf, inner.x, inner.y + 1, inner.width, auth_url, accent);
                }
                if inner.height >= 3 {
                    let code_line = format!("Code: {}", manual_code.display_text());
                    paint_clipped(buf, inner.x, inner.y + 2, inner.width, &code_line, text_s);
                }
            }
            AuthLoginPhase::DeviceCode { user_code, verification_url, status, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, &format!("Code: {user_code}"), accent);
                if inner.height >= 2 {
                    paint_clipped(buf, inner.x, inner.y + 1, inner.width, &format!("URL:  {verification_url}"), text_s);
                }
                if inner.height >= 3 {
                    paint_clipped(buf, inner.x, inner.y + 2, inner.width, status, dim);
                }
            }
            AuthLoginPhase::Progress { message, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, message, text_s);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialChoice {
    pub provider: String,
    pub kind: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogoutAction {
    Logout { provider: String },
}

#[derive(Debug, Clone)]
pub struct LogoutSelector {
    pub credentials: Vec<CredentialChoice>,
    pub selected: usize,
}

impl LogoutSelector {
    pub fn new(credentials: Vec<CredentialChoice>) -> Self {
        Self { credentials, selected: 0 }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<LogoutAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            if let Some(cred) = self.credentials.get(self.selected) {
                return SelectorOutcome::Action(LogoutAction::Logout {
                    provider: cred.provider.clone(),
                });
            }
            return SelectorOutcome::Handled;
        }
        if move_list_selection(key, self.credentials.len(), &mut self.selected, 5) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = centered_rect(area, area.width.min(68), (self.credentials.len() as u16 + 4).min(area.height));
        let inner = draw_panel_box(buf, modal, "Logout Provider", Some("Enter remove · Esc cancel"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        for (idx, cred) in self.credentials.iter().enumerate() {
            let y = inner.y + idx as u16;
            if y >= inner.bottom() {
                break;
            }
            let st = if idx == self.selected { text_s.bg(sel_bg).bold() } else { text_s };
            if idx == self.selected {
                buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
            }
            let line = format!("{} ({}) · {}", cred.provider, cred.kind, cred.label);
            paint_clipped(buf, inner.x, y, inner.width, &line, st);
        }
    }
}

// ---------------------------------------------------------------------------
// 8. HotkeysModal (`/hotkeys`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyEntry {
    pub category: String,
    pub shortcut: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct HotkeysModal {
    pub entries: Vec<HotkeyEntry>,
    pub query: TextField,
    pub scroll: usize,
}

impl HotkeysModal {
    pub fn new(entries: Vec<HotkeyEntry>) -> Self {
        Self { entries, query: TextField::single_line(), scroll: 0 }
    }

    pub fn filtered(&self) -> Vec<&HotkeyEntry> {
        fuzzy_filter_indices(&self.entries, self.query.text(), |e| {
            format!("{} {} {}", e.category, e.shortcut, e.description)
        })
        .into_iter()
        .map(|i| &self.entries[i])
        .collect()
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<()> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        let len = self.filtered().len();
        if move_list_selection(key, len, &mut self.scroll, 8) {
            return SelectorOutcome::Handled;
        }
        if self.query.handle_key(key) {
            self.scroll = 0;
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = centered_rect(area, area.width.min(84), area.height.min(24));
        let inner = draw_panel_box(buf, modal, "Keyboard Shortcuts", Some("Esc close"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("> {}", self.query.display_text()), text_s);
        let filtered = self.filtered();
        let list_h = usize::from(inner.height.saturating_sub(1));
        for dy in 0..list_h {
            let Some(e) = filtered.get(self.scroll + dy) else {
                break;
            };
            let line = format!("[{}] {:<16} {}", e.category, e.shortcut, e.description);
            paint_clipped(buf, inner.x, inner.y + 1 + dy as u16, inner.width, &line, text_s);
        }
    }
}

// ---------------------------------------------------------------------------
// 9. SessionStatsModal (`/session`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheWasteBreakdown {
    pub reason: String,
    pub wasted_tokens: u64,
    pub occurrences: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionStatsData {
    pub session_name: Option<String>,
    pub model_id: Option<String>,
    pub turns: u32,
    pub messages: u32,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_pct: Option<f64>,
    pub total_cost_usd: f64,
    pub cache_waste: Vec<CacheWasteBreakdown>,
}

impl SessionStatsData {
    pub fn total_wasted_tokens(&self) -> u64 {
        self.cache_waste.iter().map(|w| w.wasted_tokens).sum()
    }
}

#[derive(Debug, Clone)]
pub struct SessionStatsModal {
    pub data: SessionStatsData,
    pub scroll: usize,
}

impl SessionStatsModal {
    pub fn new(data: SessionStatsData) -> Self {
        Self { data, scroll: 0 }
    }

    pub fn lines(&self) -> Vec<String> {
        let d = &self.data;
        let mut out = vec![
            format!("Session:   {}", d.session_name.as_deref().unwrap_or("(unnamed)")),
            format!("Model:     {}", d.model_id.as_deref().unwrap_or("—")),
            format!("Activity:  {} turns · {} messages · {} tool calls", d.turns, d.messages, d.tool_calls),
            format!(
                "Tokens:    ↑{} input · ↓{} output",
                format_tokens_compact(d.input_tokens),
                format_tokens_compact(d.output_tokens),
            ),
            format!(
                "Cache:     {} read · {} write · hit {}",
                format_tokens_compact(d.cache_read_tokens),
                format_tokens_compact(d.cache_write_tokens),
                d.cache_hit_pct.and_then(format_pct).unwrap_or_else(|| "—".to_string()),
            ),
            format!("Est Cost:  ${:.4}", d.total_cost_usd),
        ];
        if !d.cache_waste.is_empty() {
            out.push(String::new());
            out.push(format!(
                "Cache Waste Breakdown (total {} tokens):",
                format_tokens_compact(d.total_wasted_tokens())
            ));
            for w in &d.cache_waste {
                out.push(format!(
                    "  • {} — {} tokens ({}x)",
                    w.reason,
                    format_tokens_compact(w.wasted_tokens),
                    w.occurrences,
                ));
            }
        }
        out
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<()> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        let len = self.lines().len();
        if move_list_selection(key, len, &mut self.scroll, 6) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let lines = self.lines();
        let modal = centered_rect(area, area.width.min(78), (lines.len() as u16 + 4).min(area.height));
        let inner = draw_panel_box(buf, modal, "Session Stats", Some("Esc close"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        for dy in 0..usize::from(inner.height) {
            let Some(line) = lines.get(self.scroll + dy) else {
                break;
            };
            paint_clipped(buf, inner.x, inner.y + dy as u16, inner.width, line, text_s);
        }
    }
}

// ---------------------------------------------------------------------------
// 10. SearchOverlay (`Ctrl+Shift+F` whitespace-normalized search + clickable ↑/↓)
// ---------------------------------------------------------------------------

/// Collapse any contiguous whitespace sequence into a single ASCII space and lowercase.
pub fn normalize_search_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            in_ws = false;
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Find whitespace-normalized matches across rendered `StyledRow`s with exact column spans.
pub fn find_normalized_matches(rows: &[StyledRow], query: &str) -> Vec<SearchMatch> {
    let norm_query = normalize_search_whitespace(query);
    if norm_query.is_empty() {
        return Vec::new();
    }
    let q_chars: Vec<char> = norm_query.chars().collect();
    let mut out = Vec::new();

    for (row_idx, row) in rows.iter().enumerate() {
        let plain = row.plain_text();
        let mut norm_chars: Vec<(char, usize, usize)> = Vec::new(); // (lower_char, col_start, col_end)
        let mut col = 0usize;
        let mut prev_ws = false;
        for ch in plain.chars() {
            let mut b = [0u8; 4];
            let w = display_width(ch.encode_utf8(&mut b));
            if ch.is_whitespace() {
                if !norm_chars.is_empty() && !prev_ws {
                    norm_chars.push((' ', col, col + w.max(1)));
                    prev_ws = true;
                }
            } else {
                prev_ws = false;
                for lc in ch.to_lowercase() {
                    norm_chars.push((lc, col, col + w.max(1)));
                }
            }
            col += w;
        }
        if norm_chars.last().is_some_and(|(c, _, _)| *c == ' ') {
            norm_chars.pop();
        }
        if norm_chars.len() < q_chars.len() {
            continue;
        }
        let mut start = 0usize;
        while start + q_chars.len() <= norm_chars.len() {
            let matched = q_chars
                .iter()
                .enumerate()
                .all(|(k, &qc)| norm_chars[start + k].0 == qc);
            if matched {
                let col_start = norm_chars[start].1;
                let col_end = norm_chars[start + q_chars.len() - 1].2;
                out.push(SearchMatch {
                    row: row_idx,
                    col_start,
                    col_end,
                    is_current: false,
                });
                start += q_chars.len().max(1);
            } else {
                start += 1;
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchButton {
    Prev,
    Next,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchOverlayAction {
    JumpToRow { row: usize, match_index: usize },
}

#[derive(Debug, Clone, Default)]
pub struct SearchOverlay {
    pub query: TextField,
    pub matches: Vec<SearchMatch>,
    pub current_index: usize,
    buttons: Vec<HitTarget<SearchButton>>,
}

impl SearchOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Re-run whitespace-normalized search against `rows`.
    pub fn update_matches(&mut self, rows: &[StyledRow]) {
        self.matches = find_normalized_matches(rows, self.query.text());
        if self.matches.is_empty() || self.current_index >= self.matches.len() {
            self.current_index = 0;
        }
        self.sync_current_flag();
    }

    pub fn next_match(&mut self) -> Option<SearchOverlayAction> {
        if self.matches.is_empty() {
            return None;
        }
        self.current_index = (self.current_index + 1) % self.matches.len();
        self.sync_current_flag();
        Some(SearchOverlayAction::JumpToRow {
            row: self.matches[self.current_index].row,
            match_index: self.current_index,
        })
    }

    pub fn prev_match(&mut self) -> Option<SearchOverlayAction> {
        if self.matches.is_empty() {
            return None;
        }
        self.current_index = if self.current_index == 0 {
            self.matches.len() - 1
        } else {
            self.current_index - 1
        };
        self.sync_current_flag();
        Some(SearchOverlayAction::JumpToRow {
            row: self.matches[self.current_index].row,
            match_index: self.current_index,
        })
    }

    fn sync_current_flag(&mut self) {
        for (i, m) in self.matches.iter_mut().enumerate() {
            m.is_current = i == self.current_index;
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        rows: &[StyledRow],
    ) -> SelectorOutcome<SearchOverlayAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        if key.code == KeyCode::Enter && key.modifiers.shift {
            return self.prev_match().map_or(SelectorOutcome::Handled, SelectorOutcome::Action);
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            return self.next_match().map_or(SelectorOutcome::Handled, SelectorOutcome::Action);
        }
        if key.code == KeyCode::Up && key.modifiers.is_empty() {
            return self.prev_match().map_or(SelectorOutcome::Handled, SelectorOutcome::Action);
        }
        if key.code == KeyCode::Down && key.modifiers.is_empty() {
            return self.next_match().map_or(SelectorOutcome::Handled, SelectorOutcome::Action);
        }
        if self.query.handle_key(key) {
            self.update_matches(rows);
            if let Some(m) = self.matches.get(self.current_index) {
                return SelectorOutcome::Action(SearchOverlayAction::JumpToRow {
                    row: m.row,
                    match_index: self.current_index,
                });
            }
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<SearchOverlayAction> {
        if event.kind != MouseKind::Click || !event.is_plain_left() {
            return SelectorOutcome::Ignored;
        }
        match hit_test(&self.buttons, event.x, event.y).copied() {
            Some(SearchButton::Prev) => self
                .prev_match()
                .map_or(SelectorOutcome::Handled, SelectorOutcome::Action),
            Some(SearchButton::Next) => self
                .next_match()
                .map_or(SelectorOutcome::Handled, SelectorOutcome::Action),
            Some(SearchButton::Close) => SelectorOutcome::Closed,
            None => SelectorOutcome::Ignored,
        }
    }

    pub fn button_targets(&self) -> &[HitTarget<SearchButton>] {
        &self.buttons
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.buttons.clear();
        if area.is_empty() {
            return;
        }
        let bar = Rect::new(area.x, area.y, area.width, 1);
        let bg = theme.color(ThemeToken::CustomMessageBg);
        let bar_s = Style::new().fg(theme.color(ThemeToken::Text)).bg(bg);
        let btn_s = Style::new().fg(theme.color(ThemeToken::Accent)).bg(bg).bold();
        let dim = Style::new().fg(theme.color(ThemeToken::Dim)).bg(bg);
        buf.fill_rect(bar, ' ', bar_s);

        let count_str = if self.matches.is_empty() {
            "0/0".to_string()
        } else {
            format!("{}/{}", self.current_index + 1, self.matches.len())
        };
        let controls = format!(" {count_str} [↑] [↓] [×]");
        let ctrl_w = display_width(&controls) as u16;
        let query_budget = bar.width.saturating_sub(ctrl_w + 1);
        let q_label = format!("Find: {}", self.query.display_text());
        paint_clipped(buf, bar.x, bar.y, query_budget, &q_label, bar_s);

        let mut cx = bar.right().saturating_sub(ctrl_w);
        cx = buf.write_str(cx, bar.y, bar.right(), &format!(" {count_str} "), dim, None);
        if cx + 3 <= bar.right() {
            self.buttons.push(HitTarget::new(Rect::new(cx, bar.y, 3, 1), SearchButton::Prev));
            cx = buf.write_str(cx, bar.y, bar.right(), "[↑]", btn_s, None);
        }
        cx = buf.write_str(cx, bar.y, bar.right(), " ", dim, None);
        if cx + 3 <= bar.right() {
            self.buttons.push(HitTarget::new(Rect::new(cx, bar.y, 3, 1), SearchButton::Next));
            cx = buf.write_str(cx, bar.y, bar.right(), "[↓]", btn_s, None);
        }
        cx = buf.write_str(cx, bar.y, bar.right(), " ", dim, None);
        if cx + 3 <= bar.right() {
            self.buttons.push(HitTarget::new(Rect::new(cx, bar.y, 3, 1), SearchButton::Close));
            let _ = buf.write_str(cx, bar.y, bar.right(), "[×]", btn_s, None);
        }
    }
}

// ---------------------------------------------------------------------------
// 11. BashExecutionCard (`!` / `!!`)
// ---------------------------------------------------------------------------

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
        if width == 0 {
            return Vec::new();
        }
        let bash_style = Style::new().fg(theme.color(ThemeToken::BashMode)).bold();
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let out_style = Style::new().fg(theme.color(ThemeToken::ToolOutput));
        let err_style = Style::new().fg(theme.color(ThemeToken::Error));
        let ok_style = Style::new().fg(theme.color(ThemeToken::Success));

        let prefix = if self.exclude_from_context { "!!" } else { "!" };
        let status_span = if self.running {
            StyledSpan::new(" running", Style::new().fg(theme.color(ThemeToken::Warning)))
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

        let header = decoration_row(
            vec![
                StyledSpan::new(format!("{prefix} "), bash_style),
                StyledSpan::new(
                    truncate_to_width(&clean_cmd, width.saturating_sub(24).max(4), "…"),
                    Style::new().fg(theme.color(ThemeToken::Text)),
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
            rows.push(decoration_row(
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
        for line in slice {
            rows.extend(wrap_spans(
                &[WrapInputSpan::content((*line).to_string(), out_style)],
                width.max(6),
                &opts,
            ));
        }
        rows
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> u16 {
        if area.is_empty() {
            return 0;
        }
        let rows = self.render_rows(usize::from(area.width), theme);
        let h = (rows.len() as u16).min(area.height);
        buf.paint_rows(&rows[..usize::from(h)], area, 0);
        h
    }
}

fn move_list_selection(key: KeyEvent, len: usize, selected: &mut usize, page: usize) -> bool {
    if !key.modifiers.is_empty() {
        return false;
    }
    if len == 0 {
        *selected = 0;
        return matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End
        );
    }
    match key.code {
        KeyCode::Up => {
            *selected = if *selected == 0 { len - 1 } else { *selected - 1 };
            true
        }
        KeyCode::Down => {
            *selected = (*selected + 1) % len;
            true
        }
        KeyCode::PageUp => {
            *selected = selected.saturating_sub(page);
            true
        }
        KeyCode::PageDown => {
            *selected = (*selected + page).min(len - 1);
            true
        }
        KeyCode::Home => {
            *selected = 0;
            true
        }
        KeyCode::End => {
            *selected = len - 1;
            true
        }
        _ => false,
    }
}
