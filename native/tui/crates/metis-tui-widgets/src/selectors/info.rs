use metis_tui_render::{CellBuffer, Rect, Theme, ThemeToken};

use crate::input::{KeyCode, KeyEvent, TextField};
use crate::ui::{
    SelectorOutcome, centered_rect, draw_panel_box, format_pct, format_tokens_compact,
    move_list_selection, paint_clipped,
};

use super::fuzzy::fuzzy_filter_indices_into;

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

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(84), area.height.min(24))
    }

    pub fn filtered(&self) -> Vec<&HotkeyEntry> {
        fuzzy_filter_indices_into(&self.entries, self.query.text(), |e, buf| {
            buf.push_str(&e.category);
            buf.push(' ');
            buf.push_str(&e.shortcut);
            buf.push(' ');
            buf.push_str(&e.description);
        })
        .into_iter()
        .map(|i| &self.entries[i])
        .collect()
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.query.insert_str_nonempty(text) {
            self.scroll = 0;
            true
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<()> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            if !self.query.text().is_empty() {
                self.query.clear();
                self.scroll = 0;
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Closed;
        }
        if matches!(key.code, KeyCode::Home | KeyCode::End) && key.modifiers.is_empty() {
            let _ = self.query.handle_key(key);
            return SelectorOutcome::Handled;
        }
        let len = if self.query.text().trim().is_empty() {
            self.entries.len()
        } else {
            self.filtered().len()
        };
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
        let modal = self.modal_rect(area);
        let inner = draw_panel_box(buf, modal, "Keyboard Shortcuts", Some("Esc close"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheWasteBreakdown {
    pub reason: String,
    pub wasted_tokens: u64,
    pub occurrences: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCostBreakdown {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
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
    pub by_model: Vec<ModelCostBreakdown>,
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

    pub fn line_count(&self) -> usize {
        let mut count = 6;
        if !self.data.by_model.is_empty() {
            count += 2 + self.data.by_model.len();
        }
        if !self.data.cache_waste.is_empty() {
            count += 2 + self.data.cache_waste.len();
        }
        count
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(78), (self.line_count() as u16 + 4).min(area.height))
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
        if !d.by_model.is_empty() {
            out.push(String::new());
            out.push("Per-Model Usage:".to_string());
            for m in &d.by_model {
                out.push(format!(
                    "  • {} — ↑{} ↓{} · ${:.4}",
                    m.model,
                    format_tokens_compact(m.input_tokens),
                    format_tokens_compact(m.output_tokens),
                    m.cost_usd,
                ));
            }
        }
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
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            return SelectorOutcome::Closed;
        }
        if move_list_selection(key, self.line_count(), &mut self.scroll, 6) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let lines = self.lines();
        let modal = self.modal_rect(area);
        let inner = draw_panel_box(buf, modal, "Session Stats", Some("Esc close"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let max_scroll = lines.len().saturating_sub(usize::from(inner.height));
        let scroll = self.scroll.min(max_scroll);
        for dy in 0..usize::from(inner.height) {
            let Some(line) = lines.get(scroll + dy) else {
                break;
            };
            paint_clipped(buf, inner.x, inner.y + dy as u16, inner.width, line, text_s);
        }
    }
}
