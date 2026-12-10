//! Enforces fail-closed semantics on security/trust/permission decisions and masks secret inputs
//! from display, debug logs, and composer history.

use std::collections::{HashMap, VecDeque};
use std::fmt;

use metis_tui_protocol::{
    BlockedKind, BootDecisionKind, BootDecisionPayload, BootReplyPayload, DecisionField,
    DecisionKind, DecisionOpenPayload, DecisionReplyPayload, NativeViewKind, ViewOpenPayload,
    ViewStatePatchPayload,
};
use metis_tui_render::Theme;
use metis_tui_widgets::{
    AuthLoginModal, HotkeysModal, LogoutSelector, ModelSelector, QuestionnaireModal, ResumeScope,
    ResumeSelector, ResumeSessionItem, ScopedModelsSelector, SearchOverlay, SessionStatsModal,
    SettingsSelector, ThinkingSelector, TreeSelector, wrap_step,
};
use serde_json::{Map, Value};

use crate::panels::MetisOverlayEntry;

/// Strict UI focus hierarchy (higher variants always preempt lower variants).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FocusTarget {
    Composer,
    Autocomplete,
    SearchOverlay,
    OverlayView,
    SelectorModal,
    DecisionModal,
    LoginModal,
    BootModal,
}

#[derive(Debug, Clone)]
pub enum ActiveSelector {
    Model(ModelSelector),
    Thinking(ThinkingSelector),
    ScopedModels(ScopedModelsSelector),
    Tree(TreeSelector),
    Resume(ResumeSelector),
    Settings(SettingsSelector),
    AuthLogin(AuthLoginModal),
    Logout(LogoutSelector),
    Hotkeys(HotkeysModal),
    SessionStats(SessionStatsModal),
    Trust {
        cwd: String,
        current_trusted: bool,
        selected: usize,
    },
    Changelog {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
}

/// Startup pre-session `boot.decision` modal bound to `(request_id, boot_id, canonical_cwd)`.
#[derive(Debug, Clone)]
pub struct BootDecisionModal {
    pub payload: BootDecisionPayload,
    pub selected: usize,
    pub resume: Option<ResumeSelector>,
    pub local_native: bool,
}

impl BootDecisionModal {
    pub fn new(payload: BootDecisionPayload) -> Self {
        let resume = (payload.kind == BootDecisionKind::Resume).then(|| build_boot_resume_selector(&payload));
        Self {
            payload,
            selected: 0,
            resume,
            local_native: false,
        }
    }

    pub fn local_resume(cwd: String, sessions: Vec<ResumeSessionItem>, loading: bool) -> Self {
        let mut selector = ResumeSelector::new(sessions).with_capabilities(false, true);
        selector.scope = ResumeScope::Local;
        selector.loading = loading;
        selector.local_loaded = !loading;
        selector.global_loaded = false;
        Self {
            payload: BootDecisionPayload {
                request_id: "local-boot-resume".to_string(),
                boot_id: "local-boot".to_string(),
                kind: BootDecisionKind::Resume,
                canonical_cwd: cwd,
                title: "Resume session".to_string(),
                message: Some("scope:local".to_string()),
                deadline_ms: None,
                blocked_kind: BlockedKind::Input,
                options: Vec::new(),
            },
            selected: 0,
            resume: Some(selector),
            local_native: true,
        }
    }

    pub fn is_trust(&self) -> bool {
        self.payload.kind == BootDecisionKind::Trust
    }

    pub fn move_up(&mut self) {
        self.selected = wrap_step(self.selected, self.payload.options.len(), -1);
    }

    pub fn move_down(&mut self) {
        self.selected = wrap_step(self.selected, self.payload.options.len(), 1);
    }

    pub fn select_index(&mut self, idx: usize) -> bool {
        if idx < self.payload.options.len() {
            self.selected = idx;
            true
        } else {
            false
        }
    }

    pub fn confirm_choice_id(&self, choice_id: String) -> BootReplyPayload {
        BootReplyPayload {
            request_id: self.payload.request_id.clone(),
            boot_id: self.payload.boot_id.clone(),
            canonical_cwd: self.payload.canonical_cwd.clone(),
            choice_id: Some(choice_id),
            cancelled: false,
            reason: None,
        }
    }

    /// Build a reply strictly constrained to `payload.options` (allowlist) and exact cwd/boot binding.
    pub fn confirm_selected(&self) -> Option<BootReplyPayload> {
        let opt = self.payload.options.get(self.selected)?;
        Some(self.confirm_choice_id(opt.id.clone()))
    }

    /// Fail-closed cancellation reply (`choice_id = None, cancelled = true`).
    pub fn cancel(&self, reason: &str) -> BootReplyPayload {
        BootReplyPayload {
            request_id: self.payload.request_id.clone(),
            boot_id: self.payload.boot_id.clone(),
            canonical_cwd: self.payload.canonical_cwd.clone(),
            choice_id: None,
            cancelled: true,
            reason: Some(reason.to_string()),
        }
    }
}

fn build_boot_resume_selector(payload: &BootDecisionPayload) -> ResumeSelector {
    let scope = match payload.message.as_deref() {
        Some("scope:all") => ResumeScope::Global,
        _ => ResumeScope::Local,
    };
    let sessions: Vec<ResumeSessionItem> = payload
        .options
        .iter()
        .map(|opt| {
            let meta = opt
                .description
                .as_deref()
                .filter(|d| d.starts_with('{'))
                .and_then(|d| serde_json::from_str::<Value>(d).ok());
            let name = meta
                .as_ref()
                .and_then(|v| v.get("n").and_then(Value::as_str))
                .map(ToString::to_string);
            let preview = meta
                .as_ref()
                .and_then(|v| v.get("p").and_then(Value::as_str))
                .map(ToString::to_string)
                .unwrap_or_else(|| opt.label.clone());
            let message_count = meta
                .as_ref()
                .and_then(|v| v.get("m").and_then(Value::as_u64))
                .unwrap_or(0) as u32;
            let updated_at_ms = meta
                .as_ref()
                .and_then(|v| v.get("t").and_then(Value::as_u64))
                .unwrap_or(0);
            let cwd = meta
                .as_ref()
                .and_then(|v| v.get("c").and_then(Value::as_str))
                .unwrap_or(&payload.canonical_cwd)
                .to_string();
            let parent_session_path = meta
                .as_ref()
                .and_then(|v| v.get("r").and_then(Value::as_str))
                .map(ToString::to_string);
            let is_local = meta
                .as_ref()
                .and_then(|v| v.get("l").and_then(Value::as_bool))
                .unwrap_or(scope == ResumeScope::Local);
            ResumeSessionItem {
                session_id: opt.id.clone(),
                name,
                cwd,
                path: opt.id.clone(),
                updated_at_ms,
                message_count,
                preview,
                is_local,
                parent_session_path,
            }
        })
        .collect();
    let mut selector = ResumeSelector::new(sessions).with_capabilities(false, true);
    selector.scope = scope;
    selector.local_loaded = scope == ResumeScope::Local;
    selector.global_loaded = scope == ResumeScope::Global;
    selector
}

/// Restricted login modal for secret API key / OAuth code entry when no model is configured.
///
/// Redacts its secret buffer in `Debug` output and clears memory on drop or close.
pub struct LoginModal {
    pub provider: String,
    pub login_id: Option<String>,
    pub prompt: String,
    secret_buf: String,
}

impl fmt::Debug for LoginModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginModal")
            .field("provider", &self.provider)
            .field("login_id", &self.login_id)
            .field("prompt", &self.prompt)
            .field("secret_len", &self.secret_buf.len())
            .field("secret_buf", &"[REDACTED]")
            .finish()
    }
}

impl Drop for LoginModal {
    fn drop(&mut self) {
        self.wipe_secret();
    }
}

impl LoginModal {
    pub fn restricted_default() -> Self {
        Self {
            provider: "default".to_string(),
            login_id: None,
            prompt: "No model configured. Enter API key or login token (Esc to dismiss):".to_string(),
            secret_buf: String::new(),
        }
    }

    pub fn push_char(&mut self, ch: char) {
        if !ch.is_control() {
            self.secret_buf.push(ch);
        }
    }

    pub fn push_str(&mut self, text: &str) {
        if text.bytes().all(|b| (0x20..=0x7E).contains(&b))
            || (!text.is_ascii() && text.chars().all(|c| !c.is_control()))
        {
            self.secret_buf.push_str(text);
        } else {
            self.secret_buf.extend(text.chars().filter(|c| !c.is_control()));
        }
    }

    pub fn backspace(&mut self) {
        self.secret_buf.pop();
    }

    /// Masked bullet string for rendering — NEVER echoes raw secret characters.
    pub fn masked_display(&self) -> String {
        "•".repeat(self.secret_buf.chars().count())
    }

    pub fn is_empty(&self) -> bool {
        self.secret_buf.is_empty()
    }

    pub fn take_secret(&mut self) -> String {
        std::mem::take(&mut self.secret_buf)
    }

    pub fn wipe_secret(&mut self) {
        wipe_string(&mut self.secret_buf);
    }
}

#[derive(Clone)]
pub struct DecisionModal {
    pub payload: DecisionOpenPayload,
    pub selected_option: usize,
    pub select_scroll: usize,
    pub confirm_yes: bool,
    pub text_input: String,
    pub text_cursor: usize,
    pub editor_scroll: usize,
    pub active_field: usize,
    pub field_values: Vec<String>,
    pub field_option_indices: HashMap<usize, usize>,
    pub validation_error: Option<String>,
    pub last_modal_rect: metis_tui_render::Rect,
    pub last_list_y: u16,
    pub last_list_h: u16,
    pub last_confirm_y: u16,
}

impl fmt::Debug for DecisionModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecisionModal")
            .field("request_id", &self.payload.request_id)
            .field("kind", &self.payload.kind)
            .field("title", &self.payload.title)
            .field("active_field", &self.active_field)
            .finish()
    }
}

impl Drop for DecisionModal {
    fn drop(&mut self) {
        for (idx, field) in self.payload.fields.iter().enumerate() {
            if field.secret
                && let Some(val) = self.field_values.get_mut(idx)
            {
                wipe_string(val);
            }
        }
    }
}

fn wipe_string(s: &mut String) {
    // SAFETY: replacing bytes with ASCII NUL before clearing preserves UTF-8 validity.
    unsafe {
        for b in s.as_bytes_mut() {
            *b = 0;
        }
    }
    s.clear();
}

impl DecisionModal {
    pub fn new(payload: DecisionOpenPayload) -> Self {
        let text_input = payload.prefill.clone().unwrap_or_default();
        let mut field_values = Vec::with_capacity(payload.fields.len());
        let mut field_option_indices = HashMap::new();
        for (idx, field) in payload.fields.iter().enumerate() {
            let init = field
                .default_value
                .as_ref()
                .and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Bool(b) => Some(b.to_string()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .unwrap_or_default();
            if !field.options.is_empty() {
                let opt_idx = field
                    .options
                    .iter()
                    .position(|o| o.id == init || o.label == init)
                    .unwrap_or(0);
                field_option_indices.insert(idx, opt_idx);
            }
            field_values.push(init);
        }
        let selected_option = if matches!(payload.kind, DecisionKind::Select)
            && !payload.options.is_empty()
            && payload.title.to_ascii_lowercase().contains("fork from")
        {
            payload.options.len() - 1
        } else {
            0
        };
        let text_cursor = text_input.len();
        Self {
            payload,
            selected_option,
            select_scroll: 0,
            confirm_yes: false,
            text_input,
            text_cursor,
            editor_scroll: 0,
            active_field: 0,
            field_values,
            field_option_indices,
            validation_error: None,
            last_modal_rect: metis_tui_render::Rect::default(),
            last_list_y: 0,
            last_list_h: 0,
            last_confirm_y: 0,
        }
    }

    pub fn request_id(&self) -> &str {
        &self.payload.request_id
    }

    pub fn is_form_like(&self) -> bool {
        matches!(self.payload.kind, DecisionKind::Form | DecisionKind::Questionnaire)
            || !self.payload.fields.is_empty()
    }

    pub fn move_up(&mut self) {
        if matches!(self.payload.kind, DecisionKind::Confirm | DecisionKind::Permission) {
            self.confirm_yes = !self.confirm_yes;
            return;
        }
        self.step_selection(-1);
    }

    pub fn move_down(&mut self) {
        if matches!(self.payload.kind, DecisionKind::Confirm | DecisionKind::Permission) {
            self.confirm_yes = !self.confirm_yes;
            return;
        }
        self.step_selection(1);
    }

    pub fn page_up(&mut self, page: usize) {
        if matches!(self.payload.kind, DecisionKind::Select) && !self.payload.options.is_empty() {
            self.selected_option = self.selected_option.saturating_sub(page.max(1));
        }
    }

    pub fn page_down(&mut self, page: usize) {
        if matches!(self.payload.kind, DecisionKind::Select) && !self.payload.options.is_empty() {
            self.selected_option =
                (self.selected_option + page.max(1)).min(self.payload.options.len() - 1);
        }
    }

    pub fn jump_first(&mut self) {
        if matches!(self.payload.kind, DecisionKind::Select) {
            self.selected_option = 0;
        }
    }

    pub fn jump_last(&mut self) {
        if matches!(self.payload.kind, DecisionKind::Select) && !self.payload.options.is_empty() {
            self.selected_option = self.payload.options.len() - 1;
        }
    }

    fn snap_text_cursor(&mut self) {
        let mut c = self.text_cursor.min(self.text_input.len());
        while c > 0 && !self.text_input.is_char_boundary(c) {
            c -= 1;
        }
        self.text_cursor = c;
    }

    pub fn move_cursor_left(&mut self) {
        self.snap_text_cursor();
        self.text_cursor = metis_tui_widgets::input::prev_grapheme_boundary(&self.text_input, self.text_cursor);
    }

    pub fn move_cursor_right(&mut self) {
        self.snap_text_cursor();
        self.text_cursor = metis_tui_widgets::input::next_grapheme_boundary(&self.text_input, self.text_cursor);
    }

    pub fn move_cursor_home(&mut self) {
        self.snap_text_cursor();
        self.text_cursor = self.text_input[..self.text_cursor]
            .rfind('\n')
            .map_or(0, |p| p + 1);
    }

    pub fn move_cursor_end(&mut self) {
        self.snap_text_cursor();
        self.text_cursor = self.text_input[self.text_cursor..]
            .find('\n')
            .map_or(self.text_input.len(), |off| self.text_cursor + off);
    }

    pub fn move_cursor_vertical(&mut self, dir: isize) {
        self.snap_text_cursor();
        let line_start = self.text_input[..self.text_cursor]
            .rfind('\n')
            .map_or(0, |p| p + 1);
        let col_chars = self.text_input[line_start..self.text_cursor].chars().count();
        let target_start = if dir < 0 {
            if line_start == 0 {
                return;
            }
            self.text_input[..line_start - 1]
                .rfind('\n')
                .map_or(0, |p| p + 1)
        } else {
            let Some(nl_off) = self.text_input[self.text_cursor..].find('\n') else {
                return;
            };
            self.text_cursor + nl_off + 1
        };
        let target_end = self.text_input[target_start..]
            .find('\n')
            .map_or(self.text_input.len(), |off| target_start + off);
        let mut pos = target_start;
        for _ in 0..col_chars {
            if pos >= target_end {
                break;
            }
            if let Some(ch) = self.text_input[pos..target_end].chars().next() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        self.text_cursor = pos;
    }

    pub fn delete_forward(&mut self) {
        self.validation_error = None;
        if !matches!(self.payload.kind, DecisionKind::Input | DecisionKind::Editor) {
            return;
        }
        self.snap_text_cursor();
        if self.text_cursor < self.text_input.len() {
            let next = metis_tui_widgets::input::next_grapheme_boundary(&self.text_input, self.text_cursor);
            self.text_input.drain(self.text_cursor..next);
        }
    }

    pub fn delete_to_start(&mut self) {
        self.validation_error = None;
        if !matches!(self.payload.kind, DecisionKind::Input | DecisionKind::Editor) {
            return;
        }
        self.snap_text_cursor();
        let line_start = self.text_input[..self.text_cursor]
            .rfind('\n')
            .map_or(0, |p| p + 1);
        if self.text_cursor > line_start {
            self.text_input.drain(line_start..self.text_cursor);
            self.text_cursor = line_start;
        }
    }

    pub fn delete_to_end(&mut self) {
        self.validation_error = None;
        if !matches!(self.payload.kind, DecisionKind::Input | DecisionKind::Editor) {
            return;
        }
        self.snap_text_cursor();
        let line_end = self.text_input[self.text_cursor..]
            .find('\n')
            .map_or(self.text_input.len(), |off| self.text_cursor + off);
        if line_end > self.text_cursor {
            self.text_input.drain(self.text_cursor..line_end);
        }
    }

    pub fn delete_word_backward(&mut self) {
        self.validation_error = None;
        if !matches!(self.payload.kind, DecisionKind::Input | DecisionKind::Editor) {
            return;
        }
        self.snap_text_cursor();
        let line_start = self.text_input[..self.text_cursor]
            .rfind('\n')
            .map_or(0, |p| p + 1);
        let bytes = self.text_input.as_bytes();
        let mut p = self.text_cursor;
        while p > line_start && bytes[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        while p > line_start && !bytes[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        while p > line_start && !self.text_input.is_char_boundary(p) {
            p -= 1;
        }
        if p < self.text_cursor {
            self.text_input.drain(p..self.text_cursor);
            self.text_cursor = p;
        }
    }

    fn step_selection(&mut self, delta: isize) {
        self.validation_error = None;
        if self.is_form_like() {
            if let Some(field) = self.payload.fields.get(self.active_field)
                && !field.options.is_empty()
            {
                let cur = self.field_option_indices.get(&self.active_field).copied().unwrap_or(0);
                self.field_option_indices
                    .insert(self.active_field, wrap_step(cur, field.options.len(), delta));
                return;
            }
            self.active_field = wrap_step(self.active_field, self.payload.fields.len(), delta);
            return;
        }
        self.selected_option = wrap_step(self.selected_option, self.payload.options.len(), delta);
    }

    pub fn next_field(&mut self) {
        self.step_field(1);
    }

    pub fn prev_field(&mut self) {
        self.step_field(-1);
    }

    fn step_field(&mut self, delta: isize) {
        self.validation_error = None;
        if self.is_form_like() && !self.payload.fields.is_empty() {
            self.active_field = wrap_step(self.active_field, self.payload.fields.len(), delta);
        } else if matches!(self.payload.kind, DecisionKind::Confirm | DecisionKind::Permission) {
            self.confirm_yes = !self.confirm_yes;
        }
    }

    pub fn push_char(&mut self, ch: char) {
        self.validation_error = None;
        if self.is_form_like() {
            if let Some(field) = self.payload.fields.get(self.active_field)
                && field.options.is_empty()
                && let Some(val) = self.field_values.get_mut(self.active_field)
            {
                val.push(ch);
            }
            return;
        }
        match self.payload.kind {
            DecisionKind::Confirm | DecisionKind::Permission => {
                if ch.eq_ignore_ascii_case(&'y') {
                    self.confirm_yes = true;
                } else if ch.eq_ignore_ascii_case(&'n') {
                    self.confirm_yes = false;
                }
            }
            DecisionKind::Input | DecisionKind::Editor => {
                self.snap_text_cursor();
                self.text_input.insert(self.text_cursor, ch);
                self.text_cursor += ch.len_utf8();
            }
            _ => {}
        }
    }

    pub fn push_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.validation_error = None;
        if self.is_form_like() {
            if let Some(field) = self.payload.fields.get(self.active_field)
                && field.options.is_empty()
                && let Some(val) = self.field_values.get_mut(self.active_field)
            {
                val.push_str(text);
            }
            return;
        }
        match self.payload.kind {
            DecisionKind::Confirm | DecisionKind::Permission => {
                for ch in text.chars().rev() {
                    if ch.eq_ignore_ascii_case(&'y') {
                        self.confirm_yes = true;
                        break;
                    } else if ch.eq_ignore_ascii_case(&'n') {
                        self.confirm_yes = false;
                        break;
                    }
                }
            }
            DecisionKind::Input | DecisionKind::Editor => {
                self.snap_text_cursor();
                self.text_input.insert_str(self.text_cursor, text);
                self.text_cursor += text.len();
            }
            _ => {}
        }
    }

    pub fn backspace(&mut self) {
        self.validation_error = None;
        if self.is_form_like() {
            if let Some(val) = self.field_values.get_mut(self.active_field) {
                val.pop();
            }
            return;
        }
        if matches!(self.payload.kind, DecisionKind::Input | DecisionKind::Editor) {
            self.snap_text_cursor();
            if self.text_cursor > 0 {
                let prev = metis_tui_widgets::input::prev_grapheme_boundary(&self.text_input, self.text_cursor);
                self.text_input.drain(prev..self.text_cursor);
                self.text_cursor = prev;
            }
        }
    }

    pub fn display_value_for_field(&self, idx: usize, field: &DecisionField) -> String {
        if !field.options.is_empty() {
            let opt_idx = self.field_option_indices.get(&idx).copied().unwrap_or(0);
            return field
                .options
                .get(opt_idx)
                .map(|o| o.label.clone())
                .unwrap_or_default();
        }
        let raw = self.field_values.get(idx).map(String::as_str).unwrap_or("");
        if field.secret {
            "•".repeat(raw.chars().count())
        } else {
            raw.to_string()
        }
    }

    pub fn submit(&mut self) -> Result<DecisionReplyPayload, String> {
        if self.is_form_like() {
            let mut map = Map::new();
            for (idx, field) in self.payload.fields.iter().enumerate() {
                let value = if !field.options.is_empty() {
                    let opt_idx = self.field_option_indices.get(&idx).copied().unwrap_or(0);
                    field
                        .options
                        .get(opt_idx)
                        .map(|o| o.id.clone())
                        .unwrap_or_default()
                } else {
                    self.field_values.get(idx).cloned().unwrap_or_default()
                };
                if field.required && value.trim().is_empty() {
                    let msg = format!("Field \"{}\" is required", field.label);
                    self.validation_error = Some(msg.clone());
                    return Err(msg);
                }
                map.insert(field.id.clone(), Value::String(value));
            }
            return Ok(DecisionReplyPayload {
                request_id: self.payload.request_id.clone(),
                choice_id: None,
                confirmed: Some(true),
                value: None,
                values: Some(Value::Object(map)),
                cancelled: false,
                timed_out: false,
            });
        }

        match self.payload.kind {
            DecisionKind::Confirm | DecisionKind::Permission => Ok(DecisionReplyPayload {
                request_id: self.payload.request_id.clone(),
                choice_id: None,
                confirmed: Some(self.confirm_yes),
                value: None,
                values: None,
                cancelled: false,
                timed_out: false,
            }),
            DecisionKind::Select => {
                let Some(opt) = self.payload.options.get(self.selected_option) else {
                    return Ok(self.cancel());
                };
                Ok(DecisionReplyPayload {
                    request_id: self.payload.request_id.clone(),
                    choice_id: Some(opt.id.clone()),
                    confirmed: None,
                    value: Some(opt.label.clone()),
                    values: None,
                    cancelled: false,
                    timed_out: false,
                })
            }
            DecisionKind::Input | DecisionKind::Editor | DecisionKind::Unknown(_) => {
                Ok(DecisionReplyPayload {
                    request_id: self.payload.request_id.clone(),
                    choice_id: None,
                    confirmed: None,
                    value: Some(self.text_input.clone()),
                    values: None,
                    cancelled: false,
                    timed_out: false,
                })
            }
            DecisionKind::Form | DecisionKind::Questionnaire => unreachable!(),
        }
    }

    /// Fail-closed cancellation reply (never approves permission/confirm dialogs!).
    pub fn cancel(&self) -> DecisionReplyPayload {
        DecisionReplyPayload {
            request_id: self.payload.request_id.clone(),
            choice_id: None,
            confirmed: Some(false),
            value: None,
            values: None,
            cancelled: true,
            timed_out: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtCustomOverlay {
    pub view_id: String,
    pub generation: u64,
    pub lines: Vec<String>,
    pub width: u16,
    pub overlay: bool,
    pub hidden: bool,
    pub last_rect: metis_tui_render::Rect,
}

impl ExtCustomOverlay {
    pub fn from_open(payload: ViewOpenPayload) -> Self {
        let mut out = Self {
            view_id: payload.view_id,
            generation: payload.generation,
            lines: Vec::new(),
            width: 80,
            overlay: false,
            hidden: false,
            last_rect: metis_tui_render::Rect::default(),
        };
        out.apply_state_value(&payload.state);
        out
    }

    pub fn apply_patch(&mut self, patch: ViewStatePatchPayload) {
        if patch.generation < self.generation {
            return;
        }
        self.generation = patch.generation;
        self.apply_state_value(&patch.patch);
    }

    fn apply_state_value(&mut self, val: &Value) {
        if let Some(arr) = val.get("lines").and_then(Value::as_array) {
            self.lines = arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
        }
        if let Some(w) = val.get("width").and_then(Value::as_u64) {
            self.width = (w.clamp(20, u64::from(u16::MAX))) as u16;
        }
        if let Some(ov) = val.get("overlay").and_then(Value::as_bool) {
            self.overlay = ov;
        }
        if let Some(h) = val.get("hidden").and_then(Value::as_bool) {
            self.hidden = h;
        }
    }
}

#[derive(Debug, Clone)]
pub struct NativeOverlayView {
    pub view_id: String,
    pub kind: NativeViewKind,
    pub title: String,
    pub generation: u64,
    pub state: Value,
    pub scroll_y: usize,
}

impl NativeOverlayView {
    pub fn from_open(payload: ViewOpenPayload) -> Self {
        Self {
            view_id: payload.view_id,
            kind: payload.kind,
            title: payload.title,
            generation: payload.generation,
            state: payload.state,
            scroll_y: 0,
        }
    }

    pub fn apply_patch(&mut self, patch: ViewStatePatchPayload) {
        if patch.generation < self.generation {
            return;
        }
        self.generation = patch.generation;
        if let (Value::Object(base), Value::Object(delta)) = (&mut self.state, patch.patch) {
            for (k, v) in delta {
                base.insert(k, v);
            }
        }
    }

    pub fn summary_lines(&self) -> Vec<String> {
        if let Some(lines) = self.state.get("lines").and_then(Value::as_array) {
            return lines
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
        }
        serde_json::to_string_pretty(&self.state)
            .unwrap_or_default()
            .lines()
            .map(ToString::to_string)
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct ModalStack {
    pub boot: Option<BootDecisionModal>,
    pub login: Option<LoginModal>,
    pub questionnaire: Option<QuestionnaireModal>,
    pub questionnaire_queue: VecDeque<QuestionnaireModal>,
    pub decisions: Vec<DecisionModal>,
    pub selector: Option<ActiveSelector>,
    pub selector_gen: u64,
    pub overlays: Vec<MetisOverlayEntry>,
    pub search: Option<SearchOverlay>,
}

impl ModalStack {
    pub fn active_focus(&self, autocomplete_open: bool) -> FocusTarget {
        if self.boot.is_some() {
            FocusTarget::BootModal
        } else if self.login.is_some() {
            FocusTarget::LoginModal
        } else if self.questionnaire.as_ref().is_some_and(|q| !q.collapsed)
            || !self.decisions.is_empty()
        {
            FocusTarget::DecisionModal
        } else if self.selector.is_some() {
            FocusTarget::SelectorModal
        } else if self.has_visible_overlay() {
            FocusTarget::OverlayView
        } else if self.search.is_some() {
            FocusTarget::SearchOverlay
        } else if autocomplete_open {
            FocusTarget::Autocomplete
        } else {
            FocusTarget::Composer
        }
    }

    pub fn top_visible_overlay_index(&self) -> Option<usize> {
        self.overlays.iter().rposition(|entry| {
            !matches!(
                &entry.panel,
                crate::panels::ActiveMetisPanel::ExtCustom(ov) if ov.hidden
            )
        })
    }

    pub fn has_visible_overlay(&self) -> bool {
        self.top_visible_overlay_index().is_some()
    }

    pub fn top_visible_overlay_mut(&mut self) -> Option<&mut MetisOverlayEntry> {
        let idx = self.top_visible_overlay_index()?;
        self.overlays.get_mut(idx)
    }

    pub fn has_blocking_modal(&self) -> bool {
        self.boot.is_some()
            || self.login.is_some()
            || self.questionnaire.as_ref().is_some_and(|q| !q.collapsed)
            || !self.decisions.is_empty()
            || self.selector.is_some()
    }

    pub fn open_selector(&mut self, selector: ActiveSelector) -> u64 {
        self.selector_gen = self.selector_gen.saturating_add(1);
        self.selector = Some(selector);
        self.selector_gen
    }

    pub fn close_selector(&mut self) {
        self.selector_gen = self.selector_gen.saturating_add(1);
        self.selector = None;
    }

    pub fn active_decision(&self) -> Option<&DecisionModal> {
        self.decisions.last()
    }

    pub fn active_decision_mut(&mut self) -> Option<&mut DecisionModal> {
        self.decisions.last_mut()
    }

    pub fn open_questionnaire(&mut self, modal: QuestionnaireModal) {
        if self.questionnaire.is_none() {
            self.questionnaire = Some(modal);
        } else {
            self.questionnaire_queue.push_back(modal);
        }
    }

    pub fn advance_questionnaire(&mut self) {
        self.questionnaire = self.questionnaire_queue.pop_front();
    }

    pub fn close_decision(&mut self, request_id: &str) -> bool {
        let mut closed = false;
        if self
            .questionnaire
            .as_ref()
            .is_some_and(|q| q.request_id == request_id)
        {
            self.advance_questionnaire();
            closed = true;
        }
        let q_before = self.questionnaire_queue.len();
        self.questionnaire_queue
            .retain(|q| q.request_id != request_id);
        if self.questionnaire_queue.len() != q_before {
            closed = true;
        }
        let ov_before = self.overlays.len();
        self.overlays.retain(|ov| {
            !matches!(
                &ov.panel,
                crate::panels::ActiveMetisPanel::CondenseForm {
                    decision_request_id: Some(id),
                    ..
                } if id == request_id
            )
        });
        if self.overlays.len() != ov_before {
            closed = true;
        }
        let before = self.decisions.len();
        self.decisions.retain(|d| d.request_id() != request_id);
        closed || self.decisions.len() != before
    }

    pub fn open_overlay(&mut self, payload: ViewOpenPayload, theme: &Theme) {
        let entry = MetisOverlayEntry::from_view_open(payload, theme);
        self.open_metis_overlay(entry);
    }

    pub fn open_metis_overlay(&mut self, entry: MetisOverlayEntry) {
        if let Some(existing) = self.overlays.iter_mut().find(|v| v.view_id == entry.view_id) {
            *existing = entry;
        } else {
            self.overlays.push(entry);
        }
    }

    pub fn patch_overlay(&mut self, patch: ViewStatePatchPayload, theme: &Theme) {
        let view_id = patch.view_id.clone();
        if let Some(existing) = self.overlays.iter_mut().find(|v| v.view_id == view_id)
            && !existing.apply_patch(patch, theme)
        {
            self.overlays.retain(|v| v.view_id != view_id);
        }
    }

    pub fn close_overlay(&mut self, view_id: &str) -> bool {
        let before = self.overlays.len();
        self.overlays.retain(|v| v.view_id != view_id);
        self.overlays.len() != before
    }

    /// Clear all interactive modals & wipe secrets immediately on backend disconnect.
    pub fn clear_on_disconnect(&mut self) {
        self.boot = None;
        if let Some(mut login) = self.login.take() {
            login.wipe_secret();
        }
        self.questionnaire = None;
        self.questionnaire_queue.clear();
        self.decisions.clear();
        self.selector = None;
        self.overlays.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_protocol::{BlockedKind, BootDecisionOption, DecisionOption};

    #[test]
    fn focus_priority_respects_modal_over_overlay_over_autocomplete_over_composer() {
        let mut stack = ModalStack::default();
        assert_eq!(stack.active_focus(false), FocusTarget::Composer);
        assert_eq!(stack.active_focus(true), FocusTarget::Autocomplete);

        stack.open_overlay(
            ViewOpenPayload {
                view_id: "v1".into(),
                kind: NativeViewKind::Btw,
                title: "BTW".into(),
                generation: 1,
                state: Value::Null,
            },
            &Theme::metis_default(),
        );
        assert_eq!(stack.active_focus(true), FocusTarget::OverlayView);

        stack.decisions.push(DecisionModal::new(DecisionOpenPayload {
            request_id: "d1".into(),
            kind: DecisionKind::Confirm,
            title: "Approve?".into(),
            message: Some("Run command?".into()),
            options: Vec::new(),
            fields: Vec::new(),
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Permission,
            cancellable: true,
        }));
        assert_eq!(stack.active_focus(true), FocusTarget::DecisionModal);

        stack.login = Some(LoginModal::restricted_default());
        assert_eq!(stack.active_focus(true), FocusTarget::LoginModal);

        stack.boot = Some(BootDecisionModal::new(BootDecisionPayload {
            request_id: "b1".into(),
            boot_id: "boot-1".into(),
            kind: BootDecisionKind::Trust,
            canonical_cwd: "/repo".into(),
            title: "Trust?".into(),
            message: None,
            options: vec![
                BootDecisionOption {
                    id: "trust_once".into(),
                    label: "Trust once".into(),
                    description: None,
                    destructive: false,
                },
                BootDecisionOption {
                    id: "deny".into(),
                    label: "Deny".into(),
                    description: None,
                    destructive: false,
                },
            ],
            deadline_ms: None,
            blocked_kind: BlockedKind::Permission,
        }));
        assert_eq!(stack.active_focus(true), FocusTarget::BootModal);
    }

    #[test]
    fn login_modal_masks_secret_and_redacts_debug_and_boot_trust_enforces_allowlist() {
        let mut login = LoginModal::restricted_default();
        for ch in "sk-secret-123".chars() {
            login.push_char(ch);
        }
        assert_eq!(login.masked_display(), "•••••••••••••");
        let dbg = format!("{login:?}");
        assert!(!dbg.contains("sk-secret-123"));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(login.take_secret(), "sk-secret-123");
        assert!(login.is_empty());

        let mut boot = BootDecisionModal::new(BootDecisionPayload {
            request_id: "r1".into(),
            boot_id: "b1".into(),
            kind: BootDecisionKind::Trust,
            canonical_cwd: "/canonical/cwd".into(),
            title: "Trust project?".into(),
            message: None,
            options: vec![BootDecisionOption {
                id: "deny".into(),
                label: "Deny".into(),
                description: None,
                destructive: false,
            }],
            deadline_ms: None,
            blocked_kind: BlockedKind::Permission,
        });
        assert!(!boot.select_index(9));
        let ok = boot.confirm_selected().unwrap();
        assert_eq!(ok.choice_id.as_deref(), Some("deny"));
        assert_eq!(ok.canonical_cwd, "/canonical/cwd");
        let cancelled = boot.cancel("esc");
        assert!(cancelled.cancelled);
        assert!(cancelled.choice_id.is_none());
    }

    #[test]
    fn form_decision_validates_required_and_masks_secret_fields() {
        let mut modal = DecisionModal::new(DecisionOpenPayload {
            request_id: "f1".into(),
            kind: DecisionKind::Form,
            title: "Config".into(),
            message: None,
            options: Vec::new(),
            fields: vec![
                DecisionField {
                    id: "token".into(),
                    label: "API Token".into(),
                    kind: "text".into(),
                    required: true,
                    secret: true,
                    placeholder: None,
                    default_value: None,
                    options: Vec::new(),
                },
                DecisionField {
                    id: "mode".into(),
                    label: "Mode".into(),
                    kind: "select".into(),
                    required: true,
                    secret: false,
                    placeholder: None,
                    default_value: None,
                    options: vec![
                        DecisionOption {
                            id: "fast".into(),
                            label: "Fast".into(),
                            description: None,
                            preview_markdown: None,
                        },
                        DecisionOption {
                            id: "safe".into(),
                            label: "Safe".into(),
                            description: None,
                            preview_markdown: None,
                        },
                    ],
                },
            ],
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        });

        assert!(modal.submit().is_err());
        modal.push_char('a');
        modal.push_char('b');
        assert_eq!(modal.display_value_for_field(0, &modal.payload.fields[0]), "••");
        modal.next_field();
        modal.move_down();
        let reply = modal.submit().expect("valid form");
        assert_eq!(reply.values.unwrap(), serde_json::json!({"token": "ab", "mode": "safe"}));
    }

    #[test]
    fn permission_and_confirm_modals_default_fail_closed_false() {
        for kind in [DecisionKind::Permission, DecisionKind::Confirm] {
            let mut modal = DecisionModal::new(DecisionOpenPayload {
                request_id: "d-confirm".into(),
                kind,
                title: "Approve?".into(),
                message: None,
                options: Vec::new(),
                fields: Vec::new(),
                prefill: None,
                placeholder: None,
                deadline_ms: None,
                blocked_kind: BlockedKind::Permission,
                cancellable: true,
            });
            assert!(!modal.confirm_yes);
            let reply = modal.submit().expect("confirm submit");
            assert_eq!(reply.confirmed, Some(false));
        }
    }

    #[test]
    fn clear_on_disconnect_clears_interactive_modals_but_keeps_search() {
        let mut stack = ModalStack::default();
        stack.decisions.push(DecisionModal::new(DecisionOpenPayload {
            request_id: "d-1".into(),
            kind: DecisionKind::Confirm,
            title: "Continue".into(),
            message: None,
            options: Vec::new(),
            fields: Vec::new(),
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Permission,
            cancellable: true,
        }));
        stack.search = Some(SearchOverlay::default());

        stack.clear_on_disconnect();
        assert!(stack.decisions.is_empty());
        assert!(stack.boot.is_none());
        assert!(stack.login.is_none());
        assert!(stack.selector.is_none());
        assert!(stack.overlays.is_empty());
        assert!(stack.search.is_some());
    }

    #[test]
    fn questionnaire_queue_preserves_concurrent_modals_and_dismiss_advances() {
        use metis_tui_widgets::{QuestionData, QuestionMode, QuestionOption, QuestionParams};

        let make_q = |id: &str| {
            QuestionnaireModal::new(
                id.to_string(),
                QuestionParams {
                    questions: vec![QuestionData {
                        question: "Pick".into(),
                        header: "Q".into(),
                        options: vec![
                            QuestionOption { label: "A".into(), description: "Option A".into(), preview: None },
                            QuestionOption { label: "B".into(), description: "Option B".into(), preview: None },
                        ],
                        multi_select: false,
                    }],
                    mode: QuestionMode::Blocking,
                },
            )
        };
        let mut stack = ModalStack::default();
        stack.open_questionnaire(make_q("q-1"));
        stack.open_questionnaire(make_q("q-2"));
        assert_eq!(stack.questionnaire.as_ref().map(|q| q.request_id.as_str()), Some("q-1"));
        assert_eq!(stack.questionnaire_queue.len(), 1);
        assert!(stack.close_decision("q-1"));
        assert_eq!(stack.questionnaire.as_ref().map(|q| q.request_id.as_str()), Some("q-2"));
        assert!(stack.questionnaire_queue.is_empty());
        stack.open_questionnaire(make_q("q-3"));
        assert!(stack.close_decision("q-3"));
        assert!(stack.questionnaire_queue.is_empty());
        assert_eq!(stack.questionnaire.as_ref().map(|q| q.request_id.as_str()), Some("q-2"));
        stack.clear_on_disconnect();
        assert!(stack.questionnaire.is_none());
        assert!(stack.questionnaire_queue.is_empty());
    }
}
