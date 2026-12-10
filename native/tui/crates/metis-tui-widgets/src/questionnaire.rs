//! Native multi-tab `ask_user_question` modal (`QuestionnaireModal`) matching
//! `src/ask-user-question/tool/{types,wait}.ts` and `state/state-reducer.ts`.
//!
//! Features: 1–4 question tabs + Submit tab, single/multi-select, `"Type something."`
//! inline custom input, split Markdown preview pane, per-question + global notes (`n`),
//! hide/reopen without losing draft, 10-minute shared `skip` countdown (timeout ->
//! `timedOut: true`, NEVER approval!), external `$EDITOR` handoff, and terminal BEL flag.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

use metis_tui_render::{
    CellBuffer, MarkdownOptions, Rect, SanitizeMode, StyledRow, Theme, ThemeToken,
    render_markdown, sanitize_untrusted,
};
use metis_tui_visual::VisualMarkdownHooks;
use serde::{Deserialize, Serialize};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind, TextField};
use crate::ui::{
    HitTarget, draw_inline_panel, format_duration_ms, hit_test, paint_clipped,
    paint_selectable_row, wrap_step,
};

pub const MAX_QUESTIONS: usize = 4;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 4;
pub const MAX_HEADER_LENGTH: usize = 16;
pub const MAX_LABEL_LENGTH: usize = 60;
pub const SENTINEL_OTHER: &str = "Type something.";
pub const SENTINEL_NEXT: &str = "Next";
pub const RESERVED_LABELS: [&str; 3] = ["Other", SENTINEL_OTHER, SENTINEL_NEXT];

/// 10-minute shared deadline across the entire questionnaire in `skip` mode (`wait.ts`).
pub const SKIP_TIMEOUT_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionMode {
    #[default]
    Blocking,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionData {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

/// Input parameters matching `QuestionParamsSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionParams {
    pub questions: Vec<QuestionData>,
    #[serde(default)]
    pub mode: QuestionMode,
}

/// Answer interaction kind matching `QuestionAnswer.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnswerKind {
    Option,
    Custom,
    Multi,
}

/// Byte-exact answer envelope matching `QuestionAnswer` in `src/ask-user-question/tool/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswer {
    pub question_index: usize,
    pub question: String,
    pub kind: AnswerKind,
    /// Always serialized (as JSON `null` when `None`) to match `answer: string | null`.
    pub answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Populated ONLY for single-select `kind: "option"` when the option carries a non-empty `preview`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Byte-exact questionnaire completion result matching `QuestionnaireResult` in `types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionnaireResult {
    pub answers: Vec<QuestionAnswer>,
    pub cancelled: bool,
    /// Set to `Some(true)` ONLY when `skip` mode reaches its 10-minute deadline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// Conditional omission contract: omitted unless non-empty trimmed global note exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_note: Option<String>,
    /// Blank question indices on partial submit or timeout; absent on full submit or user decline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Validation errors matching `QuestionnaireError` in `types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionnaireValidationError {
    NoQuestions,
    TooManyQuestions,
    DuplicateQuestion,
    EmptyOptions,
    DuplicateOptionLabel,
    ReservedLabel,
}

impl QuestionnaireValidationError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoQuestions => "no_questions",
            Self::TooManyQuestions => "too_many_questions",
            Self::DuplicateQuestion => "duplicate_question",
            Self::EmptyOptions => "empty_options",
            Self::DuplicateOptionLabel => "duplicate_option_label",
            Self::ReservedLabel => "reserved_label",
        }
    }
}

pub fn validate_question_params(params: &QuestionParams) -> Result<(), QuestionnaireValidationError> {
    if params.questions.is_empty() {
        return Err(QuestionnaireValidationError::NoQuestions);
    }
    if params.questions.len() > MAX_QUESTIONS {
        return Err(QuestionnaireValidationError::TooManyQuestions);
    }
    let mut seen_questions = HashSet::new();
    for q in &params.questions {
        if !seen_questions.insert(q.question.as_str()) {
            return Err(QuestionnaireValidationError::DuplicateQuestion);
        }
        if q.options.len() < MIN_OPTIONS || q.options.len() > MAX_OPTIONS {
            return Err(QuestionnaireValidationError::EmptyOptions);
        }
        let mut seen_labels = HashSet::new();
        for opt in &q.options {
            if RESERVED_LABELS
                .iter()
                .any(|r| r.eq_ignore_ascii_case(opt.label.trim()))
            {
                return Err(QuestionnaireValidationError::ReservedLabel);
            }
            if !seen_labels.insert(opt.label.as_str()) {
                return Err(QuestionnaireValidationError::DuplicateOptionLabel);
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionRowKind {
    Option(usize),
    Other,
    Next,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalEditTarget {
    CustomInput { tab: usize },
    Notes { tab: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionnaireOutcome {
    Ignored,
    Handled,
    CollapsedChanged(bool),
    OpenExternalEditor {
        target: ExternalEditTarget,
        initial_value: String,
    },
    Done(QuestionnaireResult),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModalHit {
    Tab(usize),
    Row(usize),
    SubmitChoice(usize),
    ToggleCollapse,
}

#[derive(Debug, Clone)]
struct QuestionnairePreviewCache {
    width: usize,
    theme: Theme,
    preview_text: String,
    rows: Vec<StyledRow>,
}

#[derive(Debug, Clone)]
pub struct QuestionnaireModal {
    pub request_id: String,
    pub params: QuestionParams,
    pub current_tab: usize,
    pub option_index: usize,
    pub input_mode: bool,
    pub notes_visible: bool,
    pub collapsed: bool,
    pub submit_choice_index: usize,
    pub preview_scroll: usize,
    wants_bell: bool,
    elapsed_ms: u64,
    closed: bool,

    answers: BTreeMap<usize, QuestionAnswer>,
    multi_checked: BTreeSet<usize>,
    custom_drafts_by_tab: BTreeMap<usize, String>,
    question_notes: BTreeMap<usize, String>,
    global_note: Option<String>,

    inline_input: TextField,
    notes_input: TextField,
    hits: Vec<HitTarget<ModalHit>>,
    preview_cache: Option<QuestionnairePreviewCache>,
}

impl QuestionnaireModal {
    pub fn new(request_id: impl Into<String>, params: QuestionParams) -> Self {
        let mut modal = Self {
            request_id: request_id.into(),
            params,
            current_tab: 0,
            option_index: 0,
            input_mode: false,
            notes_visible: false,
            collapsed: false,
            submit_choice_index: 0,
            preview_scroll: 0,
            wants_bell: true,
            elapsed_ms: 0,
            closed: false,
            answers: BTreeMap::new(),
            multi_checked: BTreeSet::new(),
            custom_drafts_by_tab: BTreeMap::new(),
            question_notes: BTreeMap::new(),
            global_note: None,
            inline_input: TextField::multiline(),
            notes_input: TextField::multiline(),
            hits: Vec::new(),
            preview_cache: None,
        };
        modal.sync_tab_buffers(0);
        modal
    }

    pub fn is_multi_question(&self) -> bool {
        self.params.questions.len() > 1
    }

    pub fn total_tabs(&self) -> usize {
        if self.is_multi_question() {
            self.params.questions.len() + 1
        } else {
            self.params.questions.len()
        }
    }

    pub fn is_on_submit_tab(&self) -> bool {
        self.is_multi_question() && self.current_tab == self.params.questions.len()
    }

    pub fn desired_inline_height(&self, max_height: u16) -> u16 {
        if self.collapsed {
            return 1;
        }
        let tab_rows = u16::from(self.is_multi_question());
        let body_rows = if self.is_on_submit_tab() {
            (self.params.questions.len() as u16 + 5).clamp(7, 18)
        } else if let Some(q) = self.params.questions.get(self.current_tab) {
            let opt_rows = q.options.len() as u16 + 1;
            let preview_rows = if q.options.iter().any(|o| o.preview.is_some()) { 6 } else { 0 };
            let note_rows = if self.input_mode || self.notes_visible { 2 } else { 0 };
            (opt_rows + preview_rows + note_rows + 5).clamp(8, 22)
        } else {
            8
        };
        (body_rows + tab_rows + 2).min(max_height.max(1))
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        if self.collapsed {
            Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1)
        } else {
            Rect::new(area.x, area.y, area.width, self.desired_inline_height(area.height))
        }
    }

    /// Consume the one-shot terminal BEL (`\x07`) notification flag.
    pub fn take_bell_flag(&mut self) -> bool {
        std::mem::replace(&mut self.wants_bell, false)
    }

    /// Remaining countdown milliseconds when `mode == Skip`, or `None` in `Blocking` mode.
    pub fn remaining_skip_ms(&self) -> Option<u64> {
        if self.params.mode == QuestionMode::Skip {
            Some(SKIP_TIMEOUT_MS.saturating_sub(self.elapsed_ms))
        } else {
            None
        }
    }

    /// Initialize remaining `skip`-mode countdown from a host-supplied deadline (`<= SKIP_TIMEOUT_MS`).
    pub fn set_remaining_skip_ms(&mut self, remaining_ms: u64) {
        if self.params.mode == QuestionMode::Skip {
            self.elapsed_ms = SKIP_TIMEOUT_MS.saturating_sub(remaining_ms.min(SKIP_TIMEOUT_MS));
        }
    }

    /// Advance the shared 10-minute `skip` timer by `delta`.
    /// On deadline expiry, emits `Done` with `cancelled: true, timed_out: Some(true)` (NEVER approval!).
    pub fn tick(&mut self, delta: Duration) -> QuestionnaireOutcome {
        if self.closed || self.params.mode != QuestionMode::Skip {
            return QuestionnaireOutcome::Ignored;
        }
        self.elapsed_ms = self.elapsed_ms.saturating_add(delta.as_millis() as u64);
        if self.elapsed_ms >= SKIP_TIMEOUT_MS {
            self.closed = true;
            return QuestionnaireOutcome::Done(self.build_result(true, true));
        }
        QuestionnaireOutcome::Handled
    }

    /// Toggle collapsed/hidden state while preserving all drafts, selections, and notes.
    pub fn toggle_collapsed(&mut self) -> QuestionnaireOutcome {
        if self.closed {
            return QuestionnaireOutcome::Ignored;
        }
        if self.input_mode {
            self.custom_drafts_by_tab
                .insert(self.current_tab, self.inline_input.text().to_string());
        }
        if self.notes_visible {
            self.commit_notes_draft();
        }
        self.collapsed = !self.collapsed;
        QuestionnaireOutcome::CollapsedChanged(self.collapsed)
    }

    /// Apply text returned from external `$EDITOR` handoff (`None` retains existing draft).
    pub fn apply_external_editor_result(&mut self, target: ExternalEditTarget, edited: Option<String>) {
        let Some(value) = edited else {
            return;
        };
        match target {
            ExternalEditTarget::CustomInput { tab } => {
                self.custom_drafts_by_tab.insert(tab, value.clone());
                if self.current_tab == tab {
                    self.inline_input.set_text(value);
                }
            }
            ExternalEditTarget::Notes { tab } => {
                let trimmed = self.set_tab_note(tab, &value);
                if self.current_tab == tab {
                    self.notes_input.set_text(trimmed);
                }
            }
        }
    }

    pub fn rows_for_tab(&self, tab: usize) -> Vec<QuestionRowKind> {
        let Some(q) = self.params.questions.get(tab) else {
            return Vec::new();
        };
        let mut rows: Vec<QuestionRowKind> = (0..q.options.len()).map(QuestionRowKind::Option).collect();
        rows.push(QuestionRowKind::Other);
        if q.multi_select {
            rows.push(QuestionRowKind::Next);
        }
        rows
    }

    /// True if the active single-select question has at least one option carrying a `preview`.
    pub fn active_tab_has_preview(&self) -> bool {
        let Some(q) = self.params.questions.get(self.current_tab) else {
            return false;
        };
        !q.multi_select
            && q.options
                .iter()
                .any(|o| o.preview.as_deref().is_some_and(|p| !p.is_empty()))
    }

    /// Preview markdown for the currently focused option (single-select only).
    pub fn focused_preview(&self) -> Option<&str> {
        let q = self.params.questions.get(self.current_tab)?;
        if q.multi_select || self.input_mode {
            return None;
        }
        q.options
            .get(self.option_index)?
            .preview
            .as_deref()
            .filter(|p| !p.is_empty())
    }

    pub fn handle_paste(&mut self, text: &str) -> QuestionnaireOutcome {
        if self.closed || self.collapsed {
            return QuestionnaireOutcome::Ignored;
        }
        if self.notes_visible {
            if self.notes_input.insert_str_nonempty(text) {
                return QuestionnaireOutcome::Handled;
            }
            return QuestionnaireOutcome::Ignored;
        }
        if !self.is_on_submit_tab() && self.input_mode {
            if self.inline_input.insert_str_nonempty(text) {
                self.custom_drafts_by_tab
                    .insert(self.current_tab, self.inline_input.text().to_string());
                return QuestionnaireOutcome::Handled;
            }
            return QuestionnaireOutcome::Ignored;
        }
        let mut any = false;
        for (byte_idx, ch) in text.char_indices() {
            if ch.is_control() {
                continue;
            }
            let out = self.handle_key(KeyEvent::char(ch));
            match out {
                QuestionnaireOutcome::Done(_)
                | QuestionnaireOutcome::OpenExternalEditor { .. }
                | QuestionnaireOutcome::CollapsedChanged(_) => return out,
                QuestionnaireOutcome::Handled => any = true,
                QuestionnaireOutcome::Ignored => {}
            }
            let rest = &text[byte_idx + ch.len_utf8()..];
            if rest.is_empty() {
                break;
            }
            if self.notes_visible {
                let _ = self.notes_input.insert_str_nonempty(rest);
                return QuestionnaireOutcome::Handled;
            }
            if !self.is_on_submit_tab() && self.input_mode {
                if self.inline_input.insert_str_nonempty(rest) {
                    self.custom_drafts_by_tab
                        .insert(self.current_tab, self.inline_input.text().to_string());
                }
                return QuestionnaireOutcome::Handled;
            }
        }
        if any {
            QuestionnaireOutcome::Handled
        } else {
            QuestionnaireOutcome::Ignored
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> QuestionnaireOutcome {
        if self.closed {
            return QuestionnaireOutcome::Ignored;
        }
        if key.is_ctrl(']') {
            return self.toggle_collapsed();
        }
        if self.collapsed {
            if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                self.closed = true;
                return QuestionnaireOutcome::Done(self.build_result(true, false));
            }
            return QuestionnaireOutcome::Ignored;
        }

        if self.notes_visible {
            if key.is_ctrl('g') {
                return QuestionnaireOutcome::OpenExternalEditor {
                    target: ExternalEditTarget::Notes { tab: self.current_tab },
                    initial_value: self.notes_input.text().to_string(),
                };
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter) && key.modifiers.is_empty() {
                self.commit_notes_draft();
                self.notes_visible = false;
                return QuestionnaireOutcome::Handled;
            }
            self.notes_input.handle_key(key);
            return QuestionnaireOutcome::Handled;
        }

        if self.is_on_submit_tab() {
            return self.handle_submit_tab_key(key);
        }

        if self.input_mode {
            if key.is_ctrl('g') {
                return QuestionnaireOutcome::OpenExternalEditor {
                    target: ExternalEditTarget::CustomInput { tab: self.current_tab },
                    initial_value: self.inline_input.text().to_string(),
                };
            }
            if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                self.closed = true;
                return QuestionnaireOutcome::Done(self.build_result(true, false));
            }
            if key.code == KeyCode::PageUp && key.modifiers.is_empty() {
            self.preview_scroll = self.preview_scroll.saturating_sub(4);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::PageDown && key.modifiers.is_empty() {
            self.preview_scroll = self.preview_scroll.saturating_add(4);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::Up && key.modifiers.is_empty() {
                self.navigate_row(-1);
                return QuestionnaireOutcome::Handled;
            }
            if key.code == KeyCode::Down && key.modifiers.is_empty() {
                self.navigate_row(1);
                return QuestionnaireOutcome::Handled;
            }
            if key.code == KeyCode::Tab && key.modifiers.is_empty() && self.total_tabs() > 1 {
                self.save_inline_draft_and_persist();
                self.switch_tab(wrap_step(self.current_tab, self.total_tabs(), 1));
                return QuestionnaireOutcome::Handled;
            }
            if key.code == KeyCode::BackTab && self.total_tabs() > 1 {
                self.save_inline_draft_and_persist();
                self.switch_tab(wrap_step(self.current_tab, self.total_tabs(), -1));
                return QuestionnaireOutcome::Handled;
            }
            if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                return self.confirm_current_tab();
            }
            if self.inline_input.handle_key(key) {
                self.custom_drafts_by_tab
                    .insert(self.current_tab, self.inline_input.text().to_string());
                return QuestionnaireOutcome::Handled;
            }
            return QuestionnaireOutcome::Ignored;
        }

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.closed = true;
            return QuestionnaireOutcome::Done(self.build_result(true, false));
        }
        if key.is_plain_char('n') {
            self.open_notes_editor();
            return QuestionnaireOutcome::Handled;
        }
        if ((key.code == KeyCode::Tab || key.code == KeyCode::Right) && key.modifiers.is_empty())
            && self.total_tabs() > 1
        {
            self.switch_tab(wrap_step(self.current_tab, self.total_tabs(), 1));
            return QuestionnaireOutcome::Handled;
        }
        if (key.code == KeyCode::BackTab || (key.code == KeyCode::Left && key.modifiers.is_empty()))
            && self.total_tabs() > 1
        {
            self.switch_tab(wrap_step(self.current_tab, self.total_tabs(), -1));
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::PageUp && key.modifiers.is_empty() {
            self.preview_scroll = self.preview_scroll.saturating_sub(4);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::PageDown && key.modifiers.is_empty() {
            self.preview_scroll = self.preview_scroll.saturating_add(4);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::Up && key.modifiers.is_empty() {
            self.navigate_row(-1);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::Down && key.modifiers.is_empty() {
            self.navigate_row(1);
            return QuestionnaireOutcome::Handled;
        }
        if key.is_plain_char(' ') {
            return self.handle_space_toggle();
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            let rows = self.rows_for_tab(self.current_tab);
            let is_multi_select = self.params.questions.get(self.current_tab).is_some_and(|q| q.multi_select);
            if is_multi_select
                && matches!(rows.get(self.option_index), Some(QuestionRowKind::Option(_)))
            {
                return self.handle_space_toggle();
            }
            return self.confirm_current_tab();
        }
        QuestionnaireOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> QuestionnaireOutcome {
        if self.closed {
            return QuestionnaireOutcome::Ignored;
        }
        if event.kind == MouseKind::WheelUp {
            self.preview_scroll = self.preview_scroll.saturating_sub(2);
            return QuestionnaireOutcome::Handled;
        }
        if event.kind == MouseKind::WheelDown {
            self.preview_scroll = self.preview_scroll.saturating_add(2);
            return QuestionnaireOutcome::Handled;
        }
        if event.kind != MouseKind::Click || !event.is_plain_left() {
            return QuestionnaireOutcome::Ignored;
        }
        let Some(hit) = hit_test(&self.hits, event.x, event.y).copied() else {
            return QuestionnaireOutcome::Ignored;
        };
        let close_notes = |q: &mut Self| {
            if q.notes_visible {
                q.commit_notes_draft();
                q.notes_visible = false;
            }
        };
        match hit {
            ModalHit::ToggleCollapse => self.toggle_collapsed(),
            ModalHit::Tab(t) => {
                close_notes(self);
                self.save_inline_draft_and_persist();
                self.switch_tab(t);
                QuestionnaireOutcome::Handled
            }
            ModalHit::Row(idx) => {
                close_notes(self);
                let rows = self.rows_for_tab(self.current_tab);
                if idx < rows.len() {
                    self.option_index = idx;
                    self.input_mode = matches!(rows[idx], QuestionRowKind::Other);
                    if self.input_mode {
                        let draft = self.custom_draft_for(self.current_tab);
                        self.inline_input.set_text(draft);
                        return QuestionnaireOutcome::Handled;
                    }
                    let is_multi = self.params.questions.get(self.current_tab).is_some_and(|q| q.multi_select);
                    if is_multi && matches!(rows[idx], QuestionRowKind::Option(_)) {
                        return self.handle_space_toggle();
                    }
                    return self.confirm_current_tab();
                }
                QuestionnaireOutcome::Handled
            }
            ModalHit::SubmitChoice(choice) => {
                close_notes(self);
                self.submit_choice_index = choice;
                self.closed = true;
                QuestionnaireOutcome::Done(self.build_result(choice != 0, false))
            }
        }
    }

    fn handle_submit_tab_key(&mut self, key: KeyEvent) -> QuestionnaireOutcome {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.closed = true;
            return QuestionnaireOutcome::Done(self.build_result(true, false));
        }
        if key.is_plain_char('n') {
            self.open_notes_editor();
            return QuestionnaireOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::Right) && key.modifiers.is_empty() {
            self.switch_tab(0);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::BackTab || (key.code == KeyCode::Left && key.modifiers.is_empty()) {
            self.switch_tab(self.params.questions.len().saturating_sub(1));
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::PageUp && key.modifiers.is_empty() {
            self.preview_scroll = self.preview_scroll.saturating_sub(4);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::PageDown && key.modifiers.is_empty() {
            self.preview_scroll = self.preview_scroll.saturating_add(4);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::Up && key.modifiers.is_empty() {
            self.submit_choice_index = self.submit_choice_index.saturating_sub(1);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::Down && key.modifiers.is_empty() {
            self.submit_choice_index = (self.submit_choice_index + 1).min(1);
            return QuestionnaireOutcome::Handled;
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            self.closed = true;
            return QuestionnaireOutcome::Done(self.build_result(self.submit_choice_index != 0, false));
        }
        QuestionnaireOutcome::Ignored
    }

    fn navigate_row(&mut self, delta: isize) {
        let rows = self.rows_for_tab(self.current_tab);
        if rows.is_empty() {
            return;
        }
        let was_input = self.input_mode;
        if was_input {
            self.custom_drafts_by_tab
                .insert(self.current_tab, self.inline_input.text().to_string());
        }
        let next = wrap_step(self.option_index, rows.len(), delta);
        self.option_index = next;
        self.preview_scroll = 0;
        self.input_mode = matches!(rows.get(next), Some(QuestionRowKind::Other));
        if was_input && !self.input_mode {
            self.persist_multi_select_if_applicable();
        }
        if self.input_mode {
            let draft = self.custom_draft_for(self.current_tab);
            self.inline_input.set_text(draft);
        }
    }

    fn handle_space_toggle(&mut self) -> QuestionnaireOutcome {
        let Some(q) = self.params.questions.get(self.current_tab) else {
            return QuestionnaireOutcome::Ignored;
        };
        if !q.multi_select {
            return QuestionnaireOutcome::Ignored;
        }
        let rows = self.rows_for_tab(self.current_tab);
        if let Some(QuestionRowKind::Option(opt_idx)) = rows.get(self.option_index).copied() {
            if !self.multi_checked.remove(&opt_idx) {
                self.multi_checked.insert(opt_idx);
            }
            self.persist_multi_select_if_applicable();
            return QuestionnaireOutcome::Handled;
        }
        QuestionnaireOutcome::Ignored
    }

    fn confirm_current_tab(&mut self) -> QuestionnaireOutcome {
        let tab = self.current_tab;
        let Some(q) = self.params.questions.get(tab).cloned() else {
            return QuestionnaireOutcome::Ignored;
        };
        let notes = self.question_notes.get(&tab).cloned();
        let answer = if q.multi_select {
            let custom_val = self.custom_draft_for(tab);
            let selected = self.selected_labels_for(&q);
            QuestionAnswer {
                question_index: tab,
                question: q.question,
                kind: AnswerKind::Multi,
                answer: if custom_val.trim().is_empty() { None } else { Some(custom_val) },
                selected: Some(selected),
                notes,
                preview: None,
            }
        } else if self.input_mode {
            let val = self.inline_input.text().to_string();
            QuestionAnswer {
                question_index: tab,
                question: q.question,
                kind: AnswerKind::Custom,
                answer: if val.is_empty() { None } else { Some(val) },
                selected: None,
                notes,
                preview: None,
            }
        } else {
            let rows = self.rows_for_tab(tab);
            let Some(QuestionRowKind::Option(opt_idx)) = rows.get(self.option_index).copied() else {
                return QuestionnaireOutcome::Handled;
            };
            let Some(opt) = q.options.get(opt_idx) else {
                return QuestionnaireOutcome::Handled;
            };
            QuestionAnswer {
                question_index: tab,
                question: q.question,
                kind: AnswerKind::Option,
                answer: Some(opt.label.clone()),
                selected: None,
                notes,
                preview: opt.preview.as_ref().filter(|p| !p.is_empty()).cloned(),
            }
        };

        let clear_draft = answer.kind != AnswerKind::Option;
        self.answers.insert(tab, answer);
        if clear_draft {
            self.custom_drafts_by_tab.remove(&tab);
        }

        if self.is_multi_question() {
            self.switch_tab(tab + 1);
            QuestionnaireOutcome::Handled
        } else {
            self.closed = true;
            QuestionnaireOutcome::Done(self.build_result(false, false))
        }
    }

    fn selected_labels_for(&self, q: &QuestionData) -> Vec<String> {
        q.options
            .iter()
            .enumerate()
            .filter(|(i, _)| self.multi_checked.contains(i))
            .map(|(_, o)| o.label.clone())
            .collect()
    }

    fn persist_multi_select_if_applicable(&mut self) {
        let tab = self.current_tab;
        let Some(q) = self.params.questions.get(tab).cloned() else {
            return;
        };
        if !q.multi_select {
            return;
        }
        let custom_val = self.custom_draft_for(tab);
        let selected = self.selected_labels_for(&q);
        let answer_text = if custom_val.trim().is_empty() {
            None
        } else {
            Some(custom_val)
        };
        if selected.is_empty() && answer_text.is_none() {
            self.answers.remove(&tab);
        } else {
            self.answers.insert(
                tab,
                QuestionAnswer {
                    question_index: tab,
                    question: q.question,
                    kind: AnswerKind::Multi,
                    answer: answer_text,
                    selected: Some(selected),
                    notes: self.question_notes.get(&tab).cloned(),
                    preview: None,
                },
            );
        }
    }

    fn save_inline_draft_and_persist(&mut self) {
        if self.input_mode {
            self.custom_drafts_by_tab
                .insert(self.current_tab, self.inline_input.text().to_string());
            self.persist_multi_select_if_applicable();
        }
    }

    fn switch_tab(&mut self, next_tab: usize) {
        self.current_tab = next_tab.min(self.total_tabs().saturating_sub(1));
        self.option_index = 0;
        self.input_mode = false;
        self.notes_visible = false;
        self.submit_choice_index = 0;
        self.preview_scroll = 0;
        self.sync_tab_buffers(self.current_tab);
    }

    fn sync_tab_buffers(&mut self, tab: usize) {
        self.multi_checked.clear();
        if let Some(q) = self.params.questions.get(tab)
            && q.multi_select
            && let Some(saved) = self.answers.get(&tab)
            && let Some(labels) = &saved.selected
        {
            for (idx, opt) in q.options.iter().enumerate() {
                if labels.iter().any(|l| l == &opt.label) {
                    self.multi_checked.insert(idx);
                }
            }
        }
        let draft = self.custom_draft_for(tab);
        self.inline_input.set_text(draft);
        let note = self.current_tab_note(tab);
        self.notes_input.set_text(note);
    }

    fn custom_draft_for(&self, tab: usize) -> String {
        if let Some(draft) = self.custom_drafts_by_tab.get(&tab) {
            return draft.clone();
        }
        match self.answers.get(&tab) {
            Some(a) if a.kind != AnswerKind::Option => a.answer.clone().unwrap_or_default(),
            _ => String::new(),
        }
    }

    fn current_tab_note(&self, tab: usize) -> String {
        if tab == self.params.questions.len() {
            return self.global_note.clone().unwrap_or_default();
        }
        self.question_notes
            .get(&tab)
            .cloned()
            .or_else(|| self.answers.get(&tab).and_then(|a| a.notes.clone()))
            .unwrap_or_default()
    }

    fn set_tab_note(&mut self, tab: usize, value: &str) -> String {
        let trimmed = value.trim().to_string();
        if tab == self.params.questions.len() {
            self.global_note = (!trimmed.is_empty()).then(|| trimmed.clone());
            return trimmed;
        }
        if trimmed.is_empty() {
            self.question_notes.remove(&tab);
            if let Some(ans) = self.answers.get_mut(&tab) {
                ans.notes = None;
            }
        } else {
            self.question_notes.insert(tab, trimmed.clone());
            if let Some(ans) = self.answers.get_mut(&tab) {
                ans.notes = Some(trimmed.clone());
            }
        }
        trimmed
    }

    fn open_notes_editor(&mut self) {
        let note = self.current_tab_note(self.current_tab);
        self.notes_input.set_text(note);
        self.notes_visible = true;
    }

    fn commit_notes_draft(&mut self) {
        let text = self.notes_input.text().to_string();
        self.set_tab_note(self.current_tab, &text);
    }

    fn build_result(&self, cancelled: bool, timed_out: bool) -> QuestionnaireResult {
        let mut ordered = Vec::new();
        let mut missing = Vec::new();
        for idx in 0..self.params.questions.len() {
            if let Some(ans) = self.answers.get(&idx) {
                ordered.push(ans.clone());
            } else {
                missing.push(idx);
            }
        }
        let global_note = self.global_note.as_ref().filter(|s| !s.trim().is_empty()).cloned();

        let unanswered = if (!cancelled || timed_out) && !missing.is_empty() {
            Some(missing)
        } else {
            None
        };

        QuestionnaireResult {
            answers: ordered,
            cancelled,
            timed_out: timed_out.then_some(true),
            global_note,
            unanswered,
            error: None,
        }
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        self.hits.clear();
        if area.is_empty() {
            return;
        }
        let dim = theme.fg(ThemeToken::Dim);
        let text_s = theme.fg(ThemeToken::Text);
        let accent = theme.fg(ThemeToken::Accent).bold();
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        if self.collapsed {
            let bar = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
            let bg = theme.color(ThemeToken::CustomMessageBg);
            buf.fill_rect(bar, ' ', dim.bg(bg));
            let countdown = self
                .remaining_skip_ms()
                .map(|ms| format!(" · {} left", format_duration_ms(ms)))
                .unwrap_or_default();
            let line = format!(
                " ▸ Question hidden ({}/{} answered{countdown}) — Ctrl+] or click to reopen ",
                self.answers.len(),
                self.params.questions.len(),
            );
            paint_clipped(buf, bar.x, bar.y, bar.width, &line, dim.bg(bg));
            self.hits.push(HitTarget::new(bar, ModalHit::ToggleCollapse));
            return;
        }

        let right_badge = self.remaining_skip_ms().map_or_else(
            || "Ctrl+] hide · Esc cancel".to_string(),
            |ms| format!("{} left · Ctrl+] hide", format_duration_ms(ms)),
        );
        let inner = draw_inline_panel(buf, area, "Question", Some(&right_badge), ThemeToken::BorderAccent, theme);
        if inner.is_empty() {
            return;
        }

        let mut cur_y = inner.y;

        if self.is_multi_question() && cur_y < inner.bottom() {
            let mut cx = inner.x;
            for idx in 0..self.total_tabs() {
                let is_submit = idx == self.params.questions.len();
                let chip = if is_submit {
                    " Submit ".to_string()
                } else {
                    let q = &self.params.questions[idx];
                    let mark = if self.answers.contains_key(&idx) { "✓ " } else { "" };
                    format!(" {mark}{} ", sanitize_untrusted(&q.header, SanitizeMode::SingleLine))
                };
                let st = if idx == self.current_tab { accent.bg(sel_bg) } else { dim };
                let end = buf.write_str(cx, cur_y, inner.right(), &chip, st, None);
                if end > cx {
                    self.hits.push(HitTarget::new(Rect::new(cx, cur_y, end - cx, 1), ModalHit::Tab(idx)));
                }
                cx = end.saturating_add(1);
                if cx >= inner.right() {
                    break;
                }
            }
            cur_y = cur_y.saturating_add(1);
        }

        if cur_y >= inner.bottom() {
            return;
        }

        if self.is_on_submit_tab() {
            self.render_submit_tab(buf, Rect::new(inner.x, cur_y, inner.width, inner.bottom() - cur_y), theme);
            return;
        }

        let Some(q) = self.params.questions.get(self.current_tab).cloned() else {
            return;
        };

        let q_title = sanitize_untrusted(&q.question, SanitizeMode::SingleLine);
        paint_clipped(buf, inner.x, cur_y, inner.width, &q_title, text_s.bold());
        cur_y = cur_y.saturating_add(1);
        if cur_y >= inner.bottom() {
            return;
        }

        let footer_rows: u16 = if self.notes_visible { 2 } else { 1 };
        let body_h = inner.bottom().saturating_sub(cur_y).saturating_sub(footer_rows).max(1);
        let body_rect = Rect::new(inner.x, cur_y, inner.width, body_h);

        let use_split_preview = self.active_tab_has_preview() && !self.input_mode && body_rect.width >= 52;
        let (options_rect, preview_rect) = if use_split_preview {
            let left_w = (body_rect.width * 45 / 100).max(20);
            let right_w = body_rect.width.saturating_sub(left_w + 1);
            (
                Rect::new(body_rect.x, body_rect.y, left_w, body_rect.height),
                Some(Rect::new(body_rect.x + left_w + 1, body_rect.y, right_w, body_rect.height)),
            )
        } else if self.active_tab_has_preview() && !self.input_mode && body_rect.height >= 7 {
            let top_h = (body_rect.height / 2).max(3);
            let bot_h = body_rect.height.saturating_sub(top_h + 1);
            (
                Rect::new(body_rect.x, body_rect.y, body_rect.width, top_h),
                Some(Rect::new(body_rect.x, body_rect.y + top_h + 1, body_rect.width, bot_h)),
            )
        } else {
            (body_rect, None)
        };

        let rows = self.rows_for_tab(self.current_tab);
        let mut oy = options_rect.y;
        for (row_idx, row_kind) in rows.iter().enumerate() {
            if oy >= options_rect.bottom() {
                break;
            }
            let is_sel = row_idx == self.option_index;
            let cursor = if is_sel { "› " } else { "  " };
            let line = match *row_kind {
                QuestionRowKind::Option(opt_i) => {
                    let opt = &q.options[opt_i];
                    let check = if q.multi_select {
                        if self.multi_checked.contains(&opt_i) { "[x] " } else { "[ ] " }
                    } else {
                        ""
                    };
                    format!("{cursor}{check}{}", sanitize_untrusted(&opt.label, SanitizeMode::SingleLine))
                }
                QuestionRowKind::Other => {
                    if self.input_mode {
                        format!("{cursor}{SENTINEL_OTHER} > {}", self.inline_input.display_text())
                    } else {
                        let draft = self.custom_draft_for(self.current_tab);
                        if draft.is_empty() {
                            format!("{cursor}{SENTINEL_OTHER}")
                        } else {
                            format!("{cursor}{SENTINEL_OTHER} ({draft})")
                        }
                    }
                }
                QuestionRowKind::Next => format!("{cursor}[ {SENTINEL_NEXT} ]"),
            };
            let row_rect = Rect::new(options_rect.x, oy, options_rect.width, 1);
            paint_selectable_row(buf, row_rect, &line, is_sel, text_s, sel_bg);
            self.hits.push(HitTarget::new(row_rect, ModalHit::Row(row_idx)));
            oy += 1;

            if is_sel
                && let QuestionRowKind::Option(opt_i) = *row_kind
                && oy < options_rect.bottom()
            {
                let desc = sanitize_untrusted(&q.options[opt_i].description, SanitizeMode::SingleLine);
                if !desc.is_empty() {
                    paint_clipped(buf, options_rect.x + 2, oy, options_rect.width.saturating_sub(2), &desc, dim);
                    oy += 1;
                }
            }
        }

        if let Some(prect) = preview_rect
            && !prect.is_empty()
        {
            if use_split_preview {
                let border_s = theme.fg(ThemeToken::BorderMuted);
                for y in prect.y..prect.bottom() {
                    buf.set_cell(prect.x.saturating_sub(1), y, "│", 1, border_s, 0);
                }
            }
            if let Some(md) = self.focused_preview().map(str::to_owned) {
                let width = usize::from(prect.width).max(1);
                let cache_hit = self.preview_cache.as_ref().is_some_and(|c| {
                    c.width == width && c.preview_text == md && &c.theme == theme
                });
                if !cache_hit {
                    let hooks = VisualMarkdownHooks::enabled();
                    let rendered = render_markdown(
                        &md,
                        width,
                        theme,
                        &MarkdownOptions::default(),
                        &hooks,
                    );
                    self.preview_cache = Some(QuestionnairePreviewCache {
                        width,
                        theme: theme.clone(),
                        preview_text: md,
                        rows: rendered,
                    });
                }
                let rendered = self.preview_cache.as_ref().map_or(&[][..], |c| c.rows.as_slice());
                let max_scroll = rendered.len().saturating_sub(usize::from(prect.height));
                self.preview_scroll = self.preview_scroll.min(max_scroll);
                let scroll = self.preview_scroll;
                buf.paint_rows(rendered, prect, scroll);
            } else {
                paint_clipped(buf, prect.x, prect.y, prect.width, "No preview available", dim);
            }
        }

        let fy = inner.bottom().saturating_sub(footer_rows);
        if self.notes_visible {
            let nline = format!("Note: {} (Enter/Esc save · Ctrl+G $EDITOR)", self.notes_input.display_text());
            paint_clipped(buf, inner.x, fy, inner.width, &nline, accent);
        } else {
            let has_note = self.question_notes.contains_key(&self.current_tab);
            let note_hint = if has_note { "n edit note" } else { "n add note" };
            let mode_hint = if self.input_mode {
                "Enter confirm · Ctrl+G $EDITOR · Esc cancel"
            } else if q.multi_select {
                "Space toggle · Enter next"
            } else {
                "Enter select"
            };
            let footer_text = format!("{mode_hint} · {note_hint} · Tab switch");
            paint_clipped(buf, inner.x, fy, inner.width, &footer_text, dim);
        }
    }

    fn render_submit_tab(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        if area.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let accent = theme.fg(ThemeToken::Accent).bold();
        let warn = theme.fg(ThemeToken::Warning);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let mut y = area.y;
        paint_clipped(buf, area.x, y, area.width, "Review & Submit Answers", accent);
        y += 1;

        let mut review_rows: Vec<(String, metis_tui_render::Style)> = Vec::new();
        for (idx, q) in self.params.questions.iter().enumerate() {
            let summary = match self.answers.get(&idx) {
                Some(ans) => {
                    let val = match ans.kind {
                        AnswerKind::Multi => {
                            let mut parts = ans.selected.clone().unwrap_or_default();
                            if let Some(custom) = &ans.answer {
                                parts.push(format!("\"{custom}\""));
                            }
                            if parts.is_empty() { "(none)".to_string() } else { parts.join(", ") }
                        }
                        AnswerKind::Option | AnswerKind::Custom => {
                            ans.answer.clone().unwrap_or_else(|| "(blank)".to_string())
                        }
                    };
                    format!("✓ {}: {val}", q.header)
                }
                None => format!("○ {}: (unanswered)", q.header),
            };
            let st = if self.answers.contains_key(&idx) { text_s } else { warn };
            review_rows.push((summary, st));
            if let Some(qnote) = self.question_notes.get(&idx)
                && !qnote.trim().is_empty()
            {
                review_rows.push((
                    format!("  Note: {}", sanitize_untrusted(qnote, SanitizeMode::SingleLine)),
                    dim,
                ));
            }
        }
        if let Some(gnote) = self.global_note.as_deref()
            && !gnote.trim().is_empty()
        {
            review_rows.push((
                format!("Global note: {}", sanitize_untrusted(gnote, SanitizeMode::SingleLine)),
                dim,
            ));
        }

        let review_budget = usize::from(area.bottom().saturating_sub(y).saturating_sub(3));
        let max_scroll = review_rows.len().saturating_sub(review_budget);
        self.preview_scroll = self.preview_scroll.min(max_scroll);
        for (line, st) in review_rows.iter().skip(self.preview_scroll).take(review_budget) {
            paint_clipped(buf, area.x, y, area.width, line, *st);
            y += 1;
        }

        let choices = ["Submit answers", "Cancel"];
        for (ci, label) in choices.iter().enumerate() {
            if y >= area.bottom().saturating_sub(1) {
                break;
            }
            let is_sel = ci == self.submit_choice_index;
            let prefix = if is_sel { "› " } else { "  " };
            let row_rect = Rect::new(area.x, y, area.width, 1);
            paint_selectable_row(buf, row_rect, &format!("{prefix}{label}"), is_sel, text_s, sel_bg);
            self.hits.push(HitTarget::new(row_rect, ModalHit::SubmitChoice(ci)));
            y += 1;
        }

        let fy = area.bottom().saturating_sub(1);
        if self.notes_visible {
            paint_clipped(
                buf,
                area.x,
                fy,
                area.width,
                &format!("Global note: {} (Enter save)", self.notes_input.display_text()),
                accent,
            );
        } else {
            paint_clipped(buf, area.x, fy, area.width, "Enter confirm · n global note · Esc cancel", dim);
        }
    }
}
