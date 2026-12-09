use metis_tui_render::{
    CellBuffer, Rect, RowBreakKind, SanitizeMode, StyledRow, StyledSpan, Theme, ThemeToken,
    sanitize_untrusted, truncate_to_width,
};
use serde_json::{Map, Value, json};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind};
use crate::ui::{
    HitTarget, SelectorOutcome, centered_rect, draw_panel_box, format_tokens_compact,
    handle_wheel_scroll, hit_test, paint_clipped, paint_selectable_row, scroll_window, wrap_step,
};

#[derive(Debug, Clone, PartialEq)]
pub struct CondenseOption {
    pub value: Value,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CondenseField {
    pub id: String,
    pub label: String,
    pub description: String,
    pub options: Vec<CondenseOption>,
    pub selected: usize,
    pub default_index: usize,
    pub text_value: Option<String>,
    pub default_text: Option<String>,
}

impl CondenseField {
    pub fn current_value(&self) -> Value {
        if let Some(text) = &self.text_value {
            return Value::String(text.clone());
        }
        self.options
            .get(self.selected)
            .map_or(Value::Null, |o| o.value.clone())
    }

    pub fn current_label(&self) -> &str {
        if let Some(text) = &self.text_value {
            return if text.is_empty() { "(empty)" } else { text.as_str() };
        }
        self.options
            .get(self.selected)
            .map_or("—", |o| o.label.as_str())
    }

    pub fn is_text(&self) -> bool {
        self.text_value.is_some()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CondenseFormAction {
    Save(Map<String, Value>),
    Close,
}

#[derive(Debug, Clone)]
pub struct CondenseFormModal {
    pub fields: Vec<CondenseField>,
    pub selected: usize,
    pub scroll: usize,
    pub dirty: bool,
    row_targets: Vec<HitTarget<usize>>,
}

impl CondenseFormModal {
    pub fn new(fields: Vec<CondenseField>) -> Self {
        Self { fields, selected: 0, scroll: 0, dirty: false, row_targets: Vec::new() }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(86), area.height.min(20))
    }

    /// Standard `/pruner` settings form matching `src/condense/setting-fields.ts`.
    pub fn default_pruner_form() -> Self {
        let opt = |v: Value, l: &str| CondenseOption { value: v, label: l.to_string() };
        Self::new(vec![
            CondenseField {
                id: "pruneOn".to_string(),
                label: "Prune trigger".to_string(),
                description: "When to summarize tool outputs (agent-message recommended).".to_string(),
                options: vec![
                    opt(json!("agent-message"), "Agent message"),
                    opt(json!("on-demand"), "On demand"),
                ],
                selected: 0,
                default_index: 0,
                text_value: None,
                default_text: None,
            },
            CondenseField {
                id: "batchingMode".to_string(),
                label: "Batching mode".to_string(),
                description: "Keep tool rounds per turn or merge across visible text groups.".to_string(),
                options: vec![
                    opt(json!("turn"), "Per request"),
                    opt(json!("text-group"), "Per text group"),
                ],
                selected: 0,
                default_index: 0,
                text_value: None,
                default_text: None,
            },
            CondenseField {
                id: "summarizerThinking".to_string(),
                label: "Summarizer thinking".to_string(),
                description: "Reasoning budget requested for background summarizer calls.".to_string(),
                options: vec![
                    opt(json!("default"), "Default"),
                    opt(json!("off"), "Off"),
                    opt(json!("minimal"), "Minimal"),
                    opt(json!("low"), "Low"),
                ],
                selected: 0,
                default_index: 0,
                text_value: None,
                default_text: None,
            },
            CondenseField {
                id: "autoBudget".to_string(),
                label: "Auto budget".to_string(),
                description: "Automatic token pressure ceiling before background condensing.".to_string(),
                options: vec![
                    opt(Value::Null, "Off"),
                    opt(json!(60000), "60k"),
                    opt(json!(100000), "100k"),
                    opt(json!(140000), "140k"),
                ],
                selected: 2,
                default_index: 2,
                text_value: None,
                default_text: None,
            },
            CondenseField {
                id: "showPruneStatusLine".to_string(),
                label: "Prune status line".to_string(),
                description: "Show foldable prune status line in footer.".to_string(),
                options: vec![opt(json!(true), "ON"), opt(json!(false), "OFF")],
                selected: 0,
                default_index: 0,
                text_value: None,
                default_text: None,
            },
            CondenseField {
                id: "quietOversizedSkips".to_string(),
                label: "Quiet oversized skips".to_string(),
                description: "Suppress non-error skip/deferral notifications.".to_string(),
                options: vec![opt(json!(false), "OFF"), opt(json!(true), "ON")],
                selected: 0,
                default_index: 0,
                text_value: None,
                default_text: None,
            },
        ])
    }

    pub fn values_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        for f in &self.fields {
            map.insert(f.id.clone(), f.current_value());
        }
        map
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<CondenseFormAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Action(CondenseFormAction::Close);
        }
        if key.is_ctrl('s') {
            self.dirty = false;
            return SelectorOutcome::Action(CondenseFormAction::Save(self.values_map()));
        }
        if key.is_ctrl('r') {
            for f in &mut self.fields {
                if let Some(def) = &f.default_text {
                    f.text_value = Some(def.clone());
                } else {
                    f.selected = f.default_index.min(f.options.len().saturating_sub(1));
                }
            }
            self.dirty = true;
            return SelectorOutcome::Handled;
        }
        if !self.fields.is_empty() && self.fields[self.selected].is_text() {
            let f = &mut self.fields[self.selected];
            if key.modifiers.is_empty() || key.modifiers.shift {
                match key.code {
                    KeyCode::Backspace => {
                        if let Some(text) = &mut f.text_value {
                            text.pop();
                            self.dirty = true;
                        }
                        return SelectorOutcome::Handled;
                    }
                    KeyCode::Char(c) if !c.is_control() => {
                        if let Some(text) = &mut f.text_value {
                            text.push(c);
                            self.dirty = true;
                        }
                        return SelectorOutcome::Handled;
                    }
                    _ => {}
                }
            }
        }
        if key.modifiers.is_empty() && !self.fields.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.selected = wrap_step(self.selected, self.fields.len(), -1);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down => {
                    self.selected = wrap_step(self.selected, self.fields.len(), 1);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right => {
                    let f = &mut self.fields[self.selected];
                    if !f.options.is_empty() {
                        f.selected = wrap_step(f.selected, f.options.len(), 1);
                        self.dirty = true;
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Left => {
                    let f = &mut self.fields[self.selected];
                    if !f.options.is_empty() {
                        f.selected = wrap_step(f.selected, f.options.len(), -1);
                        self.dirty = true;
                    }
                    return SelectorOutcome::Handled;
                }
                _ => {}
            }
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<CondenseFormAction> {
        if self.fields.is_empty() {
            return SelectorOutcome::Ignored;
        }
        if handle_wheel_scroll(event, &mut self.selected, self.fields.len().saturating_sub(1), 1) {
            return SelectorOutcome::Handled;
        }
        match event.kind {
            MouseKind::Click if event.is_plain_left() => {
                if let Some(&idx) = hit_test(&self.row_targets, event.x, event.y) {
                    self.selected = idx;
                    if let Some(f) = self.fields.get_mut(idx)
                        && !f.options.is_empty()
                    {
                        f.selected = wrap_step(f.selected, f.options.len(), 1);
                        self.dirty = true;
                    }
                    return SelectorOutcome::Handled;
                }
            }
            _ => {}
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.row_targets.clear();
        let modal = self.modal_rect(area);
        let badge = if self.dirty { "modified · Ctrl+S save" } else { "Ctrl+S save · Ctrl+R reset" };
        let inner = draw_panel_box(buf, modal, "Context Pruner (/pruner)", Some(badge), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let desc_lines: Vec<String> = self
            .fields
            .get(self.selected)
            .map(|f| {
                let mut out = Vec::new();
                let max_w = usize::from(inner.width).max(1);
                let mut cur = String::new();
                let mut cur_w = 0usize;
                for word in f.description.split_whitespace() {
                    let ww = word.chars().count();
                    let sep = usize::from(!cur.is_empty());
                    if cur_w + sep + ww > max_w && !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    if !cur.is_empty() {
                        cur.push(' ');
                        cur_w += 1;
                    }
                    cur.push_str(word);
                    cur_w += ww;
                }
                if !cur.is_empty() {
                    out.push(cur);
                }
                out.truncate(2);
                out
            })
            .unwrap_or_default();
        let footer_h = (desc_lines.len() as u16).min(inner.height.saturating_sub(1));
        let list_h = usize::from(inner.height.saturating_sub(footer_h + 1).max(1));
        self.scroll = scroll_window(self.fields.len(), self.selected, list_h, self.scroll);
        for dy in 0..list_h {
            let idx = self.scroll + dy;
            let Some(f) = self.fields.get(idx) else {
                break;
            };
            let y = inner.y + dy as u16;
            let line = format!("{:<24}  <{}>", f.label, f.current_label());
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
        for (i, dline) in desc_lines.iter().take(usize::from(footer_h)).enumerate() {
            let y = inner.bottom().saturating_sub(footer_h) + i as u16;
            paint_clipped(buf, inner.x, y, inner.width, dline, dim);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CondenseProgressWidget {
    pub active: bool,
    pub phase: String,
    pub completed: u32,
    pub total: u32,
    pub saved_tokens: u64,
}

impl CondenseProgressWidget {
    pub fn render_row(&self, width: usize, theme: &Theme) -> Option<StyledRow> {
        if !self.active || width == 0 {
            return None;
        }
        let pct = if self.total > 0 {
            ((u64::from(self.completed) * 100) / u64::from(self.total)).min(100) as usize
        } else {
            0
        };
        let bar_w = 10usize;
        let filled = (pct * bar_w) / 100;
        let bar = format!("[{}{}]", "█".repeat(filled), "░".repeat(bar_w - filled));
        let saved = if self.saved_tokens > 0 {
            format!(" · saved {} tok", format_tokens_compact(self.saved_tokens))
        } else {
            String::new()
        };
        let label = format!(
            "• Condensing {} {bar} {pct}% ({}/{}){saved}",
            sanitize_untrusted(&self.phase, SanitizeMode::SingleLine),
            self.completed,
            self.total,
        );
        let accent = theme.fg(ThemeToken::Accent);
        Some(StyledRow::decoration(
            vec![StyledSpan::new(truncate_to_width(&label, width, "…"), accent)],
            RowBreakKind::HardNewline,
        ))
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> bool {
        if area.is_empty() {
            return false;
        }
        let Some(row) = self.render_row(usize::from(area.width), theme) else {
            return false;
        };
        buf.paint_rows(&[row], Rect::new(area.x, area.y, area.width, 1), 0);
        true
    }
}
