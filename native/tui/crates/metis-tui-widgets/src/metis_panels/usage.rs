use metis_tui_render::{
    CellBuffer, Color, Rect, SanitizeMode, Style, Theme, ThemeToken, display_width,
    sanitize_untrusted, truncate_to_width,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    HitTarget, SelectorOutcome, centered_percent_rect, draw_panel_box, format_tokens_compact,
    hit_test, paint_clipped, paint_hit_bar, paint_scrollbar, paint_selectable_row, scroll_window,
    wrap_step,
};

const BRAILLE_BASE: u32 = 0x2800;
const DOT_BITS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
const SERIES_PALETTE: [(u8, u8, u8); 6] = [
    (86, 212, 221),
    (210, 145, 255),
    (245, 208, 86),
    (112, 224, 140),
    (110, 168, 254),
    (248, 128, 128),
];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsagePeriodTab {
    pub id: String,
    pub label: String,
    pub active: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageGraphSeries {
    pub key: String,
    pub label: String,
    pub points: Vec<f64>,
    pub total: f64,
    pub total_label: String,
    pub pct_label: String,
    pub hidden: bool,
    pub is_total: bool,
    pub is_other: bool,
    pub first_idx: i32,
    pub last_idx: i32,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageGraphPayload {
    pub metric_label: String,
    pub group_label: String,
    pub cumulative: bool,
    pub bucket_count: usize,
    pub y_max: f64,
    pub y_max_label: String,
    pub y_mid_label: String,
    pub y_zero_label: String,
    pub x_start_label: String,
    pub x_mid_label: String,
    pub x_end_label: String,
    pub series: Vec<UsageGraphSeries>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageTableModelRow {
    pub model: String,
    pub sessions: u64,
    pub messages: u64,
    pub cost: f64,
    pub tokens: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub cache_tokens: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageTableProviderRow {
    pub provider: String,
    pub sessions: u64,
    pub messages: u64,
    pub cost: f64,
    pub tokens: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub cache_tokens: u64,
    pub expanded: bool,
    pub models: Vec<UsageTableModelRow>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageTableTotals {
    pub sessions: u64,
    pub messages: u64,
    pub cost: f64,
    pub tokens: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub cache_tokens: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageTablePayload {
    pub filter: String,
    pub hidden_count: usize,
    pub rows: Vec<UsageTableProviderRow>,
    pub totals: UsageTableTotals,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageInsightItem {
    pub kind: String,
    pub stat: String,
    pub headline: String,
    pub advice: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageInsightsPayload {
    pub has_usage: bool,
    pub total_cost: f64,
    pub structure: Vec<UsageInsightItem>,
    pub alarms: Vec<UsageInsightItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsagePanelState {
    pub status: String,
    pub loading_text: String,
    pub error: String,
    pub view: String,
    pub period: String,
    pub period_label: String,
    pub period_tabs: Vec<UsagePeriodTab>,
    pub notice: String,
    pub notice_tone: String,
    pub copy_text: String,
    pub graph: Option<UsageGraphPayload>,
    pub table: Option<UsageTablePayload>,
    pub insights: Option<UsageInsightsPayload>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UsageAction {
    Send { kind: String, payload: Value },
    CopyText(String),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsageHit {
    View(&'static str),
    Period(usize),
    Series(usize),
    Provider(usize),
    Control(&'static str),
}

#[derive(Debug, Clone)]
pub struct UsagePanel {
    pub state: UsagePanelState,
    legend_selected: usize,
    legend_scroll: usize,
    table_selected: usize,
    table_scroll: usize,
    insights_scroll: usize,
    filtering: bool,
    filter_field: TextField,
    hits: Vec<HitTarget<UsageHit>>,
}

impl UsagePanel {
    pub fn new(state: UsagePanelState) -> Self {
        let mut panel = Self {
            state,
            legend_selected: 0,
            legend_scroll: 0,
            table_selected: 0,
            table_scroll: 0,
            insights_scroll: 0,
            filtering: false,
            filter_field: TextField::single_line(),
            hits: Vec::new(),
        };
        panel.clamp_selection();
        panel
    }

    pub fn apply_state(&mut self, state: UsagePanelState) {
        let view_changed = self.state.view != state.view || self.state.period != state.period;
        self.state = state;
        if view_changed {
            self.insights_scroll = 0;
        }
        if !self.filtering
            && let Some(tbl) = &self.state.table
            && self.filter_field.text() != tbl.filter
        {
            self.filter_field.set_text(&tbl.filter);
        }
        self.clamp_selection();
    }

    fn clamp_selection(&mut self) {
        if let Some(g) = &self.state.graph {
            self.legend_selected = self.legend_selected.min(g.series.len().saturating_sub(1));
        } else {
            self.legend_selected = 0;
        }
        if let Some(t) = &self.state.table {
            self.table_selected = self.table_selected.min(t.rows.len().saturating_sub(1));
        } else {
            self.table_selected = 0;
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> SelectorOutcome<UsageAction> {
        if !self.filtering {
            return SelectorOutcome::Ignored;
        }
        self.filter_field.insert_str(text);
        SelectorOutcome::Action(UsageAction::Send {
            kind: "set_filter".into(),
            payload: json!({ "filter": self.filter_field.text() }),
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<UsageAction> {
        if self.filtering {
            let prev = self.filter_field.text().to_string();
            match self.filter_field.handle_inline_edit_key(key) {
                InlineEditEvent::Cancelled => {
                    self.filtering = false;
                    self.filter_field.set_text("");
                    return SelectorOutcome::Action(UsageAction::Send {
                        kind: "set_filter".into(),
                        payload: json!({ "filter": "" }),
                    });
                }
                InlineEditEvent::Submitted(_) => {
                    self.filtering = false;
                    return SelectorOutcome::Handled;
                }
                InlineEditEvent::Continue => {
                    if self.filter_field.text() != prev {
                        return SelectorOutcome::Action(UsageAction::Send {
                            kind: "set_filter".into(),
                            payload: json!({ "filter": self.filter_field.text() }),
                        });
                    }
                    return SelectorOutcome::Handled;
                }
            }
        }

        if self.state.status == "loading" {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('q') => SelectorOutcome::Action(UsageAction::Close),
                _ => SelectorOutcome::Handled,
            };
        }

        match key.code {
            KeyCode::Esc => {
                if self.state.view == "table" && !self.filter_field.text().is_empty() {
                    self.filter_field.set_text("");
                    return SelectorOutcome::Action(UsageAction::Send {
                        kind: "set_filter".into(),
                        payload: json!({ "filter": "" }),
                    });
                }
                return SelectorOutcome::Action(UsageAction::Close);
            }
            KeyCode::Char('q') => return SelectorOutcome::Action(UsageAction::Close),
            KeyCode::Char('v') => {
                return SelectorOutcome::Action(UsageAction::Send {
                    kind: "cycle_view".into(),
                    payload: json!({}),
                });
            }
            KeyCode::Tab if key.modifiers.shift => {
                return SelectorOutcome::Action(UsageAction::Send {
                    kind: "step_period".into(),
                    payload: json!({ "delta": -1 }),
                });
            }
            KeyCode::BackTab | KeyCode::Left => {
                return SelectorOutcome::Action(UsageAction::Send {
                    kind: "step_period".into(),
                    payload: json!({ "delta": -1 }),
                });
            }
            KeyCode::Tab | KeyCode::Right => {
                return SelectorOutcome::Action(UsageAction::Send {
                    kind: "step_period".into(),
                    payload: json!({ "delta": 1 }),
                });
            }
            KeyCode::Char('e') => {
                return SelectorOutcome::Action(UsageAction::Send {
                    kind: "export".into(),
                    payload: json!({}),
                });
            }
            KeyCode::Char('y') => {
                if !self.state.copy_text.is_empty() {
                    return SelectorOutcome::Action(UsageAction::CopyText(self.state.copy_text.clone()));
                }
                return SelectorOutcome::Handled;
            }
            KeyCode::Char('r') => {
                return SelectorOutcome::Action(UsageAction::Send {
                    kind: "refresh".into(),
                    payload: json!({}),
                });
            }
            _ => {}
        }

        match self.state.view.as_str() {
            "graph" => self.handle_graph_key(key),
            "table" => self.handle_table_key(key),
            "insights" => self.handle_insights_key(key),
            _ => SelectorOutcome::Ignored,
        }
    }

    fn handle_graph_key(&mut self, key: KeyEvent) -> SelectorOutcome<UsageAction> {
        let len = self.state.graph.as_ref().map_or(0, |g| g.series.len());
        match key.code {
            KeyCode::Char('m') => SelectorOutcome::Action(UsageAction::Send {
                kind: "cycle_metric".into(),
                payload: json!({}),
            }),
            KeyCode::Char('g') => SelectorOutcome::Action(UsageAction::Send {
                kind: "cycle_group".into(),
                payload: json!({}),
            }),
            KeyCode::Char('c') => SelectorOutcome::Action(UsageAction::Send {
                kind: "toggle_cumulative".into(),
                payload: json!({}),
            }),
            KeyCode::Char('a') => SelectorOutcome::Action(UsageAction::Send {
                kind: "show_all_series".into(),
                payload: json!({}),
            }),
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                self.legend_selected = wrap_step(self.legend_selected, len, -1);
                SelectorOutcome::Handled
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                self.legend_selected = wrap_step(self.legend_selected, len, 1);
                SelectorOutcome::Handled
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(s) = self.state.graph.as_ref().and_then(|g| g.series.get(self.legend_selected)) {
                    return SelectorOutcome::Action(UsageAction::Send {
                        kind: "toggle_series".into(),
                        payload: json!({ "key": s.key }),
                    });
                }
                SelectorOutcome::Handled
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    fn handle_table_key(&mut self, key: KeyEvent) -> SelectorOutcome<UsageAction> {
        let len = self.state.table.as_ref().map_or(0, |t| t.rows.len());
        match key.code {
            KeyCode::Char('/') => {
                self.filtering = true;
                let existing = self.state.table.as_ref().map(|t| t.filter.as_str()).unwrap_or("");
                self.filter_field.set_text(existing);
                SelectorOutcome::Handled
            }
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                self.table_selected = wrap_step(self.table_selected, len, -1);
                SelectorOutcome::Handled
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                self.table_selected = wrap_step(self.table_selected, len, 1);
                SelectorOutcome::Handled
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(row) = self.state.table.as_ref().and_then(|t| t.rows.get(self.table_selected)) {
                    return SelectorOutcome::Action(UsageAction::Send {
                        kind: "toggle_provider".into(),
                        payload: json!({ "provider": row.provider }),
                    });
                }
                SelectorOutcome::Handled
            }
            KeyCode::Char('x') => {
                if let Some(row) = self.state.table.as_ref().and_then(|t| t.rows.get(self.table_selected)) {
                    return SelectorOutcome::Action(UsageAction::Send {
                        kind: "hide_provider".into(),
                        payload: json!({ "provider": row.provider }),
                    });
                }
                SelectorOutcome::Handled
            }
            KeyCode::Char('a') => {
                self.filter_field.set_text("");
                SelectorOutcome::Action(UsageAction::Send {
                    kind: "reset_table".into(),
                    payload: json!({}),
                })
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    fn handle_insights_key(&mut self, key: KeyEvent) -> SelectorOutcome<UsageAction> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.insights_scroll = self.insights_scroll.saturating_sub(1);
                SelectorOutcome::Handled
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.insights_scroll = self.insights_scroll.saturating_add(1);
                SelectorOutcome::Handled
            }
            KeyCode::PageUp => {
                self.insights_scroll = self.insights_scroll.saturating_sub(8);
                SelectorOutcome::Handled
            }
            KeyCode::PageDown => {
                self.insights_scroll = self.insights_scroll.saturating_add(8);
                SelectorOutcome::Handled
            }
            KeyCode::Home => {
                self.insights_scroll = 0;
                SelectorOutcome::Handled
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<UsageAction> {
        match event.kind {
            MouseKind::WheelUp => {
                match self.state.view.as_str() {
                    "table" => {
                        self.table_scroll = self.table_scroll.saturating_sub(3);
                        self.table_selected = self.table_selected.saturating_sub(1);
                    }
                    "insights" => self.insights_scroll = self.insights_scroll.saturating_sub(3),
                    "graph" => {
                        let len = self.state.graph.as_ref().map_or(0, |g| g.series.len());
                        if len > 0 {
                            self.legend_selected = self.legend_selected.saturating_sub(1);
                        }
                    }
                    _ => {}
                }
                SelectorOutcome::Handled
            }
            MouseKind::WheelDown => {
                match self.state.view.as_str() {
                    "table" => {
                        self.table_scroll = self.table_scroll.saturating_add(3);
                        let len = self.state.table.as_ref().map_or(0, |t| t.rows.len());
                        if len > 0 {
                            self.table_selected = (self.table_selected + 1).min(len - 1);
                        }
                    }
                    "insights" => self.insights_scroll = self.insights_scroll.saturating_add(3),
                    "graph" => {
                        let len = self.state.graph.as_ref().map_or(0, |g| g.series.len());
                        if len > 0 {
                            self.legend_selected = (self.legend_selected + 1).min(len - 1);
                        }
                    }
                    _ => {}
                }
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.is_plain_left() => {
                let Some(hit) = hit_test(&self.hits, event.x, event.y).cloned() else {
                    return SelectorOutcome::Ignored;
                };
                match hit {
                    UsageHit::View(view) => SelectorOutcome::Action(UsageAction::Send {
                        kind: "set_view".into(),
                        payload: json!({ "view": view }),
                    }),
                    UsageHit::Period(idx) => {
                        if let Some(tab) = self.state.period_tabs.get(idx) {
                            return SelectorOutcome::Action(UsageAction::Send {
                                kind: "set_period".into(),
                                payload: json!({ "period": tab.id }),
                            });
                        }
                        SelectorOutcome::Handled
                    }
                    UsageHit::Series(idx) => {
                        self.legend_selected = idx;
                        if let Some(s) = self.state.graph.as_ref().and_then(|g| g.series.get(idx)) {
                            return SelectorOutcome::Action(UsageAction::Send {
                                kind: "toggle_series".into(),
                                payload: json!({ "key": s.key }),
                            });
                        }
                        SelectorOutcome::Handled
                    }
                    UsageHit::Provider(idx) => {
                        self.table_selected = idx;
                        if let Some(r) = self.state.table.as_ref().and_then(|t| t.rows.get(idx)) {
                            return SelectorOutcome::Action(UsageAction::Send {
                                kind: "toggle_provider".into(),
                                payload: json!({ "provider": r.provider }),
                            });
                        }
                        SelectorOutcome::Handled
                    }
                    UsageHit::Control(kind) => SelectorOutcome::Action(UsageAction::Send {
                        kind: kind.into(),
                        payload: json!({}),
                    }),
                }
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> Rect {
        self.hits.clear();
        let rect = centered_percent_rect(area, 92, 88);
        let title = format!(" Usage · {} ", sanitize_untrusted(&self.state.period_label, SanitizeMode::SingleLine));
        let inner = draw_panel_box(buf, rect, &title, None, theme);
        if inner.width < 12 || inner.height < 6 {
            return rect;
        }

        let mut y = inner.y;
        let tab_st = |active: bool| {
            if active { theme.fg(ThemeToken::Accent).bold() } else { theme.fg(ThemeToken::Dim) }
        };
        let view_items = [
            (
                if self.state.view == "graph" { "[Graphs]" } else { "Graphs" },
                tab_st(self.state.view == "graph"),
                UsageHit::View("graph"),
            ),
            (
                if self.state.view == "table" { "[Table]" } else { "Table" },
                tab_st(self.state.view == "table"),
                UsageHit::View("table"),
            ),
            (
                if self.state.view == "insights" { "[Insights]" } else { "Insights" },
                tab_st(self.state.view == "insights"),
                UsageHit::View("insights"),
            ),
        ];
        paint_hit_bar(buf, inner.x, y, inner.right(), &view_items, &mut self.hits);
        y = y.saturating_add(1);

        let period_labels: Vec<(String, Style, UsageHit)> = self
            .state
            .period_tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let lbl = if t.active { format!("[{}]", t.label) } else { t.label.clone() };
                (lbl, tab_st(t.active), UsageHit::Period(i))
            })
            .collect();
        if !period_labels.is_empty() && y < inner.bottom().saturating_sub(2) {
            let refs: Vec<(&str, Style, UsageHit)> =
                period_labels.iter().map(|(s, st, h)| (s.as_str(), *st, *h)).collect();
            paint_hit_bar(buf, inner.x, y, inner.right(), &refs, &mut self.hits);
            y = y.saturating_add(1);
        }

        let footer_rows = if self.state.notice.is_empty() { 1u16 } else { 2u16 };
        let body_bottom = inner.bottom().saturating_sub(footer_rows);
        let body = Rect::new(inner.x, y.saturating_add(1), inner.width, body_bottom.saturating_sub(y.saturating_add(1)));

        if self.state.status == "loading" {
            let msg = if self.state.loading_text.is_empty() {
                "Scanning session logs..."
            } else {
                &self.state.loading_text
            };
            paint_clipped(buf, body.x, body.y.saturating_add(1), body.width, msg, theme.fg(ThemeToken::Accent));
            paint_clipped(buf, body.x, body.y.saturating_add(3), body.width, "Press Esc to cancel scan.", theme.fg(ThemeToken::Dim));
        } else if self.state.status == "error" {
            let err = sanitize_untrusted(&self.state.error, SanitizeMode::SingleLine);
            paint_clipped(buf, body.x, body.y.saturating_add(1), body.width, &err, theme.fg(ThemeToken::Error));
            paint_clipped(buf, body.x, body.y.saturating_add(3), body.width, "Press r to retry or Esc to close.", theme.fg(ThemeToken::Dim));
        } else {
            match self.state.view.as_str() {
                "graph" => self.render_graph(buf, body, theme),
                "table" => self.render_table(buf, body, theme),
                "insights" => self.render_insights(buf, body, theme),
                _ => {}
            }
        }

        let mut fy = body_bottom;
        if !self.state.notice.is_empty() && fy < inner.bottom() {
            let tok = match self.state.notice_tone.as_str() {
                "success" => ThemeToken::Success,
                "error" => ThemeToken::Error,
                _ => ThemeToken::Accent,
            };
            let text = sanitize_untrusted(&self.state.notice, SanitizeMode::SingleLine);
            paint_clipped(buf, inner.x, fy, inner.width, &text, theme.fg(tok));
            fy = fy.saturating_add(1);
        }
        if fy < inner.bottom() {
            let hints = match self.state.view.as_str() {
                "graph" => "v view · Tab/←→ period · m metric · g group · c cum/step · Enter toggle · a all · e export · y copy · q close",
                "table" => "v view · Tab/←→ period · ↑↓ select · Enter expand · / filter · x hide · a reset · e export · y copy · q close",
                _ => "v view · Tab/←→ period · ↑↓/PgUp/PgDn scroll · e export · y copy · r refresh · q close",
            };
            paint_clipped(buf, inner.x, fy, inner.width, hints, theme.fg(ThemeToken::Dim));
        }

        rect
    }

    fn render_graph(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let Some(g) = self.state.graph.clone() else {
            paint_clipped(buf, area.x, area.y, area.width, "No graph data.", theme.fg(ThemeToken::Dim));
            return;
        };
        if area.height < 6 {
            return;
        }
        let ctrl_labels = [
            (format!("Metric: {} [m]", g.metric_label), theme.fg(ThemeToken::Accent), UsageHit::Control("cycle_metric")),
            (format!("Group: {} [g]", g.group_label), theme.fg(ThemeToken::Text), UsageHit::Control("cycle_group")),
            (
                format!("Mode: {} [c]", if g.cumulative { "cumulative" } else { "per-bucket" }),
                theme.fg(ThemeToken::Dim),
                UsageHit::Control("toggle_cumulative"),
            ),
        ];
        let ctrl_refs: Vec<(&str, Style, UsageHit)> =
            ctrl_labels.iter().map(|(s, st, h)| (s.as_str(), *st, *h)).collect();
        paint_hit_bar(buf, area.x, area.y, area.right(), &ctrl_refs, &mut self.hits);

        let legend_rows = (g.series.len() as u16).min(8);
        let plot_avail = area.height.saturating_sub(legend_rows.saturating_add(3));
        let plot_h = plot_avail.clamp(4, 12) as usize;
        let chart_y = area.y.saturating_add(2);
        render_braille_chart(buf, Rect::new(area.x, chart_y, area.width, (plot_h + 1) as u16), &g, theme);

        let legend_y = chart_y.saturating_add((plot_h + 2) as u16);
        let avail_legend = area.bottom().saturating_sub(legend_y) as usize;
        self.legend_scroll = scroll_window(g.series.len(), self.legend_selected, avail_legend, self.legend_scroll);
        let start = self.legend_scroll;
        let end = (start + avail_legend).min(g.series.len());
        for (offset, idx) in (start..end).enumerate() {
            let row_y = legend_y.saturating_add(offset as u16);
            let s = &g.series[idx];
            let selected = idx == self.legend_selected;
            let dot = if s.hidden { "○" } else { "●" };
            let prefix = if selected { "▸ " } else { "  " };
            let label = truncate_to_width(&sanitize_untrusted(&s.label, SanitizeMode::SingleLine), 26, "…");
            let pct = if s.pct_label.is_empty() { String::new() } else { format!(" ({})", s.pct_label) };
            let line = format!("{prefix}{dot} {label:<26} {:>9}{pct}", s.total_label);
            let style = if s.hidden {
                theme.fg(ThemeToken::Dim)
            } else {
                let st = series_style(s, idx, theme);
                if selected { st.bold() } else { st }
            };
            paint_clipped(buf, area.x, row_y, area.width, &line, style);
            self.hits.push(HitTarget::new(
                Rect::new(area.x, row_y, area.width, 1),
                UsageHit::Series(idx),
            ));
        }
    }

    fn render_table(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let Some(tbl) = self.state.table.clone() else {
            paint_clipped(buf, area.x, area.y, area.width, "No usage data.", theme.fg(ThemeToken::Dim));
            return;
        };
        if area.height < 4 {
            return;
        }
        let mut y = area.y;
        if self.filtering || !tbl.filter.is_empty() || tbl.hidden_count > 0 {
            let banner = if self.filtering {
                format!("Filter (/): {}▏  (Enter keep · Esc clear)", self.filter_field.text())
            } else {
                let mut parts = Vec::new();
                if !tbl.filter.is_empty() {
                    parts.push(format!("filter=\"{}\"", sanitize_untrusted(&tbl.filter, SanitizeMode::SingleLine)));
                }
                if tbl.hidden_count > 0 {
                    parts.push(format!("{} hidden", tbl.hidden_count));
                }
                format!("Sliced ({}) — press a to reset", parts.join(", "))
            };
            let tok = if self.filtering { ThemeToken::Accent } else { ThemeToken::Warning };
            paint_clipped(buf, area.x, y, area.width, &banner, theme.fg(tok));
            y = y.saturating_add(1);
        }

        let w = area.width as usize;
        let show_detail = w >= 86;
        let show_msgs = w >= 58;
        let show_sess = w >= 48;
        let show_toks = w >= 38;
        let fixed_w = 10
            + if show_toks { 10 } else { 0 }
            + if show_sess { 9 } else { 0 }
            + if show_msgs { 9 } else { 0 }
            + if show_detail { 27 } else { 0 };
        let name_w = w.saturating_sub(fixed_w).max(12);

        let header = format_table_row("Provider / Model", name_w, "Sessions", "Msgs", "Cost", "Tokens", "↑In", "↓Out", "Cache",
            show_sess, show_msgs, show_toks, show_detail);
        paint_clipped(buf, area.x, y, area.width, &header, theme.fg(ThemeToken::Accent).bold());
        y = y.saturating_add(1);

        let mut flat: Vec<(Option<usize>, String, Style)> = Vec::new();
        for (p_idx, p) in tbl.rows.iter().enumerate() {
            let caret = if p.expanded { "▾" } else { "▸" };
            let name = format!("{caret} {}", sanitize_untrusted(&p.provider, SanitizeMode::SingleLine));
            let line = format_table_row(
                &name,
                name_w,
                &p.sessions.to_string(),
                &p.messages.to_string(),
                &fmt_cost(p.cost),
                &format_tokens_compact(p.tokens),
                &format_tokens_compact(p.in_tokens),
                &format_tokens_compact(p.out_tokens),
                &format_tokens_compact(p.cache_tokens),
                show_sess, show_msgs, show_toks, show_detail,
            );
            flat.push((Some(p_idx), line, theme.fg(ThemeToken::Text)));
            if p.expanded {
                for m in &p.models {
                    let mname = format!("    {}", sanitize_untrusted(&m.model, SanitizeMode::SingleLine));
                    let mline = format_table_row(
                        &mname,
                        name_w,
                        &m.sessions.to_string(),
                        &m.messages.to_string(),
                        &fmt_cost(m.cost),
                        &format_tokens_compact(m.tokens),
                        &format_tokens_compact(m.in_tokens),
                        &format_tokens_compact(m.out_tokens),
                        &format_tokens_compact(m.cache_tokens),
                        show_sess, show_msgs, show_toks, show_detail,
                    );
                    flat.push((None, mline, theme.fg(ThemeToken::Dim)));
                }
            }
        }

        let footer_h = 2u16;
        let list_h = area.bottom().saturating_sub(y.saturating_add(footer_h)) as usize;
        if flat.is_empty() {
            paint_clipped(buf, area.x, y, area.width, "No matching providers in this period.", theme.fg(ThemeToken::Dim));
        } else {
            let sel_flat = flat.iter().position(|(p, _, _)| *p == Some(self.table_selected)).unwrap_or(0);
            if sel_flat < self.table_scroll {
                self.table_scroll = sel_flat;
            } else if list_h > 0 && sel_flat >= self.table_scroll + list_h {
                self.table_scroll = sel_flat + 1 - list_h;
            }
            let max_scroll = flat.len().saturating_sub(list_h);
            self.table_scroll = self.table_scroll.min(max_scroll);
            let show_bar = flat.len() > list_h;
            let row_w = if show_bar { area.width.saturating_sub(1) } else { area.width };
            let sel_bg = theme.color(ThemeToken::SelectedBg);
            for (i, (p_idx, line, style)) in flat.iter().skip(self.table_scroll).take(list_h).enumerate() {
                let row_y = y.saturating_add(i as u16);
                let is_sel = *p_idx == Some(self.table_selected);
                paint_selectable_row(buf, Rect::new(area.x, row_y, row_w, 1), line, is_sel, *style, sel_bg);
                if let Some(pi) = p_idx {
                    self.hits.push(HitTarget::new(
                        Rect::new(area.x, row_y, row_w, 1),
                        UsageHit::Provider(*pi),
                    ));
                }
            }
            if show_bar {
                paint_scrollbar(
                    buf,
                    Rect::new(area.right().saturating_sub(1), y, 1, list_h as u16),
                    flat.len(),
                    list_h,
                    self.table_scroll,
                    theme,
                );
            }
        }

        let total_y = area.bottom().saturating_sub(2);
        let t = &tbl.totals;
        let total_line = format_table_row(
            "Total",
            name_w,
            &t.sessions.to_string(),
            &t.messages.to_string(),
            &fmt_cost(t.cost),
            &format_tokens_compact(t.tokens),
            &format_tokens_compact(t.in_tokens),
            &format_tokens_compact(t.out_tokens),
            &format_tokens_compact(t.cache_tokens),
            show_sess, show_msgs, show_toks, show_detail,
        );
        paint_clipped(buf, area.x, total_y, area.width, &total_line, theme.fg(ThemeToken::Text).bold());
        paint_clipped(
            buf,
            area.x,
            area.bottom().saturating_sub(1),
            area.width,
            "Tokens = Input + Output + CacheWrite · ↑In = Input + CacheWrite",
            theme.fg(ThemeToken::Dim),
        );
    }

    fn render_insights(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let Some(ins) = self.state.insights.clone() else {
            paint_clipped(buf, area.x, area.y, area.width, "No insights data.", theme.fg(ThemeToken::Dim));
            return;
        };
        let mut lines: Vec<(String, Style)> = Vec::new();
        if !ins.has_usage {
            lines.push(("No usage recorded in this period.".into(), theme.fg(ThemeToken::Dim)));
        } else if ins.total_cost <= 0.0 {
            lines.push(("Usage recorded, but no USD cost data available for insights.".into(), theme.fg(ThemeToken::Dim)));
        } else {
            let wrap_w = (area.width as usize).saturating_sub(11).max(16);
            lines.push(("Where it went".into(), theme.fg(ThemeToken::Accent).bold()));
            if ins.structure.is_empty() {
                lines.push(("  No dominant structural drivers in this period.".into(), theme.fg(ThemeToken::Dim)));
            } else {
                for item in &ins.structure {
                    push_insight_lines(&mut lines, item, false, wrap_w, theme);
                }
            }
            lines.push((String::new(), theme.fg(ThemeToken::Text)));
            lines.push(("Worth attention".into(), theme.fg(ThemeToken::Warning).bold()));
            if ins.alarms.is_empty() {
                lines.push(("  ✓ No waste patterns flagged in this period.".into(), theme.fg(ThemeToken::Success)));
            } else {
                for item in &ins.alarms {
                    push_insight_lines(&mut lines, item, true, wrap_w, theme);
                }
            }
        }

        let avail = area.height as usize;
        let max_scroll = lines.len().saturating_sub(avail);
        self.insights_scroll = self.insights_scroll.min(max_scroll);
        let show_bar = lines.len() > avail;
        let row_w = if show_bar { area.width.saturating_sub(1) } else { area.width };
        for (i, (line, style)) in lines.iter().skip(self.insights_scroll).take(avail).enumerate() {
            paint_clipped(buf, area.x, area.y.saturating_add(i as u16), row_w, line, *style);
        }
        if show_bar {
            paint_scrollbar(
                buf,
                Rect::new(area.right().saturating_sub(1), area.y, 1, area.height),
                lines.len(),
                avail,
                self.insights_scroll,
                theme,
            );
        }
    }
}

fn push_insight_lines(
    out: &mut Vec<(String, Style)>,
    item: &UsageInsightItem,
    is_alarm: bool,
    wrap_w: usize,
    theme: &Theme,
) {
    let badge = if is_alarm { "⚠ " } else { "  " };
    let stat = sanitize_untrusted(&item.stat, SanitizeMode::SingleLine);
    let head = sanitize_untrusted(&item.headline, SanitizeMode::SingleLine);
    let head_lines = wrap_plain(&head, wrap_w);
    let head_style = if is_alarm { theme.fg(ThemeToken::Warning) } else { theme.fg(ThemeToken::Text) };
    for (idx, chunk) in head_lines.iter().enumerate() {
        let prefix = if idx == 0 {
            format!("{badge}{stat:>7}  ")
        } else {
            "           ".to_string()
        };
        out.push((format!("{prefix}{chunk}"), head_style));
    }
    if !item.advice.is_empty() {
        let adv = sanitize_untrusted(&item.advice, SanitizeMode::SingleLine);
        for chunk in wrap_plain(&adv, wrap_w) {
            out.push((format!("           {chunk}"), theme.fg(ThemeToken::Dim)));
        }
    }
}

fn wrap_plain(text: &str, max_w: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for word in text.split_whitespace() {
        let ww = display_width(word);
        if cur_w > 0 && cur_w + 1 + ww > max_w {
            out.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        if cur_w > 0 {
            cur.push(' ');
            cur_w += 1;
        }
        cur.push_str(word);
        cur_w += ww;
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn fmt_cost(v: f64) -> String {
    if v >= 1000.0 {
        format!("${:.1}k", v / 1000.0)
    } else if v >= 100.0 {
        format!("${:.0}", v)
    } else {
        format!("${v:.2}")
    }
}

#[allow(clippy::too_many_arguments)]
fn format_table_row(
    name: &str,
    name_w: usize,
    sess: &str,
    msgs: &str,
    cost: &str,
    toks: &str,
    in_t: &str,
    out_t: &str,
    cache: &str,
    show_sess: bool,
    show_msgs: bool,
    show_toks: bool,
    show_detail: bool,
) -> String {
    let fitted = truncate_to_width(name, name_w, "…");
    let pad = name_w.saturating_sub(display_width(&fitted));
    let mut s = format!("{fitted}{}", " ".repeat(pad));
    if show_sess {
        s.push_str(&format!(" {sess:>8}"));
    }
    if show_msgs {
        s.push_str(&format!(" {msgs:>8}"));
    }
    s.push_str(&format!(" {cost:>9}"));
    if show_toks {
        s.push_str(&format!(" {toks:>9}"));
    }
    if show_detail {
        s.push_str(&format!(" {in_t:>8} {out_t:>8} {cache:>8}"));
    }
    s
}

fn series_style(series: &UsageGraphSeries, idx: usize, theme: &Theme) -> Style {
    if series.is_total {
        return theme.fg(ThemeToken::Text).bold();
    }
    if series.is_other {
        return theme.fg(ThemeToken::Muted);
    }
    let (r, g, b) = SERIES_PALETTE[idx.saturating_sub(1) % SERIES_PALETTE.len()];
    Style::default().fg(Color::Rgb(r, g, b))
}

fn render_braille_chart(buf: &mut CellBuffer, area: Rect, model: &UsageGraphPayload, theme: &Theme) {
    if area.width < 10 || area.height < 5 {
        return;
    }
    let plot_h = (area.height as usize).saturating_sub(1).max(4);
    let y_label_w = display_width(&model.y_max_label)
        .max(display_width(&model.y_mid_label))
        .max(display_width(&model.y_zero_label))
        .min((area.width as usize).saturating_sub(4));
    let axis_w = (y_label_w + 2).min(area.width as usize);
    let plot_w = (area.width as usize).saturating_sub(axis_w);
    if plot_w < 2 {
        return;
    }

    let dot_w = plot_w * 2;
    let dot_h = plot_h * 4;
    let mut masks = vec![vec![0u8; plot_w]; plot_h];
    let mut owners = vec![vec![-1i32; plot_w]; plot_h];
    let y_max = if model.y_max > 0.0 { model.y_max } else { 1.0 };
    let bucket_count = model.bucket_count.max(1);

    let mut order: Vec<(usize, &UsageGraphSeries)> = model
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden && s.first_idx >= 0 && s.last_idx >= s.first_idx)
        .collect();
    order.sort_by(|(_, a), (_, b)| {
        let rank = |s: &UsageGraphSeries| {
            if s.is_total { f64::INFINITY } else if s.is_other { -1.0 } else { s.total }
        };
        rank(a).total_cmp(&rank(b))
    });

    for (s_idx, s) in order {
        let first = s.first_idx as usize;
        let last = (s.last_idx as usize).min(s.points.len().saturating_sub(1));
        let mut prev: Option<(i32, i32)> = None;
        for i in first..=last {
            let x = if bucket_count == 1 {
                (dot_w - 1) as i32
            } else {
                ((i as f64 / (bucket_count - 1) as f64) * (dot_w - 1) as f64).round() as i32
            };
            let v = s.points[i].max(0.0);
            let y = ((1.0 - (v / y_max).min(1.0)) * (dot_h - 1) as f64).round() as i32;
            if let Some((px, py)) = prev {
                let steps = (x - px).abs().max((y - py).abs()).max(1);
                for step in 1..=steps {
                    let ix = (px as f64 + ((x - px) as f64 * step as f64) / steps as f64).round() as i32;
                    let iy = (py as f64 + ((y - py) as f64 * step as f64) / steps as f64).round() as i32;
                    set_dot(&mut masks, &mut owners, dot_w, dot_h, ix, iy, s_idx as i32);
                }
            } else {
                set_dot(&mut masks, &mut owners, dot_w, dot_h, x, y, s_idx as i32);
            }
            prev = Some((x, y));
        }
    }

    let axis_style = theme.fg(ThemeToken::Dim);
    let mid_row = (plot_h - 1) / 2;
    for row in 0..plot_h {
        let ry = area.y.saturating_add(row as u16);
        let lbl = if row == 0 {
            model.y_max_label.as_str()
        } else if row == mid_row {
            model.y_mid_label.as_str()
        } else if row == plot_h - 1 {
            model.y_zero_label.as_str()
        } else {
            ""
        };
        let tick = if lbl.is_empty() { '│' } else { '┤' };
        let fitted = truncate_to_width(lbl, y_label_w, "…");
        let pad = y_label_w.saturating_sub(display_width(&fitted));
        let prefix = format!("{}{fitted} {tick}", " ".repeat(pad));
        paint_clipped(buf, area.x, ry, axis_w as u16, &prefix, axis_style);

        for col in 0..plot_w {
            let mask = masks[row][col];
            if mask == 0 {
                continue;
            }
            let ch = char::from_u32(BRAILLE_BASE + u32::from(mask)).unwrap_or(' ');
            let owner = owners[row][col];
            let style = if owner >= 0 {
                let idx = owner as usize;
                model.series.get(idx).map(|s| series_style(s, idx, theme)).unwrap_or(axis_style)
            } else {
                axis_style
            };
            let mut enc = [0u8; 4];
            buf.set_cell(area.x.saturating_add((axis_w + col) as u16), ry, ch.encode_utf8(&mut enc), 1, style, 0);
        }
    }

    let x_y = area.y.saturating_add(plot_h as u16);
    let start_w = display_width(&model.x_start_label);
    let end_w = display_width(&model.x_end_label);
    let start_x = area.x.saturating_add(axis_w as u16);
    paint_clipped(buf, start_x, x_y, plot_w as u16, &model.x_start_label, axis_style);
    if plot_w >= start_w + end_w + 14 && !model.x_mid_label.is_empty() {
        let mid_w = display_width(&model.x_mid_label);
        let mid_x = start_x.saturating_add(plot_w.saturating_sub(mid_w) as u16 / 2);
        paint_clipped(buf, mid_x, x_y, mid_w as u16, &model.x_mid_label, axis_style);
    }
    if plot_w > end_w {
        let end_x = start_x.saturating_add((plot_w - end_w) as u16);
        paint_clipped(buf, end_x, x_y, end_w as u16, &model.x_end_label, axis_style);
    }
}

fn set_dot(
    masks: &mut [Vec<u8>],
    owners: &mut [Vec<i32>],
    dot_w: usize,
    dot_h: usize,
    x: i32,
    y: i32,
    owner: i32,
) {
    if x < 0 || y < 0 || x as usize >= dot_w || y as usize >= dot_h {
        return;
    }
    let col = (x as usize) / 2;
    let row = (y as usize) / 4;
    masks[row][col] |= DOT_BITS[(x as usize) % 2][(y as usize) % 4];
    owners[row][col] = owner;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::KeyModifiers;

    #[test]
    fn usage_panel_deserializes_renders_braille_and_dispatches_actions() {
        let raw = json!({
            "status": "ready",
            "view": "graph",
            "period": "thisWeek",
            "periodLabel": "This Week",
            "periodTabs": [{ "id": "thisWeek", "label": "This Week", "active": true }],
            "copyText": "This Week: $5.00",
            "graph": {
                "metric": "cost",
                "metricLabel": "cost",
                "groupBy": "provider",
                "groupLabel": "by provider",
                "cumulative": true,
                "bucketCount": 4,
                "yMax": 5.0,
                "yMaxLabel": "$5.00",
                "yMidLabel": "$2.50",
                "yZeroLabel": "$0.00",
                "xStartLabel": "Mon",
                "xMidLabel": "Wed",
                "xEndLabel": "Fri",
                "series": [{
                    "key": "\u{0000}total",
                    "label": "Total",
                    "points": [1.0, 2.0, 4.0, 5.0],
                    "total": 5.0,
                    "totalLabel": "$5.00",
                    "pctLabel": "",
                    "hidden": false,
                    "isTotal": true,
                    "isOther": false,
                    "firstIdx": 0,
                    "lastIdx": 3
                }]
            }
        });
        let state: UsagePanelState = serde_json::from_value(raw).expect("valid state");
        let mut panel = UsagePanel::new(state);
        let mut buf = CellBuffer::new(100, 32);
        let theme = Theme::metis_default();
        panel.render(&mut buf, Rect::new(0, 0, 100, 32), &theme);

        let mut has_braille = false;
        for y in 0..32 {
            for x in 0..100 {
                if let Some(c) = buf.get(x, y).and_then(|cell| cell.grapheme.chars().next())
                    && ('\u{2800}'..='\u{28ff}').contains(&c)
                {
                    has_braille = true;
                }
            }
        }
        assert!(has_braille, "expected braille cells in rendered graph");

        let out = panel.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        assert_eq!(
            out,
            SelectorOutcome::Action(UsageAction::Send { kind: "cycle_metric".into(), payload: json!({}) })
        );
        let cp = panel.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(cp, SelectorOutcome::Action(UsageAction::CopyText("This Week: $5.00".into())));
    }
}
