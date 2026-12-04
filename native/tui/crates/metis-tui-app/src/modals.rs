//! Floating modal and overlay stack with strict focus priority:
//! `BootDecision / Login / DecisionModal > OverlayView > ActiveSelection > Autocomplete > Composer`.
//!
//! Enforces fail-closed semantics on security/trust/permission decisions and masks secret inputs
//! from display, debug logs, and composer history.

use std::collections::HashMap;
use std::fmt;

use metis_tui_protocol::{
    BootDecisionKind, BootDecisionPayload, BootReplyPayload, DecisionField, DecisionKind,
    DecisionOpenPayload, DecisionReplyPayload, NativeViewKind, ViewOpenPayload,
    ViewStatePatchPayload,
};
use metis_tui_render::Theme;
use metis_tui_widgets::{
    AuthLoginModal, HotkeysModal, LogoutSelector, ModelSelector, QuestionnaireModal,
    ResumeSelector, ScopedModelsSelector, SearchOverlay, SessionStatsModal, SettingsSelector,
    ThinkingSelector, TreeSelector,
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

/// Active Pi built-in interactive selector / modal rendered centered over the workspace.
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
}

impl BootDecisionModal {
    pub fn new(payload: BootDecisionPayload) -> Self {
        Self { payload, selected: 0 }
    }

    pub fn is_trust(&self) -> bool {
        self.payload.kind == BootDecisionKind::Trust
    }

    pub fn move_up(&mut self) {
        if self.payload.options.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.payload.options.len() - 1
        } else {
            self.selected - 1
        };
    }

    pub fn move_down(&mut self) {
        if self.payload.options.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.payload.options.len();
    }

    pub fn select_index(&mut self, idx: usize) -> bool {
        if idx < self.payload.options.len() {
            self.selected = idx;
            true
        } else {
            false
        }
    }

    /// Build a reply strictly constrained to `payload.options` (allowlist) and exact cwd/boot binding.
    pub fn confirm_selected(&self) -> Option<BootReplyPayload> {
        let opt = self.payload.options.get(self.selected)?;
        Some(BootReplyPayload {
            request_id: self.payload.request_id.clone(),
            boot_id: self.payload.boot_id.clone(),
            canonical_cwd: self.payload.canonical_cwd.clone(),
            choice_id: Some(opt.id.clone()),
            cancelled: false,
            reason: None,
        })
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

    pub fn for_provider(provider: String, login_id: Option<String>, prompt: String) -> Self {
        Self {
            provider,
            login_id,
            prompt,
            secret_buf: String::new(),
        }
    }

    pub fn push_char(&mut self, ch: char) {
        if !ch.is_control() {
            self.secret_buf.push(ch);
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

    /// Take the secret value for secure transmission to the host and wipe the local buffer.
    pub fn take_secret(&mut self) -> String {
        std::mem::take(&mut self.secret_buf)
    }

    pub fn wipe_secret(&mut self) {
        // SAFETY: zero UTF-8 bytes before clearing to avoid lingering secret text in heap buffer.
        unsafe {
            for b in self.secret_buf.as_bytes_mut() {
                *b = 0;
            }
        }
        self.secret_buf.clear();
    }
}

/// Interactive runtime `decision.open` modal covering `permission`, `select`, `confirm`,
/// `input`, `editor`, `form`, and `questionnaire`.
#[derive(Clone)]
pub struct DecisionModal {
    pub payload: DecisionOpenPayload,
    pub selected_option: usize,
    pub confirm_yes: bool,
    pub text_input: String,
    pub active_field: usize,
    pub field_values: Vec<String>,
    pub field_option_indices: HashMap<usize, usize>,
    pub validation_error: Option<String>,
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
        Self {
            payload,
            selected_option: 0,
            // Always default permission/confirm dialogs to false (fail-closed!).
            confirm_yes: false,
            text_input,
            active_field: 0,
            field_values,
            field_option_indices,
            validation_error: None,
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
        self.validation_error = None;
        if self.is_form_like() {
            if let Some(field) = self.payload.fields.get(self.active_field)
                && !field.options.is_empty()
            {
                let cur = self.field_option_indices.get(&self.active_field).copied().unwrap_or(0);
                let next = if cur == 0 { field.options.len() - 1 } else { cur - 1 };
                self.field_option_indices.insert(self.active_field, next);
                return;
            }
            if !self.payload.fields.is_empty() {
                self.active_field = if self.active_field == 0 {
                    self.payload.fields.len() - 1
                } else {
                    self.active_field - 1
                };
            }
            return;
        }
        if !self.payload.options.is_empty() {
            self.selected_option = if self.selected_option == 0 {
                self.payload.options.len() - 1
            } else {
                self.selected_option - 1
            };
        }
    }

    pub fn move_down(&mut self) {
        self.validation_error = None;
        if self.is_form_like() {
            if let Some(field) = self.payload.fields.get(self.active_field)
                && !field.options.is_empty()
            {
                let cur = self.field_option_indices.get(&self.active_field).copied().unwrap_or(0);
                let next = (cur + 1) % field.options.len();
                self.field_option_indices.insert(self.active_field, next);
                return;
            }
            if !self.payload.fields.is_empty() {
                self.active_field = (self.active_field + 1) % self.payload.fields.len();
            }
            return;
        }
        if !self.payload.options.is_empty() {
            self.selected_option = (self.selected_option + 1) % self.payload.options.len();
        }
    }

    pub fn next_field(&mut self) {
        self.validation_error = None;
        if self.is_form_like() && !self.payload.fields.is_empty() {
            self.active_field = (self.active_field + 1) % self.payload.fields.len();
        } else if matches!(self.payload.kind, DecisionKind::Confirm | DecisionKind::Permission) {
            self.confirm_yes = !self.confirm_yes;
        }
    }

    pub fn prev_field(&mut self) {
        self.validation_error = None;
        if self.is_form_like() && !self.payload.fields.is_empty() {
            self.active_field = if self.active_field == 0 {
                self.payload.fields.len() - 1
            } else {
                self.active_field - 1
            };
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
                self.text_input.push(ch);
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
            self.text_input.pop();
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

    /// Submit the modal decision, returning `Ok(reply)` or `Err(validation_message)`.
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

/// Floating native overlay view (`btw`, `agents`, `goal`, `bg_shell`, `mcp`).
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

/// Coordinated modal & overlay stack providing deterministic focus resolution.
#[derive(Debug, Default)]
pub struct ModalStack {
    pub boot: Option<BootDecisionModal>,
    pub login: Option<LoginModal>,
    pub questionnaire: Option<QuestionnaireModal>,
    pub decisions: Vec<DecisionModal>,
    pub selector: Option<ActiveSelector>,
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
        } else if !self.overlays.is_empty() {
            FocusTarget::OverlayView
        } else if self.search.is_some() {
            FocusTarget::SearchOverlay
        } else if autocomplete_open {
            FocusTarget::Autocomplete
        } else {
            FocusTarget::Composer
        }
    }

    pub fn has_blocking_modal(&self) -> bool {
        self.boot.is_some()
            || self.login.is_some()
            || self.questionnaire.as_ref().is_some_and(|q| !q.collapsed)
            || !self.decisions.is_empty()
            || self.selector.is_some()
    }

    pub fn active_decision(&self) -> Option<&DecisionModal> {
        self.decisions.last()
    }

    pub fn active_decision_mut(&mut self) -> Option<&mut DecisionModal> {
        self.decisions.last_mut()
    }

    pub fn close_decision(&mut self, request_id: &str) -> bool {
        let mut closed = false;
        if self
            .questionnaire
            .as_ref()
            .is_some_and(|q| q.request_id == request_id)
        {
            self.questionnaire = None;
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
        if let Some(existing) = self.overlays.iter_mut().find(|v| v.view_id == patch.view_id) {
            existing.apply_patch(patch, theme);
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
        self.decisions.clear();
        self.selector = None;
        self.overlays.clear();
        // Keep `search` available so transcript remains copyable & searchable.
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

        // Required secret field empty -> validation error.
        assert!(modal.submit().is_err());
        modal.push_char('a');
        modal.push_char('b');
        assert_eq!(modal.display_value_for_field(0, &modal.payload.fields[0]), "••");
        modal.next_field();
        modal.move_down(); // select "safe"
        let reply = modal.submit().expect("valid form");
        assert_eq!(reply.values.unwrap(), serde_json::json!({"token": "ab", "mode": "safe"}));
    }
}
