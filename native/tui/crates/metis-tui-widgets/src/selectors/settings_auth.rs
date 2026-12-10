use metis_tui_render::{CellBuffer, Rect, Theme, ThemeToken};
use serde_json::{Value, json};

use crate::input::{KeyCode, KeyEvent, MouseEvent, TextField};
use crate::ui::{
    FilterListKey, SelectorOutcome, centered_rect, draw_panel_box,
    handle_filterable_list_key, handle_wheel_scroll, move_list_selection, paint_clipped,
    paint_selectable_row, scroll_window,
};

use super::fuzzy::fuzzy_filter_indices_into;

#[derive(Debug, Clone, PartialEq)]
pub enum SettingKind {
    Bool(bool),
    Choice { options: Vec<String>, index: usize },
    Int { value: i64, min: i64, max: i64, step: i64 },
    Submenu(Vec<SettingItem>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingItem {
    pub id: String,
    pub label: String,
    pub description: String,
    pub kind: SettingKind,
}

impl SettingItem {
    pub fn value_display(&self) -> String {
        match &self.kind {
            SettingKind::Bool(b) => if *b { "ON" } else { "OFF" }.to_string(),
            SettingKind::Choice { options, index } => options.get(*index).cloned().unwrap_or_default(),
            SettingKind::Int { value, .. } => value.to_string(),
            SettingKind::Submenu(children) => format!("{} items ▸", children.len()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    Update { id: String, value: Value },
}

#[derive(Debug, Clone)]
pub struct SettingsSelector {
    pub root: Vec<SettingItem>,
    path: Vec<usize>,
    pub query: TextField,
    pub selected: usize,
    pub scroll: usize,
}

impl SettingsSelector {
    pub fn new(root: Vec<SettingItem>) -> Self {
        Self {
            root,
            path: Vec::new(),
            query: TextField::single_line(),
            selected: 0,
            scroll: 0,
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(86), area.height.min(22))
    }

    pub fn depth(&self) -> usize {
        self.path.len()
    }

    fn current_items(&self) -> &[SettingItem] {
        let mut slice = self.root.as_slice();
        for &idx in &self.path {
            match slice.get(idx).map(|i| &i.kind) {
                Some(SettingKind::Submenu(children)) => slice = children.as_slice(),
                _ => break,
            }
        }
        slice
    }

    fn current_items_mut(&mut self) -> &mut [SettingItem] {
        fn descend<'a>(slice: &'a mut [SettingItem], path: &[usize]) -> &'a mut [SettingItem] {
            let Some((&first, rest)) = path.split_first() else {
                return slice;
            };
            if first < slice.len() && matches!(slice[first].kind, SettingKind::Submenu(_)) {
                match &mut slice[first].kind {
                    SettingKind::Submenu(children) => descend(children.as_mut_slice(), rest),
                    _ => unreachable!(),
                }
            } else {
                slice
            }
        }
        descend(self.root.as_mut_slice(), &self.path)
    }

    fn filtered_indices(&self) -> Vec<usize> {
        fuzzy_filter_indices_into(self.current_items(), self.query.text(), |i, buf| {
            buf.push_str(&i.id);
            buf.push(' ');
            buf.push_str(&i.label);
            buf.push(' ');
            buf.push_str(&i.description);
        })
    }

    pub fn filtered_len(&self) -> usize {
        self.filtered_indices().len()
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.query.insert_str_nonempty(text) {
            self.selected = 0;
            true
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<SettingsAction> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            if !self.query.text().is_empty() {
                self.query.clear();
                self.selected = 0;
                return SelectorOutcome::Handled;
            }
            if self.path.pop().is_some() {
                self.query.clear();
                self.selected = 0;
                return SelectorOutcome::Handled;
            }
            return SelectorOutcome::Closed;
        }
        let filtered = self.filtered_indices();
        let query_empty = self.query.text().is_empty();
        if key.modifiers.is_empty()
            && (key.code == KeyCode::Enter
                || (query_empty && matches!(key.code, KeyCode::Right | KeyCode::Char(' '))))
            && let Some(&item_idx) = filtered.get(self.selected)
        {
            if matches!(self.current_items()[item_idx].kind, SettingKind::Submenu(_)) {
                self.path.push(item_idx);
                self.query.clear();
                self.selected = 0;
                return SelectorOutcome::Handled;
            }
            return self.cycle_item(item_idx, 1);
        }
        if key.code == KeyCode::Left && key.modifiers.is_empty() && query_empty {
            if let Some(&item_idx) = filtered.get(self.selected)
                && !matches!(self.current_items()[item_idx].kind, SettingKind::Submenu(_))
            {
                return self.cycle_item(item_idx, -1);
            }
            if self.path.pop().is_some() {
                self.query.clear();
                self.selected = 0;
                return SelectorOutcome::Handled;
            }
        }
        match handle_filterable_list_key(key, &mut self.query, filtered.len(), &mut self.selected, 8) {
            FilterListKey::Navigated => SelectorOutcome::Handled,
            FilterListKey::QueryChanged => {
                self.selected = 0;
                SelectorOutcome::Handled
            }
            FilterListKey::Ignored => SelectorOutcome::Ignored,
        }
    }

    fn cycle_item(&mut self, item_idx: usize, dir: i64) -> SelectorOutcome<SettingsAction> {
        let items = self.current_items_mut();
        let Some(item) = items.get_mut(item_idx) else {
            return SelectorOutcome::Handled;
        };
        let value = match &mut item.kind {
            SettingKind::Bool(b) => {
                *b = !*b;
                json!(*b)
            }
            SettingKind::Choice { options, index } => {
                if options.is_empty() {
                    return SelectorOutcome::Handled;
                }
                let len = options.len() as i64;
                *index = ((*index as i64 + dir).rem_euclid(len)) as usize;
                json!(options[*index])
            }
            SettingKind::Int { value, min, max, step } => {
                let (lo, hi) = ((*min).min(*max), (*min).max(*max));
                let delta = dir.saturating_mul((*step).max(1));
                *value = value.saturating_add(delta).clamp(lo, hi);
                json!(*value)
            }
            SettingKind::Submenu(_) => return SelectorOutcome::Handled,
        };
        SelectorOutcome::Action(SettingsAction::Update {
            id: item.id.clone(),
            value,
        })
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = self.modal_rect(area);
        let title = if self.path.is_empty() { "Settings" } else { "Settings ▸ Submenu" };
        let inner = draw_panel_box(buf, modal, title, Some("Enter/←/→ change · Esc back"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        paint_clipped(buf, inner.x, inner.y, inner.width, &format!("> {}", self.query.display_text()), text_s);
        if inner.height < 2 {
            return;
        }
        let filtered = self.filtered_indices();
        let list_y = inner.y + 1;
        let list_h = usize::from(inner.height.saturating_sub(2).max(1));
        self.scroll = scroll_window(filtered.len(), self.selected, list_h, self.scroll);
        let items = self.current_items();

        for dy in 0..list_h {
            let f_idx = self.scroll + dy;
            let Some(&item_idx) = filtered.get(f_idx) else {
                break;
            };
            let item = &items[item_idx];
            let y = list_y + dy as u16;
            let line = format!("{:<30}  {}", item.label, item.value_display());
            paint_selectable_row(
                buf,
                Rect::new(inner.x, y, inner.width, 1),
                &line,
                f_idx == self.selected,
                text_s,
                sel_bg,
            );
        }

        if inner.height >= 3
            && let Some(&item_idx) = filtered.get(self.selected)
        {
            paint_clipped(
                buf,
                inner.x,
                inner.bottom() - 1,
                inner.width,
                &items[item_idx].description,
                dim,
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProviderChoice {
    pub id: String,
    pub display_label: String,
    pub login_label: Option<String>,
    pub signed_in_label: Option<String>,
}

impl AuthProviderChoice {
    pub fn from_id(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            display_label: id.clone(),
            id,
            login_label: None,
            signed_in_label: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum AuthLoginPhase {
    PickProvider {
        providers: Vec<AuthProviderChoice>,
        selected: usize,
    },
    ApiKey {
        provider: String,
        login_id: Option<String>,
        prompt: String,
        input: TextField,
    },
    OAuth {
        provider: String,
        login_id: String,
        auth_url: String,
        instructions: String,
        manual_code: TextField,
    },
    DeviceCode {
        provider: String,
        login_id: String,
        user_code: String,
        verification_url: String,
        status: String,
    },
    Progress {
        provider: String,
        login_id: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthLoginAction {
    SelectProvider { provider: String },
    SubmitApiKey { provider: String, api_key: String },
    SubmitOAuthCode { login_id: String, code: String },
    CopyUrl(String),
    Cancel { login_id: Option<String> },
}

#[derive(Debug, Clone)]
pub struct AuthLoginModal {
    pub phase: AuthLoginPhase,
}

impl AuthLoginModal {
    pub fn pick_provider(providers: Vec<String>) -> Self {
        Self::pick_provider_choices(providers.into_iter().map(AuthProviderChoice::from_id).collect())
    }

    pub fn pick_provider_choices(providers: Vec<AuthProviderChoice>) -> Self {
        Self {
            phase: AuthLoginPhase::PickProvider {
                providers,
                selected: 0,
            },
        }
    }

    pub fn api_key(provider: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            phase: AuthLoginPhase::ApiKey {
                provider: provider.into(),
                login_id: None,
                prompt: prompt.into(),
                input: TextField::secret(),
            },
        }
    }

    pub fn api_key_with_login_id(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            phase: AuthLoginPhase::ApiKey {
                provider: provider.into(),
                login_id: Some(login_id.into()),
                prompt: prompt.into(),
                input: TextField::secret(),
            },
        }
    }

    pub fn login_id(&self) -> Option<&str> {
        match &self.phase {
            AuthLoginPhase::PickProvider { .. } => None,
            AuthLoginPhase::ApiKey { login_id, .. } => login_id.as_deref(),
            AuthLoginPhase::OAuth { login_id, .. }
            | AuthLoginPhase::DeviceCode { login_id, .. }
            | AuthLoginPhase::Progress { login_id, .. } => {
                (!login_id.is_empty()).then_some(login_id.as_str())
            }
        }
    }

    pub fn oauth(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        auth_url: impl Into<String>,
        instructions: impl Into<String>,
    ) -> Self {
        Self {
            phase: AuthLoginPhase::OAuth {
                provider: provider.into(),
                login_id: login_id.into(),
                auth_url: auth_url.into(),
                instructions: instructions.into(),
                manual_code: TextField::single_line(),
            },
        }
    }

    pub fn device_code(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        user_code: impl Into<String>,
        verification_url: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self {
            phase: AuthLoginPhase::DeviceCode {
                provider: provider.into(),
                login_id: login_id.into(),
                user_code: user_code.into(),
                verification_url: verification_url.into(),
                status: status.into(),
            },
        }
    }

    pub fn progress(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            phase: AuthLoginPhase::Progress {
                provider: provider.into(),
                login_id: login_id.into(),
                message: message.into(),
            },
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        match &self.phase {
            AuthLoginPhase::OAuth { auth_url, .. } => {
                let width = area.width.min(92);
                let inner_w = usize::from(width.saturating_sub(4)).max(1);
                let url_rows = wrap_plain_chunks(auth_url, inner_w).len() as u16;
                let height = (url_rows.saturating_add(6)).clamp(11, 18).min(area.height);
                centered_rect(area, width, height)
            }
            AuthLoginPhase::DeviceCode { verification_url, .. } => {
                let width = area.width.min(92);
                let inner_w = usize::from(width.saturating_sub(4)).max(1);
                let url_rows = wrap_plain_chunks(verification_url, inner_w).len() as u16;
                let height = (url_rows.saturating_add(6)).clamp(11, 18).min(area.height);
                centered_rect(area, width, height)
            }
            _ => centered_rect(area, area.width.min(78), area.height.min(11)),
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        match &mut self.phase {
            AuthLoginPhase::ApiKey { input, .. } => input.insert_str_nonempty(text),
            AuthLoginPhase::OAuth { manual_code, .. } => manual_code.insert_str_nonempty(text),
            AuthLoginPhase::PickProvider { .. }
            | AuthLoginPhase::DeviceCode { .. }
            | AuthLoginPhase::Progress { .. } => false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<AuthLoginAction> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            let login_id = self.login_id().map(ToString::to_string);
            return SelectorOutcome::Action(AuthLoginAction::Cancel { login_id });
        }
        match &mut self.phase {
            AuthLoginPhase::PickProvider { providers, selected } => {
                if providers.is_empty() {
                    return SelectorOutcome::Handled;
                }
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        *selected = selected.saturating_sub(1);
                        return SelectorOutcome::Handled;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *selected = (*selected + 1).min(providers.len().saturating_sub(1));
                        return SelectorOutcome::Handled;
                    }
                    KeyCode::Enter if key.modifiers.is_empty() => {
                        if let Some(choice) = providers.get(*selected) {
                            return SelectorOutcome::Action(AuthLoginAction::SelectProvider {
                                provider: choice.id.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            AuthLoginPhase::ApiKey { provider, input, .. } => {
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let key_val = input.take();
                    if key_val.trim().is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    return SelectorOutcome::Action(AuthLoginAction::SubmitApiKey {
                        provider: provider.clone(),
                        api_key: key_val,
                    });
                }
                if input.handle_key(key) {
                    return SelectorOutcome::Handled;
                }
            }
            AuthLoginPhase::OAuth { login_id, auth_url, manual_code, .. } => {
                if key.is_ctrl('y') {
                    return SelectorOutcome::Action(AuthLoginAction::CopyUrl(auth_url.clone()));
                }
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let code = manual_code.text().trim().to_string();
                    if code.is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    return SelectorOutcome::Action(AuthLoginAction::SubmitOAuthCode {
                        login_id: login_id.clone(),
                        code,
                    });
                }
                if manual_code.handle_key(key) {
                    return SelectorOutcome::Handled;
                }
            }
            AuthLoginPhase::DeviceCode { verification_url, .. } => {
                if key.is_ctrl('y') {
                    return SelectorOutcome::Action(AuthLoginAction::CopyUrl(verification_url.clone()));
                }
            }
            AuthLoginPhase::Progress { .. } => {}
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = self.modal_rect(area);
        let title = match &self.phase {
            AuthLoginPhase::PickProvider { .. } => "Login · Select Provider".to_string(),
            AuthLoginPhase::ApiKey { provider, .. } => format!("Login · {provider}"),
            AuthLoginPhase::OAuth { provider, .. } => format!("OAuth Login · {provider}"),
            AuthLoginPhase::DeviceCode { provider, .. } => format!("Device Login · {provider}"),
            AuthLoginPhase::Progress { provider, .. } => format!("Authenticating · {provider}"),
        };
        let footer_hint = match &self.phase {
            AuthLoginPhase::OAuth { .. } => "Ctrl+Y copy URL · Enter submit · Esc cancel",
            AuthLoginPhase::DeviceCode { .. } => "Ctrl+Y copy URL · Esc cancel",
            _ => "Esc cancel",
        };
        let inner = draw_panel_box(buf, modal, &title, Some(footer_hint), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let accent = theme.fg(ThemeToken::Accent).bold();
        let dim = theme.fg(ThemeToken::Dim);

        match &self.phase {
            AuthLoginPhase::PickProvider { providers, selected } => {
                paint_clipped(
                    buf,
                    inner.x,
                    inner.y,
                    inner.width,
                    "Select a provider (Up/Down + Enter):",
                    dim,
                );
                let visible = usize::from(inner.height.saturating_sub(1));
                let start = selected.saturating_sub(visible.saturating_sub(1));
                for (row, idx) in (start..providers.len()).take(visible).enumerate() {
                    let is_sel = idx == *selected;
                    let prefix = if is_sel { "> " } else { "  " };
                    let choice = &providers[idx];
                    let line = match choice.login_label.as_deref().filter(|s| !s.is_empty()) {
                        Some(label) => format!("{prefix}{} — {label}", choice.id),
                        None => format!("{prefix}{}", choice.display_label),
                    };
                    paint_clipped(
                        buf,
                        inner.x,
                        inner.y + 1 + row as u16,
                        inner.width,
                        &line,
                        if is_sel { accent } else { text_s },
                    );
                }
            }
            AuthLoginPhase::ApiKey { prompt, input, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, prompt, dim);
                if inner.height >= 2 {
                    let masked = format!("> {}", input.display_text());
                    paint_clipped(buf, inner.x, inner.y + 1, inner.width, &masked, text_s);
                }
            }
            AuthLoginPhase::OAuth { auth_url, instructions, manual_code, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, instructions, dim);
                let url_budget = usize::from(inner.height.saturating_sub(2));
                let url_lines = wrap_plain_chunks(auth_url, usize::from(inner.width));
                for (i, line) in url_lines.iter().take(url_budget).enumerate() {
                    paint_clipped(buf, inner.x, inner.y + 1 + i as u16, inner.width, line, accent);
                }
                if inner.height >= 2 {
                    let code_y = (inner.y + 1 + url_lines.len().min(url_budget) as u16)
                        .min(inner.bottom().saturating_sub(1));
                    let code_line = format!("Code: {}", manual_code.display_text());
                    paint_clipped(buf, inner.x, code_y, inner.width, &code_line, text_s);
                }
            }
            AuthLoginPhase::DeviceCode { user_code, verification_url, status, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, &format!("Code: {user_code}"), accent);
                let url_budget = usize::from(inner.height.saturating_sub(2));
                let url_lines = wrap_plain_chunks(verification_url, usize::from(inner.width));
                for (i, line) in url_lines.iter().take(url_budget).enumerate() {
                    paint_clipped(buf, inner.x, inner.y + 1 + i as u16, inner.width, line, text_s);
                }
                if inner.height >= 2 {
                    let status_y = (inner.y + 1 + url_lines.len().min(url_budget) as u16)
                        .min(inner.bottom().saturating_sub(1));
                    paint_clipped(buf, inner.x, status_y, inner.width, status, dim);
                }
            }
            AuthLoginPhase::Progress { message, .. } => {
                paint_clipped(buf, inner.x, inner.y, inner.width, message, text_s);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialChoice {
    pub provider: String,
    pub kind: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogoutAction {
    Logout { provider: String },
}

#[derive(Debug, Clone)]
pub struct LogoutSelector {
    pub credentials: Vec<CredentialChoice>,
    pub selected: usize,
    pub scroll: usize,
}

impl LogoutSelector {
    pub fn new(credentials: Vec<CredentialChoice>) -> Self {
        Self {
            credentials,
            selected: 0,
            scroll: 0,
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(
            area,
            area.width.min(68),
            (self.credentials.len().max(1) as u16 + 4).min(area.height),
        )
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<LogoutAction> {
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            return SelectorOutcome::Closed;
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            if let Some(cred) = self.credentials.get(self.selected) {
                return SelectorOutcome::Action(LogoutAction::Logout {
                    provider: cred.provider.clone(),
                });
            }
            return SelectorOutcome::Handled;
        }
        if move_list_selection(key, self.credentials.len(), &mut self.selected, 5) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> SelectorOutcome<LogoutAction> {
        if handle_wheel_scroll(event, &mut self.selected, self.credentials.len().saturating_sub(1), 1) {
            return SelectorOutcome::Handled;
        }
        SelectorOutcome::Ignored
    }

    pub fn render(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let modal = self.modal_rect(area);
        let inner = draw_panel_box(buf, modal, "Logout Provider", Some("Enter remove · Esc cancel"), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let sel_bg = theme.color(ThemeToken::SelectedBg);
        if self.credentials.is_empty() {
            paint_clipped(buf, inner.x, inner.y, inner.width, "(no stored credentials)", dim);
            return;
        }
        let list_h = usize::from(inner.height.max(1));
        self.scroll = scroll_window(self.credentials.len(), self.selected, list_h, self.scroll);
        for dy in 0..list_h {
            let idx = self.scroll + dy;
            let Some(cred) = self.credentials.get(idx) else {
                break;
            };
            let y = inner.y + dy as u16;
            let line = format!("{} ({}) · {}", cred.provider, cred.kind, cred.label);
            paint_selectable_row(
                buf,
                Rect::new(inner.x, y, inner.width, 1),
                &line,
                idx == self.selected,
                text_s,
                sel_bg,
            );
        }
    }
}

fn wrap_plain_chunks(text: &str, width: usize) -> Vec<String> {
    let max_cols = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut col = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            lines.push(std::mem::take(&mut current));
            col = 0;
            continue;
        }
        let w = metis_tui_render::display_width(&ch.to_string()).max(1);
        if col + w > max_cols && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            col = 0;
        }
        current.push(ch);
        col += w;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}
