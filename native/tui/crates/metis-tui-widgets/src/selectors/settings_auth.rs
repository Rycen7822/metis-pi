use metis_tui_render::{
    CellBuffer, CopySpanKind, Rect, RowBreakKind, SelectionExtractor, SelectionHighlight,
    SelectionPoint, SelectionRange, Style, StyledRow, StyledSpan, Theme, ThemeToken,
    display_width, truncate_to_width,
};
use serde_json::{Value, json};

use crate::input::{KeyCode, KeyEvent, MouseEvent, TextField};
use crate::ui::{
    FilterListKey, SelectorOutcome, draw_inline_panel,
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

    pub fn desired_inline_height(&self, max_height: u16) -> u16 {
        (self.filtered_len().max(1) as u16 + 5)
            .clamp(7, 18)
            .min(max_height.max(1))
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        Rect::new(area.x, area.y, area.width, self.desired_inline_height(area.height))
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
        let title = if self.path.is_empty() { "Settings" } else { "Settings ▸ Submenu" };
        let inner = draw_inline_panel(
            buf,
            area,
            title,
            Some("Enter/←/→ change · Esc back"),
            ThemeToken::BorderAccent,
            theme,
        );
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
    CopySelection(String),
    Cancel { login_id: Option<String> },
}

#[derive(Debug, Clone)]
pub struct AuthLoginModal {
    pub phase: AuthLoginPhase,
    pub last_area: Rect,
    pub last_rows: Vec<StyledRow>,
    pub selection: Option<SelectionRange>,
    drag_anchor: Option<SelectionPoint>,
    dragging: bool,
    url_row_range: Option<(usize, usize)>,
    provider_row_range: Option<(usize, usize)>,
    provider_window_start: usize,
}

struct InlineAuthLayout {
    rows: Vec<StyledRow>,
    url_row_range: Option<(usize, usize)>,
    provider_row_range: Option<(usize, usize)>,
    provider_window_start: usize,
    cursor: Option<(u16, u16)>,
}

fn new_auth_modal(phase: AuthLoginPhase) -> AuthLoginModal {
    AuthLoginModal {
        phase,
        last_area: Rect::default(),
        last_rows: Vec::new(),
        selection: None,
        drag_anchor: None,
        dragging: false,
        url_row_range: None,
        provider_row_range: None,
        provider_window_start: 0,
    }
}

fn is_web_url(url: &str) -> bool {
    let trimmed = url.trim();
    (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
        && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn inline_row_parts(
    pad: usize,
    parts: Vec<(StyledSpan, CopySpanKind)>,
    line_break: RowBreakKind,
) -> StyledRow {
    if pad == 0 {
        return StyledRow::from_parts(parts, line_break);
    }
    let mut full = Vec::with_capacity(parts.len() + 1);
    full.push((StyledSpan::new(" ".repeat(pad), Style::default()), CopySpanKind::Decoration));
    full.extend(parts);
    StyledRow::from_parts(full, line_break)
}

fn push_wrapped_rows(
    rows: &mut Vec<StyledRow>,
    pad: usize,
    inner_w: usize,
    text: &str,
    style: Style,
    copyable: bool,
    hyperlink: Option<&str>,
) -> Option<(usize, usize)> {
    if text.is_empty() {
        return None;
    }
    let start = rows.len();
    let chunks = wrap_plain_chunks(text, inner_w);
    let last_idx = chunks.len().saturating_sub(1);
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let brk = if idx == last_idx {
            RowBreakKind::HardNewline
        } else {
            RowBreakKind::SoftWrap
        };
        let span = match hyperlink {
            Some(target) => StyledSpan::with_hyperlink(chunk.clone(), style, target),
            None => StyledSpan::new(chunk.clone(), style),
        };
        let kind = if copyable {
            CopySpanKind::Literal(chunk)
        } else {
            CopySpanKind::Decoration
        };
        rows.push(inline_row_parts(pad, vec![(span, kind)], brk));
    }
    Some((start, rows.len()))
}

fn push_wrapped_url_rows(
    rows: &mut Vec<StyledRow>,
    pad: usize,
    inner_w: usize,
    url: &str,
    style: Style,
) -> Option<(usize, usize)> {
    let trimmed = url.trim();
    let link_target = is_web_url(trimmed).then_some(trimmed);
    push_wrapped_rows(rows, pad, inner_w, trimmed, style, true, link_target)
}

fn push_decor_line(rows: &mut Vec<StyledRow>, pad: usize, inner_w: usize, text: &str, style: Style) {
    rows.push(inline_row_parts(
        pad,
        vec![(StyledSpan::new(truncate_to_width(text, inner_w, "…"), style), CopySpanKind::Decoration)],
        RowBreakKind::HardNewline,
    ));
}

fn push_url_hint_row(rows: &mut Vec<StyledRow>, pad: usize, inner_w: usize, url: &str, dim: Style) {
    let trimmed = url.trim();
    let click_label = if cfg!(target_os = "macos") {
        "Cmd+click to open"
    } else {
        "Ctrl+click to open"
    };
    let tail = " · Ctrl+Y copy URL · drag/double-click URL to select";
    let mut parts = Vec::new();
    let click_text = truncate_to_width(click_label, inner_w, "…");
    let click_w = display_width(&click_text);
    let click_span = if is_web_url(trimmed) {
        StyledSpan::with_hyperlink(click_text, dim, trimmed)
    } else {
        StyledSpan::new(click_text, dim)
    };
    parts.push((click_span, CopySpanKind::Decoration));
    let rem = inner_w.saturating_sub(click_w);
    if rem > 0 {
        let clipped_tail = truncate_to_width(tail, rem, "…");
        if !clipped_tail.is_empty() {
            parts.push((StyledSpan::new(clipped_tail, dim), CopySpanKind::Decoration));
        }
    }
    rows.push(inline_row_parts(pad, parts, RowBreakKind::HardNewline));
}

fn visible_input_tail(display_text: &str, max_cols: usize) -> String {
    if display_width(display_text) <= max_cols {
        return display_text.to_string();
    }
    let mut rev_chars = Vec::new();
    let mut w = 0usize;
    for ch in display_text.chars().rev() {
        let cw = display_width(&ch.to_string()).max(1);
        if w + cw > max_cols {
            break;
        }
        w += cw;
        rev_chars.push(ch);
    }
    rev_chars.into_iter().rev().collect()
}

impl AuthLoginModal {
    pub fn pick_provider_choices(providers: Vec<AuthProviderChoice>) -> Self {
        new_auth_modal(AuthLoginPhase::PickProvider {
            providers,
            selected: 0,
        })
    }

    pub fn api_key(provider: impl Into<String>, prompt: impl Into<String>) -> Self {
        new_auth_modal(AuthLoginPhase::ApiKey {
            provider: provider.into(),
            login_id: None,
            prompt: prompt.into(),
            input: TextField::secret(),
        })
    }

    pub fn api_key_with_login_id(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        new_auth_modal(AuthLoginPhase::ApiKey {
            provider: provider.into(),
            login_id: Some(login_id.into()),
            prompt: prompt.into(),
            input: TextField::secret(),
        })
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
        new_auth_modal(AuthLoginPhase::OAuth {
            provider: provider.into(),
            login_id: login_id.into(),
            auth_url: auth_url.into(),
            instructions: instructions.into(),
            manual_code: TextField::single_line(),
        })
    }

    pub fn device_code(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        user_code: impl Into<String>,
        verification_url: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        new_auth_modal(AuthLoginPhase::DeviceCode {
            provider: provider.into(),
            login_id: login_id.into(),
            user_code: user_code.into(),
            verification_url: verification_url.into(),
            status: status.into(),
        })
    }

    pub fn progress(
        provider: impl Into<String>,
        login_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        new_auth_modal(AuthLoginPhase::Progress {
            provider: provider.into(),
            login_id: login_id.into(),
            message: message.into(),
        })
    }

    pub fn accepts_text_input(&self) -> bool {
        matches!(self.phase, AuthLoginPhase::ApiKey { .. } | AuthLoginPhase::OAuth { .. })
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
        self.drag_anchor = None;
        self.dragging = false;
    }

    pub fn extract_selection(&self) -> Option<String> {
        let range = self.selection?;
        SelectionExtractor::extract(&self.last_rows, range)
    }

    pub fn select_url(&mut self) -> Option<String> {
        let (start, end) = self.url_row_range?;
        if end <= start || end > self.last_rows.len() {
            return None;
        }
        let last_w = self.last_rows[end - 1].display_width().max(1);
        self.selection = Some(SelectionRange::new(start, 0, end - 1, last_w));
        self.extract_selection()
    }

    pub fn on_mouse_press(&mut self, x: u16, y: u16, click_count: u8) -> Option<String> {
        if !self.last_area.contains(x, y) || self.last_rows.is_empty() {
            self.clear_selection();
            return None;
        }
        let local_row = usize::from(y - self.last_area.y).min(self.last_rows.len().saturating_sub(1));
        let local_col = usize::from(x - self.last_area.x);
        if click_count >= 2 {
            self.dragging = false;
            self.drag_anchor = None;
            if self.url_row_range.is_some_and(|(s, e)| local_row >= s && local_row < e) {
                return self.select_url();
            }
            let row_w = self.last_rows[local_row].display_width();
            if row_w > 0 {
                self.selection = Some(SelectionRange::new(local_row, 0, local_row, row_w));
                return self.extract_selection();
            }
            self.selection = None;
            return None;
        }
        self.selection = None;
        self.drag_anchor = Some(SelectionPoint {
            row: local_row,
            col: local_col,
        });
        self.dragging = true;
        None
    }

    pub fn on_mouse_drag(&mut self, x: u16, y: u16) {
        if !self.dragging || self.last_area.is_empty() || self.last_rows.is_empty() {
            return;
        }
        let max_row = self.last_rows.len().saturating_sub(1);
        let (local_row, local_col) = if y >= self.last_area.bottom() {
            (max_row, usize::from(self.last_area.width))
        } else {
            let cy = y.clamp(self.last_area.y, self.last_area.bottom().saturating_sub(1));
            let r = usize::from(cy - self.last_area.y).min(max_row);
            let c = if x >= self.last_area.right() {
                usize::from(self.last_area.width)
            } else if x < self.last_area.x {
                0
            } else {
                usize::from(x - self.last_area.x)
            };
            (r, c)
        };
        if let Some(anchor) = self.drag_anchor {
            let cur = SelectionPoint {
                row: local_row,
                col: local_col,
            };
            if anchor != cur {
                let (s, e) = if cur > anchor { (anchor, cur) } else { (cur, anchor) };
                self.selection = Some(SelectionRange {
                    start: s,
                    end: SelectionPoint {
                        row: e.row,
                        col: (e.col + 1).min(usize::from(self.last_area.width)),
                    },
                });
            }
        }
    }

    pub fn on_mouse_release(&mut self) -> bool {
        let was_dragging = self.dragging;
        self.dragging = false;
        self.drag_anchor = None;
        was_dragging
    }

    pub fn provider_at_point(&self, x: u16, y: u16) -> Option<usize> {
        let AuthLoginPhase::PickProvider { providers, .. } = &self.phase else {
            return None;
        };
        if !self.last_area.contains(x, y) {
            return None;
        }
        let (start, end) = self.provider_row_range?;
        let local_row = usize::from(y - self.last_area.y);
        if local_row < start || local_row >= end {
            return None;
        }
        let idx = self.provider_window_start + (local_row - start);
        (idx < providers.len()).then_some(idx)
    }

    pub fn hyperlink_at_point(&self, x: u16, y: u16) -> Option<&str> {
        if !self.last_area.contains(x, y) {
            return None;
        }
        let local_row = usize::from(y - self.last_area.y);
        let local_col = usize::from(x - self.last_area.x);
        let row = self.last_rows.get(local_row)?;
        let mut col = 0usize;
        for span in &row.cells {
            let w = span.display_width();
            if local_col >= col && local_col < col + w {
                return span.hyperlink.as_deref();
            }
            col += w;
        }
        None
    }

    pub fn scroll_providers(&mut self, delta: isize) -> bool {
        let AuthLoginPhase::PickProvider { providers, selected } = &mut self.phase else {
            return false;
        };
        if providers.is_empty() {
            return false;
        }
        let max_idx = providers.len().saturating_sub(1);
        let next = if delta < 0 {
            selected.saturating_sub(delta.unsigned_abs())
        } else {
            selected.saturating_add(delta as usize).min(max_idx)
        };
        let changed = next != *selected;
        *selected = next;
        changed
    }

    pub fn desired_inline_height(&self, width: u16, max_height: u16, theme: &Theme) -> u16 {
        let cap = max_height.max(1);
        (self.build_inline_layout(width, cap, theme).rows.len() as u16).clamp(1, cap)
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        self.clear_selection();
        match &mut self.phase {
            AuthLoginPhase::ApiKey { input, .. } => input.insert_str_nonempty(text),
            AuthLoginPhase::OAuth { manual_code, .. } => manual_code.insert_str_nonempty(text),
            AuthLoginPhase::PickProvider { .. }
            | AuthLoginPhase::DeviceCode { .. }
            | AuthLoginPhase::Progress { .. } => false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SelectorOutcome<AuthLoginAction> {
        if key.is_ctrl('c')
            && let Some(copied) = self.extract_selection()
        {
            self.clear_selection();
            return SelectorOutcome::Action(AuthLoginAction::CopySelection(copied));
        }
        if (key.code == KeyCode::Esc && key.modifiers.is_empty()) || key.is_ctrl('c') {
            self.clear_selection();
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
                        self.selection = None;
                        *selected = selected.saturating_sub(1);
                        return SelectorOutcome::Handled;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.selection = None;
                        *selected = (*selected + 1).min(providers.len().saturating_sub(1));
                        return SelectorOutcome::Handled;
                    }
                    KeyCode::Enter if key.modifiers.is_empty() => {
                        if let Some(choice) = providers.get(*selected) {
                            self.selection = None;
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
                    self.selection = None;
                    return SelectorOutcome::Action(AuthLoginAction::SubmitApiKey {
                        provider: provider.clone(),
                        api_key: key_val,
                    });
                }
                if input.handle_key(key) {
                    self.selection = None;
                    return SelectorOutcome::Handled;
                }
            }
            AuthLoginPhase::OAuth { login_id, auth_url, manual_code, .. } => {
                if key.is_ctrl('y') || key.is_ctrl('x') {
                    return SelectorOutcome::Action(AuthLoginAction::CopyUrl(auth_url.clone()));
                }
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let code = manual_code.text().trim().to_string();
                    if code.is_empty() {
                        return SelectorOutcome::Handled;
                    }
                    self.selection = None;
                    return SelectorOutcome::Action(AuthLoginAction::SubmitOAuthCode {
                        login_id: login_id.clone(),
                        code,
                    });
                }
                if manual_code.handle_key(key) {
                    self.selection = None;
                    return SelectorOutcome::Handled;
                }
            }
            AuthLoginPhase::DeviceCode { verification_url, .. } => {
                if key.is_ctrl('y') || key.is_ctrl('x') {
                    return SelectorOutcome::Action(AuthLoginAction::CopyUrl(verification_url.clone()));
                }
            }
            AuthLoginPhase::Progress { .. } => {}
        }
        SelectorOutcome::Ignored
    }

    fn build_inline_layout(&self, width: u16, max_height: u16, theme: &Theme) -> InlineAuthLayout {
        let w = usize::from(width.max(1));
        let max_h = usize::from(max_height.max(1));
        let pad = usize::from(width >= 4);
        let inner_w = w.saturating_sub(pad * 2).max(1);
        let border_style = theme.fg(ThemeToken::Border);
        let text_s = theme.fg(ThemeToken::Text);
        let accent = theme.fg(ThemeToken::Accent).bold();
        let url_style = theme.fg(ThemeToken::Accent);
        let warn_s = theme.fg(ThemeToken::Warning);
        let dim = theme.fg(ThemeToken::Dim);

        let title = match &self.phase {
            AuthLoginPhase::PickProvider { .. } => "Login · Select Provider".to_string(),
            AuthLoginPhase::ApiKey { provider, .. } => format!("Login · {provider}"),
            AuthLoginPhase::OAuth { provider, .. } => format!("OAuth Login · {provider}"),
            AuthLoginPhase::DeviceCode { provider, .. } => format!("Device Login · {provider}"),
            AuthLoginPhase::Progress { provider, .. } => format!("Authenticating · {provider}"),
        };

        let mut content: Vec<StyledRow> = Vec::new();
        let mut url_row_range: Option<(usize, usize)> = None;
        let mut provider_row_range: Option<(usize, usize)> = None;
        let mut provider_window_start = 0usize;
        let mut cursor: Option<(u16, u16)> = None;

        push_decor_line(&mut content, pad, inner_w, &title, accent);

        match &self.phase {
            AuthLoginPhase::PickProvider { providers, selected } => {
                push_decor_line(
                    &mut content,
                    pad,
                    inner_w,
                    "Select a provider (↑/↓ select · Enter login · Esc cancel):",
                    dim,
                );
                let visible_cap = max_h.saturating_sub(4).clamp(1, 8);
                let visible = visible_cap.min(providers.len());
                let start = selected.saturating_sub(visible.saturating_sub(1));
                provider_window_start = start;
                let row_start = content.len();
                for idx in start..(start + visible).min(providers.len()) {
                    let is_sel = idx == *selected;
                    let prefix = if is_sel { "> " } else { "  " };
                    let choice = &providers[idx];
                    let label = match choice.login_label.as_deref().filter(|s| !s.is_empty()) {
                        Some(label) => format!("{} — {label}", choice.id),
                        None => choice.display_label.clone(),
                    };
                    let clipped = truncate_to_width(&label, inner_w.saturating_sub(2).max(1), "…");
                    let st = if is_sel { accent } else { text_s };
                    content.push(inline_row_parts(
                        pad,
                        vec![
                            (StyledSpan::new(prefix, st), CopySpanKind::Decoration),
                            (StyledSpan::new(clipped.clone(), st), CopySpanKind::Literal(clipped)),
                        ],
                        RowBreakKind::HardNewline,
                    ));
                }
                provider_row_range = Some((row_start, content.len()));
            }
            AuthLoginPhase::ApiKey { prompt, input, .. } => {
                let _ = push_wrapped_rows(&mut content, pad, inner_w, prompt, dim, true, None);
                let masked = visible_input_tail(&input.display_text(), inner_w.saturating_sub(2).max(1));
                let cur_x = (pad + 2 + display_width(&masked)).min(w.saturating_sub(1)) as u16;
                cursor = Some((cur_x, content.len() as u16));
                content.push(inline_row_parts(
                    pad,
                    vec![
                        (StyledSpan::new("> ", accent), CopySpanKind::Decoration),
                        (StyledSpan::new(masked, text_s), CopySpanKind::Decoration),
                    ],
                    RowBreakKind::HardNewline,
                ));
                push_decor_line(&mut content, pad, inner_w, "(Enter submit · Esc cancel)", dim);
            }
            AuthLoginPhase::OAuth { auth_url, instructions, manual_code, .. } => {
                let _ = push_wrapped_rows(&mut content, pad, inner_w, instructions, warn_s, true, None);
                url_row_range = push_wrapped_url_rows(&mut content, pad, inner_w, auth_url, url_style);
                if url_row_range.is_some() {
                    push_url_hint_row(&mut content, pad, inner_w, auth_url, dim);
                }
                let shown_code = visible_input_tail(&manual_code.display_text(), inner_w.saturating_sub(6).max(1));
                let cur_x = (pad + 6 + display_width(&shown_code)).min(w.saturating_sub(1)) as u16;
                cursor = Some((cur_x, content.len() as u16));
                content.push(inline_row_parts(
                    pad,
                    vec![
                        (StyledSpan::new("Code: ", dim), CopySpanKind::Decoration),
                        (StyledSpan::new(shown_code.clone(), text_s), CopySpanKind::Literal(shown_code)),
                    ],
                    RowBreakKind::HardNewline,
                ));
                if content.len() + 3 <= max_h {
                    push_decor_line(&mut content, pad, inner_w, "(Enter submit · Esc cancel)", dim);
                }
            }
            AuthLoginPhase::DeviceCode { user_code, verification_url, status, .. } => {
                content.push(inline_row_parts(
                    pad,
                    vec![
                        (StyledSpan::new("Enter code: ", dim), CopySpanKind::Decoration),
                        (StyledSpan::new(user_code.clone(), warn_s.bold()), CopySpanKind::Literal(user_code.clone())),
                    ],
                    RowBreakKind::HardNewline,
                ));
                url_row_range = push_wrapped_url_rows(&mut content, pad, inner_w, verification_url, url_style);
                if url_row_range.is_some() {
                    push_url_hint_row(&mut content, pad, inner_w, verification_url, dim);
                }
                let status_line = if status.is_empty() {
                    "(Esc cancel)".to_string()
                } else {
                    format!("{status} · Esc cancel")
                };
                let _ = push_wrapped_rows(&mut content, pad, inner_w, &status_line, dim, false, None);
            }
            AuthLoginPhase::Progress { message, .. } => {
                let _ = push_wrapped_rows(&mut content, pad, inner_w, message, text_s, true, None);
                push_decor_line(&mut content, pad, inner_w, "(Esc cancel)", dim);
            }
        }

        let rule_row = StyledRow::decoration(
            vec![StyledSpan::new("─".repeat(w), border_style)],
            RowBreakKind::BlockBoundary,
        );
        let mut rows = Vec::with_capacity(content.len() + 2);
        let top_offset = if max_h >= content.len() + 2 {
            rows.push(rule_row.clone());
            rows.extend(content);
            rows.push(rule_row);
            1usize
        } else if max_h >= content.len() + 1 {
            rows.push(rule_row);
            rows.extend(content);
            1usize
        } else {
            rows.extend(content);
            rows.truncate(max_h);
            0usize
        };

        let total_rows = rows.len();
        let clamp_range = |r: Option<(usize, usize)>| {
            r.and_then(|(s, e)| {
                let ns = s + top_offset;
                let ne = (e + top_offset).min(total_rows);
                (ns < ne).then_some((ns, ne))
            })
        };
        let shifted_cursor = cursor.and_then(|(cx, cy)| {
            let ny = usize::from(cy) + top_offset;
            (ny < total_rows).then_some((cx, ny as u16))
        });

        InlineAuthLayout {
            rows,
            url_row_range: clamp_range(url_row_range),
            provider_row_range: clamp_range(provider_row_range),
            provider_window_start,
            cursor: shifted_cursor,
        }
    }

    fn paint_inline_layout(&self, buf: &mut CellBuffer, clip: Rect, theme: &Theme) -> InlineAuthLayout {
        buf.fill_rect(clip, ' ', Style::default());
        let layout = self.build_inline_layout(clip.width, clip.height, theme);
        buf.paint_rows(&layout.rows, clip, 0);
        if let Some(sel) = self.selection {
            buf.apply_selection_highlight(sel, clip, SelectionHighlight::ReverseVideo);
        }
        layout
    }

    pub fn render_inline(&mut self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> Option<(u16, u16)> {
        let clip = area.intersect(buf.bounds());
        if clip.is_empty() {
            self.last_area = Rect::default();
            self.last_rows.clear();
            self.url_row_range = None;
            self.provider_row_range = None;
            return None;
        }
        let layout = self.paint_inline_layout(buf, clip, theme);
        self.last_area = clip;
        self.last_rows = layout.rows;
        self.url_row_range = layout.url_row_range;
        self.provider_row_range = layout.provider_row_range;
        self.provider_window_start = layout.provider_window_start;
        layout.cursor.map(|(cx, cy)| (clip.x + cx, clip.y + cy))
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) {
        let clip = area.intersect(buf.bounds());
        if !clip.is_empty() {
            let _ = self.paint_inline_layout(buf, clip, theme);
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

    pub fn desired_inline_height(&self, max_height: u16) -> u16 {
        (self.credentials.len().max(1) as u16 + 3)
            .clamp(4, 14)
            .min(max_height.max(1))
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        Rect::new(area.x, area.y, area.width, self.desired_inline_height(area.height))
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
        let inner = draw_inline_panel(
            buf,
            area,
            "Logout Provider",
            Some("Enter remove · Esc cancel"),
            ThemeToken::BorderAccent,
            theme,
        );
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
