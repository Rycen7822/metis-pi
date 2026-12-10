use std::collections::HashSet;

use metis_tui_render::{CellBuffer, Rect, Theme, ThemeToken};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    FilterListKey, HitTarget, SelectorOutcome, draw_inline_panel, format_tokens_compact,
    handle_filterable_list_key, handle_wheel_scroll, hit_test, paint_clipped, paint_scrollbar,
    paint_selectable_row, scroll_window,
};

use super::fuzzy::{fuzzy_filter_indices_into, fuzzy_filter_indices_into_with_penalty};

const RANK_SEARCH_PENALTY: f64 = 5.0;

#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    pub provider: String,
    pub model_id: String,
    pub display_name: String,
    pub label: Option<String>,
    pub rank: i32,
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
    scoped_keys: HashSet<String>,
    pub scoped_only: bool,
    filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    row_targets: Vec<HitTarget<usize>>,
}

impl ModelSelector {
    pub fn new(items: Vec<ModelChoice>) -> Self {
        Self::with_scoped_keys(items, Vec::new())
    }

    pub fn with_scoped_keys(items: Vec<ModelChoice>, scoped_keys: Vec<String>) -> Self {
        let scoped_set: HashSet<String> = scoped_keys
            .into_iter()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        let scoped_only = !scoped_set.is_empty();
        let mut sel = Self {
            items,
            query: TextField::single_line(),
            scoped_keys: scoped_set,
            scoped_only,
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            row_targets: Vec::new(),
        };
        sel.refilter();
        if let Some(pos) = sel
            .filtered
            .iter()
            .position(|&i| sel.items.get(i).is_some_and(|m| m.is_current))
        {
            sel.selected = pos;
        }
        sel
    }

    pub fn desired_inline_height(&self, max_height: u16) -> u16 {
        (self.filtered.len().max(1) as u16 + 4).clamp(6, 18).min(max_height.max(1))
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        Rect::new(area.x, area.y, area.width, self.desired_inline_height(area.height))
    }

    pub fn filtered_len(&self) -> usize {
        self.filtered.len()
    }

    pub fn selected_choice(&self) -> Option<&ModelChoice> {
        self.filtered.get(self.selected).and_then(|&i| self.items.get(i))
    }

    fn matches_scope(&self, m: &ModelChoice) -> bool {
        if !self.scoped_only || self.scoped_keys.is_empty() {
            return true;
        }
        let key = format!("{}/{}", m.provider, m.model_id).to_ascii_lowercase();
        self.scoped_keys.contains(&key)
    }

    fn refilter(&mut self) {
        let raw = fuzzy_filter_indices_into_with_penalty(
            &self.items,
            self.query.text(),
            |m, buf| {
                buf.push_str(&m.provider);
                buf.push(' ');
                buf.push_str(&m.model_id);
                buf.push(' ');
                buf.push_str(&m.display_name);
                if let Some(label) = m.label.as_deref() {
                    buf.push(' ');
                    buf.push_str(label);
                }
            },
            |m| f64::from(m.rank) * RANK_SEARCH_PENALTY,
        );
        self.filtered = raw
            .into_iter()
            .filter(|&i| self.items.get(i).is_some_and(|m| self.matches_scope(m)))
            .collect();
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
        self.scroll = 0;
    }

    pub fn set_query(&mut self, text: &str) {
        self.query = TextField::single_line();
        if !text.is_empty() {
            let _ = self.query.insert_str_nonempty(text);
        }
        self.refilter();
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.query.insert_str_nonempty(text) {
            self.refilter();
            true
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ModelSelectorAction> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            if !self.query.text().is_empty() {
                self.query.clear();
                self.refilter();
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Closed;
        }
        if key.code == KeyCode::Tab && key.modifiers.is_empty() && !self.scoped_keys.is_empty() {
            self.scoped_only = !self.scoped_only;
            self.refilter();
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('s') {
            return self.confirm(true);
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            return self.confirm(false);
        }
        match handle_filterable_list_key(key, &mut self.query, self.filtered.len(), &mut self.selected, 10) {
            FilterListKey::Navigated => SelectorOutcome::Handled,
            FilterListKey::QueryChanged => {
                self.refilter();
                SelectorOutcome::Handled
            }
            FilterListKey::Ignored => SelectorOutcome::Ignored,
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<ModelSelectorAction> {
        let max_idx = self.filtered.len().saturating_sub(1);
        if handle_wheel_scroll(event, &mut self.selected, max_idx, 3) {
            return SelectorOutcome::Handled;
        }
        if event.kind == MouseKind::Click
            && event.is_plain_left()
            && let Some(&idx) = hit_test(&self.row_targets, event.x, event.y)
        {
            self.selected = idx;
            return self.confirm(false);
        }
        SelectorOutcome::Ignored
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
        let inner = draw_inline_panel(
            buf,
            area,
            "Select Model",
            Some("Enter select · Ctrl+S save default"),
            ThemeToken::BorderAccent,
            theme,
        );
        if inner.is_empty() {
            return;
        }
        let dim = theme.fg(ThemeToken::Dim);
        let text_s = theme.fg(ThemeToken::Text);
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        let accent = theme.fg(ThemeToken::Accent);

        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("> {}", self.query.display_text()), text_s);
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
                let label_suffix = item
                    .label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" · {s}"))
                    .unwrap_or_default();
                let line = format!("{marker}{}{label_suffix}  [{}]", item.model_id, badges.join(" · "));
                let row_rect = Rect::new(inner.x, y, list_w, 1);
                paint_selectable_row(buf, row_rect, &line, idx == self.selected, text_s, sel_bg);
                self.row_targets.push(HitTarget::new(row_rect, idx));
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
            let scope_hint = if self.scoped_keys.is_empty() {
                String::new()
            } else if self.scoped_only {
                " · Scope: scoped (Tab all)".to_string()
            } else {
                " · Scope: all (Tab scoped)".to_string()
            };
            let count = format!(
                "{}/{} models{scope_hint} · Esc/Ctrl+C close",
                self.filtered.len(),
                self.items.len()
            );
            paint_clipped(buf, inner.x, footer_y, inner.width, &count, accent.dim());
        }
    }
}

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
    pub query: TextField,
    pub selected: usize,
    filtered: Vec<usize>,
    row_targets: Vec<HitTarget<usize>>,
}

impl ThinkingSelector {
    pub fn default_levels(current: &str) -> Self {
        Self::for_levels(&[], current)
    }

    pub fn for_levels(allowed: &[String], current: &str) -> Self {
        let defs = [
            ("off", "No explicit reasoning"),
            ("minimal", "Minimal reasoning budget"),
            ("low", "Fast reasoning for straightforward tasks"),
            ("medium", "Balanced reasoning depth"),
            ("high", "Deep reasoning for complex work"),
            ("xhigh", "Extended high-depth reasoning"),
            ("max", "Maximum available reasoning budget"),
        ];
        let mut items: Vec<ThinkingLevelChoice> = defs
            .into_iter()
            .filter(|(lvl, _)| {
                allowed.is_empty() || allowed.iter().any(|a| a.eq_ignore_ascii_case(lvl))
            })
            .map(|(lvl, desc)| ThinkingLevelChoice {
                level: lvl.to_string(),
                description: desc.to_string(),
                is_current: lvl.eq_ignore_ascii_case(current),
            })
            .collect();
        for extra in allowed {
            if !items.iter().any(|it| it.level.eq_ignore_ascii_case(extra)) {
                items.push(ThinkingLevelChoice {
                    level: extra.clone(),
                    description: "Model-supported reasoning level".to_string(),
                    is_current: extra.eq_ignore_ascii_case(current),
                });
            }
        }
        Self::new(items)
    }

    pub fn new(items: Vec<ThinkingLevelChoice>) -> Self {
        let selected = items.iter().position(|i| i.is_current).unwrap_or(0);
        let filtered: Vec<usize> = (0..items.len()).collect();
        Self {
            items,
            query: TextField::single_line(),
            selected,
            filtered,
            row_targets: Vec::new(),
        }
    }

    fn refilter(&mut self) {
        let q = self.query.text();
        self.filtered = fuzzy_filter_indices_into(&self.items, q, |item, buf| {
            buf.push_str(&item.level);
            buf.push(' ');
            buf.push_str(&item.description);
        });
        if self.filtered.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len() - 1;
        }
    }

    pub fn filtered_len(&self) -> usize {
        self.filtered.len()
    }

    pub fn desired_inline_height(&self, max_height: u16) -> u16 {
        (self.items.len().max(1) as u16 + 4).clamp(5, 12).min(max_height.max(1))
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        Rect::new(area.x, area.y, area.width, self.desired_inline_height(area.height))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ThinkingSelectorAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Closed;
        }
        if key.is_ctrl('c') {
            if !self.query.text().is_empty() {
                self.query.clear();
                self.refilter();
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Closed;
        }
        if key.is_ctrl('s') {
            return self.confirm(true);
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            return self.confirm(false);
        }
        match handle_filterable_list_key(key, &mut self.query, self.filtered.len(), &mut self.selected, 5) {
            FilterListKey::Navigated => SelectorOutcome::Handled,
            FilterListKey::QueryChanged => {
                self.refilter();
                SelectorOutcome::Handled
            }
            FilterListKey::Ignored => SelectorOutcome::Ignored,
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<ThinkingSelectorAction> {
        let max_idx = self.filtered.len().saturating_sub(1);
        if handle_wheel_scroll(event, &mut self.selected, max_idx, 1) {
            return SelectorOutcome::Handled;
        }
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
        let Some(&orig_idx) = self.filtered.get(self.selected) else {
            return SelectorOutcome::Handled;
        };
        let Some(item) = self.items.get(orig_idx) else {
            return SelectorOutcome::Handled;
        };
        SelectorOutcome::Action(ThinkingSelectorAction::Select {
            level: item.level.clone(),
            persist,
        })
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.row_targets.clear();
        let inner = draw_inline_panel(
            buf,
            area,
            "Thinking Level",
            Some("Type to filter · Enter apply · Ctrl+S save"),
            ThemeToken::BorderAccent,
            theme,
        );
        if inner.is_empty() {
            return;
        }
        let dim = theme.fg(ThemeToken::Dim);
        let text_s = theme.fg(ThemeToken::Text);
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        let search_line = if self.query.text().is_empty() {
            "Search: (type to filter)".to_string()
        } else {
            format!("Search: {}", self.query.text())
        };
        paint_clipped(
            buf,
            inner.x,
            inner.y,
            inner.width,
            &search_line,
            if self.query.text().is_empty() { dim } else { text_s },
        );
        for (vis_idx, &orig_idx) in self.filtered.iter().enumerate() {
            let y = inner.y + 1 + vis_idx as u16;
            if y >= inner.bottom() {
                break;
            }
            let item = &self.items[orig_idx];
            let mark = if item.is_current { "●" } else { " " };
            let line = format!("{mark} {:<8} {}", item.level, item.description);
            let row_rect = Rect::new(inner.x, y, inner.width, 1);
            paint_selectable_row(buf, row_rect, &line, vis_idx == self.selected, text_s, sel_bg);
            self.row_targets.push(HitTarget::new(row_rect, vis_idx));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedModelEntry {
    pub provider: String,
    pub model_id: String,
    pub label: Option<String>,
    pub rank: i32,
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
    row_targets: Vec<HitTarget<usize>>,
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
            row_targets: Vec::new(),
        }
    }

    pub fn desired_inline_height(&self, max_height: u16) -> u16 {
        (self.filtered.len().max(1) as u16 + 4).clamp(6, 18).min(max_height.max(1))
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        Rect::new(area.x, area.y, area.width, self.desired_inline_height(area.height))
    }

    pub fn enabled_models(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|m| m.enabled)
            .map(ScopedModelEntry::qualified_id)
            .collect()
    }

    fn refilter(&mut self) {
        self.filtered = fuzzy_filter_indices_into_with_penalty(
            &self.items,
            self.query.text(),
            |m, buf| {
                buf.push_str(&m.provider);
                buf.push(' ');
                buf.push_str(&m.model_id);
                if let Some(label) = m.label.as_deref() {
                    buf.push(' ');
                    buf.push_str(label);
                }
            },
            |m| f64::from(m.rank) * RANK_SEARCH_PENALTY,
        );
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
    }

    pub fn set_query(&mut self, text: &str) {
        self.query = TextField::single_line();
        if !text.is_empty() {
            let _ = self.query.insert_str_nonempty(text);
        }
        self.refilter();
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.query.insert_str_nonempty(text) {
            self.refilter();
            true
        } else {
            false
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

    /// Reorder the currently selected item up (`delta = -1`) or down (`delta = 1`).
    pub fn reorder_selected(&mut self, delta: isize) -> bool {
        if self.filtered.len() < 2 {
            return false;
        }
        let target_vis =
            (self.selected as isize + delta).clamp(0, (self.filtered.len() - 1) as isize) as usize;
        if target_vis == self.selected {
            return false;
        }
        let a = self.filtered[self.selected];
        let b = self.filtered[target_vis];
        self.items.swap(a, b);
        self.selected = target_vis;
        self.refilter();
        self.selected = target_vis.min(self.filtered.len().saturating_sub(1));
        true
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ScopedModelsAction> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            if !self.query.text().is_empty() {
                self.query.clear();
                self.refilter();
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Closed;
        }
        if key.is_ctrl('s') {
            return SelectorOutcome::Action(ScopedModelsAction::Save {
                models: self.enabled_models(),
            });
        }
        if key.modifiers.is_empty() && matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
            self.toggle_current();
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('p') {
            self.toggle_provider_group();
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('a') {
            for &idx in &self.filtered {
                if let Some(item) = self.items.get_mut(idx) {
                    item.enabled = true;
                }
            }
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('x') {
            for &idx in &self.filtered {
                if let Some(item) = self.items.get_mut(idx) {
                    item.enabled = false;
                }
            }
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
        match handle_filterable_list_key(key, &mut self.query, self.filtered.len(), &mut self.selected, 10) {
            FilterListKey::Navigated => SelectorOutcome::Handled,
            FilterListKey::QueryChanged => {
                self.refilter();
                SelectorOutcome::Handled
            }
            FilterListKey::Ignored => SelectorOutcome::Ignored,
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<ScopedModelsAction> {
        let max_idx = self.filtered.len().saturating_sub(1);
        if handle_wheel_scroll(event, &mut self.selected, max_idx, 3) {
            return SelectorOutcome::Handled;
        }
        if event.kind == MouseKind::Click
            && event.is_plain_left()
            && let Some(&idx) = hit_test(&self.row_targets, event.x, event.y)
        {
            self.selected = idx;
            self.toggle_current();
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.row_targets.clear();
        let inner = draw_inline_panel(
            buf,
            area,
            "Scoped Models",
            Some("Space toggle · Ctrl+P group · Alt+↑↓ reorder · Ctrl+S save"),
            ThemeToken::BorderAccent,
            theme,
        );
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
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
            let check = if item.enabled { "[x]" } else { "[ ]" };
            let label_suffix = item
                .label
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" · {s}"))
                .unwrap_or_default();
            let line = format!("{check} {} / {}{label_suffix}", item.provider, item.model_id);
            let row_rect = Rect::new(inner.x, y, inner.width, 1);
            paint_selectable_row(
                buf,
                row_rect,
                &line,
                idx == self.selected,
                text_s,
                sel_bg,
            );
            self.row_targets.push(HitTarget::new(row_rect, idx));
        }
    }
}
