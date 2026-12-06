use metis_tui_render::{
    CellBuffer, Rect, SanitizeMode, Style, Theme, ThemeToken, display_width, sanitize_untrusted,
    truncate_to_width,
};

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    HitTarget, SelectorOutcome, centered_rect, draw_panel_box, hit_test, paint_clipped,
    paint_hit_bar, paint_selectable_row, scroll_window, wrap_step,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpFieldEditor {
    Text { value: String, placeholder: String },
    Choice { value: String, choices: Vec<(String, String)> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpDetailField {
    pub label: String,
    pub value: String,
    pub source: Option<String>,
    pub action: Option<String>,
    pub editor: Option<CpFieldEditor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpDetailSection {
    pub title: String,
    pub fields: Vec<CpDetailField>,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub tag: Option<String>,
    pub mark: Option<String>,
    pub search_text: String,
    pub details: Vec<CpDetailSection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpActionSpec {
    pub id: String,
    pub label: String,
    pub shortcut: Option<String>,
    pub disabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
    Choice { item_value: String, field_action: String, choices: Vec<(String, String)>, index: usize },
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
        let prev_selected_val = self.current_item().map(|i| i.value.clone());
        let field_err = next.field_error.clone();
        self.state = next;

        if let Some(err) = field_err {
            self.inline_error = Some(err);
            return;
        }
        self.inline_error = None;
        self.editor = None;

        if screen_changed {
            self.query.clear();
            self.selected_row = 0;
            self.list_scroll = 0;
            self.selected_field = 0;
            self.detail_scroll = 0;
            self.selected_action = 0;
            self.focus = if self.state.form_mode { FocusPane::Details } else { FocusPane::List };
        }

        let target_val = self.state.selected_value.clone().or(prev_selected_val);
        let visible = self.visible_indices();
        if let Some(target) = target_val
            && let Some(pos) = visible.iter().position(|&idx| self.state.items[idx].value == target)
        {
            self.selected_row = pos;
        } else if !visible.is_empty() {
            self.selected_row = self.selected_row.min(visible.len() - 1);
        } else {
            self.selected_row = 0;
        }

        let field_count = self.current_fields().len();
        if field_count > 0 {
            self.selected_field = self.selected_field.min(field_count - 1);
        } else {
            self.selected_field = 0;
        }
        if !self.state.actions.is_empty() {
            self.selected_action = self.selected_action.min(self.state.actions.len() - 1);
        } else {
            self.selected_action = 0;
        }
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
            .map(|(idx, _)| idx)
            .collect()
    }

    fn current_item(&self) -> Option<&CpItem> {
        let vis = self.visible_indices();
        let idx = *vis.get(self.selected_row).or_else(|| vis.first())?;
        self.state.items.get(idx)
    }

    fn current_fields(&self) -> Vec<&CpDetailField> {
        let Some(item) = self.current_item() else {
            return Vec::new();
        };
        item.details.iter().flat_map(|s| s.fields.iter()).collect()
    }

    fn cycle_focus(&mut self, delta: isize) {
        let mut panes = Vec::new();
        if !self.state.form_mode {
            panes.push(FocusPane::List);
        }
        if !self.current_fields().is_empty() || self.state.form_mode {
            panes.push(FocusPane::Details);
        }
        if !self.state.actions.is_empty() {
            panes.push(FocusPane::Actions);
        }
        if panes.is_empty() {
            return;
        }
        let cur = panes.iter().position(|&p| p == self.focus).unwrap_or(0);
        let next = wrap_step(cur, panes.len(), delta);
        self.focus = panes[next];
    }

    fn match_shortcut(&self, key: KeyEvent) -> Option<&CpActionSpec> {
        for action in &self.state.actions {
            if action.disabled {
                continue;
            }
            let Some(sc) = action.shortcut.as_deref() else {
                continue;
            };
            if let Some(ch) = sc.strip_prefix("Ctrl+").or_else(|| sc.strip_prefix("ctrl+"))
                && ch.len() == 1
                && let Some(c) = ch.chars().next()
                && key.is_ctrl(c.to_ascii_lowercase())
            {
                return Some(action);
            }
        }
        None
    }

    fn begin_edit_current_field(&mut self) -> bool {
        let Some(item) = self.current_item() else {
            return false;
        };
        let item_value = item.value.clone();
        let (action, editor) = {
            let fields = self.current_fields();
            let Some(field) = fields.get(self.selected_field) else {
                return false;
            };
            let (Some(action), Some(editor)) = (&field.action, &field.editor) else {
                return false;
            };
            (action.clone(), editor.clone())
        };
        self.inline_error = None;
        self.editor = Some(match editor {
            CpFieldEditor::Text { value, placeholder } => {
                let mut tf = TextField::single_line();
                tf.set_text(value);
                InlineEditor::Text {
                    item_value,
                    field_action: action,
                    field: tf,
                    placeholder,
                }
            }
            CpFieldEditor::Choice { value, choices } => {
                let index = choices.iter().position(|(v, _)| v == &value).unwrap_or(0);
                InlineEditor::Choice {
                    item_value,
                    field_action: action,
                    choices,
                    index,
                }
            }
        });
        true
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if let Some(InlineEditor::Text { field, .. }) = &mut self.editor {
            return field.insert_str_nonempty(text);
        }
        false
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        if let Some(editor) = &mut self.editor {
            match editor {
                InlineEditor::Text {
                    item_value,
                    field_action,
                    field,
                    ..
                } => {
                    if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                        self.editor = None;
                        self.inline_error = None;
                        return SelectorOutcome::Handled;
                    }
                    match field.handle_inline_edit_key(key) {
                        InlineEditEvent::Submitted(val) => {
                            let iv = item_value.clone();
                            let fa = field_action.clone();
                            return SelectorOutcome::Action(CustomProvidersAction::EditField {
                                item_value: iv,
                                field_action: fa,
                                value: val,
                            });
                        }
                        InlineEditEvent::Cancelled => {
                            self.editor = None;
                            self.inline_error = None;
                            return SelectorOutcome::Handled;
                        }
                        InlineEditEvent::Continue => return SelectorOutcome::Handled,
                    }
                }
                InlineEditor::Choice {
                    item_value,
                    field_action,
                    choices,
                    index,
                } => {
                    if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                        self.editor = None;
                        self.inline_error = None;
                        return SelectorOutcome::Handled;
                    }
                    if choices.is_empty() {
                        self.editor = None;
                        return SelectorOutcome::Handled;
                    }
                    match key.code {
                        KeyCode::Up | KeyCode::Left => {
                            *index = wrap_step(*index, choices.len(), -1);
                            return SelectorOutcome::Handled;
                        }
                        KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                            *index = wrap_step(*index, choices.len(), 1);
                            return SelectorOutcome::Handled;
                        }
                        KeyCode::Enter => {
                            let val = choices[*index].0.clone();
                            let iv = item_value.clone();
                            let fa = field_action.clone();
                            return SelectorOutcome::Action(CustomProvidersAction::EditField {
                                item_value: iv,
                                field_action: fa,
                                value: val,
                            });
                        }
                        _ => return SelectorOutcome::Handled,
                    }
                }
            }
        }

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if !self.query.is_empty() && self.focus == FocusPane::List {
                self.query.clear();
                self.selected_row = 0;
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Action(if self.state.can_go_back {
                CustomProvidersAction::Back
            } else {
                CustomProvidersAction::Close
            });
        }

        if let Some(action) = self.match_shortcut(key) {
            return SelectorOutcome::Action(CustomProvidersAction::Invoke {
                action_id: action.id.clone(),
                item_value: self.current_item().map(|i| i.value.clone()),
            });
        }

        if self.state.selectable && key.is_ctrl('a') {
            let values = self
                .visible_indices()
                .into_iter()
                .map(|i| self.state.items[i].value.clone())
                .collect();
            return SelectorOutcome::Action(CustomProvidersAction::ToggleAll { values });
        }

        if key.code == KeyCode::Tab {
            self.cycle_focus(if key.modifiers.shift { -1 } else { 1 });
            return SelectorOutcome::Handled;
        }
        if key.code == KeyCode::BackTab {
            self.cycle_focus(-1);
            return SelectorOutcome::Handled;
        }

        match self.focus {
            FocusPane::List => self.handle_list_key(key),
            FocusPane::Details => self.handle_details_key(key),
            FocusPane::Actions => self.handle_actions_key(key),
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        let vis = self.visible_indices();
        match key.code {
            KeyCode::Up if !vis.is_empty() => {
                self.selected_row = wrap_step(self.selected_row, vis.len(), -1);
                self.selected_field = 0;
                self.detail_scroll = 0;
                SelectorOutcome::Handled
            }
            KeyCode::Down if !vis.is_empty() => {
                self.selected_row = wrap_step(self.selected_row, vis.len(), 1);
                self.selected_field = 0;
                self.detail_scroll = 0;
                SelectorOutcome::Handled
            }
            KeyCode::Right if !self.current_fields().is_empty() => {
                self.focus = FocusPane::Details;
                SelectorOutcome::Handled
            }
            KeyCode::Char(' ') if self.state.selectable && key.modifiers.is_empty() => {
                if let Some(item) = self.current_item() {
                    SelectorOutcome::Action(CustomProvidersAction::Toggle {
                        value: item.value.clone(),
                    })
                } else {
                    SelectorOutcome::Handled
                }
            }
            KeyCode::Enter => {
                if self.state.selectable {
                    if let Some(primary) = self.state.actions.first().filter(|a| !a.disabled) {
                        return SelectorOutcome::Action(CustomProvidersAction::Invoke {
                            action_id: primary.id.clone(),
                            item_value: self.current_item().map(|i| i.value.clone()),
                        });
                    }
                }
                if let Some(item) = self.current_item() {
                    if self.state.screen == "models" {
                        if !self.current_fields().is_empty() {
                            self.focus = FocusPane::Details;
                        }
                        return SelectorOutcome::Handled;
                    }
                    SelectorOutcome::Action(CustomProvidersAction::Select {
                        value: item.value.clone(),
                    })
                } else {
                    SelectorOutcome::Handled
                }
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected_row = 0;
                SelectorOutcome::Handled
            }
            _ => {
                if let Some(ch) = key.printable_char() {
                    self.query.push(ch);
                    self.selected_row = 0;
                    self.selected_field = 0;
                    return SelectorOutcome::Handled;
                }
                SelectorOutcome::Handled
            }
        }
    }

    fn handle_details_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        let fields = self.current_fields();
        match key.code {
            KeyCode::Up if !fields.is_empty() => {
                self.selected_field = wrap_step(self.selected_field, fields.len(), -1);
                SelectorOutcome::Handled
            }
            KeyCode::Down if !fields.is_empty() => {
                self.selected_field = wrap_step(self.selected_field, fields.len(), 1);
                SelectorOutcome::Handled
            }
            KeyCode::Left if !self.state.form_mode => {
                self.focus = FocusPane::List;
                SelectorOutcome::Handled
            }
            KeyCode::Enter => {
                if self.begin_edit_current_field() {
                    return SelectorOutcome::Handled;
                }
                if self.state.form_mode
                    && let Some(primary) = self.state.actions.first().filter(|a| !a.disabled)
                {
                    return SelectorOutcome::Action(CustomProvidersAction::Invoke {
                        action_id: primary.id.clone(),
                        item_value: self.current_item().map(|i| i.value.clone()),
                    });
                }
                SelectorOutcome::Handled
            }
            _ => SelectorOutcome::Handled,
        }
    }

    fn handle_actions_key(&mut self, key: KeyEvent) -> SelectorOutcome<CustomProvidersAction> {
        let len = self.state.actions.len();
        if len == 0 {
            return SelectorOutcome::Handled;
        }
        match key.code {
            KeyCode::Left | KeyCode::Up => {
                self.selected_action = wrap_step(self.selected_action, len, -1);
                SelectorOutcome::Handled
            }
            KeyCode::Right | KeyCode::Down => {
                self.selected_action = wrap_step(self.selected_action, len, 1);
                SelectorOutcome::Handled
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let action = &self.state.actions[self.selected_action];
                if action.disabled {
                    return SelectorOutcome::Handled;
                }
                SelectorOutcome::Action(CustomProvidersAction::Invoke {
                    action_id: action.id.clone(),
                    item_value: self.current_item().map(|i| i.value.clone()),
                })
            }
            _ => SelectorOutcome::Handled,
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<CustomProvidersAction> {
        match event.kind {
            MouseKind::WheelUp => {
                if self.left_rect.contains(event.x, event.y) && !self.visible_indices().is_empty() {
                    self.selected_row = self.selected_row.saturating_sub(1);
                } else if self.right_rect.contains(event.x, event.y) {
                    self.detail_scroll = self.detail_scroll.saturating_sub(2);
                }
                SelectorOutcome::Handled
            }
            MouseKind::WheelDown => {
                let vis_len = self.visible_indices().len();
                if self.left_rect.contains(event.x, event.y) && vis_len > 0 {
                    self.selected_row = (self.selected_row + 1).min(vis_len - 1);
                } else if self.right_rect.contains(event.x, event.y) {
                    self.detail_scroll = self.detail_scroll.saturating_add(2);
                }
                SelectorOutcome::Handled
            }
            MouseKind::Click | MouseKind::Press => {
                if let Some(&hit) = hit_test(&self.hits, event.x, event.y) {
                    match hit {
                        CpHit::Row(row) => {
                            self.focus = FocusPane::List;
                            self.editor = None;
                            let same_row = self.selected_row == row;
                            self.selected_row = row;
                            self.selected_field = 0;
                            self.detail_scroll = 0;
                            if self.state.selectable
                                && let Some(item) = self.current_item()
                            {
                                return SelectorOutcome::Action(CustomProvidersAction::Toggle {
                                    value: item.value.clone(),
                                });
                            }
                            if same_row
                                && self.state.screen != "models"
                                && let Some(item) = self.current_item()
                            {
                                return SelectorOutcome::Action(CustomProvidersAction::Select {
                                    value: item.value.clone(),
                                });
                            }
                        }
                        CpHit::Field(idx) => {
                            self.focus = FocusPane::Details;
                            self.selected_field = idx;
                            let _ = self.begin_edit_current_field();
                        }
                        CpHit::Action(idx) => {
                            if let Some(action) = self.state.actions.get(idx)
                                && !action.disabled
                            {
                                self.focus = FocusPane::Actions;
                                self.selected_action = idx;
                                return SelectorOutcome::Action(CustomProvidersAction::Invoke {
                                    action_id: action.id.clone(),
                                    item_value: self.current_item().map(|i| i.value.clone()),
                                });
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
        if inner.height < 4 || inner.width < 20 {
            return rect;
        }

        let mut y = inner.y;

        if let Some(busy) = &self.state.busy {
            let line = format!("⟳ {}", sanitize_untrusted(busy, SanitizeMode::SingleLine));
            paint_clipped(buf, inner.x, y, inner.width, &line, theme.fg(ThemeToken::Warning).bold());
            y += 1;
        } else if let Some(err) = self.inline_error.as_ref().or(self.state.error.as_ref()) {
            let line = format!("! {}", sanitize_untrusted(err, SanitizeMode::SingleLine));
            paint_clipped(buf, inner.x, y, inner.width, &line, theme.fg(ThemeToken::Error));
            y += 1;
        } else if let Some(sub) = &self.state.subtitle {
            let line = sanitize_untrusted(sub, SanitizeMode::SingleLine);
            paint_clipped(buf, inner.x, y, inner.width, &line, theme.fg(ThemeToken::Muted));
            y += 1;
        }

        if !self.state.form_mode {
            let search_label = if self.query.is_empty() {
                "Filter: (type to search)".to_string()
            } else {
                format!("Filter: {}", sanitize_untrusted(&self.query, SanitizeMode::SingleLine))
            };
            let status = self.state.status.as_deref().unwrap_or("");
            let right_w = display_width(status) as u16;
            let left_w = inner.width.saturating_sub(right_w.saturating_add(2));
            paint_clipped(
                buf,
                inner.x,
                y,
                left_w,
                &search_label,
                theme.fg(if self.query.is_empty() { ThemeToken::Dim } else { ThemeToken::Text }),
            );
            if !status.is_empty() {
                paint_clipped(
                    buf,
                    inner.right().saturating_sub(right_w),
                    y,
                    right_w,
                    status,
                    theme.fg(ThemeToken::Accent),
                );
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
            let right_x = div_x + 2;
            let right_w = inner.right().saturating_sub(right_x);
            self.left_rect = Rect::new(inner.x, y, left_w, body_h);
            self.right_rect = Rect::new(right_x, y, right_w, body_h);

            self.render_list(buf, self.left_rect, theme);
            for dy in 0..body_h {
                buf.write_str(div_x, y + dy, div_x + 1, "│", theme.fg(ThemeToken::BorderMuted), None);
            }
            if right_w >= 8 {
                self.render_details(buf, self.right_rect, theme);
            }
        }

        let bar_items: Vec<(String, CpHit, Style)> = self
            .state
            .actions
            .iter()
            .enumerate()
            .map(|(i, act)| {
                let text = match &act.shortcut {
                    Some(sc) => format!("[{} {}]", act.label, sc),
                    None => format!("[{}]", act.label),
                };
                let style = if act.disabled {
                    theme.fg(ThemeToken::Dim)
                } else if self.focus == FocusPane::Actions && self.selected_action == i {
                    theme.fg(ThemeToken::Accent).reverse().bold()
                } else {
                    theme.fg(ThemeToken::Accent)
                };
                (text, CpHit::Action(i), style)
            })
            .collect();
        let bar_refs: Vec<(&str, Style, CpHit)> = bar_items.iter().map(|(s, h, st)| (s.as_str(), *st, *h)).collect();
        paint_hit_bar(buf, inner.x, footer_y, inner.right(), &bar_refs, &mut self.hits);

        let hint = if self.editor.is_some() {
            "Enter save · Esc cancel"
        } else if self.state.selectable {
            "Space toggle · Ctrl+A all · Tab focus · Enter apply/edit · Esc back"
        } else {
            "↑/↓ navigate · Tab switch pane · Enter open/edit · Esc back"
        };
        paint_clipped(buf, inner.x, hint_y, inner.width, hint, theme.fg(ThemeToken::Dim));
        rect
    }

    fn render_list(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let vis = self.visible_indices();
        if vis.is_empty() {
            let msg = self.state.empty.as_deref().unwrap_or("No matching items.");
            paint_clipped(buf, area.x, area.y, area.width, msg, theme.fg(ThemeToken::Muted));
            return;
        }
        let rows_per_item = 2usize;
        let max_items = (usize::from(area.height) / rows_per_item).max(1);
        self.list_scroll = scroll_window(vis.len(), self.selected_row, max_items, self.list_scroll);

        for slot in 0..max_items {
            let vis_pos = self.list_scroll + slot;
            let Some(&item_idx) = vis.get(vis_pos) else {
                break;
            };
            let item = &self.state.items[item_idx];
            let ry = area.y + (slot * rows_per_item) as u16;
            if ry >= area.bottom() {
                break;
            }
            let selected = vis_pos == self.selected_row;
            let active = selected && self.focus == FocusPane::List;
            let prefix = match &item.mark {
                Some(m) => format!("{m} "),
                None => String::new(),
            };
            let tag = match &item.tag {
                Some(t) => format!(" [{t}]"),
                None => String::new(),
            };
            let primary = format!(
                "{}{}{}",
                prefix,
                sanitize_untrusted(&item.label, SanitizeMode::SingleLine),
                tag
            );
            let row_rect = Rect::new(area.x, ry, area.width, 1);
            paint_selectable_row(
                buf,
                row_rect,
                &primary,
                active || selected,
                theme.fg(ThemeToken::Text),
                theme.color(ThemeToken::SelectedBg),
            );
            self.hits.push(HitTarget::new(row_rect, CpHit::Row(vis_pos)));
            if let Some(desc) = &item.description
                && ry + 1 < area.bottom()
            {
                let line = format!("  {}", sanitize_untrusted(desc, SanitizeMode::SingleLine));
                paint_clipped(buf, area.x, ry + 1, area.width, &line, theme.fg(ThemeToken::Dim));
                self.hits.push(HitTarget::new(
                    Rect::new(area.x, ry + 1, area.width, 1),
                    CpHit::Row(vis_pos),
                ));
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
        for section in &item.details {
            if !section.title.is_empty() {
                lines.push((
                    sanitize_untrusted(&section.title, SanitizeMode::SingleLine).to_string(),
                    theme.fg(ThemeToken::Accent).bold(),
                    None,
                ));
            }
            for line in &section.lines {
                lines.push((
                    format!("  {}", sanitize_untrusted(line, SanitizeMode::SingleLine)),
                    theme.fg(ThemeToken::Muted),
                    None,
                ));
            }
            for field in &section.fields {
                let idx = field_idx;
                field_idx += 1;
                let is_sel = self.focus == FocusPane::Details && idx == self.selected_field;
                let is_editing = match &self.editor {
                    Some(InlineEditor::Text { field_action, .. }) | Some(InlineEditor::Choice { field_action, .. }) => {
                        field.action.as_deref() == Some(field_action.as_str()) && is_sel
                    }
                    None => false,
                };
                let value_display = if is_editing {
                    match &self.editor {
                        Some(InlineEditor::Text { field: tf, placeholder, .. }) => {
                            let txt = tf.display_text();
                            if txt.is_empty() && !placeholder.is_empty() {
                                format!("[| {placeholder}]")
                            } else {
                                format!("[{txt}|]")
                            }
                        }
                        Some(InlineEditor::Choice { choices, index, .. }) => {
                            let label = choices.get(*index).map(|(_, l)| l.as_str()).unwrap_or("");
                            format!("◀ {label} ▶")
                        }
                        None => field.value.clone(),
                    }
                } else {
                    field.value.clone()
                };
                let src = match &field.source {
                    Some(s) if !s.is_empty() => format!("  ({s})"),
                    _ => String::new(),
                };
                let marker = if is_sel { "▸ " } else { "  " };
                let row = format!(
                    "{}{}: {}{}",
                    marker,
                    sanitize_untrusted(&field.label, SanitizeMode::SingleLine),
                    sanitize_untrusted(&value_display, SanitizeMode::SingleLine),
                    src
                );
                let style = if is_editing {
                    theme.fg(ThemeToken::Accent).bold()
                } else if is_sel {
                    theme.fg(ThemeToken::Text).reverse()
                } else if field.editor.is_some() {
                    theme.fg(ThemeToken::Text)
                } else {
                    theme.fg(ThemeToken::Muted)
                };
                lines.push((row, style, field.editor.as_ref().map(|_| idx)));
            }
            lines.push((String::new(), theme.fg(ThemeToken::Dim), None));
        }

        let visible_h = usize::from(area.height).max(1);
        let max_scroll = lines.len().saturating_sub(visible_h);
        if self.detail_scroll > max_scroll {
            self.detail_scroll = max_scroll;
        }
        for dy in 0..visible_h {
            let Some((text, style, hit_field)) = lines.get(self.detail_scroll + dy) else {
                break;
            };
            let ry = area.y + dy as u16;
            let clipped = truncate_to_width(text, usize::from(area.width), "…");
            buf.write_str(area.x, ry, area.right(), &clipped, *style, None);
            if let Some(fidx) = hit_field {
                self.hits.push(HitTarget::new(Rect::new(area.x, ry, area.width, 1), CpHit::Field(*fidx)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> CustomProvidersState {
        CustomProvidersState {
            screen: "providers".into(),
            title: "Custom providers".into(),
            items: vec![CpItem {
                value: "custom.demo".into(),
                label: "custom.demo".into(),
                description: Some("2 models · openai-completions".into()),
                tag: Some("static".into()),
                mark: None,
                search_text: "custom.demo https://demo.test/v1".into(),
                details: vec![CpDetailSection {
                    title: "Connection".into(),
                    lines: Vec::new(),
                    fields: vec![
                        CpDetailField {
                            label: "Endpoint".into(),
                            value: "https://demo.test/v1".into(),
                            source: Some("saved".into()),
                            action: Some("endpoint".into()),
                            editor: Some(CpFieldEditor::Text {
                                value: "https://demo.test/v1".into(),
                                placeholder: "Required".into(),
                            }),
                        },
                        CpDetailField {
                            label: "API".into(),
                            value: "openai-completions".into(),
                            source: Some("saved".into()),
                            action: Some("api".into()),
                            editor: Some(CpFieldEditor::Choice {
                                value: "openai-completions".into(),
                                choices: vec![
                                    ("openai-completions".into(), "OpenAI Chat".into()),
                                    ("openai-responses".into(), "OpenAI Responses".into()),
                                ],
                            }),
                        },
                    ],
                }],
            }],
            actions: vec![CpActionSpec {
                id: "add".into(),
                label: "+ Add provider".into(),
                shortcut: Some("Ctrl+N".into()),
                disabled: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn renders_two_pane_workbench_and_handles_shortcuts_and_inline_edits() {
        let mut panel = CustomProvidersPanel::new(sample_state());
        let theme = Theme::metis_default();
        let mut buf = CellBuffer::new(100, 26);
        let rect = panel.render(&mut buf, Rect::new(0, 0, 100, 26), &theme);
        assert!(rect.width > 40);

        let shortcut_out = panel.handle_key(KeyEvent::ctrl('n'));
        assert_eq!(
            shortcut_out,
            SelectorOutcome::Action(CustomProvidersAction::Invoke {
                action_id: "add".into(),
                item_value: Some("custom.demo".into()),
            })
        );

        panel.handle_key(KeyEvent::named(KeyCode::Tab));
        panel.handle_key(KeyEvent::named(KeyCode::Down));
        panel.handle_key(KeyEvent::named(KeyCode::Enter));
        panel.handle_key(KeyEvent::named(KeyCode::Down));
        let edit_out = panel.handle_key(KeyEvent::named(KeyCode::Enter));
        assert_eq!(
            edit_out,
            SelectorOutcome::Action(CustomProvidersAction::EditField {
                item_value: "custom.demo".into(),
                field_action: "api".into(),
                value: "openai-responses".into(),
            })
        );
    }
}
