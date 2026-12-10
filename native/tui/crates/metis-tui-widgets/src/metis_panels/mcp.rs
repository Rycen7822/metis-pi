use metis_tui_render::{CellBuffer, Rect, SanitizeMode, Theme, ThemeToken, display_width, sanitize_untrusted};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind};
use crate::ui::{
    HitTarget, SelectorOutcome, centered_rect, draw_panel_box, handle_wheel_scroll, hit_test,
    paint_clipped, paint_hit_bar, paint_selectable_row, scroll_window, wrap_step,
};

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
    Logout { server: String },
    ToggleEnabled { server: String, enabled: bool },
    Refresh,
    Reload,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpHit {
    Row(usize),
    Reconnect,
    Auth,
    Logout,
    Toggle,
    Refresh,
    Reload,
}

#[derive(Debug, Clone)]
pub struct McpPanel {
    pub servers: Vec<McpServerItem>,
    pub errors: Vec<String>,
    pub busy_server: Option<String>,
    pub selected: usize,
    pub scroll: usize,
    pub show_tools: bool,
    hits: Vec<HitTarget<McpHit>>,
}

impl McpPanel {
    pub fn new(servers: Vec<McpServerItem>) -> Self {
        Self {
            servers,
            errors: Vec::new(),
            busy_server: None,
            selected: 0,
            scroll: 0,
            show_tools: false,
            hits: Vec::new(),
        }
    }

    pub fn modal_rect(&self, area: Rect) -> Rect {
        centered_rect(area, area.width.min(92), area.height.min(22))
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
        if key.code == KeyCode::Char('R') && !key.modifiers.ctrl && !key.modifiers.alt {
            return SelectorOutcome::Action(McpAction::Reload);
        }
        if key.is_plain_char('a') {
            return self.emit_auth();
        }
        if key.is_plain_char('x') {
            return self.emit_logout();
        }
        if key.is_plain_char('t') {
            return self.emit_toggle();
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Up if !self.servers.is_empty() => {
                    self.selected = wrap_step(self.selected, self.servers.len(), -1);
                    return SelectorOutcome::Handled;
                }
                KeyCode::Down if !self.servers.is_empty() => {
                    self.selected = wrap_step(self.selected, self.servers.len(), 1);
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
        if !self.servers.is_empty()
            && handle_wheel_scroll(event, &mut self.selected, self.servers.len().saturating_sub(1), 1)
        {
            return SelectorOutcome::Handled;
        }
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
            Some(McpHit::Logout) => self.emit_logout(),
            Some(McpHit::Toggle) => self.emit_toggle(),
            Some(McpHit::Refresh) => SelectorOutcome::Action(McpAction::Refresh),
            Some(McpHit::Reload) => SelectorOutcome::Action(McpAction::Reload),
            _ => SelectorOutcome::Ignored,
        }
    }

    fn emit_reconnect(&self) -> SelectorOutcome<McpAction> {
        self.selected_server().map_or(SelectorOutcome::Handled, |s| {
            SelectorOutcome::Action(McpAction::Reconnect { server: s.name.clone() })
        })
    }

    fn emit_remote_action(&self, make: impl FnOnce(String) -> McpAction) -> SelectorOutcome<McpAction> {
        self.selected_server().map_or(SelectorOutcome::Handled, |s| {
            if s.transport.eq_ignore_ascii_case("stdio") {
                return SelectorOutcome::Handled;
            }
            SelectorOutcome::Action(make(s.name.clone()))
        })
    }

    fn emit_auth(&self) -> SelectorOutcome<McpAction> {
        self.emit_remote_action(|server| McpAction::Authenticate { server })
    }

    fn emit_logout(&self) -> SelectorOutcome<McpAction> {
        self.emit_remote_action(|server| McpAction::Logout { server })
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
        let modal = self.modal_rect(area);
        let connected = self
            .servers
            .iter()
            .filter(|s| s.status == McpServerStatus::Connected)
            .count();
        let badge = match self.busy_server.as_deref() {
            Some(busy) if !busy.is_empty() => {
                format!("{connected}/{} connected · busy: {busy}", self.servers.len())
            }
            _ => format!("{connected}/{} connected", self.servers.len()),
        };
        let inner = draw_panel_box(buf, modal, "MCP Servers (/mcp)", Some(&badge), theme);
        if inner.is_empty() {
            return;
        }
        let text_s = theme.fg(ThemeToken::Text);
        let dim = theme.fg(ThemeToken::Dim);
        let accent = theme.fg(ThemeToken::Accent).bold();
        let sel_bg = theme.color(ThemeToken::SelectedBg);

        let error_h: u16 = u16::from(!self.errors.is_empty() && inner.height >= 4);
        let tool_preview_h: u16 = if self.show_tools { 3 } else { 0 };
        let list_h = usize::from(inner.height.saturating_sub(1 + tool_preview_h + error_h).max(1));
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
                let row_rect = Rect::new(inner.x, y, inner.width, 1);
                paint_selectable_row(buf, row_rect, &line, idx == self.selected, text_s, sel_bg);
                self.hits.push(HitTarget::new(row_rect, McpHit::Row(idx)));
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

        if error_h > 0
            && let Some(err) = self.errors.first()
        {
            let ey = inner.bottom().saturating_sub(1 + error_h);
            paint_clipped(
                buf,
                inner.x,
                ey,
                inner.width,
                &format!("! {}", sanitize_untrusted(err, SanitizeMode::SingleLine)),
                theme.fg(ThemeToken::Warning),
            );
        }

        let fy = inner.bottom().saturating_sub(1);
        let cx = paint_hit_bar(
            buf,
            inner.x,
            fy,
            inner.right(),
            &[
                ("[r Reconnect]", accent, McpHit::Reconnect),
                ("[a Login]", accent, McpHit::Auth),
                ("[x Logout]", accent, McpHit::Logout),
                ("[t Toggle]", accent, McpHit::Toggle),
                ("[R Reload]", accent, McpHit::Reload),
                ("[Ctrl+R Refresh]", accent, McpHit::Refresh),
            ],
            &mut self.hits,
        );
        let rem = inner.right().saturating_sub(cx);
        if rem > display_width("Esc close") as u16 {
            paint_clipped(buf, cx, fy, rem, "Esc close", dim);
        }
    }
}
