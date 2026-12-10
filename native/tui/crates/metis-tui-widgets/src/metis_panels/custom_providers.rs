use metis_tui_render::{
    CellBuffer, Rect, SanitizeMode, Style, Theme, ThemeToken, display_width, sanitize_untrusted,
};
use serde::Deserialize;

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    HitTarget, SelectorOutcome, centered_rect, draw_panel_box, hit_test, paint_clipped,
    paint_hit_bar, paint_selectable_row, scroll_window, wrap_step,
};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CpChoice {
    pub value: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CpFieldEditor {
    Text {
        #[serde(default)]
        value: String,
        #[serde(default)]
        placeholder: String,
    },
    Choice {
        #[serde(default)]
        value: String,
        #[serde(default)]
        choices: Vec<CpChoice>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CpDetailField {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub value: String,
    pub source: Option<String>,
    pub action: Option<String>,
    pub editor: Option<CpFieldEditor>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CpDetailSection {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub fields: Vec<CpDetailField>,
    #[serde(default)]
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CpItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub tag: Option<String>,
    pub mark: Option<String>,
    pub search_text: String,
    pub details: Vec<CpDetailSection>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CpActionSpec {
    pub id: String,
    pub label: String,
    pub shortcut: Option<String>,
    pub disabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CustomProvidersState {
    pub screen: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub status: Option<String>,
    pub busy: Option<String>,
    pub error: Option<String>,
    pub field_error: Option<String>,
    pub empty: Option<String>,
    pub form_mode: bool,
    pub selectable: bool,
    pub selected_value: Option<String>,
    pub items: Vec<CpItem>,
    pub actions: Vec<CpActionSpec>,
    pub can_go_back: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomProvidersAction {
    Select { value: String },
    Toggle { value: String },
    ToggleAll { values: Vec<String> },
    EditField { item_value: String, field_action: String, value: String },
    Invoke { action_id: String, item_value: Option<String> },
    Back,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPane {
    List,
    Details,
    Actions,
}

#[derive(Debug, Clone)]
enum InlineEditor {
    Text { item_value: String, field_action: String, field: TextField, placeholder: String },
    Choice { item_value: String, field_action: String, choices: Vec<CpChoice>, index: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpHit {
    Row(usize),
    Field(usize),
    Action(usize),
}

#[derive(Debug, Clone)]
pub struct CustomProvidersPanel {
    pub state: CustomProvidersState,
    focus: FocusPane,
    query: String,
    selected_row: usize,
    list_scroll: usize,
    selected_field: usize,
    detail_scroll: usize,
    selected_action: usize,
    editor: Option<InlineEditor>,
    inline_error: Option<String>,
    hits: Vec<HitTarget<CpHit>>,
    left_rect: Rect,
    right_rect: Rect,
}

impl CustomProvidersPanel {
    pub fn new(state: CustomProvidersState) -> Self {
        let mut panel = Self {
            focus: if state.form_mode { FocusPane::Details } else { FocusPane::List },
            state: CustomProvidersState::default(),
            query: String::new(),
            selected_row: 0,
            list_scroll: 0,
            selected_field: 0,
            detail_scroll: 0,
            selected_action: 0,
            editor: None,
            inline_error: None,
            hits: Vec::new(),
            left_rect: Rect::default(),
            right_rect: Rect::default(),
        };
        panel.apply_state(state);
        panel
    }

    pub fn apply_state(&mut self, next: CustomProvidersState) {
        let screen_changed = self.state.screen != next.screen;
        let prev_val = self.current_item().map(|i| i.value.clone());
        let field_err = next.field_error.clone();
        self.state = next;
        if let Some(err) = field_err {
            self.inline_error = Some(err);
        } else {
            self.inline_error = None;
            self.editor = None;
        }
        if screen_changed {
            self.query.clear();
            self.selected_row = 0;
            self.list_scroll = 0;
            self.selected_field = 0;
            self.detail_scroll = 0;
            self.selected_action = 0;
            self.focus = if self.state.form_mode { FocusPane::Details } else { FocusPane::List };
            if self.inline_error.is_some() {
                self.editor = None;
            }
        }
        let vis = self.visible_indices();
        let target = self.state.selected_value.clone().or(prev_val);
        self.selected_row = target
            .and_then(|t| vis.iter().position(|&idx| self.state.items[idx].value == t))
            .unwrap_or_else(|| self.selected_row.min(vis.len().saturating_sub(1)));
        self.selected_field = self.selected_field.min(self.current_fields().len().saturating_sub(1));
        self.selected_action = self.selected_action.min(self.state.actions.len().saturating_sub(1));
        if self.state.form_mode && self.focus == FocusPane::List {
            self.focus = FocusPane::Details;
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(114), area.height.min(30))
    }

    fn visible_indices(&self) -> Vec<usize> {
        let q = self.query.trim().to_ascii_lowercase();
        if q.is_empty() || self.state.form_mode {
            return (0..self.state.items.len()).collect();
        }
        let terms: Vec<&str> = q.split_whitespace().collect();
        self.state
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                let hay = format!(
                    "{} {} {} {} {}",
                    item.label,
                    item.value,
                    item.description.as_deref().unwrap_or(""),
                    item.tag.as_deref().unwrap_or(""),
                    item.search_text
                )
                .to_ascii_lowercase();
                terms.iter().all(|t| hay.contains(t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn current_item(&self) -> Option<&CpItem> {
        let vis = self.visible_indices();
        self.state.items.get(*vis.get(self.selected_row).or_else(|| vis.first())?)
    }

    fn current_fields(&self) -> Vec<&CpDetailField> {
        self.current_item().map(|i| i.details.iter().flat_map(|s| s.fields.iter()).collect()).unwrap_or_default()
    }

    fn invoke(&self, id: &str) -> SelectorOutcome<CustomProvidersAction> {
        SelectorOutcome::Action(CustomProvidersAction::Invoke {
            action_id: id.to_string(),
            item_value: self.current_item().map(|i| i.value.clone()),
        })
    }

    fn invoke_primary(&self) -> Option<SelectorOutcome<CustomProvidersAction>> {
        self.state.actions.first().filter(|a| !a.disabled).map(|a| self.invoke(&a.id))
    }

    fn cycle_focus(&mut self, delta: isize) {
        let mut panes = Vec::new();
        if !self.state.form_mode { panes.push(FocusPane::List); }
        if !self.current_fields().is_empty() || self.state.form_mode { panes.push(FocusPane::Details); }
        if !self.state.actions.is_empty() { panes.push(FocusPane::Actions); }
        if let Some(&next) = panes.get(wrap_step(panes.iter().position(|&p| p == self.focus).unwrap_or(0), panes.len(), delta)) {
            self.focus = next;
        }
    }

    fn match_shortcut(&self, key: KeyEvent) -> Option<&str> {
        self.state.actions.iter().find_map(|a| {
            let sc = (!a.disabled).then_some(a.shortcut.as_deref())??;
            let ch = sc.strip_prefix("Ctrl+").or_else(|| sc.strip_prefix("ctrl+"))?;
            (ch.len() == 1 && ch.chars().next().is_some_and(|c| key.is_ctrl(c.to_ascii_lowercase()))).then_some(a.id.as_str())
        })
    }

    fn begin_edit_current_field(&mut self) -> bool {
        let Some(item_value) = self.current_item().map(|i| i.value.clone()) else { return false };
        let (action, editor) = {
            let fields = self.current_fields();
            let Some(f) = fields.get(self.selected_field) else { return false };
            let (Some(a), Some(e)) = (&f.action, &f.editor) else { return false };
            (a.clone(), e.clone())
        };
        self.inline_error = None;
        self.editor = Some(match editor {
            CpFieldEditor::Text { value, placeholder } => {
                let mut field = TextField::single_line();
                field.set_text(value);
                InlineEditor::Text { item_value, field_action: action, field, placeholder }
            }
            CpFieldEditor::Choice { value, choices } => {
                let index = choices.iter().position(|c| c.value == value).unwrap_or(0);
                InlineEditor::Choice { item_value, field_action: action, choices, index }
            }
        });
        true
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if let Some(InlineEditor::Text { field, .. }) = &mut self.editor {
            field.insert_str_nonempty(text)
        } else if !self.state.form_mode && self.focus == FocusPane::List {
            let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
            if cleaned.is_empty() {
                return false;
            }
            self.query.push_str(&cleaned);
            self.selected_row = 0;
            true
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        if self.editor.is_some() {
            return self.handle_editor_key(key);
        }
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if !self.query.is_empty() && self.focus == FocusPane::List {
                self.query.clear();
                self.selected_row = 0;
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Action(if self.state.can_go_back { CustomProvidersAction::Back } else { CustomProvidersAction::Close });
        }
        if let Some(id) = self.match_shortcut(key).map(str::to_string) {
            return self.invoke(&id);
        }
        if self.state.selectable && key.is_ctrl('a') {
            let values = self.visible_indices().into_iter().map(|i| self.state.items[i].value.clone()).collect();
            return SelectorOutcome::Action(CustomProvidersAction::ToggleAll { values });
        }
        if key.code == KeyCode::Tab || key.code == KeyCode::BackTab {
            self.cycle_focus(if key.code == KeyCode::BackTab || key.modifiers.shift { -1 } else { 1 });
            return SelectorOutcome::Handled;
        }
        match self.focus {
            FocusPane::List => self.handle_list_key(key),
            FocusPane::Details => self.handle_details_key(key),
            FocusPane::Actions => self.handle_actions_key(key),
        }
    }

    fn handle_editor_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.editor = None;
            self.inline_error = None;
            return SelectorOutcome::Handled;
        }
        let Some(editor) = &mut self.editor else { return SelectorOutcome::Handled };
        match editor {
            InlineEditor::Text { item_value, field_action, field, .. } => match field.handle_inline_edit_key(key) {
                InlineEditEvent::Submitted(value) => {
                    field.set_text(value.clone());
                    SelectorOutcome::Action(CustomProvidersAction::EditField {
                        item_value: item_value.clone(),
                        field_action: field_action.clone(),
                        value,
                    })
                }
                InlineEditEvent::Cancelled => {
                    self.editor = None;
                    self.inline_error = None;
                    SelectorOutcome::Handled
                }
                InlineEditEvent::Continue => SelectorOutcome::Handled,
            },
            InlineEditor::Choice { item_value, field_action, choices, index } => {
                if choices.is_empty() {
                    self.editor = None;
                    return SelectorOutcome::Handled;
                }
                match key.code {
                    KeyCode::Up | KeyCode::Left => *index = wrap_step(*index, choices.len(), -1),
                    KeyCode::Down | KeyCode::Right | KeyCode::Tab => *index = wrap_step(*index, choices.len(), 1),
                    KeyCode::Enter => {
                        return SelectorOutcome::Action(CustomProvidersAction::EditField {
                            item_value: item_value.clone(),
                            field_action: field_action.clone(),
                            value: choices[*index].value.clone(),
                        });
                    }
                    _ => {}
                }
                SelectorOutcome::Handled
            }
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        let vis = self.visible_indices();
        match key.code {
            KeyCode::Up | KeyCode::Down if !vis.is_empty() => {
                self.selected_row = wrap_step(self.selected_row, vis.len(), if key.code == KeyCode::Up { -1 } else { 1 });
                self.selected_field = 0;
                self.detail_scroll = 0;
            }
            KeyCode::Right if !self.current_fields().is_empty() => self.focus = FocusPane::Details,
            KeyCode::Char(' ') if self.state.selectable && key.modifiers.is_empty() => {
                if let Some(item) = self.current_item() {
                    return SelectorOutcome::Action(CustomProvidersAction::Toggle { value: item.value.clone() });
                }
            }
            KeyCode::Enter => {
                if self.state.selectable
                    && let Some(out) = self.invoke_primary()
                {
                    return out;
                }
                if let Some(item) = self.current_item() {
                    if self.state.screen == "models" {
                        if !self.current_fields().is_empty() { self.focus = FocusPane::Details; }
                        return SelectorOutcome::Handled;
                    }
                    return SelectorOutcome::Action(CustomProvidersAction::Select { value: item.value.clone() });
                }
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected_row = 0;
            }
            _ => {
                if let Some(ch) = key.printable_char() {
                    self.query.push(ch);
                    self.selected_row = 0;
                    self.selected_field = 0;
                }
            }
        }
        SelectorOutcome::Handled
    }

    fn handle_details_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        let fields = self.current_fields();
        match key.code {
            KeyCode::Up | KeyCode::Down if !fields.is_empty() => {
                self.selected_field = wrap_step(self.selected_field, fields.len(), if key.code == KeyCode::Up { -1 } else { 1 });
            }
            KeyCode::Left if !self.state.form_mode => self.focus = FocusPane::List,
            KeyCode::Enter => {
                if !self.begin_edit_current_field()
                    && self.state.form_mode
                    && let Some(out) = self.invoke_primary()
                {
                    return out;
                }
            }
            _ => {}
        }
        SelectorOutcome::Handled
    }

    fn handle_actions_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        let len = self.state.actions.len();
        if len == 0 { return SelectorOutcome::Handled; }
        match key.code {
            KeyCode::Left | KeyCode::Up => self.selected_action = wrap_step(self.selected_action, len, -1),
            KeyCode::Right | KeyCode::Down => self.selected_action = wrap_step(self.selected_action, len, 1),
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(act) = self.state.actions.get(self.selected_action)
                    && !act.disabled
                {
                    return self.invoke(&act.id.clone());
                }
            }
            _ => {}
        }
        SelectorOutcome::Handled
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<CustomProvidersAction> {
        match event.kind {
            MouseKind::WheelUp | MouseKind::WheelDown => {
                let up = event.kind == MouseKind::WheelUp;
                let vis_len = self.visible_indices().len();
                if self.left_rect.contains(event.x, event.y) && vis_len > 0 {
                    self.selected_row = if up { self.selected_row.saturating_sub(1) } else { (self.selected_row + 1).min(vis_len - 1) };
                } else if self.right_rect.contains(event.x, event.y) {
                    self.detail_scroll = if up { self.detail_scroll.saturating_sub(2) } else { self.detail_scroll.saturating_add(2) };
                }
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.is_plain_left() => {
                if let Some(&hit) = hit_test(&self.hits, event.x, event.y) {
                    match hit {
                        CpHit::Row(row) => {
                            self.focus = FocusPane::List;
                            self.editor = None;
                            let same = self.selected_row == row;
                            self.selected_row = row;
                            self.selected_field = 0;
                            self.detail_scroll = 0;
                            if let Some(item) = self.current_item() {
                                if self.state.selectable {
                                    return SelectorOutcome::Action(CustomProvidersAction::Toggle { value: item.value.clone() });
                                }
                                if same && self.state.screen != "models" {
                                    return SelectorOutcome::Action(CustomProvidersAction::Select { value: item.value.clone() });
                                }
                            }
                        }
                        CpHit::Field(idx) => {
                            self.focus = FocusPane::Details;
                            self.selected_field = idx;
                            let _ = self.begin_edit_current_field();
                        }
                        CpHit::Action(idx) => {
                            if let Some(a) = self.state.actions.get(idx).filter(|a| !a.disabled) {
                                self.focus = FocusPane::Actions;
                                self.selected_action = idx;
                                return self.invoke(&a.id.clone());
                            }
                        }
                    }
                }
                SelectorOutcome::Handled
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> Rect {
        self.hits.clear();
        let rect = self.modal_rect(area);
        let title = sanitize_untrusted(&self.state.title, SanitizeMode::SingleLine);
        let inner = draw_panel_box(buf, rect, &title, None, theme);
        if inner.height < 4 || inner.width < 20 { return rect; }
        let mut y = inner.y;

        if let Some(busy) = &self.state.busy {
            let msg = format!("⟳ {}", sanitize_untrusted(busy, SanitizeMode::SingleLine));
            paint_clipped(buf, inner.x, y, inner.width, &msg, theme.fg(ThemeToken::Warning).bold());
            y += 1;
        } else if let Some(err) = self.inline_error.as_ref().or(self.state.error.as_ref()) {
            let msg = format!("! {}", sanitize_untrusted(err, SanitizeMode::SingleLine));
            paint_clipped(buf, inner.x, y, inner.width, &msg, theme.fg(ThemeToken::Error));
            y += 1;
        } else if let Some(sub) = &self.state.subtitle {
            paint_clipped(buf, inner.x, y, inner.width, &sanitize_untrusted(sub, SanitizeMode::SingleLine), theme.fg(ThemeToken::Muted));
            y += 1;
        }

        if !self.state.form_mode {
            let filter = if self.query.is_empty() {
                "Filter: (type to search)".to_string()
            } else {
                format!("Filter: {}", sanitize_untrusted(&self.query, SanitizeMode::SingleLine))
            };
            let status = self.state.status.as_deref().unwrap_or("");
            let right_w = display_width(status) as u16;
            paint_clipped(
                buf, inner.x, y, inner.width.saturating_sub(right_w.saturating_add(2)), &filter,
                theme.fg(if self.query.is_empty() { ThemeToken::Dim } else { ThemeToken::Text }),
            );
            if !status.is_empty() {
                paint_clipped(buf, inner.right().saturating_sub(right_w), y, right_w, status, theme.fg(ThemeToken::Accent));
            }
            y += 1;
        } else if let Some(status) = &self.state.status {
            paint_clipped(buf, inner.x, y, inner.width, status, theme.fg(ThemeToken::Accent));
            y += 1;
        }

        let footer_y = inner.bottom().saturating_sub(2);
        let hint_y = inner.bottom().saturating_sub(1);
        let body_h = footer_y.saturating_sub(y).max(1);
        if self.state.form_mode {
            self.left_rect = Rect::default();
            self.right_rect = Rect::new(inner.x, y, inner.width, body_h);
            self.render_details(buf, self.right_rect, theme);
        } else {
            let left_w = (inner.width * 42 / 100).clamp(18, inner.width.saturating_sub(18).max(18));
            let div_x = inner.x + left_w;
            self.left_rect = Rect::new(inner.x, y, left_w, body_h);
            self.right_rect = Rect::new(div_x + 2, y, inner.right().saturating_sub(div_x + 2), body_h);
            self.render_list(buf, self.left_rect, theme);
            for dy in 0..body_h {
                buf.write_str(div_x, y + dy, div_x + 1, "│", theme.fg(ThemeToken::BorderMuted), None);
            }
            if self.right_rect.width >= 8 { self.render_details(buf, self.right_rect, theme); }
        }

        let bar_items: Vec<(String, Style, CpHit)> = self.state.actions.iter().enumerate().map(|(i, act)| {
            let txt = match &act.shortcut { Some(sc) => format!("[{} {}]", act.label, sc), None => format!("[{}]", act.label) };
            let st = if act.disabled { theme.fg(ThemeToken::Dim) }
                else if self.focus == FocusPane::Actions && self.selected_action == i { theme.fg(ThemeToken::Accent).reverse().bold() }
                else { theme.fg(ThemeToken::Accent) };
            (txt, st, CpHit::Action(i))
        }).collect();
        let bar_refs: Vec<(&str, Style, CpHit)> = bar_items.iter().map(|(s, st, h)| (s.as_str(), *st, *h)).collect();
        paint_hit_bar(buf, inner.x, footer_y, inner.right(), &bar_refs, &mut self.hits);

        let hint = if self.editor.is_some() { "Enter save · Esc cancel" }
            else if self.state.selectable { "Space toggle · Ctrl+A all · Tab focus · Enter apply/edit · Esc back" }
            else { "↑/↓ navigate · Tab switch pane · Enter open/edit · Esc back" };
        paint_clipped(buf, inner.x, hint_y, inner.width, hint, theme.fg(ThemeToken::Dim));
        rect
    }

    fn render_list(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let vis = self.visible_indices();
        if vis.is_empty() {
            paint_clipped(buf, area.x, area.y, area.width, self.state.empty.as_deref().unwrap_or("No matching items."), theme.fg(ThemeToken::Muted));
            return;
        }
        let max_items = (usize::from(area.height) / 2).max(1);
        self.list_scroll = scroll_window(vis.len(), self.selected_row, max_items, self.list_scroll);
        for slot in 0..max_items {
            let Some(&item_idx) = vis.get(self.list_scroll + slot) else { break };
            let ry = area.y + (slot * 2) as u16;
            if ry >= area.bottom() { break; }
            let item = &self.state.items[item_idx];
            let primary = format!(
                "{}{}{}",
                item.mark.as_deref().map(|m| format!("{m} ")).unwrap_or_default(),
                sanitize_untrusted(&item.label, SanitizeMode::SingleLine),
                item.tag.as_deref().map(|t| format!(" [{t}]")).unwrap_or_default(),
            );
            let row_rect = Rect::new(area.x, ry, area.width, 1);
            paint_selectable_row(
                buf, row_rect, &primary, self.list_scroll + slot == self.selected_row,
                theme.fg(ThemeToken::Text), theme.color(ThemeToken::SelectedBg),
            );
            self.hits.push(HitTarget::new(row_rect, CpHit::Row(self.list_scroll + slot)));
            if let Some(desc) = &item.description && ry + 1 < area.bottom() {
                let drect = Rect::new(area.x, ry + 1, area.width, 1);
                let line = format!("  {}", sanitize_untrusted(desc, SanitizeMode::SingleLine));
                paint_clipped(buf, drect.x, drect.y, drect.width, &line, theme.fg(ThemeToken::Dim));
                self.hits.push(HitTarget::new(drect, CpHit::Row(self.list_scroll + slot)));
            }
        }
    }

    fn render_details(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let Some(item) = self.current_item().cloned() else {
            paint_clipped(buf, area.x, area.y, area.width, "Select an item to inspect.", theme.fg(ThemeToken::Dim));
            return;
        };
        let mut lines: Vec<(String, Style, Option<usize>)> = Vec::new();
        let mut field_idx = 0usize;
        for sec in &item.details {
            if !sec.title.is_empty() {
                lines.push((sanitize_untrusted(&sec.title, SanitizeMode::SingleLine).to_string(), theme.fg(ThemeToken::Accent).bold(), None));
            }
            for line in &sec.lines {
                lines.push((format!("  {}", sanitize_untrusted(line, SanitizeMode::SingleLine)), theme.fg(ThemeToken::Muted), None));
            }
            for f in &sec.fields {
                let idx = field_idx;
                field_idx += 1;
                let is_sel = self.focus == FocusPane::Details && idx == self.selected_field;
                let is_ed = is_sel && matches!(
                    &self.editor,
                    Some(InlineEditor::Text { field_action, .. } | InlineEditor::Choice { field_action, .. })
                        if f.action.as_deref() == Some(field_action.as_str())
                );
                let val = if is_ed {
                    match &self.editor {
                        Some(InlineEditor::Text { field: tf, placeholder, .. }) => {
                            let t = tf.display_text();
                            if t.is_empty() && !placeholder.is_empty() {
                                format!("[| {placeholder}]")
                            } else {
                                let char_pos = tf.text()[..tf.cursor_byte().min(tf.text().len())].chars().count();
                                let split = t.char_indices().nth(char_pos).map_or(t.len(), |(i, _)| i);
                                format!("[{}|{}]", &t[..split], &t[split..])
                            }
                        }
                        Some(InlineEditor::Choice { choices, index, .. }) => {
                            let lbl = choices.get(*index).map(|c| if c.label.is_empty() { c.value.as_str() } else { c.label.as_str() }).unwrap_or("");
                            format!("◀ {lbl} ▶")
                        }
                        None => f.value.clone(),
                    }
                } else {
                    f.value.clone()
                };
                let src = f.source.as_deref().filter(|s| !s.is_empty()).map(|s| format!("  ({s})")).unwrap_or_default();
                let row = format!(
                    "{}{}: {}{}",
                    if is_sel { "▸ " } else { "  " },
                    sanitize_untrusted(&f.label, SanitizeMode::SingleLine),
                    sanitize_untrusted(&val, SanitizeMode::SingleLine),
                    src
                );
                let st = if is_ed { theme.fg(ThemeToken::Accent).bold() }
                    else if is_sel { theme.fg(ThemeToken::Text).reverse() }
                    else if f.editor.is_some() { theme.fg(ThemeToken::Text) }
                    else { theme.fg(ThemeToken::Muted) };
                lines.push((row, st, f.editor.as_ref().map(|_| idx)));
            }
            lines.push((String::new(), theme.fg(ThemeToken::Dim), None));
        }
        let vis_h = usize::from(area.height).max(1);
        if self.focus == FocusPane::Details
            && let Some(sel_line) = lines.iter().position(|(_, _, hit)| *hit == Some(self.selected_field))
        {
            self.detail_scroll = scroll_window(lines.len(), sel_line, vis_h, self.detail_scroll);
        }
        self.detail_scroll = self.detail_scroll.min(lines.len().saturating_sub(vis_h));
        for dy in 0..vis_h {
            let Some((text, style, hit)) = lines.get(self.detail_scroll + dy) else { break };
            let ry = area.y + dy as u16;
            paint_clipped(buf, area.x, ry, area.width, text, *style);
            if let Some(fidx) = hit {
                self.hits.push(HitTarget::new(Rect::new(area.x, ry, area.width, 1), CpHit::Field(*fidx)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_two_pane_workbench_and_handles_shortcuts_and_inline_edits() {
        let state: CustomProvidersState = serde_json::from_value(serde_json::json!({
            "screen": "providers",
            "title": "Custom providers",
            "items": [{
                "value": "custom.demo",
                "label": "custom.demo",
                "description": "2 models · openai-completions",
                "tag": "static",
                "details": [{
                    "title": "Connection",
                    "fields": [
                        {
                            "label": "Endpoint",
                            "value": "https://demo.test/v1",
                            "action": "endpoint",
                            "editor": { "kind": "text", "value": "https://demo.test/v1" }
                        },
                        {
                            "label": "API",
                            "value": "openai-completions",
                            "action": "api",
                            "editor": {
                                "kind": "choice",
                                "value": "openai-completions",
                                "choices": [
                                    { "value": "openai-completions", "label": "OpenAI Chat" },
                                    { "value": "openai-responses", "label": "OpenAI Responses" }
                                ]
                            }
                        }
                    ]
                }]
            }],
            "actions": [{ "id": "add", "label": "+ Add provider", "shortcut": "Ctrl+N" }]
        }))
        .unwrap();
        let mut panel = CustomProvidersPanel::new(state);
        let mut buf = CellBuffer::new(100, 26);
        assert!(panel.render(&mut buf, Rect::new(0, 0, 100, 26), &Theme::metis_default()).width > 40);
        assert_eq!(
            panel.handle_key(KeyEvent::ctrl('n')),
            SelectorOutcome::Action(CustomProvidersAction::Invoke { action_id: "add".into(), item_value: Some("custom.demo".into()) })
        );
        panel.handle_key(KeyEvent::named(KeyCode::Tab));
        panel.handle_key(KeyEvent::named(KeyCode::Down));
        panel.handle_key(KeyEvent::named(KeyCode::Enter));
        panel.handle_key(KeyEvent::named(KeyCode::Down));
        assert_eq!(
            panel.handle_key(KeyEvent::named(KeyCode::Enter)),
            SelectorOutcome::Action(CustomProvidersAction::EditField {
                item_value: "custom.demo".into(),
                field_action: "api".into(),
                value: "openai-responses".into(),
            })
        );
    }
}
