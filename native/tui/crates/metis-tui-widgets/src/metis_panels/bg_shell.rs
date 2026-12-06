use metis_tui_render::{
    CellBuffer, Rect, RowBreakKind, SanitizeMode, StyledRow, StyledSpan, Theme, ThemeToken,
    sanitize_untrusted, truncate_to_width,
};

use crate::input::{KeyEvent, MouseEvent, MouseKind};
use crate::ui::{paint_rows_clamped, wrap_step};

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

    pub fn trigger_toggle(&mut self) -> Option<BgShellAction> {
        if self.sessions.is_empty() {
            return None;
        }
        self.folded = !self.folded;
        Some(BgShellAction::ToggledFold(self.folded))
    }

    pub fn trigger_step(&mut self, delta: isize) -> Option<BgShellAction> {
        if self.sessions.is_empty() {
            return None;
        }
        let idx = self.resolve_active_index()?;
        let next = wrap_step(idx, self.sessions.len(), delta);
        let id = self.sessions[next].id;
        self.active_session_id = Some(id);
        Some(BgShellAction::SelectedSession(id))
    }

    pub fn trigger_close(&mut self) -> Option<BgShellAction> {
        if self.sessions.is_empty() {
            return None;
        }
        let idx = self.resolve_active_index()?;
        Some(BgShellAction::CloseSession(self.sessions[idx].id))
    }

    /// Handle `alt+w` (toggle fold), `alt+q` (prev), `alt+e` (next), `alt+r` (close).
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<BgShellAction> {
        if key.is_alt('w') {
            return self.trigger_toggle();
        }
        if key.is_alt('q') {
            return self.trigger_step(-1);
        }
        if key.is_alt('e') {
            return self.trigger_step(1);
        }
        if key.is_alt('r') {
            return self.trigger_close();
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
        let accent = theme.fg(ThemeToken::Accent);
        let dim = theme.fg(ThemeToken::Dim);
        let muted = theme.fg(ThemeToken::Muted);
        let warn = theme.fg(ThemeToken::Warning);
        let ok = theme.fg(ThemeToken::Success);
        let err = theme.fg(ThemeToken::Error);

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
        let mut rows = vec![StyledRow::decoration(header_spans, RowBreakKind::HardNewline)];

        if !self.folded {
            let cmd = sanitize_untrusted(&active.command, SanitizeMode::SingleLine);
            rows.push(StyledRow::decoration(
                vec![
                    StyledSpan::new("│ $ ", muted),
                    StyledSpan::new(
                        truncate_to_width(&cmd, width.saturating_sub(4).min(120), "…"),
                        theme.fg(ThemeToken::Text),
                    ),
                ],
                RowBreakKind::HardNewline,
            ));

            let clean_tail = sanitize_untrusted(active.output_tail.trim_end(), SanitizeMode::Multiline);
            let tail_lines: Vec<&str> = clean_tail.lines().collect();
            if tail_lines.is_empty() {
                rows.push(StyledRow::decoration(
                    vec![
                        StyledSpan::new("│ ", muted),
                        StyledSpan::new("(no output yet)", dim),
                    ],
                    RowBreakKind::HardNewline,
                ));
            } else {
                let start = tail_lines.len().saturating_sub(6);
                for line in &tail_lines[start..] {
                    rows.push(StyledRow::decoration(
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
            rows.push(StyledRow::decoration(
                vec![
                    StyledSpan::new("│ ", muted),
                    StyledSpan::new(format!("session {} · updated {age} ago", active.id), dim),
                ],
                RowBreakKind::HardNewline,
            ));
        }

        rows.push(StyledRow::decoration(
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
        self.paint_precomputed(buf, area, &rows)
    }

    pub fn paint_precomputed(&mut self, buf: &mut CellBuffer, area: Rect, rows: &[StyledRow]) -> u16 {
        if area.is_empty() || rows.is_empty() {
            self.last_area = Rect::default();
            return 0;
        }
        let h = paint_rows_clamped(buf, area, rows);
        self.last_area = Rect::new(area.x, area.y, area.width, h);
        h
    }
}
