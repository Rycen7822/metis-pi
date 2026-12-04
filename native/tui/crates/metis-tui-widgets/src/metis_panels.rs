//! First-class Metis native UI panels and widgets:
//! - `BtwPanel`: 90%x70% side-session modal with read-only/read-write toggle & draft prompt
//! - `GoalPopup` & `GoalJudgeViewer`: scrollable plan/gate/judge views, inline note, `Esc -> op.cancel`
//! - `SubagentWidget` & `SubagentViewer`: animated clickable tree + multi-tab live transcript viewer
//! - `BackgroundShellWidget`: collapsible bottom shell tail panel (`alt+w/q/e/r` + click)
//! - `CondenseFormModal` & `CondenseProgressWidget`: `/pruner` structured form + live progress
//! - `McpPanel`: Pi built-in `/mcp` native management overlay

use std::time::Duration;

use metis_tui_render::{
    CellBuffer, Rect, RowBreakKind, SanitizeMode, Style, StyledRow, StyledSpan, Theme, ThemeToken,
    display_width, sanitize_untrusted, truncate_to_width,
};
use serde_json::{Map, Value, json};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::selectors::SelectorOutcome;
use crate::ui::{
    CODEX_ORANGE, CODEX_SURFACE_BG, HitTarget, centered_percent_rect, centered_rect,
    decoration_row, draw_codex_rail_surface, draw_panel_box, format_tokens_compact, hit_test,
    paint_clipped, paint_scrollbar, scroll_window,
};

// ===========================================================================
// 1. BtwPanel (`/btw` 90%x70% centered side-session modal)
// ===========================================================================

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BtwAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

impl BtwAccess {
    pub const fn toggle(self) -> Self {
        match self {
            Self::ReadOnly => Self::ReadWrite,
            Self::ReadWrite => Self::ReadOnly,
        }
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Self::ReadOnly => "[read-only]",
            Self::ReadWrite => "[read-write]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtwAction {
    Submit(String),
    ToggleAccess(BtwAccess),
    Reset,
    Handoff,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtwHit {
    ToggleAccess,
    Reset,
    Handoff,
    Close,
}

/// Centered 90%x70% side-session modal with transcript rows, access badge, and prompt draft.
#[derive(Debug, Clone)]
pub struct BtwPanel {
    pub access: BtwAccess,
    pub status: String,
    pub rows: Vec<StyledRow>,
    pub scroll: usize,
    pub draft: TextField,
    pub tools_expanded: bool,
    pub thinking_visible: bool,
    hits: Vec<HitTarget<BtwHit>>,
}

impl Default for BtwPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl BtwPanel {
    pub fn new() -> Self {
        Self {
            access: BtwAccess::ReadOnly,
            status: "idle".to_string(),
            rows: Vec::new(),
            scroll: 0,
            draft: TextField::single_line(),
            tools_expanded: false,
            thinking_visible: false,
            hits: Vec::new(),
        }
    }

    /// Compute the canonical 90%x70% centered modal rectangle inside `viewport`.
    pub fn modal_rect(viewport: Rect) -> Rect {
        centered_percent_rect(viewport, 90, 70)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<BtwAction> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('d') {
            return SelectorOutcome::Action(BtwAction::Close);
        }
        if key.is_alt('p') {
            self.access = self.access.toggle();
            return SelectorOutcome::Action(BtwAction::ToggleAccess(self.access));
        }
        if key.is_ctrl('r') {
            return SelectorOutcome::Action(BtwAction::Reset);
        }
        if key.is_ctrl('h') {
            return SelectorOutcome::Action(BtwAction::Handoff);
        }
        if key.is_ctrl('o') {
            self.tools_expanded = !self.tools_expanded;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('t') {
            self.thinking_visible = !self.thinking_visible;
            return SelectorOutcome::Handled;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(6);
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(6).min(self.rows.len());
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter => {
                    let prompt = self.draft.text().trim().to_string();
                    if prompt.is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    self.draft.clear();
                    return SelectorOutcome::Action(BtwAction::Submit(prompt));
                }
                _ => {}
            }
        }
        if self.draft.handle_key(key) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<BtwAction> {
        match event.kind {
            MouseKind::WheelUp => {
                self.scroll = self.scroll.saturating_sub(3);
                SelectorOutcome::Handled
            }
            MouseKind::WheelDown => {
                self.scroll = self.scroll.saturating_add(3).min(self.rows.len());
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.is_plain_left() => match hit_test(&self.hits, event.x, event.y).copied() {
                Some(BtwHit::ToggleAccess) => {
                    self.access = self.access.toggle();
                    SelectorOutcome::Action(BtwAction::ToggleAccess(self.access))
                }
                Some(BtwHit::Reset) => SelectorOutcome::Action(BtwAction::Reset),
                Some(BtwHit::Handoff) => SelectorOutcome::Action(BtwAction::Handoff),
                Some(BtwHit::Close) => SelectorOutcome::Action(BtwAction::Close),
                None => SelectorOutcome::Ignored,
            },
            _ => SelectorOutcome::Ignored,
        }
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> Rect {
        self.hits.clear();
        let modal = Self::modal_rect(area);
        let inner = draw_panel_box(buf, modal, "BTW side chat", None, theme);
        if inner.is_empty() {
            return modal;
        }

        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let accent = Style::new().fg(theme.color(ThemeToken::Accent)).bold();
        let access_s = match self.access {
            BtwAccess::ReadOnly => Style::new().fg(theme.color(ThemeToken::Success)).bold(),
            BtwAccess::ReadWrite => Style::new().fg(theme.color(ThemeToken::Warning)).bold(),
        };

        // Top action row: access badge, [Reset], [Handoff], [X].
        let mut cx = inner.x;
        let top_y = inner.y;
        let badge = self.access.badge();
        let end = buf.write_str(cx, top_y, inner.right(), badge, access_s, None);
        if end > cx {
            self.hits.push(HitTarget::new(Rect::new(cx, top_y, end - cx, 1), BtwHit::ToggleAccess));
        }
        cx = end.saturating_add(1);
        for (lbl, target) in [("[Reset]", BtwHit::Reset), ("[Handoff]", BtwHit::Handoff), ("[X]", BtwHit::Close)] {
            if cx >= inner.right() {
                break;
            }
            let e = buf.write_str(cx, top_y, inner.right(), lbl, accent, None);
            if e > cx {
                self.hits.push(HitTarget::new(Rect::new(cx, top_y, e - cx, 1), target));
            }
            cx = e.saturating_add(1);
        }

        if inner.height < 3 {
            return modal;
        }

        // Transcript viewport (rows between header and bottom 2 lines: prompt + footer).
        let transcript_h = inner.height.saturating_sub(3).max(1);
        let transcript_rect = Rect::new(inner.x, inner.y + 1, inner.width.saturating_sub(1).max(1), transcript_h);
        let max_scroll = self.rows.len().saturating_sub(usize::from(transcript_h));
        let scroll = self.scroll.min(max_scroll);
        if self.rows.is_empty() {
            paint_clipped(buf, transcript_rect.x, transcript_rect.y, transcript_rect.width, "Ask a side question…", dim);
        } else {
            buf.paint_rows(&self.rows, transcript_rect, scroll);
            paint_scrollbar(
                buf,
                Rect::new(inner.x, inner.y + 1, inner.width, transcript_h),
                self.rows.len(),
                usize::from(transcript_h),
                scroll,
                theme,
            );
        }

        // Embedded prompt draft + status footer.
        let prompt_y = inner.bottom().saturating_sub(2);
        let prompt_line = format!("› {}", self.draft.display_text());
        paint_clipped(buf, inner.x, prompt_y, inner.width, &prompt_line, text_s);

        let footer_y = inner.bottom().saturating_sub(1);
        let hint = format!(
            "{} · Alt+P access · Ctrl+R reset · Ctrl+H handoff · Esc close",
            sanitize_untrusted(&self.status, SanitizeMode::SingleLine)
        );
        paint_clipped(buf, inner.x, footer_y, inner.width, &hint, dim);
        modal
    }
}

// ===========================================================================
// 2. GoalPopup & GoalJudgeViewer (`/goal`)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    Complete,
    UsageLimited,
    BudgetLimited,
}

impl GoalStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "Pursuing",
            Self::Paused => "Paused",
            Self::Blocked => "Blocked",
            Self::Complete => "Completed",
            Self::UsageLimited => "Usage limited",
            Self::BudgetLimited => "Budget limited",
        }
    }

    /// Status-specific control buttons matching `goalPopupControls` in `src/goal/view.ts`.
    pub const fn controls(self) -> &'static [GoalControlKind] {
        match self {
            Self::Active => &[GoalControlKind::Pause],
            Self::Paused => &[GoalControlKind::Resume, GoalControlKind::Clear],
            Self::Complete => &[GoalControlKind::Clear],
            Self::Blocked | Self::UsageLimited | Self::BudgetLimited => {
                &[GoalControlKind::Pause, GoalControlKind::Resume]
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalControlKind {
    Pause,
    Resume,
    Clear,
}

impl GoalControlKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pause => "Pause",
            Self::Resume => "Resume",
            Self::Clear => "Clear",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalGateView {
    pub mode: String,
    pub command: String,
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalWaitBarrier {
    pub kind: String,
    pub reason: String,
    pub remaining_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalSnapshot {
    pub id: String,
    pub objective: String,
    pub status: GoalStatus,
    pub contract: Option<String>,
    pub gates: Vec<GoalGateView>,
    pub last_judge_verdict: Option<String>,
    pub last_judge_reason: Option<String>,
    pub last_judge_next_step: Option<String>,
    pub wait_barrier: Option<GoalWaitBarrier>,
    pub notes: Vec<String>,
    /// Active gate/judge operation ID: `Esc` emits `CancelOp { op_id }` instead of aborting main model!
    pub active_op_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalAction {
    Control(GoalControlKind),
    SaveObjective { goal_id: String, objective: String },
    AddNote { goal_id: String, note: String },
    OpenJudgeViewer { goal_id: String },
    CancelOp { op_id: String },
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalButton {
    Edit,
    AddNote,
    JudgeLog,
    Control(GoalControlKind),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalInputMode {
    View,
    Note,
    EditObjective,
}

#[derive(Debug, Clone)]
pub struct GoalPopup {
    pub goal: GoalSnapshot,
    pub scroll: usize,
    pub selected_button: usize,
    mode: GoalInputMode,
    input: TextField,
    button_hits: Vec<HitTarget<GoalButton>>,
}

impl GoalPopup {
    pub fn new(goal: GoalSnapshot) -> Self {
        Self {
            goal,
            scroll: 0,
            selected_button: 0,
            mode: GoalInputMode::View,
            input: TextField::single_line(),
            button_hits: Vec::new(),
        }
    }

    pub fn is_editing_note(&self) -> bool {
        self.mode == GoalInputMode::Note
    }

    pub fn is_editing_objective(&self) -> bool {
        self.mode == GoalInputMode::EditObjective
    }

    fn buttons(&self) -> Vec<GoalButton> {
        let mut out = vec![GoalButton::Edit, GoalButton::AddNote, GoalButton::JudgeLog];
        for &c in self.goal.status.controls() {
            out.push(GoalButton::Control(c));
        }
        out.push(GoalButton::Close);
        out
    }

    pub fn body_lines(&self) -> Vec<String> {
        let mut lines = vec![sanitize_untrusted(&self.goal.objective, SanitizeMode::SingleLine).into_owned()];
        if let Some(c) = self.goal.contract.as_deref().filter(|s| !s.trim().is_empty()) {
            lines.push(String::new());
            lines.push("Contract:".to_string());
            for l in c.lines() {
                lines.push(sanitize_untrusted(l, SanitizeMode::SingleLine).into_owned());
            }
        }
        if !self.goal.gates.is_empty() {
            lines.push(String::new());
            lines.push("Quality Gates:".to_string());
            for (i, g) in self.goal.gates.iter().enumerate() {
                let st = g.status.as_deref().map(|s| format!(" ({s})")).unwrap_or_default();
                lines.push(format!(
                    "{}. [{}] {}{st}",
                    i + 1,
                    sanitize_untrusted(&g.mode, SanitizeMode::SingleLine),
                    sanitize_untrusted(&g.command, SanitizeMode::SingleLine),
                ));
            }
        }
        if let Some(verdict) = &self.goal.last_judge_verdict {
            lines.push(String::new());
            let reason = self.goal.last_judge_reason.as_deref().unwrap_or("");
            let next = self
                .goal
                .last_judge_next_step
                .as_deref()
                .map(|n| format!(" → {n}"))
                .unwrap_or_default();
            lines.push(format!("Last Judge: [{verdict}] {reason}{next}"));
        }
        if let Some(wb) = &self.goal.wait_barrier {
            lines.push(String::new());
            lines.push(format!("Waiting ({}, ~{}s left): {}", wb.kind, wb.remaining_secs, wb.reason));
        }
        if !self.goal.notes.is_empty() {
            lines.push(String::new());
            lines.push("Notes:".to_string());
            for note in &self.goal.notes {
                lines.push(format!("• {}", sanitize_untrusted(note, SanitizeMode::SingleLine)));
            }
        }
        lines
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<GoalAction> {
        if self.mode != GoalInputMode::View {
            if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                self.mode = GoalInputMode::View;
                self.input.clear();
                return SelectorOutcome::Handled;
            }
            if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                let text = self.input.text().trim().to_string();
                let mode = self.mode;
                self.mode = GoalInputMode::View;
                self.input.clear();
                if text.is_empty() {
                    return SelectorOutcome::Handled;
                }
                return match mode {
                    GoalInputMode::Note => {
                        self.goal.notes.push(text.clone());
                        SelectorOutcome::Action(GoalAction::AddNote {
                            goal_id: self.goal.id.clone(),
                            note: text,
                        })
                    }
                    GoalInputMode::EditObjective => {
                        self.goal.objective = text.clone();
                        SelectorOutcome::Action(GoalAction::SaveObjective {
                            goal_id: self.goal.id.clone(),
                            objective: text,
                        })
                    }
                    GoalInputMode::View => SelectorOutcome::Handled,
                };
            }
            self.input.handle_key(key);
            return SelectorOutcome::Handled;
        }

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if let Some(op_id) = self.goal.active_op_id.clone() {
                return SelectorOutcome::Action(GoalAction::CancelOp { op_id });
            }
            return SelectorOutcome::Action(GoalAction::Close);
        }
        if key.is_plain_char('n') {
            self.mode = GoalInputMode::Note;
            self.input.clear();
            return SelectorOutcome::Handled;
        }
        if key.is_plain_char('e') {
            self.mode = GoalInputMode::EditObjective;
            self.input.set_text(self.goal.objective.clone());
            return SelectorOutcome::Handled;
        }
        let buttons = self.buttons();
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.scroll = self.scroll.saturating_sub(1);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down => {
                    self.scroll = self.scroll.saturating_add(1).min(self.body_lines().len());
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(6);
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(6).min(self.body_lines().len());
                    return SelectorOutcome::Handled;
                }
                KeyCode::Left => {
                    if !buttons.is_empty() {
                        self.selected_button = if self.selected_button == 0 {
                            buttons.len() - 1
                        } else {
                            self.selected_button - 1
                        };
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Right | KeyCode::Tab => {
                    if !buttons.is_empty() {
                        self.selected_button = (self.selected_button + 1) % buttons.len();
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter => {
                    if let Some(&btn) = buttons.get(self.selected_button) {
                        return self.activate_button(btn);
                    }
                }
                _ => {}
            }
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<GoalAction> {
        match event.kind {
            MouseKind::WheelUp => {
                self.scroll = self.scroll.saturating_sub(3);
                SelectorOutcome::Handled
            }
            MouseKind::WheelDown => {
                self.scroll = self.scroll.saturating_add(3).min(self.body_lines().len());
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.is_plain_left() => {
                if let Some(&btn) = hit_test(&self.button_hits, event.x, event.y) {
                    return self.activate_button(btn);
                }
                SelectorOutcome::Ignored
            }
            _ => SelectorOutcome::Ignored,
        }
    }

    fn activate_button(&mut self, btn: GoalButton) -> SelectorOutcome<GoalAction> {
        match btn {
            GoalButton::Edit => {
                self.mode = GoalInputMode::EditObjective;
                self.input.set_text(self.goal.objective.clone());
                SelectorOutcome::Handled
            }
            GoalButton::AddNote => {
                self.mode = GoalInputMode::Note;
                self.input.clear();
                SelectorOutcome::Handled
            }
            GoalButton::JudgeLog => SelectorOutcome::Action(GoalAction::OpenJudgeViewer {
                goal_id: self.goal.id.clone(),
            }),
            GoalButton::Control(ctrl) => SelectorOutcome::Action(GoalAction::Control(ctrl)),
            GoalButton::Close => SelectorOutcome::Action(GoalAction::Close),
        }
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.button_hits.clear();
        let modal = centered_rect(area, area.width.min(92), area.height.min(24));
        let inner = draw_codex_rail_surface(buf, modal, CODEX_ORANGE, CODEX_SURFACE_BG);
        if inner.is_empty() {
            return;
        }
        let bg = CODEX_SURFACE_BG;
        let text_s = Style::new().fg(theme.color(ThemeToken::Text)).bg(bg);
        let accent = Style::new().fg(theme.color(ThemeToken::Accent)).bg(bg).bold();
        let dim = Style::new().fg(theme.color(ThemeToken::Dim)).bg(bg);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let op_tag = if self.goal.active_op_id.is_some() {
            " · op running (Esc cancels op)"
        } else {
            ""
        };
        let header = format!("Goal · {}{op_tag}", self.goal.status.label());
        paint_clipped(buf, inner.x, inner.y, inner.width, &header, accent);
        if inner.height < 2 {
            return;
        }

        let body = self.body_lines();
        let body_h = inner.height.saturating_sub(2).max(1);
        let max_scroll = body.len().saturating_sub(usize::from(body_h));
        let scroll = self.scroll.min(max_scroll);
        for dy in 0..usize::from(body_h) {
            let Some(line) = body.get(scroll + dy) else {
                break;
            };
            paint_clipped(buf, inner.x, inner.y + 1 + dy as u16, inner.width, line, text_s);
        }

        let bottom_y = inner.bottom() - 1;
        match self.mode {
            GoalInputMode::Note => {
                paint_clipped(
                    buf,
                    inner.x,
                    bottom_y,
                    inner.width,
                    &format!("Add note: {} (Enter save · Esc cancel)", self.input.display_text()),
                    accent,
                );
            }
            GoalInputMode::EditObjective => {
                paint_clipped(
                    buf,
                    inner.x,
                    bottom_y,
                    inner.width,
                    &format!("Objective: {} (Enter save · Esc cancel)", self.input.display_text()),
                    accent,
                );
            }
            GoalInputMode::View => {
                let buttons = self.buttons();
                let mut cx = inner.x;
                for (i, btn) in buttons.iter().enumerate() {
                    let lbl = match btn {
                        GoalButton::Edit => "[Edit]",
                        GoalButton::AddNote => "[Note]",
                        GoalButton::JudgeLog => "[Judge]",
                        GoalButton::Control(c) => match c {
                            GoalControlKind::Pause => "[Pause]",
                            GoalControlKind::Resume => "[Resume]",
                            GoalControlKind::Clear => "[Clear]",
                        },
                        GoalButton::Close => "[Close]",
                    };
                    let st = if i == self.selected_button { text_s.bg(sel_bg).bold() } else { dim };
                    let end = buf.write_str(cx, bottom_y, inner.right(), lbl, st, None);
                    if end > cx {
                        self.button_hits.push(HitTarget::new(Rect::new(cx, bottom_y, end - cx, 1), *btn));
                    }
                    cx = end.saturating_add(1);
                    if cx >= inner.right() {
                        break;
                    }
                }
            }
        }
    }
}

/// Cap matching `MAX_JUDGE_VIEWER_LINES` in `src/goal/view.ts`.
pub const MAX_JUDGE_VIEWER_LINES: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgeTurnView {
    pub turn: u32,
    pub verdict: String,
    pub reason: String,
    pub next_step: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalJudgeAction {
    CancelOp { op_id: String },
    Close,
}

#[derive(Debug, Clone)]
pub struct GoalJudgeViewer {
    pub title: String,
    pub turns: Vec<JudgeTurnView>,
    pub active_op_id: Option<String>,
    pub scroll: usize,
}

impl GoalJudgeViewer {
    pub fn new(title: impl Into<String>, turns: Vec<JudgeTurnView>, active_op_id: Option<String>) -> Self {
        Self { title: title.into(), turns, active_op_id, scroll: 0 }
    }

    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for t in &self.turns {
            out.push(format!("Turn {} · [{}]", t.turn, sanitize_untrusted(&t.verdict, SanitizeMode::SingleLine)));
            out.push(format!("  {}", sanitize_untrusted(&t.reason, SanitizeMode::SingleLine)));
            if let Some(next) = &t.next_step {
                out.push(format!("  → {}", sanitize_untrusted(next, SanitizeMode::SingleLine)));
            }
            if out.len() >= MAX_JUDGE_VIEWER_LINES {
                out.truncate(MAX_JUDGE_VIEWER_LINES);
                break;
            }
        }
        out
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<GoalJudgeAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if let Some(op_id) = self.active_op_id.clone() {
                return SelectorOutcome::Action(GoalJudgeAction::CancelOp { op_id });
            }
            return SelectorOutcome::Action(GoalJudgeAction::Close);
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.scroll = self.scroll.saturating_sub(1);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down => {
                    self.scroll = self.scroll.saturating_add(1).min(self.lines().len());
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(8);
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(8).min(self.lines().len());
                    return SelectorOutcome::Handled;
                }
                _ => {}
            }
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = centered_rect(area, area.width.min(92), area.height.min(24));
        let inner = draw_codex_rail_surface(buf, modal, CODEX_ORANGE, CODEX_SURFACE_BG);
        if inner.is_empty() {
            return;
        }
        let bg = CODEX_SURFACE_BG;
        let accent = Style::new().fg(theme.color(ThemeToken::Accent)).bg(bg).bold();
        let text_s = Style::new().fg(theme.color(ThemeToken::Text)).bg(bg);
        let hint = if self.active_op_id.is_some() { "Esc cancel judge op" } else { "Esc close" };
        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("{} · {hint}", self.title), accent);
        let lines = self.lines();
        let body_h = usize::from(inner.height.saturating_sub(1));
        for dy in 0..body_h {
            let Some(line) = lines.get(self.scroll + dy) else {
                break;
            };
            paint_clipped(buf, inner.x, inner.y + 1 + dy as u16, inner.width, line, text_s);
        }
    }
}

// ===========================================================================
// 3. SubagentWidget & SubagentViewer (`src/subagents/ui/{widget,viewer}.ts`)
// ===========================================================================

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

/// Animated clickable bottom subagent tree widget matching `src/subagents/ui/widget.ts`.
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

    pub fn active_count(&self) -> usize {
        self.agents.iter().filter(|a| a.is_active()).count()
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
        // Sort `needs_input` agents to the top so attention items are never buried.
        active.sort_by_key(|a| !a.needs_input());

        let accent = Style::new().fg(theme.color(ThemeToken::Accent));
        let warn = Style::new().fg(theme.color(ThemeToken::Warning));
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let muted = Style::new().fg(theme.color(ThemeToken::Muted));

        let attn = self.attention_count();
        let header_text = if attn > 0 {
            format!("● Subagents · {} active · {attn} needs input", active.len())
        } else {
            format!("● Subagents · {} active", active.len())
        };
        let mut rows = vec![decoration_row(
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
            rows.push(decoration_row(
                vec![
                    StyledSpan::new(branch, dim),
                    StyledSpan::new(format!("{icon} {clean_name}"), tone.bold()),
                    StyledSpan::new(
                        truncate_to_width(&format!(" · {state_lbl}{stats_suffix}"), width.saturating_sub(16), "…"),
                        muted,
                    ),
                ],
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
            rows.push(decoration_row(
                vec![
                    StyledSpan::new(sub_branch, dim),
                    StyledSpan::new(
                        truncate_to_width(&activity, width.saturating_sub(8), "…"),
                        if waiting { warn } else { muted },
                    ),
                ],
                RowBreakKind::HardNewline,
            ));

            self.hits.push(HitTarget::new(
                Rect::new(origin_x, row1_y, width as u16, 1),
                agent.id.clone(),
            ));
            self.hits.push(HitTarget::new(
                Rect::new(origin_x, row2_y, width as u16, 1),
                agent.id.clone(),
            ));
        }

        if overflow > 0 {
            rows.push(decoration_row(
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
        let h = (rows.len() as u16).min(area.height);
        buf.paint_rows(&rows[..usize::from(h)], area, 0);
        self.hits.retain(|t| t.rect.y < area.bottom());
        h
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

/// One live agent tab inside `SubagentViewer`.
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
}

/// Multi-tab live subagent transcript viewer (`inspect`/`answer`/`interrupt`/`close`).
#[derive(Debug, Clone)]
pub struct SubagentViewer {
    pub tabs: Vec<SubagentViewerTab>,
    pub active_tab: usize,
    pub answer_input: TextField,
    pub answering: bool,
    hits: Vec<HitTarget<ViewerHit>>,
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
            hits: Vec::new(),
        }
    }

    pub fn active(&self) -> Option<&SubagentViewerTab> {
        self.tabs.get(self.active_tab)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<SubagentViewerAction> {
        if self.answering {
            if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                self.answering = false;
                self.answer_input.clear();
                return SelectorOutcome::Handled;
            }
            if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                let text = self.answer_input.text().trim().to_string();
                self.answering = false;
                self.answer_input.clear();
                if text.is_empty() {
                    return SelectorOutcome::Handled;
                }
                if let Some(tab) = self.active() {
                    return SelectorOutcome::Action(SubagentViewerAction::Answer {
                        agent_id: tab.agent_id.clone(),
                        text,
                    });
                }
                return SelectorOutcome::Handled;
            }
            self.answer_input.handle_key(key);
            return SelectorOutcome::Handled;
        }

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Action(SubagentViewerAction::Close);
        }
        if key.is_plain_char('a') {
            self.answering = true;
            return SelectorOutcome::Handled;
        }
        if key.is_ctrl('x') {
            if let Some(tab) = self.active() {
                return SelectorOutcome::Action(SubagentViewerAction::Interrupt {
                    agent_id: tab.agent_id.clone(),
                });
            }
            return SelectorOutcome::Handled;
        }
        if key.is_plain_char('r') {
            if let Some(tab) = self.active() {
                return SelectorOutcome::Action(SubagentViewerAction::Inspect {
                    agent_id: tab.agent_id.clone(),
                    after: tab.next_cursor,
                });
            }
            return SelectorOutcome::Handled;
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Tab | KeyCode::Right if !self.tabs.is_empty() => {
                    self.active_tab = (self.active_tab + 1) % self.tabs.len();
                    let tab = &self.tabs[self.active_tab];
                    return SelectorOutcome::Action(SubagentViewerAction::Inspect {
                        agent_id: tab.agent_id.clone(),
                        after: tab.next_cursor,
                    });
                }
                KeyCode::BackTab | KeyCode::Left if !self.tabs.is_empty() => {
                    self.active_tab = if self.active_tab == 0 {
                        self.tabs.len() - 1
                    } else {
                        self.active_tab - 1
                    };
                    let tab = &self.tabs[self.active_tab];
                    return SelectorOutcome::Action(SubagentViewerAction::Inspect {
                        agent_id: tab.agent_id.clone(),
                        after: tab.next_cursor,
                    });
                }
                KeyCode::Up => {
                    if let Some(t) = self.tabs.get_mut(self.active_tab) {
                        t.scroll = t.scroll.saturating_sub(1);
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down => {
                    if let Some(t) = self.tabs.get_mut(self.active_tab) {
                        t.scroll = t.scroll.saturating_add(1).min(t.rows.len());
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageUp => {
                    if let Some(t) = self.tabs.get_mut(self.active_tab) {
                        t.scroll = t.scroll.saturating_sub(8);
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::PageDown => {
                    if let Some(t) = self.tabs.get_mut(self.active_tab) {
                        t.scroll = t.scroll.saturating_add(8).min(t.rows.len());
                    }
                    return SelectorOutcome::Handled;
                }
                _ => {}
            }
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<SubagentViewerAction> {
        match event.kind {
            MouseKind::WheelUp => {
                if let Some(t) = self.tabs.get_mut(self.active_tab) {
                    t.scroll = t.scroll.saturating_sub(3);
                }
                SelectorOutcome::Handled
            }
            MouseKind::WheelDown => {
                if let Some(t) = self.tabs.get_mut(self.active_tab) {
                    t.scroll = t.scroll.saturating_add(3).min(t.rows.len());
                }
                SelectorOutcome::Handled
            }
            MouseKind::Click if event.is_plain_left() => match hit_test(&self.hits, event.x, event.y).copied() {
                Some(ViewerHit::Tab(idx)) if idx < self.tabs.len() => {
                    self.active_tab = idx;
                    let tab = &self.tabs[idx];
                    SelectorOutcome::Action(SubagentViewerAction::Inspect {
                        agent_id: tab.agent_id.clone(),
                        after: tab.next_cursor,
                    })
                }
                Some(ViewerHit::Interrupt) => self.active().map_or(SelectorOutcome::Handled, |t| {
                    SelectorOutcome::Action(SubagentViewerAction::Interrupt {
                        agent_id: t.agent_id.clone(),
                    })
                }),
                Some(ViewerHit::Close) => SelectorOutcome::Action(SubagentViewerAction::Close),
                _ => SelectorOutcome::Ignored,
            },
            _ => SelectorOutcome::Ignored,
        }
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.hits.clear();
        let modal = centered_percent_rect(area, 90, 80);
        let inner = draw_codex_rail_surface(buf, modal, CODEX_ORANGE, CODEX_SURFACE_BG);
        if inner.is_empty() {
            return;
        }
        let bg = CODEX_SURFACE_BG;
        let accent = Style::new().fg(theme.color(ThemeToken::Accent)).bg(bg).bold();
        let warn = Style::new().fg(theme.color(ThemeToken::Warning)).bg(bg).bold();
        let dim = Style::new().fg(theme.color(ThemeToken::Dim)).bg(bg);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        // Tab strip + controls.
        let mut cx = inner.x;
        let top_y = inner.y;
        let ctrl_reserve = 18u16;
        let tab_limit = inner.right().saturating_sub(ctrl_reserve).max(inner.x);
        for (i, tab) in self.tabs.iter().enumerate() {
            let attn = if tab.state == "needs_input" { "? " } else { "" };
            let chip = format!(" {attn}{} ", sanitize_untrusted(&tab.name, SanitizeMode::SingleLine));
            let st = if i == self.active_tab {
                accent.bg(sel_bg)
            } else if tab.state == "needs_input" {
                warn
            } else {
                dim
            };
            let end = buf.write_str(cx, top_y, tab_limit, &chip, st, None);
            if end > cx {
                self.hits.push(HitTarget::new(Rect::new(cx, top_y, end - cx, 1), ViewerHit::Tab(i)));
            }
            cx = end.saturating_add(1);
            if cx >= tab_limit {
                break;
            }
        }
        let int_x = inner.right().saturating_sub(15).max(inner.x);
        let int_end = buf.write_str(int_x, top_y, inner.right(), "[Interrupt]", warn, None);
        if int_end > int_x {
            self.hits.push(HitTarget::new(Rect::new(int_x, top_y, int_end - int_x, 1), ViewerHit::Interrupt));
        }
        let close_x = inner.right().saturating_sub(3).max(inner.x);
        let close_end = buf.write_str(close_x, top_y, inner.right(), "[X]", accent, None);
        if close_end > close_x {
            self.hits.push(HitTarget::new(Rect::new(close_x, top_y, close_end - close_x, 1), ViewerHit::Close));
        }

        if inner.height < 3 {
            return;
        }
        let body_h = inner.height.saturating_sub(2);
        let body_rect = Rect::new(inner.x, inner.y + 1, inner.width, body_h);
        if let Some(tab) = self.tabs.get(self.active_tab) {
            let max_s = tab.rows.len().saturating_sub(usize::from(body_h));
            buf.paint_rows(&tab.rows, body_rect, tab.scroll.min(max_s));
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
                "←/→ tab · a answer · r inspect · Ctrl+X interrupt · Esc close",
                dim,
            );
        }
    }
}

// ===========================================================================
// 4. BackgroundShellWidget (`src/execution/ui/background-shell-widget.ts`)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgShellSession {
    pub id: u32,
    pub command: String,
    pub running: bool,
    pub terminating: bool,
    pub exit_code: Option<i32>,
    pub output_tail: String,
    pub updated_ago_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BgShellAction {
    ToggledFold(bool),
    SelectedSession(u32),
    CloseSession(u32),
}

/// Collapsible bottom background shell tail panel with `alt+w/q/e/r` and click toggle.
#[derive(Debug, Clone)]
pub struct BackgroundShellWidget {
    pub sessions: Vec<BgShellSession>,
    pub active_session_id: Option<u32>,
    pub folded: bool,
    last_area: Rect,
}

impl Default for BackgroundShellWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundShellWidget {
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            active_session_id: None,
            folded: true,
            last_area: Rect::default(),
        }
    }

    pub fn active_session(&self) -> Option<&BgShellSession> {
        if let Some(id) = self.active_session_id
            && let Some(found) = self.sessions.iter().find(|s| s.id == id)
        {
            return Some(found);
        }
        self.sessions.first()
    }

    fn resolve_active_index(&mut self) -> Option<usize> {
        if self.sessions.is_empty() {
            self.active_session_id = None;
            return None;
        }
        if let Some(id) = self.active_session_id
            && let Some(idx) = self.sessions.iter().position(|s| s.id == id)
        {
            return Some(idx);
        }
        self.active_session_id = Some(self.sessions[0].id);
        Some(0)
    }

    /// Handle `alt+w` (toggle fold), `alt+q` (prev), `alt+e` (next), `alt+r` (close).
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<BgShellAction> {
        if self.sessions.is_empty() {
            return None;
        }
        if key.is_alt('w') {
            self.folded = !self.folded;
            return Some(BgShellAction::ToggledFold(self.folded));
        }
        if key.is_alt('q') {
            let idx = self.resolve_active_index()?;
            let prev = if idx == 0 { self.sessions.len() - 1 } else { idx - 1 };
            let id = self.sessions[prev].id;
            self.active_session_id = Some(id);
            return Some(BgShellAction::SelectedSession(id));
        }
        if key.is_alt('e') {
            let idx = self.resolve_active_index()?;
            let next = (idx + 1) % self.sessions.len();
            let id = self.sessions[next].id;
            self.active_session_id = Some(id);
            return Some(BgShellAction::SelectedSession(id));
        }
        if key.is_alt('r') {
            let idx = self.resolve_active_index()?;
            let id = self.sessions[idx].id;
            return Some(BgShellAction::CloseSession(id));
        }
        None
    }

    /// Primary left click inside the panel toggles fold (drags/wheels pass through).
    pub fn handle_mouse(&mut self, event: MouseEvent) -> Option<BgShellAction> {
        if self.sessions.is_empty() {
            return None;
        }
        if event.kind == MouseKind::Click
            && event.is_plain_left()
            && self.last_area.contains(event.x, event.y)
        {
            self.folded = !self.folded;
            return Some(BgShellAction::ToggledFold(self.folded));
        }
        None
    }

    pub fn render_rows(&mut self, width: usize, theme: &Theme) -> Vec<StyledRow> {
        if width == 0 || self.sessions.is_empty() {
            return Vec::new();
        }
        let idx = self.resolve_active_index().unwrap_or(0);
        let active = &self.sessions[idx];
        let accent = Style::new().fg(theme.color(ThemeToken::Accent));
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let muted = Style::new().fg(theme.color(ThemeToken::Muted));
        let warn = Style::new().fg(theme.color(ThemeToken::Warning));
        let ok = Style::new().fg(theme.color(ThemeToken::Success));
        let err = Style::new().fg(theme.color(ThemeToken::Error));

        let (st_text, st_style) = if active.terminating {
            ("terminating".to_string(), warn)
        } else if active.running {
            ("running".to_string(), warn)
        } else if active.exit_code == Some(0) {
            ("exited 0".to_string(), ok)
        } else {
            let code = active.exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
            (format!("failed {code}"), err)
        };

        let mut header_spans = vec![
            StyledSpan::new("╭─ background shell ", accent),
            StyledSpan::new(st_text, st_style),
            StyledSpan::new(" sessions ", dim),
        ];
        for (i, s) in self.sessions.iter().enumerate() {
            if i > 0 {
                header_spans.push(StyledSpan::new(" ", dim));
            }
            let (lbl, sp_s) = if s.id == active.id {
                (format!("[{}]", s.id), accent)
            } else if s.running {
                (s.id.to_string(), warn)
            } else if s.exit_code == Some(0) {
                (s.id.to_string(), ok)
            } else {
                (s.id.to_string(), err)
            };
            header_spans.push(StyledSpan::new(lbl, sp_s));
        }
        let mut rows = vec![decoration_row(header_spans, RowBreakKind::HardNewline)];

        if !self.folded {
            let cmd = sanitize_untrusted(&active.command, SanitizeMode::SingleLine);
            rows.push(decoration_row(
                vec![
                    StyledSpan::new("│ $ ", muted),
                    StyledSpan::new(
                        truncate_to_width(&cmd, width.saturating_sub(4).min(120), "…"),
                        Style::new().fg(theme.color(ThemeToken::Text)),
                    ),
                ],
                RowBreakKind::HardNewline,
            ));

            let clean_tail = sanitize_untrusted(active.output_tail.trim_end(), SanitizeMode::Multiline);
            let tail_lines: Vec<&str> = clean_tail.lines().collect();
            if tail_lines.is_empty() {
                rows.push(decoration_row(
                    vec![
                        StyledSpan::new("│ ", muted),
                        StyledSpan::new("(no output yet)", dim),
                    ],
                    RowBreakKind::HardNewline,
                ));
            } else {
                let start = tail_lines.len().saturating_sub(6);
                for line in &tail_lines[start..] {
                    rows.push(decoration_row(
                        vec![
                            StyledSpan::new("│ ", muted),
                            StyledSpan::new(truncate_to_width(line, width.saturating_sub(2), "…"), dim),
                        ],
                        RowBreakKind::HardNewline,
                    ));
                }
            }
            let age = if active.updated_ago_secs < 60 {
                format!("{}s", active.updated_ago_secs)
            } else if active.updated_ago_secs < 3600 {
                format!("{}m", active.updated_ago_secs / 60)
            } else {
                format!("{}h", active.updated_ago_secs / 3600)
            };
            rows.push(decoration_row(
                vec![
                    StyledSpan::new("│ ", muted),
                    StyledSpan::new(format!("session {} · updated {age} ago", active.id), dim),
                ],
                RowBreakKind::HardNewline,
            ));
        }

        rows.push(decoration_row(
            vec![
                StyledSpan::new("╰─ ", muted),
                StyledSpan::new(
                    truncate_to_width(
                        "alt+q/e select · click / alt+w fold/open · alt+r close",
                        width.saturating_sub(3),
                        "…",
                    ),
                    dim,
                ),
            ],
            RowBreakKind::HardNewline,
        ));
        rows
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> u16 {
        if area.is_empty() || self.sessions.is_empty() {
            self.last_area = Rect::default();
            return 0;
        }
        let rows = self.render_rows(usize::from(area.width), theme);
        let h = (rows.len() as u16).min(area.height);
        buf.paint_rows(&rows[..usize::from(h)], area, 0);
        self.last_area = Rect::new(area.x, area.y, area.width, h);
        h
    }
}

// ===========================================================================
// 5. CondenseFormModal (`/pruner`) & CondenseProgressWidget
// ===========================================================================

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
}

impl CondenseField {
    pub fn current_value(&self) -> Value {
        self.options
            .get(self.selected)
            .map_or(Value::Null, |o| o.value.clone())
    }

    pub fn current_label(&self) -> &str {
        self.options
            .get(self.selected)
            .map_or("—", |o| o.label.as_str())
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
}

impl CondenseFormModal {
    pub fn new(fields: Vec<CondenseField>) -> Self {
        Self { fields, selected: 0, scroll: 0, dirty: false }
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
            },
            CondenseField {
                id: "showPruneStatusLine".to_string(),
                label: "Prune status line".to_string(),
                description: "Show foldable prune status line in footer.".to_string(),
                options: vec![opt(json!(true), "ON"), opt(json!(false), "OFF")],
                selected: 0,
                default_index: 0,
            },
            CondenseField {
                id: "quietOversizedSkips".to_string(),
                label: "Quiet oversized skips".to_string(),
                description: "Suppress non-error skip/deferral notifications.".to_string(),
                options: vec![opt(json!(false), "OFF"), opt(json!(true), "ON")],
                selected: 0,
                default_index: 0,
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
                f.selected = f.default_index.min(f.options.len().saturating_sub(1));
            }
            self.dirty = true;
            return SelectorOutcome::Handled;
        }
        if key.modifiers.is_empty() && !self.fields.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.selected = if self.selected == 0 { self.fields.len() - 1 } else { self.selected - 1 };
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down => {
                    self.selected = (self.selected + 1) % self.fields.len();
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right => {
                    let f = &mut self.fields[self.selected];
                    if !f.options.is_empty() {
                        f.selected = (f.selected + 1) % f.options.len();
                        self.dirty = true;
                    }
                    return SelectorOutcome::Handled;
                }
                KeyCode::Left => {
                    let f = &mut self.fields[self.selected];
                    if !f.options.is_empty() {
                        f.selected = if f.selected == 0 { f.options.len() - 1 } else { f.selected - 1 };
                        self.dirty = true;
                    }
                    return SelectorOutcome::Handled;
                }
                _ => {}
            }
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = centered_rect(area, area.width.min(86), area.height.min(20));
        let badge = if self.dirty { "modified · Ctrl+S save" } else { "Ctrl+S save · Ctrl+R reset" };
        let inner = draw_panel_box(buf, modal, "Context Pruner (/pruner)", Some(badge), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let list_h = usize::from(inner.height.saturating_sub(2).max(1));
        self.scroll = scroll_window(self.fields.len(), self.selected, list_h, self.scroll);
        for dy in 0..list_h {
            let idx = self.scroll + dy;
            let Some(f) = self.fields.get(idx) else {
                break;
            };
            let y = inner.y + dy as u16;
            let is_sel = idx == self.selected;
            let st = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
            if is_sel {
                buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
            }
            let line = format!("{:<24}  <{}>", f.label, f.current_label());
            paint_clipped(buf, inner.x, y, inner.width, &line, st);
        }
        if inner.height >= 2
            && let Some(f) = self.fields.get(self.selected)
        {
            paint_clipped(buf, inner.x, inner.bottom() - 1, inner.width, &f.description, dim);
        }
    }
}

/// Live compact progress widget for active `/pruner` condensing operations.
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
        let accent = Style::new().fg(theme.color(ThemeToken::Accent));
        Some(decoration_row(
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

// ===========================================================================
// 6. McpPanel (Pi built-in `/mcp` native management overlay)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerStatus {
    Connected,
    Connecting,
    Disconnected,
    AuthRequired,
    Error(String),
}

impl McpServerStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Connected => "connected".to_string(),
            Self::Connecting => "connecting".to_string(),
            Self::Disconnected => "disconnected".to_string(),
            Self::AuthRequired => "auth required".to_string(),
            Self::Error(msg) => format!("error: {}", sanitize_untrusted(msg, SanitizeMode::SingleLine)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerItem {
    pub name: String,
    pub transport: String,
    pub status: McpServerStatus,
    pub enabled: bool,
    pub tool_count: usize,
    pub resource_count: usize,
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAction {
    Reconnect { server: String },
    Authenticate { server: String },
    ToggleEnabled { server: String, enabled: bool },
    Refresh,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpHit {
    Row(usize),
    Reconnect,
    Auth,
    Toggle,
    Refresh,
}

/// Pi built-in `/mcp` native management overlay.
#[derive(Debug, Clone)]
pub struct McpPanel {
    pub servers: Vec<McpServerItem>,
    pub selected: usize,
    pub scroll: usize,
    pub show_tools: bool,
    hits: Vec<HitTarget<McpHit>>,
}

impl McpPanel {
    pub fn new(servers: Vec<McpServerItem>) -> Self {
        Self {
            servers,
            selected: 0,
            scroll: 0,
            show_tools: false,
            hits: Vec::new(),
        }
    }

    pub fn selected_server(&self) -> Option<&McpServerItem> {
        self.servers.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<McpAction> {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return SelectorOutcome::Action(McpAction::Close);
        }
        if key.is_ctrl('r') {
            return SelectorOutcome::Action(McpAction::Refresh);
        }
        if key.is_plain_char('r') {
            return self.emit_reconnect();
        }
        if key.is_plain_char('a') {
            return self.emit_auth();
        }
        if key.is_plain_char('t') {
            return self.emit_toggle();
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Up if !self.servers.is_empty() => {
                    self.selected = if self.selected == 0 { self.servers.len() - 1 } else { self.selected - 1 };
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down if !self.servers.is_empty() => {
                    self.selected = (self.selected + 1) % self.servers.len();
                    return SelectorOutcome::Handled;
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    self.show_tools = !self.show_tools;
                    return SelectorOutcome::Handled;
                }
                _ => {}
            }
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<McpAction> {
        if event.kind != MouseKind::Click || !event.is_plain_left() {
            return SelectorOutcome::Ignored;
        }
        match hit_test(&self.hits, event.x, event.y).copied() {
            Some(McpHit::Row(idx)) if idx < self.servers.len() => {
                self.selected = idx;
                SelectorOutcome::Handled
            }
            Some(McpHit::Reconnect) => self.emit_reconnect(),
            Some(McpHit::Auth) => self.emit_auth(),
            Some(McpHit::Toggle) => self.emit_toggle(),
            Some(McpHit::Refresh) => SelectorOutcome::Action(McpAction::Refresh),
            _ => SelectorOutcome::Ignored,
        }
    }

    fn emit_reconnect(&self) -> SelectorOutcome<McpAction> {
        self.selected_server().map_or(SelectorOutcome::Handled, |s| {
            SelectorOutcome::Action(McpAction::Reconnect { server: s.name.clone() })
        })
    }

    fn emit_auth(&self) -> SelectorOutcome<McpAction> {
        self.selected_server().map_or(SelectorOutcome::Handled, |s| {
            SelectorOutcome::Action(McpAction::Authenticate { server: s.name.clone() })
        })
    }

    fn emit_toggle(&mut self) -> SelectorOutcome<McpAction> {
        let Some(s) = self.servers.get_mut(self.selected) else {
            return SelectorOutcome::Handled;
        };
        s.enabled = !s.enabled;
        SelectorOutcome::Action(McpAction::ToggleEnabled {
            server: s.name.clone(),
            enabled: s.enabled,
        })
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.hits.clear();
        let modal = centered_rect(area, area.width.min(92), area.height.min(22));
        let connected = self
            .servers
            .iter()
            .filter(|s| s.status == McpServerStatus::Connected)
            .count();
        let badge = format!("{connected}/{} connected", self.servers.len());
        let inner = draw_panel_box(buf, modal, "MCP Servers (/mcp)", Some(&badge), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = Style::new().fg(theme.color(ThemeToken::Text));
        let dim = Style::new().fg(theme.color(ThemeToken::Dim));
        let accent = Style::new().fg(theme.color(ThemeToken::Accent)).bold();
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let tool_preview_h: u16 = if self.show_tools { 3 } else { 0 };
        let list_h = usize::from(inner.height.saturating_sub(1 + tool_preview_h).max(1));
        self.scroll = scroll_window(self.servers.len(), self.selected, list_h, self.scroll);

        if self.servers.is_empty() {
            paint_clipped(buf, inner.x, inner.y, inner.width, "No MCP servers configured", dim);
        } else {
            for dy in 0..list_h {
                let idx = self.scroll + dy;
                let Some(srv) = self.servers.get(idx) else {
                    break;
                };
                let y = inner.y + dy as u16;
                let is_sel = idx == self.selected;
                let st = if is_sel { text_s.bg(sel_bg).bold() } else { text_s };
                if is_sel {
                    buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', st);
                }
                let state_dot = match srv.status {
                    McpServerStatus::Connected => "●",
                    McpServerStatus::Connecting => "◐",
                    McpServerStatus::AuthRequired => "!",
                    McpServerStatus::Disconnected => "○",
                    McpServerStatus::Error(_) => "✗",
                };
                let en = if srv.enabled { "on" } else { "off" };
                let line = format!(
                    "{state_dot} {:<18} [{}] {:<12} {} tools · {} res · {en}",
                    sanitize_untrusted(&srv.name, SanitizeMode::SingleLine),
                    srv.transport,
                    srv.status.label(),
                    srv.tool_count,
                    srv.resource_count,
                );
                paint_clipped(buf, inner.x, y, inner.width, &line, st);
                self.hits.push(HitTarget::new(Rect::new(inner.x, y, inner.width, 1), McpHit::Row(idx)));
            }
        }

        if self.show_tools
            && inner.height >= 4
            && let Some(srv) = self.selected_server()
        {
            let py = inner.bottom().saturating_sub(1 + tool_preview_h);
            let tools_str = if srv.tools.is_empty() {
                "(no tools advertised)".to_string()
            } else {
                srv.tools.join(", ")
            };
            paint_clipped(buf, inner.x, py, inner.width, &format!("Tools: {tools_str}"), dim);
        }

        // Action bar at bottom.
        let fy = inner.bottom().saturating_sub(1);
        let mut cx = inner.x;
        for (lbl, target) in [
            ("[r Reconnect]", McpHit::Reconnect),
            ("[a Auth]", McpHit::Auth),
            ("[t Toggle]", McpHit::Toggle),
            ("[Ctrl+R Refresh]", McpHit::Refresh),
        ] {
            if cx >= inner.right() {
                break;
            }
            let end = buf.write_str(cx, fy, inner.right(), lbl, accent, None);
            if end > cx {
                self.hits.push(HitTarget::new(Rect::new(cx, fy, end - cx, 1), target));
            }
            cx = end.saturating_add(1);
        }
        let rem = inner.right().saturating_sub(cx);
        if rem > display_width("Esc close") as u16 {
            paint_clipped(buf, cx, fy, rem, "Esc close", dim);
        }
    }
}
