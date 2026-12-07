use metis_tui_render::{
    CellBuffer, Color, Rect, SanitizeMode, Style, Theme, ThemeToken, display_width,
    sanitize_untrusted, truncate_to_width,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    HitTarget, SelectorOutcome, centered_percent_rect, draw_panel_box, hit_test, paint_clipped,
    paint_hit_bar, paint_scrollbar, paint_selectable_row, scroll_window, wrap_step,
};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextGlyphs {
    pub buffer: String,
    pub free: String,
    pub partial: String,
    pub full: String,
    pub compacted: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextMapCell {
    pub cat: String,
    pub fill: String,
    pub overflow: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextLegendRow {
    pub id: String,
    pub label: String,
    pub tokens: u64,
    pub tokens_label: String,
    pub pct_label: String,
    pub selectable: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextUsageBlock {
    pub header: String,
    pub tokens_label: String,
    pub lines: Vec<String>,
    pub hidden_lines: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextPreviewLine {
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextUsagePayload {
    pub level: u8,
    pub scale_mode: String,
    pub can_zoom: bool,
    pub pct_mode: String,
    pub icon_style: String,
    pub glyphs: ContextGlyphs,
    pub map_cols: usize,
    pub map_rows: usize,
    pub block_tokens_label: String,
    pub cells: Vec<ContextMapCell>,
    pub legend: Vec<ContextLegendRow>,
    pub category_label: String,
    pub blocks: Vec<ContextUsageBlock>,
    pub preview_title: String,
    pub preview_lines: Vec<ContextPreviewLine>,
    pub search_query: String,
    pub match_lines: Vec<usize>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextInjectionRow {
    pub id: String,
    pub depth: u8,
    pub is_last: bool,
    pub label: String,
    pub tokens: u64,
    pub tokens_label: String,
    pub added: u64,
    pub removed: u64,
    pub markers: Vec<String>,
    pub change_summary: String,
    pub changed_by: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextInjectionsPayload {
    pub level: u8,
    pub filter: String,
    pub filter_mode: String,
    pub total_tokens_label: String,
    pub total_added: u64,
    pub total_removed: u64,
    pub rows: Vec<ContextInjectionRow>,
    pub preview_title: String,
    pub preview_meta: String,
    pub preview_lines: Vec<ContextPreviewLine>,
    pub search_query: String,
    pub match_lines: Vec<usize>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextViewState {
    pub tab: String,
    pub source_badge: String,
    pub model_label: String,
    pub header_usage: String,
    pub error: String,
    pub notice: String,
    pub usage: Option<ContextUsagePayload>,
    pub injections: Option<ContextInjectionsPayload>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ContextViewAction {
    Send { kind: String, payload: Value },
    CopyText(String),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CtxHit {
    Tab(&'static str),
    Legend(usize),
    Block(usize),
    InjRow(usize),
    Control(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptMode {
    None,
    UsageSearch,
    InjFilter,
    InjSearch,
}

#[derive(Debug, Clone)]
pub struct ContextViewPanel {
    pub state: ContextViewState,
    legend_sel: usize,
    legend_scroll: usize,
    block_sel: usize,
    block_scroll: usize,
    preview_scroll: usize,
    inj_sel: usize,
    inj_scroll: usize,
    match_cursor: usize,
    prompt_mode: PromptMode,
    prompt_field: TextField,
    hits: Vec<HitTarget<CtxHit>>,
}

impl ContextViewPanel {
    pub fn new(state: ContextViewState) -> Self {
        let mut p = Self {
            state,
            legend_sel: 0,
            legend_scroll: 0,
            block_sel: 0,
            block_scroll: 0,
            preview_scroll: 0,
            inj_sel: 0,
            inj_scroll: 0,
            match_cursor: 0,
            prompt_mode: PromptMode::None,
            prompt_field: TextField::single_line(),
            hits: Vec::new(),
        };
        p.clamp_selection();
        p
    }

    pub fn apply_state(&mut self, state: ContextViewState) {
        let prev_level = self.current_level();
        let prev_tab = self.state.tab.clone();
        self.state = state;
        if self.state.tab != prev_tab || self.current_level() != prev_level {
            self.preview_scroll = 0;
            self.match_cursor = 0;
            if self.prompt_mode != PromptMode::InjFilter {
                self.prompt_mode = PromptMode::None;
            }
        }
        if let Some(u) = &self.state.usage
            && u.level == 2
        {
            self.block_sel = self.block_sel.min(u.blocks.len().saturating_sub(1));
        }
        self.clamp_selection();
    }

    fn current_level(&self) -> u8 {
        if self.state.tab == "injections" {
            self.state.injections.as_ref().map_or(1, |i| i.level)
        } else {
            self.state.usage.as_ref().map_or(1, |u| u.level)
        }
    }

    fn clamp_selection(&mut self) {
        if let Some(u) = &self.state.usage {
            let selectable: Vec<usize> = u
                .legend
                .iter()
                .enumerate()
                .filter(|(_, r)| r.selectable)
                .map(|(i, _)| i)
                .collect();
            if !selectable.contains(&self.legend_sel) {
                self.legend_sel = selectable.first().copied().unwrap_or(0);
            }
            self.block_sel = self.block_sel.min(u.blocks.len().saturating_sub(1));
        }
        if let Some(inj) = &self.state.injections {
            self.inj_sel = self.inj_sel.min(inj.rows.len().saturating_sub(1));
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> SelectorOutcome<ContextViewAction> {
        if self.prompt_mode == PromptMode::None {
            return SelectorOutcome::Ignored;
        }
        self.prompt_field.insert_str(text);
        self.emit_prompt_update()
    }

    fn emit_prompt_update(&self) -> SelectorOutcome<ContextViewAction> {
        let q = self.prompt_field.text();
        let kind = match self.prompt_mode {
            PromptMode::UsageSearch => "set_usage_search",
            PromptMode::InjFilter => "set_inj_filter",
            PromptMode::InjSearch => "set_inj_search",
            PromptMode::None => return SelectorOutcome::Handled,
        };
        SelectorOutcome::Action(ContextViewAction::Send {
            kind: kind.into(),
            payload: json!({ "query": q }),
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<ContextViewAction> {
        if self.prompt_mode != PromptMode::None {
            if self.prompt_mode == PromptMode::InjFilter {
                match key.code {
                    KeyCode::Tab => {
                        return SelectorOutcome::Action(ContextViewAction::Send {
                            kind: "toggle_inj_filter_mode".into(),
                            payload: json!({}),
                        });
                    }
                    KeyCode::Up => {
                        let len = self.state.injections.as_ref().map_or(0, |i| i.rows.len());
                        if len > 0 {
                            self.inj_sel = wrap_step(self.inj_sel, len, -1);
                        }
                        return SelectorOutcome::Handled;
                    }
                    KeyCode::Down => {
                        let len = self.state.injections.as_ref().map_or(0, |i| i.rows.len());
                        if len > 0 {
                            self.inj_sel = wrap_step(self.inj_sel, len, 1);
                        }
                        return SelectorOutcome::Handled;
                    }
                    _ => {}
                }
            }
            let prev = self.prompt_field.text().to_string();
            match self.prompt_field.handle_inline_edit_key(key) {
                InlineEditEvent::Cancelled => {
                    let mode = self.prompt_mode;
                    self.prompt_mode = PromptMode::None;
                    self.prompt_field.set_text("");
                    let kind = match mode {
                        PromptMode::UsageSearch => "set_usage_search",
                        PromptMode::InjFilter => "set_inj_filter",
                        PromptMode::InjSearch => "set_inj_search",
                        PromptMode::None => return SelectorOutcome::Handled,
                    };
                    return SelectorOutcome::Action(ContextViewAction::Send {
                        kind: kind.into(),
                        payload: json!({ "query": "" }),
                    });
                }
                InlineEditEvent::Submitted(_) => {
                    self.prompt_mode = PromptMode::None;
                    self.jump_match(0);
                    return SelectorOutcome::Handled;
                }
                InlineEditEvent::Continue => {
                    if self.prompt_field.text() != prev {
                        return self.emit_prompt_update();
                    }
                    return SelectorOutcome::Handled;
                }
            }
        }

        if !self.state.error.is_empty() {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('q') => SelectorOutcome::Action(ContextViewAction::Close),
                KeyCode::Char('r') => SelectorOutcome::Action(ContextViewAction::Send {
                    kind: "refresh".into(),
                    payload: json!({}),
                }),
                _ => SelectorOutcome::Handled,
            };
        }

        let level = self.current_level();
        if level == 1 {
            match key.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    return SelectorOutcome::Action(ContextViewAction::Send {
                        kind: "toggle_tab".into(),
                        payload: json!({}),
                    });
                }
                KeyCode::Char('1') => {
                    return SelectorOutcome::Action(ContextViewAction::Send {
                        kind: "set_tab".into(),
                        payload: json!({ "tab": "usage" }),
                    });
                }
                KeyCode::Char('2') => {
                    return SelectorOutcome::Action(ContextViewAction::Send {
                        kind: "set_tab".into(),
                        payload: json!({ "tab": "injections" }),
                    });
                }
                KeyCode::Char('r') => {
                    return SelectorOutcome::Action(ContextViewAction::Send {
                        kind: "refresh".into(),
                        payload: json!({}),
                    });
                }
                _ => {}
            }
        }

        if self.state.tab == "injections" {
            self.handle_injections_key(key)
        } else {
            self.handle_usage_key(key)
        }
    }

    fn handle_usage_key(&mut self, key: KeyEvent) -> SelectorOutcome<ContextViewAction> {
        let level = self.state.usage.as_ref().map_or(1, |u| u.level);
        if level == 1 {
            let selectable: Vec<usize> = self
                .state
                .usage
                .as_ref()
                .map(|u| {
                    u.legend
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.selectable)
                        .map(|(i, _)| i)
                        .collect()
                })
                .unwrap_or_default();
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => SelectorOutcome::Action(ContextViewAction::Close),
                KeyCode::Up | KeyCode::Char('k') if !selectable.is_empty() => {
                    let pos = selectable.iter().position(|&i| i == self.legend_sel).unwrap_or(0);
                    self.legend_sel = selectable[wrap_step(pos, selectable.len(), -1)];
                    SelectorOutcome::Handled
                }
                KeyCode::Down | KeyCode::Char('j') if !selectable.is_empty() => {
                    let pos = selectable.iter().position(|&i| i == self.legend_sel).unwrap_or(0);
                    self.legend_sel = selectable[wrap_step(pos, selectable.len(), 1)];
                    SelectorOutcome::Handled
                }
                KeyCode::Home if !selectable.is_empty() => {
                    self.legend_sel = selectable[0];
                    SelectorOutcome::Handled
                }
                KeyCode::End if !selectable.is_empty() => {
                    self.legend_sel = *selectable.last().unwrap();
                    SelectorOutcome::Handled
                }
                KeyCode::Enter => {
                    if let Some(row) = self.state.usage.as_ref().and_then(|u| u.legend.get(self.legend_sel))
                        && row.selectable
                    {
                        return SelectorOutcome::Action(ContextViewAction::Send {
                            kind: "open_category".into(),
                            payload: json!({ "id": row.id }),
                        });
                    }
                    SelectorOutcome::Handled
                }
                KeyCode::Char('c') => {
                    let id = self
                        .state
                        .usage
                        .as_ref()
                        .and_then(|u| u.legend.get(self.legend_sel))
                        .map(|r| r.id.clone())
                        .unwrap_or_default();
                    SelectorOutcome::Action(ContextViewAction::Send {
                        kind: "copy".into(),
                        payload: json!({ "id": id }),
                    })
                }
                KeyCode::Char('z') => SelectorOutcome::Action(ContextViewAction::Send {
                    kind: "toggle_zoom".into(),
                    payload: json!({}),
                }),
                KeyCode::Char('p') => SelectorOutcome::Action(ContextViewAction::Send {
                    kind: "toggle_pct".into(),
                    payload: json!({}),
                }),
                KeyCode::Char('i') => SelectorOutcome::Action(ContextViewAction::Send {
                    kind: "cycle_icon_style".into(),
                    payload: json!({}),
                }),
                _ => SelectorOutcome::Ignored,
            }
        } else if level == 2 {
            let len = self.state.usage.as_ref().map_or(0, |u| u.blocks.len());
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => SelectorOutcome::Action(ContextViewAction::Send {
                    kind: "usage_back".into(),
                    payload: json!({}),
                }),
                KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                    self.block_sel = wrap_step(self.block_sel, len, -1);
                    SelectorOutcome::Handled
                }
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    self.block_sel = wrap_step(self.block_sel, len, 1);
                    SelectorOutcome::Handled
                }
                KeyCode::Enter => SelectorOutcome::Action(ContextViewAction::Send {
                    kind: "open_block".into(),
                    payload: json!({ "index": self.block_sel }),
                }),
                KeyCode::Char('c') => {
                    if let Some(b) = self.state.usage.as_ref().and_then(|u| u.blocks.get(self.block_sel)) {
                        return SelectorOutcome::Action(ContextViewAction::CopyText(b.lines.join("\n")));
                    }
                    SelectorOutcome::Handled
                }
                _ => SelectorOutcome::Ignored,
            }
        } else {
            self.handle_preview_key(key, "usage_back", PromptMode::UsageSearch)
        }
    }

    fn handle_injections_key(&mut self, key: KeyEvent) -> SelectorOutcome<ContextViewAction> {
        let level = self.state.injections.as_ref().map_or(1, |i| i.level);
        if level == 1 {
            let len = self.state.injections.as_ref().map_or(0, |i| i.rows.len());
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    let has_filter = self.state.injections.as_ref().is_some_and(|i| !i.filter.is_empty());
                    if has_filter {
                        self.prompt_field.set_text("");
                        return SelectorOutcome::Action(ContextViewAction::Send {
                            kind: "set_inj_filter".into(),
                            payload: json!({ "query": "" }),
                        });
                    }
                    SelectorOutcome::Action(ContextViewAction::Close)
                }
                KeyCode::Char('/') => {
                    self.prompt_mode = PromptMode::InjFilter;
                    let q = self.state.injections.as_ref().map(|i| i.filter.as_str()).unwrap_or("");
                    self.prompt_field.set_text(q);
                    SelectorOutcome::Handled
                }
                KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                    self.inj_sel = wrap_step(self.inj_sel, len, -1);
                    SelectorOutcome::Handled
                }
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    self.inj_sel = wrap_step(self.inj_sel, len, 1);
                    SelectorOutcome::Handled
                }
                KeyCode::PageUp => {
                    self.inj_sel = self.inj_sel.saturating_sub(8);
                    SelectorOutcome::Handled
                }
                KeyCode::PageDown if len > 0 => {
                    self.inj_sel = (self.inj_sel + 8).min(len - 1);
                    SelectorOutcome::Handled
                }
                KeyCode::Home => {
                    self.inj_sel = 0;
                    SelectorOutcome::Handled
                }
                KeyCode::End if len > 0 => {
                    self.inj_sel = len - 1;
                    SelectorOutcome::Handled
                }
                KeyCode::Enter => {
                    if let Some(row) = self.state.injections.as_ref().and_then(|i| i.rows.get(self.inj_sel)) {
                        return SelectorOutcome::Action(ContextViewAction::Send {
                            kind: "open_injection".into(),
                            payload: json!({ "id": row.id }),
                        });
                    }
                    SelectorOutcome::Handled
                }
                KeyCode::Char('c') => {
                    let id = self
                        .state
                        .injections
                        .as_ref()
                        .and_then(|i| i.rows.get(self.inj_sel))
                        .map(|r| r.id.clone())
                        .unwrap_or_default();
                    SelectorOutcome::Action(ContextViewAction::Send {
                        kind: "copy".into(),
                        payload: json!({ "id": id }),
                    })
                }
                _ => SelectorOutcome::Ignored,
            }
        } else {
            self.handle_preview_key(key, "inj_back", PromptMode::InjSearch)
        }
    }

    fn handle_preview_key(
        &mut self,
        key: KeyEvent,
        back_kind: &'static str,
        search_mode: PromptMode,
    ) -> SelectorOutcome<ContextViewAction> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => SelectorOutcome::Action(ContextViewAction::Send {
                kind: back_kind.into(),
                payload: json!({}),
            }),
            KeyCode::Up | KeyCode::Char('k') => {
                self.preview_scroll = self.preview_scroll.saturating_sub(1);
                SelectorOutcome::Handled
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.preview_scroll = self.preview_scroll.saturating_add(1);
                SelectorOutcome::Handled
            }
            KeyCode::PageUp => {
                self.preview_scroll = self.preview_scroll.saturating_sub(10);
                SelectorOutcome::Handled
            }
            KeyCode::PageDown => {
                self.preview_scroll = self.preview_scroll.saturating_add(10);
                SelectorOutcome::Handled
            }
            KeyCode::Home => {
                self.preview_scroll = 0;
                SelectorOutcome::Handled
            }
            KeyCode::Char('/') => {
                self.prompt_mode = search_mode;
                let existing = match search_mode {
                    PromptMode::UsageSearch => self.state.usage.as_ref().map(|u| u.search_query.as_str()).unwrap_or(""),
                    PromptMode::InjSearch => self.state.injections.as_ref().map(|i| i.search_query.as_str()).unwrap_or(""),
                    _ => "",
                };
                self.prompt_field.set_text(existing);
                SelectorOutcome::Handled
            }
            KeyCode::Char('n') => {
                self.jump_match(1);
                SelectorOutcome::Handled
            }
            KeyCode::Char('N') => {
                self.jump_match(-1);
                SelectorOutcome::Handled
            }
            KeyCode::Char('c') => {
                let text = self.current_preview_text();
                if !text.is_empty() {
                    return SelectorOutcome::Action(ContextViewAction::CopyText(text));
                }
                SelectorOutcome::Handled
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    fn current_preview_text(&self) -> String {
        let lines = if self.state.tab == "injections" {
            self.state.injections.as_ref().map(|i| i.preview_lines.as_slice())
        } else {
            self.state.usage.as_ref().map(|u| u.preview_lines.as_slice())
        };
        lines
            .unwrap_or(&[])
            .iter()
            .filter(|l| l.kind != "meta")
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn jump_match(&mut self, delta: isize) {
        let matches = if self.state.tab == "injections" {
            self.state.injections.as_ref().map(|i| i.match_lines.as_slice()).unwrap_or(&[])
        } else {
            self.state.usage.as_ref().map(|u| u.match_lines.as_slice()).unwrap_or(&[])
        };
        if matches.is_empty() {
            return;
        }
        self.match_cursor = wrap_step(self.match_cursor, matches.len(), delta);
        self.preview_scroll = matches[self.match_cursor].saturating_sub(2);
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<ContextViewAction> {
        let level = self.current_level();
        match event.kind {
            MouseKind::WheelUp => {
                if level >= 2 && !(self.state.tab == "usage" && level == 2) {
                    self.preview_scroll = self.preview_scroll.saturating_sub(3);
                } else if self.state.tab == "usage" && level == 2 {
                    self.block_scroll = self.block_scroll.saturating_sub(3);
                    self.block_sel = self.block_sel.saturating_sub(1);
                } else if self.state.tab == "injections" {
                    self.inj_scroll = self.inj_scroll.saturating_sub(3);
                    self.inj_sel = self.inj_sel.saturating_sub(1);
                } else {
                    self.legend_scroll = self.legend_scroll.saturating_sub(2);
                    let selectable: Vec<usize> = self
                        .state
                        .usage
                        .as_ref()
                        .map(|u| u.legend.iter().enumerate().filter(|(_, r)| r.selectable).map(|(i, _)| i).collect())
                        .unwrap_or_default();
                    if let Some(pos) = selectable.iter().position(|&i| i == self.legend_sel) {
                        self.legend_sel = selectable[pos.saturating_sub(1)];
                    }
                }
                SelectorOutcome::Handled
            }
            MouseKind::WheelDown => {
                if level >= 2 && !(self.state.tab == "usage" && level == 2) {
                    self.preview_scroll = self.preview_scroll.saturating_add(3);
                } else if self.state.tab == "usage" && level == 2 {
                    self.block_scroll = self.block_scroll.saturating_add(3);
                    let len = self.state.usage.as_ref().map_or(0, |u| u.blocks.len());
                    if len > 0 {
                        self.block_sel = (self.block_sel + 1).min(len - 1);
                    }
                } else if self.state.tab == "injections" {
                    self.inj_scroll = self.inj_scroll.saturating_add(3);
                    let len = self.state.injections.as_ref().map_or(0, |i| i.rows.len());
                    if len > 0 {
                        self.inj_sel = (self.inj_sel + 1).min(len - 1);
                    }
                } else {
                    self.legend_scroll = self.legend_scroll.saturating_add(2);
                    let selectable: Vec<usize> = self
                        .state
                        .usage
                        .as_ref()
                        .map(|u| u.legend.iter().enumerate().filter(|(_, r)| r.selectable).map(|(i, _)| i).collect())
                        .unwrap_or_default();
                    if let Some(pos) = selectable.iter().position(|&i| i == self.legend_sel)
                        && !selectable.is_empty()
                    {
                        self.legend_sel = selectable[(pos + 1).min(selectable.len() - 1)];
                    }
                }
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.is_plain_left() => {
                let Some(hit) = hit_test(&self.hits, event.x, event.y).copied() else {
                    return SelectorOutcome::Ignored;
                };
                match hit {
                    CtxHit::Tab(tab) => SelectorOutcome::Action(ContextViewAction::Send {
                        kind: "set_tab".into(),
                        payload: json!({ "tab": tab }),
                    }),
                    CtxHit::Legend(idx) => {
                        self.legend_sel = idx;
                        if let Some(r) = self.state.usage.as_ref().and_then(|u| u.legend.get(idx))
                            && r.selectable
                        {
                            return SelectorOutcome::Action(ContextViewAction::Send {
                                kind: "open_category".into(),
                                payload: json!({ "id": r.id }),
                            });
                        }
                        SelectorOutcome::Handled
                    }
                    CtxHit::Block(idx) => {
                        self.block_sel = idx;
                        SelectorOutcome::Action(ContextViewAction::Send {
                            kind: "open_block".into(),
                            payload: json!({ "index": idx }),
                        })
                    }
                    CtxHit::InjRow(idx) => {
                        self.inj_sel = idx;
                        if let Some(r) = self.state.injections.as_ref().and_then(|i| i.rows.get(idx)) {
                            return SelectorOutcome::Action(ContextViewAction::Send {
                                kind: "open_injection".into(),
                                payload: json!({ "id": r.id }),
                            });
                        }
                        SelectorOutcome::Handled
                    }
                    CtxHit::Control(kind) => SelectorOutcome::Action(ContextViewAction::Send {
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
        let rect = centered_percent_rect(area, 94, 90);
        let badge = format!(
            "{} · {}",
            sanitize_untrusted(&self.state.source_badge, SanitizeMode::SingleLine),
            sanitize_untrusted(&self.state.header_usage, SanitizeMode::SingleLine)
        );
        let title = if self.state.model_label.is_empty() {
            " Context ".to_string()
        } else {
            format!(" Context · {} ", sanitize_untrusted(&self.state.model_label, SanitizeMode::SingleLine))
        };
        let inner = draw_panel_box(buf, rect, &title, Some(&badge), theme);
        if inner.width < 16 || inner.height < 8 {
            return rect;
        }

        let tab_st = |active: bool| {
            if active { theme.fg(ThemeToken::Accent).bold() } else { theme.fg(ThemeToken::Dim) }
        };
        let tabs = [
            (
                if self.state.tab != "injections" { "[1 Usage]" } else { "1 Usage" },
                tab_st(self.state.tab != "injections"),
                CtxHit::Tab("usage"),
            ),
            (
                if self.state.tab == "injections" { "[2 Injections]" } else { "2 Injections" },
                tab_st(self.state.tab == "injections"),
                CtxHit::Tab("injections"),
            ),
        ];
        paint_hit_bar(buf, inner.x, inner.y, inner.right(), &tabs, &mut self.hits);

        let footer_rows = if self.state.notice.is_empty() { 1u16 } else { 2u16 };
        let body_y = inner.y.saturating_add(2);
        let body_bottom = inner.bottom().saturating_sub(footer_rows);
        let body = Rect::new(inner.x, body_y, inner.width, body_bottom.saturating_sub(body_y));

        if !self.state.error.is_empty() {
            let err = sanitize_untrusted(&self.state.error, SanitizeMode::SingleLine);
            paint_clipped(buf, body.x, body.y.saturating_add(1), body.width, &err, theme.fg(ThemeToken::Warning));
        } else if self.state.tab == "injections" {
            self.render_injections(buf, body, theme);
        } else {
            self.render_usage(buf, body, theme);
        }

        let mut fy = body_bottom;
        if !self.state.notice.is_empty() && fy < inner.bottom() {
            let n = sanitize_untrusted(&self.state.notice, SanitizeMode::SingleLine);
            paint_clipped(buf, inner.x, fy, inner.width, &n, theme.fg(ThemeToken::Success));
            fy = fy.saturating_add(1);
        }
        if fy < inner.bottom() {
            let hint = self.footer_hint();
            paint_clipped(buf, inner.x, fy, inner.width, hint, theme.fg(ThemeToken::Dim));
        }
        rect
    }

    fn footer_hint(&self) -> &'static str {
        let lvl = self.current_level();
        if self.state.tab == "injections" {
            if lvl == 1 {
                "Tab switch · ↑↓ select · Enter preview · / filter (Tab mode) · c copy · r refresh · q close"
            } else {
                "↑↓/PgUp/PgDn scroll · / search · n/N next/prev · c copy · Esc back"
            }
        } else if lvl == 1 {
            "Tab switch · ↑↓ select · Enter inspect · z zoom · p %mode · i icons · c copy · r refresh · q close"
        } else if lvl == 2 {
            "↑↓ select block · Enter full content · c copy block · Esc back"
        } else {
            "↑↓/PgUp/PgDn scroll · / search · n/N next/prev · c copy · Esc back"
        }
    }

    fn render_usage(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let Some(u) = self.state.usage.clone() else {
            return;
        };
        if u.level == 1 {
            self.render_usage_dashboard(buf, area, &u, theme);
        } else if u.level == 2 {
            self.render_usage_blocks(buf, area, &u, theme);
        } else {
            self.render_preview_view(buf, area, &u.preview_title, "", &u.preview_lines, &u.search_query, &u.match_lines, theme);
        }
    }

    fn render_usage_dashboard(&mut self, buf: &mut CellBuffer, area: Rect, u: &ContextUsagePayload, theme: &Theme) {
        if area.height < 4 {
            return;
        }
        let scale_lbl = if u.can_zoom {
            format!("Scale: {} [z]", if u.scale_mode == "fit" { "Fit" } else { "Window" })
        } else {
            "Scale: Window".into()
        };
        let pct_lbl = format!("Pct: {} [p]", if u.pct_mode == "content" { "Content %" } else { "Window %" });
        let icon_lbl = format!("Icons: {} [i]", u.icon_style);
        let ctrls = [
            (scale_lbl.as_str(), theme.fg(ThemeToken::Accent), CtxHit::Control("toggle_zoom")),
            (pct_lbl.as_str(), theme.fg(ThemeToken::Text), CtxHit::Control("toggle_pct")),
            (icon_lbl.as_str(), theme.fg(ThemeToken::Dim), CtxHit::Control("cycle_icon_style")),
        ];
        paint_hit_bar(buf, area.x, area.y, area.right(), &ctrls, &mut self.hits);

        let notes_h = (u.notes.len() as u16).min(2);
        let content_y = area.y.saturating_add(2);
        let content_h = area.bottom().saturating_sub(content_y.saturating_add(notes_h));
        let show_map = !u.cells.is_empty() && area.width >= 56 && u.map_cols > 0 && u.map_rows > 0;
        let wide_gap = area.width >= 82;
        let map_col_w = if show_map {
            let cell_stride = if wide_gap { 2 } else { 1 };
            ((u.map_cols * cell_stride) as u16).min(area.width / 2).max(8)
        } else {
            0
        };

        if show_map {
            let stride = if wide_gap { 2u16 } else { 1u16 };
            let max_r = (u.map_rows as u16).min(content_h.saturating_sub(1));
            for r in 0..max_r {
                for c in 0..u.map_cols {
                    let idx = (r as usize) * u.map_cols + c;
                    let Some(cell) = u.cells.get(idx) else { continue };
                    let x = area.x.saturating_add((c as u16) * stride);
                    if x >= area.x.saturating_add(map_col_w) {
                        break;
                    }
                    let glyph = match cell.fill.as_str() {
                        "buffer" => &u.glyphs.buffer,
                        "free" => &u.glyphs.free,
                        "partial" => &u.glyphs.partial,
                        _ => {
                            if cell.cat == "compacted-data" { &u.glyphs.compacted } else { &u.glyphs.full }
                        }
                    };
                    let mut st = category_style(&cell.cat, theme);
                    if cell.overflow {
                        st = st.bg(theme.color(ThemeToken::ToolErrorBg));
                    }
                    buf.set_cell(x, content_y.saturating_add(r), glyph, 1, st, 0);
                }
            }
            if !u.block_tokens_label.is_empty() && max_r < content_h {
                paint_clipped(
                    buf,
                    area.x,
                    content_y.saturating_add(max_r),
                    map_col_w,
                    &format!("{} {} = {}", u.glyphs.full, u.glyphs.partial, u.block_tokens_label),
                    theme.fg(ThemeToken::Dim),
                );
            }
        }

        let leg_x = if show_map { area.x.saturating_add(map_col_w + 2) } else { area.x };
        let leg_w = area.right().saturating_sub(leg_x);
        let vis = content_h as usize;
        self.legend_scroll = scroll_window(u.legend.len(), self.legend_sel, vis, self.legend_scroll);
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        for (off, idx) in (self.legend_scroll..(self.legend_scroll + vis).min(u.legend.len())).enumerate() {
            let ry = content_y.saturating_add(off as u16);
            let row = &u.legend[idx];
            let is_sel = row.selectable && idx == self.legend_sel;
            let glyph = match row.id.as_str() {
                "buffer" => u.glyphs.buffer.as_str(),
                "free" => u.glyphs.free.as_str(),
                "compacted-data" => u.glyphs.compacted.as_str(),
                _ => u.glyphs.full.as_str(),
            };
            let arrow = if is_sel { "→ " } else { "  " };
            let name_w = (leg_w as usize).saturating_sub(24).max(10);
            let lbl = truncate_to_width(&sanitize_untrusted(&row.label, SanitizeMode::SingleLine), name_w, "…");
            let pad = name_w.saturating_sub(display_width(&lbl));
            let line = format!("{arrow}{glyph} {lbl}{} {:>8} {:>6}", " ".repeat(pad), row.tokens_label, row.pct_label);
            let style = category_style(&row.id, theme);
            paint_selectable_row(buf, Rect::new(leg_x, ry, leg_w, 1), &line, is_sel, style, sel_bg);
            if row.selectable {
                self.hits.push(HitTarget::new(Rect::new(leg_x, ry, leg_w, 1), CtxHit::Legend(idx)));
            }
        }

        for (i, note) in u.notes.iter().take(notes_h as usize).enumerate() {
            let ny = area.bottom().saturating_sub(notes_h).saturating_add(i as u16);
            let clean = sanitize_untrusted(note, SanitizeMode::SingleLine);
            paint_clipped(buf, area.x, ny, area.width, &clean, theme.fg(ThemeToken::Dim));
        }
    }

    fn render_usage_blocks(&mut self, buf: &mut CellBuffer, area: Rect, u: &ContextUsagePayload, theme: &Theme) {
        let head = format!("{} ({} entries)", sanitize_untrusted(&u.category_label, SanitizeMode::SingleLine), u.blocks.len());
        paint_clipped(buf, area.x, area.y, area.width, &head, theme.fg(ThemeToken::Accent).bold());

        let mut rows: Vec<(usize, String, Style)> = Vec::new();
        for (idx, b) in u.blocks.iter().enumerate() {
            let sel = idx == self.block_sel;
            let bar = if sel { "┃ " } else { "│ " };
            rows.push((
                idx,
                format!("{bar}{} · {}", sanitize_untrusted(&b.header, SanitizeMode::SingleLine), b.tokens_label),
                if sel { theme.fg(ThemeToken::Accent).bold() } else { theme.fg(ThemeToken::Text).bold() },
            ));
            for l in &b.lines {
                rows.push((idx, format!("{bar}{}", sanitize_untrusted(l, SanitizeMode::SingleLine)), theme.fg(ThemeToken::Dim)));
            }
            if b.truncated {
                rows.push((idx, format!("{bar}… (+{} lines, Enter to expand)", b.hidden_lines), theme.fg(ThemeToken::Muted)));
            }
        }

        let list_y = area.y.saturating_add(2);
        let list_h = area.bottom().saturating_sub(list_y) as usize;
        if let Some(sel_row) = rows.iter().position(|(i, _, _)| *i == self.block_sel) {
            if sel_row < self.block_scroll {
                self.block_scroll = sel_row;
            } else if list_h > 0 && sel_row >= self.block_scroll + list_h {
                self.block_scroll = sel_row + 1 - list_h;
            }
        }
        self.block_scroll = self.block_scroll.min(rows.len().saturating_sub(list_h));
        let show_bar = rows.len() > list_h;
        let row_w = if show_bar { area.width.saturating_sub(1) } else { area.width };
        for (off, (b_idx, text, st)) in rows.iter().skip(self.block_scroll).take(list_h).enumerate() {
            let ry = list_y.saturating_add(off as u16);
            paint_clipped(buf, area.x, ry, row_w, text, *st);
            self.hits.push(HitTarget::new(Rect::new(area.x, ry, row_w, 1), CtxHit::Block(*b_idx)));
        }
        if show_bar {
            paint_scrollbar(
                buf,
                Rect::new(area.right().saturating_sub(1), list_y, 1, list_h as u16),
                rows.len(),
                list_h,
                self.block_scroll,
                theme,
            );
        }
    }

    fn render_injections(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let Some(inj) = self.state.injections.clone() else {
            return;
        };
        if inj.level == 2 {
            self.render_preview_view(
                buf,
                area,
                &inj.preview_title,
                &inj.preview_meta,
                &inj.preview_lines,
                &inj.search_query,
                &inj.match_lines,
                theme,
            );
            return;
        }
        if area.height < 6 {
            return;
        }
        let mut y = area.y;
        if self.prompt_mode == PromptMode::InjFilter || !inj.filter.is_empty() {
            let mode_lbl = if inj.filter_mode == "content" { "Content" } else { "Name" };
            let txt = if self.prompt_mode == PromptMode::InjFilter {
                format!("Filter [{mode_lbl}] (/): {}▏  (Tab mode · Enter keep · Esc clear)", self.prompt_field.text())
            } else {
                format!("Filter [{mode_lbl}]: \"{}\"  (Esc clear)", sanitize_untrusted(&inj.filter, SanitizeMode::SingleLine))
            };
            paint_clipped(buf, area.x, y, area.width, &txt, theme.fg(ThemeToken::Accent));
            y = y.saturating_add(1);
        }

        let status_h = 3u16;
        let list_h = area.bottom().saturating_sub(y.saturating_add(status_h)) as usize;
        self.inj_scroll = scroll_window(inj.rows.len(), self.inj_sel, list_h, self.inj_scroll);
        let show_bar = inj.rows.len() > list_h;
        let row_w = if show_bar { area.width.saturating_sub(1) } else { area.width };
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        for (off, idx) in (self.inj_scroll..(self.inj_scroll + list_h).min(inj.rows.len())).enumerate() {
            let ry = y.saturating_add(off as u16);
            let row = &inj.rows[idx];
            let is_sel = idx == self.inj_sel;
            let prefix = if row.depth == 0 {
                if is_sel { "→ " } else { "  " }
            } else if row.is_last {
                if is_sel { "→ └─ " } else { "  └─ " }
            } else if is_sel {
                "→ ├─ "
            } else {
                "  ├─ "
            };
            let diff_str = if row.added > 0 || row.removed > 0 {
                format!(" +{}/-{}", row.added, row.removed)
            } else {
                String::new()
            };
            let tags = if row.markers.is_empty() { String::new() } else { format!(" [{}]", row.markers.join(",")) };
            let right_w = 10 + display_width(&diff_str) + display_width(&tags);
            let lbl_w = (row_w as usize).saturating_sub(display_width(prefix) + right_w + 1).max(10);
            let lbl = truncate_to_width(&sanitize_untrusted(&row.label, SanitizeMode::SingleLine), lbl_w, "…");
            let pad = lbl_w.saturating_sub(display_width(&lbl));
            let line = format!("{prefix}{lbl}{} {:>8}{diff_str}{tags}", " ".repeat(pad), row.tokens_label);
            let style = if row.depth == 0 {
                theme.fg(ThemeToken::Accent).bold()
            } else if row.removed > 0 && row.tokens == 0 {
                theme.fg(ThemeToken::ToolDiffRemoved)
            } else if row.added > 0 {
                theme.fg(ThemeToken::ToolDiffAdded)
            } else {
                theme.fg(ThemeToken::Text)
            };
            paint_selectable_row(buf, Rect::new(area.x, ry, row_w, 1), &line, is_sel, style, sel_bg);
            self.hits.push(HitTarget::new(Rect::new(area.x, ry, row_w, 1), CtxHit::InjRow(idx)));
        }
        if show_bar {
            paint_scrollbar(
                buf,
                Rect::new(area.right().saturating_sub(1), y, 1, list_h as u16),
                inj.rows.len(),
                list_h,
                self.inj_scroll,
                theme,
            );
        }

        let tot_y = area.bottom().saturating_sub(status_h);
        let diff_tot = if inj.total_added > 0 || inj.total_removed > 0 {
            format!("  +{}/-{}", inj.total_added, inj.total_removed)
        } else {
            String::new()
        };
        paint_clipped(
            buf,
            area.x,
            tot_y,
            area.width,
            &format!("TOTAL: {} tok{diff_tot}", inj.total_tokens_label),
            theme.fg(ThemeToken::Text).bold(),
        );

        if let Some(sel) = inj.rows.get(self.inj_sel) {
            let status1 = format!(
                "Selected: {} · Change: {} · By: {}",
                sanitize_untrusted(&sel.label, SanitizeMode::SingleLine),
                sanitize_untrusted(&sel.change_summary, SanitizeMode::SingleLine),
                sanitize_untrusted(&sel.changed_by, SanitizeMode::SingleLine),
            );
            paint_clipped(buf, area.x, tot_y.saturating_add(1), area.width, &status1, theme.fg(ThemeToken::Muted));
            let status2 = if !sel.markers.is_empty() {
                format!("Markers: {}", sel.markers.join(" · "))
            } else if let Some(note) = inj.notes.first() {
                sanitize_untrusted(note, SanitizeMode::SingleLine).into_owned()
            } else {
                String::new()
            };
            if !status2.is_empty() {
                paint_clipped(buf, area.x, tot_y.saturating_add(2), area.width, &status2, theme.fg(ThemeToken::Dim));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_preview_view(
        &mut self,
        buf: &mut CellBuffer,
        area: Rect,
        title: &str,
        meta: &str,
        lines: &[ContextPreviewLine],
        search_query: &str,
        match_lines: &[usize],
        theme: &Theme,
    ) {
        if area.height < 4 {
            return;
        }
        let mut y = area.y;
        paint_clipped(buf, area.x, y, area.width, &sanitize_untrusted(title, SanitizeMode::SingleLine), theme.fg(ThemeToken::Accent).bold());
        y = y.saturating_add(1);
        if !meta.is_empty() {
            paint_clipped(buf, area.x, y, area.width, &sanitize_untrusted(meta, SanitizeMode::SingleLine), theme.fg(ThemeToken::Muted));
            y = y.saturating_add(1);
        }
        let searching = self.prompt_mode == PromptMode::UsageSearch || self.prompt_mode == PromptMode::InjSearch;
        if searching || !search_query.is_empty() {
            let bar = if searching {
                format!("Search (/): {}▏  ({} matches · Enter jump · Esc clear)", self.prompt_field.text(), match_lines.len())
            } else {
                format!("Search: \"{}\" ({} matches · n/N jump)", sanitize_untrusted(search_query, SanitizeMode::SingleLine), match_lines.len())
            };
            paint_clipped(buf, area.x, y, area.width, &bar, theme.fg(ThemeToken::Warning));
            y = y.saturating_add(1);
        }

        let vis = area.bottom().saturating_sub(y) as usize;
        self.preview_scroll = self.preview_scroll.min(lines.len().saturating_sub(vis));
        let show_bar = lines.len() > vis;
        let row_w = if show_bar { area.width.saturating_sub(1) } else { area.width };
        let match_bg = theme.color(ThemeToken::SearchMatchBg);
        for (off, idx) in (self.preview_scroll..(self.preview_scroll + vis).min(lines.len())).enumerate() {
            let ry = y.saturating_add(off as u16);
            let line = &lines[idx];
            let mut st = match line.kind.as_str() {
                "header" => theme.fg(ThemeToken::Accent).bold(),
                "added" => theme.fg(ThemeToken::ToolDiffAdded),
                "removed" => theme.fg(ThemeToken::ToolDiffRemoved),
                "meta" => theme.fg(ThemeToken::Dim),
                _ => theme.fg(ThemeToken::Text),
            };
            if match_lines.binary_search(&idx).is_ok() {
                st = st.bg(match_bg);
                buf.fill_rect(Rect::new(area.x, ry, row_w, 1), ' ', st);
            }
            paint_clipped(buf, area.x, ry, row_w, &sanitize_untrusted(&line.text, SanitizeMode::SingleLine), st);
        }
        if show_bar {
            paint_scrollbar(
                buf,
                Rect::new(area.right().saturating_sub(1), y, 1, vis as u16),
                lines.len(),
                vis,
                self.preview_scroll,
                theme,
            );
        }
    }
}

fn category_style(id: &str, theme: &Theme) -> Style {
    match id {
        "system-prompt" | "built-in-tools" => theme.fg(ThemeToken::Accent),
        "context-files" => Style::default().fg(Color::Rgb(110, 168, 254)),
        "skills" | "assistant-thinking" => Style::default().fg(Color::Rgb(210, 145, 255)),
        "custom-tools" | "tool-calls" => Style::default().fg(Color::Rgb(86, 212, 221)),
        "mcp-tools" | "extensions" => Style::default().fg(Color::Rgb(120, 180, 255)),
        "user-messages" => theme.fg(ThemeToken::Success),
        "assistant-messages" => theme.fg(ThemeToken::Warning),
        "tool-output" => theme.fg(ThemeToken::Muted),
        "compacted-data" => Style::default().fg(Color::Rgb(245, 178, 86)),
        "overflow" => theme.fg(ThemeToken::Error),
        _ => theme.fg(ThemeToken::Dim),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::KeyModifiers;

    #[test]
    fn context_view_panel_renders_map_legend_and_switches_tabs() {
        let raw = json!({
            "tab": "usage",
            "sourceBadge": "Live projection",
            "modelLabel": "anthropic/claude-opus",
            "headerUsage": "10.0k / 200.0k (5.0%)",
            "usage": {
                "level": 1,
                "scaleMode": "window",
                "canZoom": true,
                "pctMode": "window",
                "iconStyle": "Square",
                "glyphs": { "buffer": "⛝", "free": "⛶", "partial": "◧", "full": "■", "compacted": "▦" },
                "mapCols": 4,
                "mapRows": 2,
                "blockTokensLabel": "25.0k/cell",
                "cells": [
                    { "cat": "system-prompt", "fill": "full" },
                    { "cat": "user-messages", "fill": "partial" },
                    { "cat": "free", "fill": "free" },
                    { "cat": "buffer", "fill": "buffer" }
                ],
                "legend": [
                    {
                        "id": "system-prompt", "label": "System Prompt", "tokens": 5000,
                        "tokensLabel": "5.0k", "pctLabel": "2.5%", "selectable": true, "entryCount": 1
                    },
                    {
                        "id": "free", "label": "Free space", "tokens": 195000,
                        "tokensLabel": "195.0k", "pctLabel": "97.5%", "selectable": false, "entryCount": 0
                    }
                ]
            }
        });
        let state: ContextViewState = serde_json::from_value(raw).expect("valid state");
        let mut panel = ContextViewPanel::new(state);
        let mut buf = CellBuffer::new(110, 32);
        let theme = Theme::metis_default();
        panel.render(&mut buf, Rect::new(0, 0, 110, 32), &theme);

        let mut found_full = false;
        for y in 0..32 {
            for x in 0..110 {
                if buf.get(x, y).map(|c| c.grapheme.as_str()) == Some("■") {
                    found_full = true;
                }
            }
        }
        assert!(found_full, "expected map glyph ■ in rendered grid");

        let tab = panel.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            tab,
            SelectorOutcome::Action(ContextViewAction::Send { kind: "toggle_tab".into(), payload: json!({}) })
        );
        let open = panel.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            open,
            SelectorOutcome::Action(ContextViewAction::Send {
                kind: "open_category".into(),
                payload: json!({ "id": "system-prompt" })
            })
        );
    }
}
