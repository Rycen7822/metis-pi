use metis_tui_render::{CellBuffer, Rect, SanitizeMode, Theme, ThemeToken, sanitize_untrusted};

use crate::input::{InlineEditEvent, KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    CODEX_ORANGE, CODEX_SURFACE_BG, HitTarget, SelectorOutcome, centered_rect,
    draw_codex_rail_surface, handle_scroll_key, handle_wheel_scroll, hit_test, paint_clipped,
    paint_hit_bar, wrap_step,
};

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

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(92), area.height.min(24))
    }

    fn buttons(&self) -> Vec<GoalButton> {
        let mut out = vec![GoalButton::Edit, GoalButton::AddNote, GoalButton::JudgeLog];
        for &c in self.goal.status.controls() {
            out.push(GoalButton::Control(c));
        }
        out.push(GoalButton::Close);
        out
    }

    fn body_line_count(&self) -> usize {
        let mut n = 1;
        if let Some(c) = self.goal.contract.as_deref().filter(|s| !s.trim().is_empty()) {
            n += 2 + c.lines().count();
        }
        if !self.goal.gates.is_empty() {
            n += 2 + self.goal.gates.len();
        }
        if self.goal.last_judge_verdict.is_some() {
            n += 2;
        }
        if self.goal.wait_barrier.is_some() {
            n += 2;
        }
        if !self.goal.notes.is_empty() {
            n += 2 + self.goal.notes.len();
        }
        n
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

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.mode != GoalInputMode::View {
            self.input.insert_str_nonempty(text)
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<GoalAction> {
        if self.mode != GoalInputMode::View {
            match self.input.handle_inline_edit_key(key) {
                InlineEditEvent::Cancelled => self.mode = GoalInputMode::View,
                InlineEditEvent::Submitted(text) => {
                    let mode = self.mode;
                    self.mode = GoalInputMode::View;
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
                InlineEditEvent::Continue => {}
            }
            return SelectorOutcome::Handled;
        }

        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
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
        let max_scroll = self.body_line_count();
        if handle_scroll_key(key, &mut self.scroll, max_scroll, 6) {
            return SelectorOutcome::Handled;
        }
        let buttons = self.buttons();
        self.selected_button = self.selected_button.min(buttons.len().saturating_sub(1));
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Left => {
                    self.selected_button = wrap_step(self.selected_button, buttons.len(), -1);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Right | KeyCode::Tab => {
                    self.selected_button = wrap_step(self.selected_button, buttons.len(), 1);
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
        let max_scroll = self.body_line_count();
        if handle_wheel_scroll(event, &mut self.scroll, max_scroll, 3) {
            return SelectorOutcome::Handled;
        }
        if event.kind == MouseKind::Click
            && event.is_plain_left()
            && let Some(&btn) = hit_test(&self.button_hits, event.x, event.y)
        {
            return self.activate_button(btn);
        }
        SelectorOutcome::Ignored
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
        let modal = self.modal_rect(area);
        let inner = draw_codex_rail_surface(buf, modal, CODEX_ORANGE, CODEX_SURFACE_BG);
        if inner.is_empty() {
            return;
        }
        let bg = CODEX_SURFACE_BG;
        let text_s = theme.fg(ThemeToken::Text).bg(bg);
        let accent = theme.fg(ThemeToken::Accent).bg(bg).bold();
        let dim = theme.fg(ThemeToken::Dim).bg(bg);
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
        self.scroll = self.scroll.min(max_scroll);
        let scroll = self.scroll;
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
                self.selected_button = self.selected_button.min(buttons.len().saturating_sub(1));
                let owned: Vec<(String, metis_tui_render::Style, GoalButton)> = buttons
                    .iter()
                    .enumerate()
                    .map(|(i, btn)| {
                        let lbl = match btn {
                            GoalButton::Edit => "[Edit]".to_string(),
                            GoalButton::AddNote => "[Note]".to_string(),
                            GoalButton::JudgeLog => "[Judge]".to_string(),
                            GoalButton::Control(c) => format!("[{}]", c.label()),
                            GoalButton::Close => "[Close]".to_string(),
                        };
                        let st = if i == self.selected_button { text_s.bg(sel_bg).bold() } else { dim };
                        (lbl, st, *btn)
                    })
                    .collect();
                let items: Vec<(&str, metis_tui_render::Style, GoalButton)> =
                    owned.iter().map(|(l, s, b)| (l.as_str(), *s, *b)).collect();
                paint_hit_bar(buf, inner.x, bottom_y, inner.right(), &items, &mut self.button_hits);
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

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(92), area.height.min(24))
    }

    fn line_count(&self) -> usize {
        self.turns
            .iter()
            .map(|t| 2 + usize::from(t.next_step.is_some()))
            .sum::<usize>()
            .min(MAX_JUDGE_VIEWER_LINES)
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
        if (key.code == KeyCode::Esc && key.modifiers.is_empty())
            || key.is_ctrl('c')
            || key.is_plain_char('q')
        {
            if let Some(op_id) = self.active_op_id.clone() {
                return SelectorOutcome::Action(GoalJudgeAction::CancelOp { op_id });
            }
            return SelectorOutcome::Action(GoalJudgeAction::Close);
        }
        let max_scroll = self.line_count();
        if handle_scroll_key(key, &mut self.scroll, max_scroll, 8) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = self.modal_rect(area);
        let inner = draw_codex_rail_surface(buf, modal, CODEX_ORANGE, CODEX_SURFACE_BG);
        if inner.is_empty() {
            return;
        }
        let bg = CODEX_SURFACE_BG;
        let accent = theme.fg(ThemeToken::Accent).bg(bg).bold();
        let text_s = theme.fg(ThemeToken::Text).bg(bg);
        let hint = if self.active_op_id.is_some() { "Esc cancel judge op" } else { "Esc close" };
        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("{} · {hint}", self.title), accent);
        let lines = self.lines();
        let body_h = usize::from(inner.height.saturating_sub(1));
        let max_scroll = lines.len().saturating_sub(body_h);
        self.scroll = self.scroll.min(max_scroll);
        let scroll = self.scroll;
        for dy in 0..body_h {
            let Some(line) = lines.get(scroll + dy) else {
                break;
            };
            paint_clipped(buf, inner.x, inner.y + 1 + dy as u16, inner.width, line, text_s);
        }
    }
}
