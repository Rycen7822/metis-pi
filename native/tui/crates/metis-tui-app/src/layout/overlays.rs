use metis_tui_protocol::{BootDecisionKind, DecisionKind};
use metis_tui_render::{
    CellBuffer, MarkdownOptions, Rect, Style, StyledRow, Theme, ThemeToken,
    parse_ansi_line_clipped, render_markdown,
};
use metis_tui_visual::VisualMarkdownHooks;
use metis_tui_widgets::{centered_rect, draw_inline_panel, draw_panel_box};

use crate::modals::{
    ActiveSelector, BootDecisionModal, DecisionModal, ExtCustomOverlay, ModalStack,
    NativeOverlayView,
};
use crate::panels::{ActiveMetisPanel, MetisOverlayEntry};

use super::truncate_to_width;

pub(super) fn inline_dock_height(
    modals: &ModalStack,
    width: u16,
    max_height: u16,
    theme: &Theme,
) -> u16 {
    let cap = max_height.max(1);
    if let Some(boot) = &modals.boot {
        if boot.resume.is_some() {
            return 0;
        }
        return (6 + boot.payload.options.len() as u16).clamp(7, 16).min(cap);
    }
    if let Some(q) = &modals.questionnaire
        && !q.collapsed
    {
        return q.desired_inline_height(cap);
    }
    if let Some(decision) = modals.decisions.last() {
        let desired = if decision.is_form_like() {
            (5 + decision.payload.fields.len() as u16 * 2).clamp(7, 18)
        } else if !decision.payload.options.is_empty() {
            (5 + decision.payload.options.len() as u16).clamp(6, 16)
        } else if decision.payload.kind == DecisionKind::Editor {
            12
        } else {
            7
        };
        return desired.min(cap);
    }
    if let Some(selector) = &modals.selector {
        return match selector {
            ActiveSelector::Resume(_) => 0,
            ActiveSelector::AuthLogin(a) => a.desired_inline_height(width, cap, theme),
            ActiveSelector::Model(m) => m.desired_inline_height(cap),
            ActiveSelector::Thinking(t) => t.desired_inline_height(cap),
            ActiveSelector::ScopedModels(s) => s.desired_inline_height(cap),
            ActiveSelector::Tree(t) => t.desired_inline_height(cap),
            ActiveSelector::Settings(s) => s.desired_inline_height(cap),
            ActiveSelector::Logout(l) => l.desired_inline_height(cap),
            ActiveSelector::Hotkeys(h) => (h.entries.len().max(1) as u16 + 4).clamp(6, 18).min(cap),
            ActiveSelector::SessionStats(s) => (s.line_count() as u16 + 3).clamp(6, 18).min(cap),
            ActiveSelector::Trust { .. } => 8.min(cap),
            ActiveSelector::Changelog { lines, .. } => (lines.len().max(1) as u16 + 3).clamp(6, 18).min(cap),
        };
    }
    if let Some(idx) = modals.top_visible_overlay_index()
        && let Some(entry) = modals.overlays.get(idx)
        && let ActiveMetisPanel::ExtCustom(ov) = &entry.panel
        && !ov.overlay
        && !ov.hidden
    {
        return (ov.lines.len().max(1) as u16).min(cap);
    }
    0
}

pub(super) fn paint_inline_dock(
    buf: &mut CellBuffer,
    rect: Rect,
    modals: &mut ModalStack,
    theme: &Theme,
) -> Option<(u16, u16)> {
    if rect.is_empty() {
        return None;
    }
    if let Some(boot) = &mut modals.boot {
        if boot.resume.is_none() {
            paint_boot_inline(buf, rect, boot, theme);
        }
        return None;
    }
    if let Some(q) = &mut modals.questionnaire
        && !q.collapsed
    {
        q.render(buf, rect, theme);
        return None;
    }
    if let Some(decision) = modals.active_decision_mut() {
        paint_decision_inline(buf, rect, decision, theme);
        return None;
    }
    if let Some(selector) = &mut modals.selector {
        return match selector {
            ActiveSelector::Resume(_) => None,
            ActiveSelector::AuthLogin(a) => a.render_inline(buf, rect, theme),
            ActiveSelector::Model(m) => { m.render(buf, rect, theme); None }
            ActiveSelector::Thinking(t) => { t.render(buf, rect, theme); None }
            ActiveSelector::ScopedModels(s) => { s.render(buf, rect, theme); None }
            ActiveSelector::Tree(t) => { t.render(buf, rect, theme); None }
            ActiveSelector::Settings(s) => { s.render(buf, rect, theme); None }
            ActiveSelector::Logout(l) => { l.render(buf, rect, theme); None }
            ActiveSelector::Hotkeys(h) => { h.render(buf, rect, theme); None }
            ActiveSelector::SessionStats(s) => { s.render(buf, rect, theme); None }
            ActiveSelector::Trust { cwd, current_trusted, selected } => {
                paint_trust_inline(buf, rect, cwd, *current_trusted, *selected, theme);
                None
            }
            ActiveSelector::Changelog { title, lines, scroll } => {
                paint_text_lines_inline(buf, rect, title, lines, *scroll, theme);
                None
            }
        };
    }
    if let Some(entry) = modals.top_visible_overlay_mut()
        && let ActiveMetisPanel::ExtCustom(ov) = &mut entry.panel
        && !ov.overlay
        && !ov.hidden
    {
        paint_ext_custom_inline(buf, rect, ov, theme);
    }
    None
}

fn paint_boot_inline(
    buf: &mut CellBuffer,
    rect: Rect,
    modal: &mut BootDecisionModal,
    theme: &Theme,
) {
    let border_tok = if modal.is_trust() {
        ThemeToken::Warning
    } else {
        ThemeToken::BorderAccent
    };
    let inner = draw_inline_panel(buf, rect, &modal.payload.title, None, border_tok, theme);
    if inner.is_empty() {
        return;
    }
    let inner_w = usize::from(inner.width);
    let mut y = inner.y;
    let cwd_line = format!("Directory: {}", modal.payload.canonical_cwd);
    buf.write_str(
        inner.x,
        y,
        inner.right(),
        &truncate_to_width(&cwd_line, inner_w),
        theme.fg(ThemeToken::Accent).bold(),
        None,
    );
    y += 1;
    if y < inner.bottom() {
        if modal.payload.kind == BootDecisionKind::Trust {
            buf.write_str(
                inner.x,
                y,
                inner.right(),
                &truncate_to_width("Untrusted project resources require explicit approval.", inner_w),
                theme.fg(ThemeToken::Warning),
                None,
            );
            y += 1;
        } else if let Some(msg) = &modal.payload.message {
            buf.write_str(
                inner.x,
                y,
                inner.right(),
                &truncate_to_width(msg, inner_w),
                theme.fg(ThemeToken::Muted),
                None,
            );
            y += 1;
        }
    }
    let max_opt_rows = usize::from(inner.bottom().saturating_sub(y + 1)).max(1);
    let total_opts = modal.payload.options.len();
    let scroll_start = if total_opts <= max_opt_rows {
        0
    } else {
        modal.selected.saturating_sub(max_opt_rows / 2).min(total_opts - max_opt_rows)
    };
    for (idx, opt) in modal.payload.options.iter().enumerate().skip(scroll_start).take(max_opt_rows) {
        if y >= inner.bottom().saturating_sub(1) {
            break;
        }
        let is_sel = idx == modal.selected;
        let style = if is_sel {
            theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::SelectedBg)).bold()
        } else if opt.destructive {
            theme.fg(ThemeToken::Error)
        } else {
            theme.fg(ThemeToken::Text)
        };
        buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', style);
        let prefix = if is_sel { "▸ " } else { "  " };
        let label = match &opt.description {
            Some(desc) if !desc.is_empty() && !desc.starts_with('{') => {
                format!("{prefix}{}. {} — {desc}", idx + 1, opt.label)
            }
            _ => format!("{prefix}{}. {}", idx + 1, opt.label),
        };
        buf.write_str(inner.x, y, inner.right(), &truncate_to_width(&label, inner_w), style, None);
        y += 1;
    }
    if inner.height >= 2 {
        buf.write_str(
            inner.x,
            inner.bottom() - 1,
            inner.right(),
            &truncate_to_width("↑/↓ select · Enter confirm · Esc cancel (fail-closed)", inner_w),
            theme.fg(ThemeToken::Dim),
            None,
        );
    }
}

pub(super) fn paint_boot_fullscreen_resume(
    buf: &mut CellBuffer,
    content: Rect,
    modal: &mut BootDecisionModal,
    theme: &Theme,
) -> Rect {
    if let Some(resume) = &mut modal.resume {
        resume.render_fullscreen(buf, content, theme);
        return content;
    }
    Rect::default()
}

fn paint_decision_inline(
    buf: &mut CellBuffer,
    rect: Rect,
    modal: &mut DecisionModal,
    theme: &Theme,
) {
    modal.last_modal_rect = rect;
    let border_tok = if matches!(modal.payload.kind, DecisionKind::Permission | DecisionKind::Confirm) {
        ThemeToken::Warning
    } else {
        ThemeToken::BorderAccent
    };
    let inner = draw_inline_panel(buf, rect, &modal.payload.title, None, border_tok, theme);
    if inner.is_empty() {
        return;
    }
    let has_preview = modal
        .payload
        .options
        .get(modal.selected_option)
        .and_then(|o| o.preview_markdown.as_ref())
        .is_some();
    let inner_w = usize::from(inner.width);
    let mut y = inner.y;
    let footer_y = inner.bottom() - 1;

    if let Some(msg) = &modal.payload.message
        && y < footer_y
    {
        buf.write_str(
            inner.x,
            y,
            inner.right(),
            &truncate_to_width(msg, inner_w),
            theme.fg(ThemeToken::Muted),
            None,
        );
        y += 1;
    }

    if modal.is_form_like() {
        modal.last_list_y = y;
        modal.last_list_h = footer_y.saturating_sub(y);
        for (idx, field) in modal.payload.fields.iter().enumerate() {
            if y >= footer_y {
                break;
            }
            let active = idx == modal.active_field;
            let req = if field.required { "*" } else { "" };
            let val = modal.display_value_for_field(idx, field);
            let line = format!("{}{}{}: {}", if active { "▸ " } else { "  " }, field.label, req, val);
            let style = if active {
                theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::SelectedBg)).bold()
            } else {
                theme.fg(ThemeToken::Text)
            };
            buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', style);
            buf.write_str(inner.x, y, inner.right(), &truncate_to_width(&line, inner_w), style, None);
            y += 1;
        }
        if let Some(err) = &modal.validation_error
            && y < footer_y
        {
            buf.write_str(inner.x, y, inner.right(), &truncate_to_width(err, inner_w), theme.fg(ThemeToken::Error), None);
        }
        buf.write_str(
            inner.x,
            footer_y,
            inner.right(),
            &truncate_to_width("Tab next field · ↑/↓ option · Enter submit · Esc cancel", inner_w),
            theme.fg(ThemeToken::Dim),
            None,
        );
        return;
    }

    match modal.payload.kind {
        DecisionKind::Confirm | DecisionKind::Permission => {
            modal.last_confirm_y = y;
            let no_style = if !modal.confirm_yes {
                theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::SelectedBg)).bold()
            } else {
                theme.fg(ThemeToken::Muted)
            };
            let yes_style = if modal.confirm_yes {
                theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::Success)).bold()
            } else {
                theme.fg(ThemeToken::Muted)
            };
            buf.write_str(rect.x + 4, y, inner.right(), " [ No ] ", no_style, None);
            buf.write_str(rect.x + 15, y, inner.right(), " [ Yes ] ", yes_style, None);
            buf.write_str(
                inner.x,
                footer_y,
                inner.right(),
                &truncate_to_width("y/n or Tab toggle · Enter confirm · Esc deny", inner_w),
                theme.fg(ThemeToken::Dim),
                None,
            );
        }
        DecisionKind::Select => {
            let list_w = if has_preview { inner.width / 2 } else { inner.width };
            let list_h = usize::from(footer_y.saturating_sub(y).max(1));
            modal.last_list_y = y;
            modal.last_list_h = list_h as u16;
            let total = modal.payload.options.len();
            modal.select_scroll = metis_tui_widgets::scroll_window(
                total,
                modal.selected_option,
                list_h,
                modal.select_scroll,
            );
            for dy in 0..list_h {
                let idx = modal.select_scroll + dy;
                let Some(opt) = modal.payload.options.get(idx) else {
                    break;
                };
                let row_y = y + dy as u16;
                let is_sel = idx == modal.selected_option;
                let style = if is_sel {
                    theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::SelectedBg)).bold()
                } else {
                    theme.fg(ThemeToken::Text)
                };
                buf.fill_rect(Rect::new(inner.x, row_y, list_w, 1), ' ', style);
                let line = format!("{}{}", if is_sel { "▸ " } else { "  " }, opt.label);
                buf.write_str(
                    inner.x,
                    row_y,
                    inner.x + list_w,
                    &truncate_to_width(&line, usize::from(list_w)),
                    style,
                    None,
                );
            }
            if has_preview
                && let Some(md) = modal
                    .payload
                    .options
                    .get(modal.selected_option)
                    .and_then(|o| o.preview_markdown.as_deref())
            {
                let px = inner.x + list_w + 1;
                let pw = inner.right().saturating_sub(px).max(4);
                let ph = footer_y.saturating_sub(y);
                let hooks = VisualMarkdownHooks::enabled();
                let md_rows = render_markdown(md, usize::from(pw), theme, &MarkdownOptions::default(), &hooks);
                buf.paint_rows(&md_rows, Rect::new(px, y, pw, ph), 0);
            }
            let hint = if total > list_h {
                format!("({}/{}) ↑/↓ select · Enter choose · Esc cancel", modal.selected_option + 1, total)
            } else {
                "↑/↓ select · Enter choose · Esc cancel".to_string()
            };
            buf.write_str(inner.x, footer_y, inner.right(), &truncate_to_width(&hint, inner_w), theme.fg(ThemeToken::Dim), None);
        }
        DecisionKind::Input | DecisionKind::Editor | DecisionKind::Unknown(_) => {
            let bg = theme.color(ThemeToken::UserMessageBg);
            let area_h = if modal.payload.kind == DecisionKind::Editor {
                footer_y.saturating_sub(y).max(1)
            } else {
                1
            };
            buf.fill_rect(Rect::new(inner.x, y, inner.width, area_h), ' ', theme.fg(ThemeToken::Text).bg(bg));
            if modal.text_input.is_empty() {
                let placeholder = modal.payload.placeholder.as_deref().unwrap_or("");
                buf.write_str(
                    inner.x + 1,
                    y,
                    inner.right(),
                    &truncate_to_width(placeholder, inner_w.saturating_sub(1)),
                    theme.fg(ThemeToken::Dim).bg(bg),
                    None,
                );
                buf.write_str(inner.x + 1, y, inner.right(), "▌", theme.fg(ThemeToken::Accent).bg(bg), None);
            } else {
                let cur = modal.text_cursor.min(modal.text_input.len());
                let before = &modal.text_input[..cur];
                let cursor_line = before.bytes().filter(|&b| b == b'\n').count();
                let mut all_lines: Vec<String> = modal.text_input.split('\n').map(ToString::to_string).collect();
                let cur_col_bytes = before.rfind('\n').map_or(before.len(), |p| before.len() - p - 1);
                if let Some(l) = all_lines.get_mut(cursor_line) {
                    let ins = cur_col_bytes.min(l.len());
                    if l.is_char_boundary(ins) {
                        l.insert(ins, '│');
                    }
                }
                let vis_h = usize::from(area_h);
                modal.editor_scroll = metis_tui_widgets::scroll_window(
                    all_lines.len(),
                    cursor_line,
                    vis_h,
                    modal.editor_scroll,
                );
                for (i, line) in all_lines.iter().skip(modal.editor_scroll).take(vis_h).enumerate() {
                    buf.write_str(
                        inner.x + 1,
                        y + i as u16,
                        inner.right(),
                        &truncate_to_width(line, inner_w.saturating_sub(1)),
                        theme.fg(ThemeToken::Text).bg(bg),
                        None,
                    );
                }
            }
            let hint = if modal.payload.kind == DecisionKind::Editor {
                "Enter submit · Shift+Enter newline · Esc cancel"
            } else {
                "Enter submit · Esc cancel"
            };
            buf.write_str(inner.x, footer_y, inner.right(), &truncate_to_width(hint, inner_w), theme.fg(ThemeToken::Dim), None);
        }
        DecisionKind::Form | DecisionKind::Questionnaire => {}
    }
}

fn paint_trust_inline(
    buf: &mut CellBuffer,
    rect: Rect,
    cwd: &str,
    current_trusted: bool,
    selected: usize,
    theme: &Theme,
) {
    let inner = draw_inline_panel(
        buf,
        rect,
        "Project Trust",
        Some("↑/↓ select · Enter apply · Esc cancel"),
        ThemeToken::BorderAccent,
        theme,
    );
    if inner.is_empty() {
        return;
    }
    let status = if current_trusted { "trusted" } else { "untrusted" };
    let opts = [
        "Trust this project (remember)",
        "Trust for this session only",
        "Deny / revoke trust",
    ];
    let inner_w = usize::from(inner.width);
    let mut y = inner.y;
    let info = format!("Workspace: {cwd} ({status})");
    buf.write_str(inner.x, y, inner.right(), &truncate_to_width(&info, inner_w), theme.fg(ThemeToken::Muted), None);
    y += 1;
    for (i, opt) in opts.iter().enumerate() {
        if y >= inner.bottom() {
            break;
        }
        let is_sel = i == selected;
        let style = if is_sel {
            theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::SelectedBg)).bold()
        } else {
            theme.fg(ThemeToken::Text)
        };
        buf.fill_rect(Rect::new(inner.x, y, inner.width, 1), ' ', style);
        let line = format!("{} {opt}", if is_sel { "▸" } else { " " });
        buf.write_str(inner.x, y, inner.right(), &truncate_to_width(&line, inner_w), style, None);
        y += 1;
    }
}

fn paint_text_lines_inline(
    buf: &mut CellBuffer,
    rect: Rect,
    title: &str,
    lines: &[String],
    scroll: usize,
    theme: &Theme,
) {
    let inner = draw_inline_panel(buf, rect, title, Some("↑/↓ scroll · Esc close"), ThemeToken::BorderAccent, theme);
    if inner.is_empty() {
        return;
    }
    let inner_w = usize::from(inner.width);
    for (dy, line) in lines.iter().skip(scroll).take(usize::from(inner.height)).enumerate() {
        let row = parse_ansi_line_clipped(line, theme.fg(ThemeToken::Text), inner_w, false);
        buf.paint_rows(std::slice::from_ref(&row), Rect::new(inner.x, inner.y + dy as u16, inner.width, 1), 0);
    }
}

fn paint_ext_custom_inline(
    buf: &mut CellBuffer,
    rect: Rect,
    overlay: &mut ExtCustomOverlay,
    theme: &Theme,
) {
    overlay.last_rect = rect;
    let base_style = theme.fg(ThemeToken::Text);
    buf.fill_rect(rect, ' ', Style::default());
    let rows: Vec<StyledRow> = overlay
        .lines
        .iter()
        .take(usize::from(rect.height))
        .map(|l| parse_ansi_line_clipped(l, base_style, usize::from(rect.width), false))
        .collect();
    buf.paint_rows(&rows, rect, 0);
}

pub(super) fn paint_fullscreen_selector(
    buf: &mut CellBuffer,
    content: Rect,
    selector: &mut ActiveSelector,
    theme: &Theme,
) -> Rect {
    if let ActiveSelector::Resume(r) = selector {
        r.render_fullscreen(buf, content, theme);
        return content;
    }
    Rect::default()
}

pub(super) fn paint_metis_overlay(
    buf: &mut CellBuffer,
    content: Rect,
    entry: &mut MetisOverlayEntry,
    theme: &Theme,
) -> Rect {
    match &mut entry.panel {
        ActiveMetisPanel::Btw(btw) => btw.render(buf, content, theme),
        ActiveMetisPanel::Goal { popup, .. } => {
            popup.render(buf, content, theme);
            popup.modal_rect(content)
        }
        ActiveMetisPanel::GoalJudge(viewer) => {
            viewer.render(buf, content, theme);
            viewer.modal_rect(content)
        }
        ActiveMetisPanel::SubagentViewer { viewer, .. } => {
            viewer.render(buf, content, theme);
            viewer.modal_rect(content)
        }
        ActiveMetisPanel::CondenseForm { form, .. } => {
            form.render(buf, content, theme);
            form.modal_rect(content)
        }
        ActiveMetisPanel::Mcp(panel) => {
            panel.render(buf, content, theme);
            panel.modal_rect(content)
        }
        ActiveMetisPanel::CustomProviders(panel) => panel.render(buf, content, theme),
        ActiveMetisPanel::Usage(panel) => panel.render(buf, content, theme),
        ActiveMetisPanel::ContextView(panel) => panel.render(buf, content, theme),
        ActiveMetisPanel::ExtCustom(ov) if ov.overlay => paint_ext_custom_overlay(buf, content, ov, theme),
        ActiveMetisPanel::ExtCustom(_) => Rect::default(),
        ActiveMetisPanel::Generic(ov) => paint_overlay(buf, content, ov, theme),
    }
}

fn paint_ext_custom_overlay(
    buf: &mut CellBuffer,
    content: Rect,
    overlay: &mut ExtCustomOverlay,
    theme: &Theme,
) -> Rect {
    if overlay.hidden || content.is_empty() {
        overlay.last_rect = Rect::default();
        return Rect::default();
    }
    let box_w = overlay.width.min(content.width).max(20).min(content.width);
    let box_h = (overlay.lines.len().max(1) as u16).min(content.height.saturating_sub(2).max(1));
    let dest = centered_rect(content, box_w, box_h);
    overlay.last_rect = dest;
    let base_style = theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::UserMessageBg));
    buf.fill_rect(dest, ' ', base_style);
    let rows: Vec<StyledRow> = overlay
        .lines
        .iter()
        .take(usize::from(dest.height))
        .map(|l| parse_ansi_line_clipped(l, base_style, usize::from(dest.width), false))
        .collect();
    buf.paint_rows(&rows, dest, 0);
    dest
}

fn paint_overlay(buf: &mut CellBuffer, content: Rect, overlay: &NativeOverlayView, theme: &Theme) -> Rect {
    let title = format!("{} [{}]", overlay.title, overlay.kind.as_str());
    let lines = overlay.summary_lines();
    let box_w = content.width.clamp(36, 84);
    let box_h = content.height.saturating_sub(4).clamp(8, 22);
    let dest = centered_rect(content, box_w, box_h);
    let inner = draw_panel_box(buf, dest, &title, Some("↑/↓ scroll · Esc close"), theme);
    if !inner.is_empty() {
        let inner_w = usize::from(inner.width);
        for (dy, line) in lines.iter().skip(overlay.scroll_y).take(usize::from(inner.height)).enumerate() {
            let row = parse_ansi_line_clipped(line, theme.fg(ThemeToken::Text), inner_w, false);
            buf.paint_rows(std::slice::from_ref(&row), Rect::new(inner.x, inner.y + dy as u16, inner.width, 1), 0);
        }
    }
    dest
}
