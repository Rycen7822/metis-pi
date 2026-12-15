use std::collections::HashMap;
use std::time::Duration;

use metis_tui_render::{
    CellBuffer, Color, Rect, RowBreakKind, SanitizeMode, StyledRow, StyledSpan, Theme, ThemeToken,
    clip_styled_spans, sanitize_untrusted, truncate_to_width,
};

use super::{
    BtwRowKind, PanelRowToggle, overrides_fingerprint, project_tagged_panel_rows,
    push_panel_toggle_hits, toggle_bool_override,
};

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    CODEX_ORANGE, CODEX_SURFACE_BG, HitTarget, SelectorOutcome, centered_percent_rect,
    draw_codex_rail_surface, format_tokens_compact, handle_scroll_key, handle_wheel_scroll,
    hit_test, paint_clipped, paint_hit_bar, paint_rows_clamped, paint_scrollbar, wrap_step,
};

const SUBAGENT_SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
pub const SUBAGENT_FRAME_MS: u64 = 100;
const SUBAGENT_ANIMATION_DELAY_MS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentSummary {
    pub id: String,
    pub name: String,
    pub state: String,
    pub active_tools: Vec<String>,
    pub tool_uses: u32,
    pub total_tokens: u64,
    pub thinking: bool,
    pub elapsed_secs: u64,
    pub running_elapsed_ms: u64,
}

impl SubagentSummary {
    pub fn is_active(&self) -> bool {
        matches!(self.state.as_str(), "starting" | "running" | "needs_input" | "stopping")
    }

    pub fn needs_input(&self) -> bool {
        self.state == "needs_input"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentWidgetAction {
    OpenAgent(String),
}

#[derive(Debug, Clone)]
pub struct SubagentWidget {
    pub agents: Vec<SubagentSummary>,
    pub reduced_motion: bool,
    elapsed_anim_ms: u64,
    hits: Vec<HitTarget<String>>,
}

impl Default for SubagentWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentWidget {
    pub fn new() -> Self {
        Self {
            agents: Vec::new(),
            reduced_motion: false,
            elapsed_anim_ms: 0,
            hits: Vec::new(),
        }
    }

    pub fn attention_count(&self) -> usize {
        self.agents.iter().filter(|a| a.needs_input()).count()
    }

    pub fn next_tick_interval(&self) -> Option<Duration> {
        let any_running = self.agents.iter().any(|a| a.state == "running");
        (any_running && !self.reduced_motion).then_some(Duration::from_millis(SUBAGENT_FRAME_MS))
    }

    pub fn tick(&mut self, delta: Duration) -> bool {
        if self.next_tick_interval().is_none() {
            return false;
        }
        self.elapsed_anim_ms = self.elapsed_anim_ms.saturating_add(delta.as_millis() as u64);
        true
    }

    pub fn render_rows_at(
        &mut self,
        origin_x: u16,
        origin_y: u16,
        width: usize,
        theme: &Theme,
    ) -> Vec<StyledRow> {
        self.hits.clear();
        if width == 0 {
            return Vec::new();
        }
        let mut active: Vec<&SubagentSummary> = self.agents.iter().filter(|a| a.is_active()).collect();
        if active.is_empty() {
            return Vec::new();
        }
        active.sort_by_key(|a| !a.needs_input());

        let accent = theme.fg(ThemeToken::Accent);
        let warn = theme.fg(ThemeToken::Warning);
        let dim = theme.fg(ThemeToken::Dim);
        let muted = theme.fg(ThemeToken::Muted);

        let attn = self.attention_count();
        let header_text = if attn > 0 {
            format!("• Subagents · {} active · {attn} needs input", active.len())
        } else {
            format!("• Subagents · {} active", active.len())
        };
        let mut rows = vec![StyledRow::decoration(
            vec![StyledSpan::new(truncate_to_width(&header_text, width, "…"), accent)],
            RowBreakKind::HardNewline,
        )];

        let shown = &active[..active.len().min(5)];
        let overflow = active.len().saturating_sub(shown.len());

        for (idx, agent) in shown.iter().enumerate() {
            let waiting = agent.needs_input();
            let last = idx + 1 == shown.len() && overflow == 0;
            let tone = if waiting { warn } else { accent };
            let icon = if waiting {
                "?"
            } else if agent.state == "running" {
                let eff = agent.running_elapsed_ms.max(self.elapsed_anim_ms);
                let frame = if self.reduced_motion || eff < SUBAGENT_ANIMATION_DELAY_MS {
                    0
                } else {
                    (((eff - SUBAGENT_ANIMATION_DELAY_MS) / SUBAGENT_FRAME_MS) as usize)
                        % SUBAGENT_SPINNER.len()
                };
                SUBAGENT_SPINNER[frame]
            } else {
                "◦"
            };

            let mut stats = Vec::new();
            if agent.tool_uses > 0 {
                let plural = if agent.tool_uses == 1 { "" } else { "s" };
                stats.push(format!("{} tool use{plural}", agent.tool_uses));
            }
            if agent.total_tokens > 0 {
                stats.push(format!("{} tokens", format_tokens_compact(agent.total_tokens)));
            }
            if agent.elapsed_secs > 0 {
                stats.push(if agent.elapsed_secs < 60 {
                    format!("{}s", agent.elapsed_secs)
                } else {
                    format!("{}m {}s", agent.elapsed_secs / 60, agent.elapsed_secs % 60)
                });
            }
            let state_lbl = if waiting { "waiting for input" } else { agent.state.as_str() };
            let stats_suffix = if stats.is_empty() {
                String::new()
            } else {
                format!(" · {}", stats.join(" · "))
            };
            let clean_name = sanitize_untrusted(&agent.name, SanitizeMode::SingleLine);
            let branch = if last { "└─ " } else { "├─ " };
            let row1_y = origin_y + rows.len() as u16;
            rows.push(StyledRow::decoration(
                clip_styled_spans(
                    &[
                        StyledSpan::new(branch, dim),
                        StyledSpan::new(format!("{icon} {clean_name}"), tone.bold()),
                        StyledSpan::new(format!(" · {state_lbl}{stats_suffix}"), muted),
                    ],
                    width,
                ),
                RowBreakKind::HardNewline,
            ));

            let activity = if waiting {
                "waiting for input".to_string()
            } else if !agent.active_tools.is_empty() {
                format!("{}…", agent.active_tools.join(", "))
            } else if agent.state == "running" {
                if agent.thinking { "thinking…" } else { "working…" }.to_string()
            } else {
                state_lbl.to_string()
            };
            let sub_branch = if last { "     ⎿  " } else { "│    ⎿  " };
            let row2_y = origin_y + rows.len() as u16;
            rows.push(StyledRow::decoration(
                clip_styled_spans(
                    &[
                        StyledSpan::new(sub_branch, dim),
                        StyledSpan::new(activity, if waiting { warn } else { muted }),
                    ],
                    width,
                ),
                RowBreakKind::HardNewline,
            ));

            self.hits.push(HitTarget::new(Rect::new(origin_x, row1_y, width as u16, 1), agent.id.clone()));
            self.hits.push(HitTarget::new(Rect::new(origin_x, row2_y, width as u16, 1), agent.id.clone()));
        }

        if overflow > 0 {
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(format!("└─ +{overflow} more active"), dim)],
                RowBreakKind::HardNewline,
            ));
        }
        rows
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> u16 {
        if area.is_empty() {
            self.hits.clear();
            return 0;
        }
        let rows = self.render_rows_at(area.x, area.y, usize::from(area.width), theme);
        self.paint_precomputed(buf, area, 0, &rows)
    }

    pub fn paint_precomputed(
        &mut self,
        buf: &mut CellBuffer,
        area: Rect,
        y_offset: u16,
        rows: &[StyledRow],
    ) -> u16 {
        if area.is_empty() {
            self.hits.clear();
            return 0;
        }
        if y_offset > 0 {
            for hit in &mut self.hits {
                hit.rect.y = hit.rect.y.saturating_add(y_offset);
            }
        }
        let h = paint_rows_clamped(buf, area, rows);
        self.hits.retain(|t| t.rect.y < area.bottom());
        h
    }

    pub fn clear_hits(&mut self) {
        self.hits.clear();
    }

    pub fn handle_mouse(&self, event: MouseEvent) -> Option<SubagentWidgetAction> {
        if event.kind == MouseKind::Click && event.is_plain_left() {
            return hit_test(&self.hits, event.x, event.y)
                .cloned()
                .map(SubagentWidgetAction::OpenAgent);
        }
        None
    }
}

#[derive(Debug, Clone)]
pub struct SubagentViewerTab {
    pub agent_id: String,
    pub name: String,
    pub state: String,
    pub model: Option<String>,
    pub rows: Vec<StyledRow>,
    pub next_cursor: Option<u64>,
    pub scroll: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentViewerAction {
    Inspect { agent_id: String, after: Option<u64> },
    Answer { agent_id: String, text: String },
    Interrupt { agent_id: String },
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerHit {
    Tab(usize),
    Interrupt,
    Close,
    ToggleThinking(usize),
    ToggleTool(usize),
}

#[derive(Debug, Clone)]
struct SubagentWrappedCache {
    tab_idx: usize,
    agent_id: String,
    width: usize,
    rows_len: usize,
    hash_a: u64,
    hash_b: u64,
    thinking_visible: bool,
    tools_expanded: bool,
    overrides_hash: u64,
    wrapped: Vec<StyledRow>,
    toggles: Vec<Option<PanelRowToggle>>,
}

#[derive(Debug, Clone)]
pub struct SubagentViewer {
    pub tabs: Vec<SubagentViewerTab>,
    pub active_tab: usize,
    pub answer_input: TextField,
    pub answering: bool,
    pub tools_expanded: bool,
    pub thinking_visible: bool,
    tab_row_kinds: HashMap<String, Vec<BtwRowKind>>,
    tab_follow_tail: HashMap<String, bool>,
    thinking_overrides: HashMap<String, HashMap<usize, bool>>,
    tool_overrides: HashMap<String, HashMap<usize, bool>>,
    last_wrapped_len: usize,
    last_body_height: usize,
    hits: Vec<HitTarget<ViewerHit>>,
    wrapped_cache: Option<SubagentWrappedCache>,
}

impl SubagentViewer {
    pub fn new(tabs: Vec<SubagentViewerTab>, initial_agent_id: Option<&str>) -> Self {
        let active_tab = initial_agent_id
            .and_then(|id| tabs.iter().position(|t| t.agent_id == id))
            .unwrap_or(0);
        Self {
            tabs,
            active_tab,
            answer_input: TextField::single_line(),
            answering: false,
            tools_expanded: false,
            thinking_visible: false,
            tab_row_kinds: HashMap::new(),
            tab_follow_tail: HashMap::new(),
            thinking_overrides: HashMap::new(),
            tool_overrides: HashMap::new(),
            last_wrapped_len: 0,
            last_body_height: 0,
            hits: Vec::new(),
            wrapped_cache: None,
        }
    }

    pub fn set_tab_tagged_rows(
        &mut self,
        agent_id: &str,
        rows: Vec<StyledRow>,
        row_kinds: Vec<BtwRowKind>,
    ) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.agent_id == agent_id) {
            tab.rows = rows;
        }
        self.tab_row_kinds.insert(agent_id.to_string(), row_kinds);
        self.wrapped_cache = None;
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.answering {
            self.answer_input.insert_str_nonempty(text)
        } else {
            false
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_percent_rect(area, 90, 80)
    }

    pub fn active(&self) -> Option<&SubagentViewerTab> {
        self.tabs.get(self.active_tab)
    }

    fn inspect_active(&self) -> SelectorOutcome<SubagentViewerAction> {
        self.active().map_or(SelectorOutcome::Handled, |tab| {
            SelectorOutcome::Action(SubagentViewerAction::Inspect {
                agent_id: tab.agent_id.clone(),
                after: tab.next_cursor,
            })
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<SubagentViewerAction> {
        if self.answering {
            match self.answer_input.handle_inline_edit_key(key) {
                InlineEditEvent::Cancelled => self.answering = false,
                InlineEditEvent::Submitted(text) => {
                    self.answering = false;
                    if !text.is_empty()
                        && let Some(tab) = self.active()
                    {
                        return SelectorOutcome::Action(SubagentViewerAction::Answer {
                            agent_id: tab.agent_id.clone(),
                            text,
                        });
                    }
                }
                InlineEditEvent::Continue => {}
            }
            return SelectorOutcome::Handled;
        }

        if (key.code == KeyCode::Esc && key.modifiers.is_empty())
            || key.is_ctrl('c')
            || key.is_plain_char('q')
        {
            return SelectorOutcome::Action(SubagentViewerAction::Close);
        }
        if key.is_ctrl('o') {
            self.tools_expanded = !self.tools_expanded;
            self.tool_overrides.clear();
            self.wrapped_cache = None;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('t') {
            self.thinking_visible = !self.thinking_visible;
            self.thinking_overrides.clear();
            self.wrapped_cache = None;
            return SelectorOutcome::Handled;
        }
        if key.is_plain_char('a') {
            self.answering = true;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('x') {
            return self.active().map_or(SelectorOutcome::Handled, |tab| {
                SelectorOutcome::Action(SubagentViewerAction::Interrupt {
                    agent_id: tab.agent_id.clone(),
                })
            });
        }
        if key.is_plain_char('r') {
            return self.inspect_active();
        }
        if !self.tabs.is_empty() {
            if matches!(key.code, KeyCode::Tab | KeyCode::Right) && key.modifiers.is_empty() {
                self.active_tab = wrap_step(self.active_tab, self.tabs.len(), 1);
                self.last_wrapped_len = 0;
                return self.inspect_active();
            }
            if key.code == KeyCode::BackTab || (key.code == KeyCode::Left && key.modifiers.is_empty()) {
                self.active_tab = wrap_step(self.active_tab, self.tabs.len(), -1);
                self.last_wrapped_len = 0;
                return self.inspect_active();
            }
        }
        let wrapped_len = self.last_wrapped_len;
        let body_h = self.last_body_height;
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let max_s = wrapped_len.max(tab.rows.len()).saturating_sub(body_h);
            let scrolled = if key.modifiers.is_empty() && key.code == KeyCode::Home {
                tab.scroll = 0;
                true
            } else if key.modifiers.is_empty() && key.code == KeyCode::End {
                tab.scroll = max_s;
                true
            } else {
                handle_scroll_key(key, &mut tab.scroll, max_s, 8)
            };
            if scrolled {
                let follow = matches!(key.code, KeyCode::End) || tab.scroll >= max_s;
                self.tab_follow_tail.insert(tab.agent_id.clone(), follow);
                return SelectorOutcome::Handled;
            }
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<SubagentViewerAction> {
        let wrapped_len = self.last_wrapped_len;
        let body_h = self.last_body_height;
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let max_s = wrapped_len.max(tab.rows.len()).saturating_sub(body_h);
            if handle_wheel_scroll(event, &mut tab.scroll, max_s, 3) {
                let follow = event.kind != MouseKind::WheelUp && tab.scroll >= max_s;
                self.tab_follow_tail.insert(tab.agent_id.clone(), follow);
                return SelectorOutcome::Handled;
            }
        }
        if event.kind == MouseKind::Click && event.is_plain_left() {
            return match hit_test(&self.hits, event.x, event.y).copied() {
                Some(ViewerHit::Tab(idx)) if idx < self.tabs.len() => {
                    self.active_tab = idx;
                    self.last_wrapped_len = 0;
                    self.inspect_active()
                }
                Some(ViewerHit::Interrupt) => self.active().map_or(SelectorOutcome::Handled, |t| {
                    SelectorOutcome::Action(SubagentViewerAction::Interrupt {
                        agent_id: t.agent_id.clone(),
                    })
                }),
                Some(ViewerHit::Close) => SelectorOutcome::Action(SubagentViewerAction::Close),
                Some(ViewerHit::ToggleThinking(idx)) => {
                    if let Some(agent_id) = self.active().map(|t| t.agent_id.clone()) {
                        let map = self.thinking_overrides.entry(agent_id.clone()).or_default();
                        toggle_bool_override(map, idx, self.thinking_visible);
                        if map.is_empty() {
                            self.thinking_overrides.remove(&agent_id);
                        }
                        self.wrapped_cache = None;
                    }
                    SelectorOutcome::Handled
                }
                Some(ViewerHit::ToggleTool(idx)) => {
                    if let Some(agent_id) = self.active().map(|t| t.agent_id.clone()) {
                        let map = self.tool_overrides.entry(agent_id.clone()).or_default();
                        toggle_bool_override(map, idx, self.tools_expanded);
                        if map.is_empty() {
                            self.tool_overrides.remove(&agent_id);
                        }
                        self.wrapped_cache = None;
                    }
                    SelectorOutcome::Handled
                }
                _ => SelectorOutcome::Ignored,
            };
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.hits.clear();
        let modal = self.modal_rect(area);
        let inner = draw_codex_rail_surface(buf, modal, CODEX_ORANGE, CODEX_SURFACE_BG);
        if inner.is_empty() {
            return;
        }
        let bg = CODEX_SURFACE_BG;
        let accent = theme.fg(ThemeToken::Accent).bg(bg).bold();
        let warn = theme.fg(ThemeToken::Warning).bg(bg).bold();
        let dim = theme.fg(ThemeToken::Dim).bg(bg);

        let top_y = inner.y;
        let tab_limit = inner.right().saturating_sub(18).max(inner.x);
        let tab_owned: Vec<(String, metis_tui_render::Style, ViewerHit)> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let attn = if tab.state == "needs_input" { "? " } else { "" };
                let label = format!("{attn}{}", sanitize_untrusted(&tab.name, SanitizeMode::SingleLine));
                let chip = if i == self.active_tab { format!("[{label}]") } else { label };
                let st = if i == self.active_tab {
                    accent
                } else if tab.state == "needs_input" {
                    warn
                } else {
                    dim
                };
                (chip, st, ViewerHit::Tab(i))
            })
            .collect();
        let tab_items: Vec<(&str, metis_tui_render::Style, ViewerHit)> =
            tab_owned.iter().map(|(c, s, h)| (c.as_str(), *s, *h)).collect();
        paint_hit_bar(buf, inner.x, top_y, tab_limit, &tab_items, &mut self.hits);
        let int_x = inner.right().saturating_sub(15).max(inner.x);
        paint_hit_bar(
            buf,
            int_x,
            top_y,
            inner.right(),
            &[("[Interrupt]", warn, ViewerHit::Interrupt), ("[X]", accent, ViewerHit::Close)],
            &mut self.hits,
        );

        if inner.height < 3 {
            return;
        }
        let meta_line = self.active().map(|tab| {
            let state = sanitize_untrusted(&tab.state, SanitizeMode::SingleLine);
            match tab.model.as_deref().filter(|m| !m.is_empty()) {
                Some(m) => format!("{state} · {}", sanitize_untrusted(m, SanitizeMode::SingleLine)),
                None => state.into_owned(),
            }
        });
        let has_meta = meta_line.as_deref().is_some_and(|m| !m.is_empty()) && inner.height >= 4;
        if has_meta && let Some(meta) = meta_line.as_deref() {
            paint_clipped(buf, inner.x, inner.y + 1, inner.width, meta, dim);
        }
        let body_top = inner.y + 1 + u16::from(has_meta);
        let body_h = inner.height.saturating_sub(2 + u16::from(has_meta));
        let has_scrollbar = inner.width >= 10 && modal.right() > inner.right();
        let body_w = if has_scrollbar { inner.width.saturating_sub(1) } else { inner.width };
        let body_rect = Rect::new(inner.x, body_top, body_w, body_h);
        self.last_body_height = usize::from(body_h);
        if self.active_tab < self.tabs.len() {
            let wrap_w = usize::from(body_rect.width);
            let empty_overrides = HashMap::new();
            let (rows_len, hash_a, hash_b, overrides_hash, agent_id_match) = {
                let tab = &self.tabs[self.active_tab];
                let (len, ha, hb) = super::rows_fingerprint(&tab.rows);
                let t_ov = self.thinking_overrides.get(&tab.agent_id).unwrap_or(&empty_overrides);
                let tool_ov = self.tool_overrides.get(&tab.agent_id).unwrap_or(&empty_overrides);
                let ov_hash = overrides_fingerprint(t_ov, tool_ov);
                let id_ok = self.wrapped_cache.as_ref().is_some_and(|c| {
                    c.tab_idx == self.active_tab
                        && c.width == wrap_w
                        && c.rows_len == len
                        && c.hash_a == ha
                        && c.hash_b == hb
                        && c.thinking_visible == self.thinking_visible
                        && c.tools_expanded == self.tools_expanded
                        && c.overrides_hash == ov_hash
                        && c.agent_id == tab.agent_id
                });
                (len, ha, hb, ov_hash, id_ok)
            };
            if !agent_id_match {
                let tab = &self.tabs[self.active_tab];
                let kinds = self
                    .tab_row_kinds
                    .get(&tab.agent_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let t_ov = self.thinking_overrides.get(&tab.agent_id).unwrap_or(&empty_overrides);
                let tool_ov = self.tool_overrides.get(&tab.agent_id).unwrap_or(&empty_overrides);
                let (mut wrapped, toggles) = project_tagged_panel_rows(
                    &tab.rows,
                    kinds,
                    wrap_w,
                    theme,
                    self.thinking_visible,
                    self.tools_expanded,
                    t_ov,
                    tool_ov,
                );
                for row in &mut wrapped {
                    for span in &mut row.cells {
                        if span.style.bg == Color::Default {
                            span.style.bg = bg;
                        }
                    }
                }
                self.wrapped_cache = Some(SubagentWrappedCache {
                    tab_idx: self.active_tab,
                    agent_id: tab.agent_id.clone(),
                    width: wrap_w,
                    rows_len,
                    hash_a,
                    hash_b,
                    thinking_visible: self.thinking_visible,
                    tools_expanded: self.tools_expanded,
                    overrides_hash,
                    wrapped,
                    toggles,
                });
            }
            let wrapped = self.wrapped_cache.as_ref().map_or(&[][..], |c| c.wrapped.as_slice());
            let toggles = self.wrapped_cache.as_ref().map_or(&[][..], |c| c.toggles.as_slice());
            self.last_wrapped_len = wrapped.len();
            let max_s = wrapped.len().saturating_sub(usize::from(body_h));
            let tab = &mut self.tabs[self.active_tab];
            let follow_tail = self.tab_follow_tail.get(&tab.agent_id).copied().unwrap_or(true);
            if follow_tail {
                tab.scroll = max_s;
            } else {
                tab.scroll = tab.scroll.min(max_s);
            }
            let scroll = tab.scroll;
            buf.paint_rows(wrapped, body_rect, scroll);
            if has_scrollbar && wrapped.len() > usize::from(body_h) {
                paint_scrollbar(
                    buf,
                    Rect::new(modal.right() - 1, body_top, 1, body_h),
                    wrapped.len(),
                    usize::from(body_h),
                    scroll,
                    theme,
                );
            }
            push_panel_toggle_hits(body_rect, scroll, toggles, &mut self.hits, |t| match t {
                PanelRowToggle::Thinking(id) => ViewerHit::ToggleThinking(id),
                PanelRowToggle::Tool(id) => ViewerHit::ToggleTool(id),
            });
        }

        let fy = inner.bottom() - 1;
        if self.answering {
            paint_clipped(
                buf,
                inner.x,
                fy,
                inner.width,
                &format!("Answer: {} (Enter send · Esc cancel)", self.answer_input.display_text()),
                accent,
            );
        } else {
            paint_clipped(
                buf,
                inner.x,
                fy,
                inner.width,
                "←/→ tab · ↑/↓ scroll · Ctrl+O tools · Ctrl+T thinking · a answer · r refresh · Ctrl+X interrupt · Esc close",
                dim,
            );
        }
    }
}
