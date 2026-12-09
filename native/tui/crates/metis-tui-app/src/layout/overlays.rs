use metis_tui_protocol::{BootDecisionKind, DecisionKind};
use metis_tui_render::{
    CellBuffer, MarkdownOptions, Rect, StyledRow, Theme, ThemeToken, parse_ansi_line_clipped,
    render_markdown,
};
use metis_tui_visual::VisualMarkdownHooks;
use metis_tui_widgets::centered_rect;

use crate::modals::{
    ActiveSelector, BootDecisionModal, DecisionModal, ExtCustomOverlay, LoginModal,
    NativeOverlayView,
};
use crate::panels::{ActiveMetisPanel, MetisOverlayEntry};

use super::truncate_to_width;

pub(super) fn paint_boot_modal(
    buf: &mut CellBuffer,
    content: Rect,
    modal: &mut BootDecisionModal,
    theme: &Theme,
) -> Rect {
    if let Some(resume) = &mut modal.resume {
        resume.render_fullscreen(buf, content, theme);
        return content;
    }
    let box_w = content.width.clamp(36, 78);
    let box_h = (8 + modal.payload.options.len() as u16)
        .min(content.height.saturating_sub(2))
        .max(8);
    let dest = centered_rect(content, box_w, box_h);
    let border_tok = if modal.is_trust() {
        ThemeToken::Warning
    } else {
        ThemeToken::BorderAccent
    };
    let mut ov = build_box_buffer(box_w, box_h, &modal.payload.title, theme, border_tok);

    let inner_w = usize::from(box_w.saturating_sub(4));
    let mut y = 1u16;
    let cwd_line = format!("Directory: {}", modal.payload.canonical_cwd);
    ov.write_str(
        2,
        y,
        box_w - 2,
        &truncate_to_width(&cwd_line, inner_w),
        theme.fg(ThemeToken::Accent).bold(),
        None,
    );
    y += 1;

    if modal.payload.kind == BootDecisionKind::Trust {
        ov.write_str(
            2,
            y,
            box_w - 2,
            &truncate_to_width("Untrusted project resources require explicit approval.", inner_w),
            theme.fg(ThemeToken::Warning),
            None,
        );
        y += 1;
    } else if let Some(msg) = &modal.payload.message {
        ov.write_str(2, y, box_w - 2, &truncate_to_width(msg, inner_w), theme.fg(ThemeToken::Muted), None);
        y += 1;
    }
    y += 1;

    let max_opt_rows = usize::from(box_h.saturating_sub(2).saturating_sub(y)).max(1);
    let total_opts = modal.payload.options.len();
    let scroll_start = if total_opts <= max_opt_rows {
        0
    } else {
        modal.selected.saturating_sub(max_opt_rows / 2).min(total_opts - max_opt_rows)
    };
    for (idx, opt) in modal.payload.options.iter().enumerate().skip(scroll_start).take(max_opt_rows) {
        let is_sel = idx == modal.selected;
        let style = if is_sel {
            theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::SelectedBg)).bold()
        } else if opt.destructive {
            theme.fg(ThemeToken::Error)
        } else {
            theme.fg(ThemeToken::Text)
        };
        ov.fill_rect(Rect::new(1, y, box_w - 2, 1), ' ', style);
        let prefix = if is_sel { "▸ " } else { "  " };
        let label = match &opt.description {
            Some(desc) if !desc.is_empty() && !desc.starts_with('{') => {
                format!("{prefix}{}. {} — {desc}", idx + 1, opt.label)
            }
            _ => format!("{prefix}{}. {}", idx + 1, opt.label),
        };
        ov.write_str(2, y, box_w - 2, &truncate_to_width(&label, inner_w), style, None);
        y += 1;
    }

    ov.write_str(
        2,
        box_h - 2,
        box_w - 2,
        &truncate_to_width("↑/↓ select · Enter confirm · Esc cancel (fail-closed)", inner_w),
        theme.fg(ThemeToken::Dim),
        None,
    );
    buf.composite(&ov, dest, buf.bounds());
    dest
}

pub(super) fn paint_login_modal(
    buf: &mut CellBuffer,
    content: Rect,
    modal: &LoginModal,
    theme: &Theme,
) -> Rect {
    let box_w = content.width.clamp(36, 72);
    let box_h = 8u16.min(content.height.saturating_sub(2)).max(6);
    let dest = centered_rect(content, box_w, box_h);
    let title = format!("Restricted Login ({})", modal.provider);
    let mut ov = build_box_buffer(box_w, box_h, &title, theme, ThemeToken::Warning);
    let inner_w = usize::from(box_w.saturating_sub(4));

    ov.write_str(
        2,
        1,
        box_w - 2,
        &truncate_to_width(&modal.prompt, inner_w),
        theme.fg(ThemeToken::Muted),
        None,
    );
    let masked = modal.masked_display();
    let display = if masked.is_empty() {
        "[secret input hidden]".to_string()
    } else {
        masked
    };
    let input_bg = theme.color(ThemeToken::UserMessageBg);
    ov.fill_rect(Rect::new(2, 3, box_w - 4, 1), ' ', theme.fg(ThemeToken::Text).bg(input_bg));
    ov.write_str(
        3,
        3,
        box_w - 3,
        &truncate_to_width(&display, inner_w.saturating_sub(2)),
        theme.fg(ThemeToken::Text).bg(input_bg),
        None,
    );
    ov.write_str(
        2,
        box_h - 2,
        box_w - 2,
        &truncate_to_width("Secret is never echoed or logged · Enter submit · Esc dismiss", inner_w),
        theme.fg(ThemeToken::Dim),
        None,
    );
    buf.composite(&ov, dest, buf.bounds());
    dest
}

pub(super) fn paint_decision_modal(
    buf: &mut CellBuffer,
    content: Rect,
    modal: &mut DecisionModal,
    theme: &Theme,
) -> Rect {
    let has_preview = modal
        .payload
        .options
        .get(modal.selected_option)
        .and_then(|o| o.preview_markdown.as_ref())
        .is_some();
    let box_w = content.width.clamp(38, if has_preview { 96 } else { 76 });
    let desired_h: u16 = if modal.is_form_like() {
        (7 + modal.payload.fields.len() as u16 * 2).min(20)
    } else if !modal.payload.options.is_empty() {
        (7 + modal.payload.options.len() as u16).min(18)
    } else if modal.payload.kind == DecisionKind::Editor {
        14
    } else {
        9
    };
    let box_h = desired_h.min(content.height.saturating_sub(2)).max(7);
    let dest = centered_rect(content, box_w, box_h);
    modal.last_modal_rect = dest;
    let border_tok = if matches!(modal.payload.kind, DecisionKind::Permission | DecisionKind::Confirm) {
        ThemeToken::Warning
    } else {
        ThemeToken::BorderAccent
    };
    let mut ov = build_box_buffer(box_w, box_h, &modal.payload.title, theme, border_tok);
    let inner_w = usize::from(box_w.saturating_sub(4));
    let mut y = 1u16;

    if let Some(msg) = &modal.payload.message {
        ov.write_str(2, y, box_w - 2, &truncate_to_width(msg, inner_w), theme.fg(ThemeToken::Muted), None);
        y += 2;
    }

    if modal.is_form_like() {
        modal.last_list_y = dest.y + y;
        modal.last_list_h = box_h.saturating_sub(y + 3);
        for (idx, field) in modal.payload.fields.iter().enumerate() {
            if y >= box_h.saturating_sub(3) {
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
            ov.fill_rect(Rect::new(1, y, box_w - 2, 1), ' ', style);
            ov.write_str(2, y, box_w - 2, &truncate_to_width(&line, inner_w), style, None);
            y += 1;
        }
        if let Some(err) = &modal.validation_error
            && y < box_h.saturating_sub(2)
        {
            ov.write_str(2, y, box_w - 2, &truncate_to_width(err, inner_w), theme.fg(ThemeToken::Error), None);
        }
        ov.write_str(
            2,
            box_h - 2,
            box_w - 2,
            &truncate_to_width("Tab next field · ↑/↓ option · Enter submit · Esc cancel", inner_w),
            theme.fg(ThemeToken::Dim),
            None,
        );
    } else {
        match modal.payload.kind {
            DecisionKind::Confirm | DecisionKind::Permission => {
                modal.last_confirm_y = dest.y + y;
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
                ov.write_str(4, y, box_w - 2, " [ No ] ", no_style, None);
                ov.write_str(15, y, box_w - 2, " [ Yes ] ", yes_style, None);
                ov.write_str(
                    2,
                    box_h - 2,
                    box_w - 2,
                    &truncate_to_width("y/n or Tab toggle · Enter confirm · Esc deny", inner_w),
                    theme.fg(ThemeToken::Dim),
                    None,
                );
            }
            DecisionKind::Select => {
                let list_w = if has_preview { box_w / 2 } else { box_w - 2 };
                let list_h = usize::from(box_h.saturating_sub(y + 2).max(1));
                modal.last_list_y = dest.y + y;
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
                    ov.fill_rect(Rect::new(1, row_y, list_w.saturating_sub(1), 1), ' ', style);
                    let line = format!("{}{}", if is_sel { "▸ " } else { "  " }, opt.label);
                    ov.write_str(
                        2,
                        row_y,
                        list_w,
                        &truncate_to_width(&line, usize::from(list_w.saturating_sub(2))),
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
                    let px = list_w + 1;
                    let pw = box_w.saturating_sub(px + 2).max(4);
                    let ph = box_h.saturating_sub(y + 2);
                    let hooks = VisualMarkdownHooks::enabled();
                    let md_rows = render_markdown(md, usize::from(pw), theme, &MarkdownOptions::default(), &hooks);
                    ov.paint_rows(&md_rows, Rect::new(px, y, pw, ph), 0);
                }
                let hint = if total > list_h {
                    format!(
                        "({}/{}) ↑/↓ select · Enter choose · Esc cancel",
                        modal.selected_option + 1,
                        total
                    )
                } else {
                    "↑/↓ select · Enter choose · Esc cancel".to_string()
                };
                ov.write_str(
                    2,
                    box_h - 2,
                    box_w - 2,
                    &truncate_to_width(&hint, inner_w),
                    theme.fg(ThemeToken::Dim),
                    None,
                );
            }
            DecisionKind::Input | DecisionKind::Editor | DecisionKind::Unknown(_) => {
                let bg = theme.color(ThemeToken::UserMessageBg);
                let area_h = if modal.payload.kind == DecisionKind::Editor {
                    box_h.saturating_sub(y + 3).max(1)
                } else {
                    1
                };
                ov.fill_rect(Rect::new(2, y, box_w - 4, area_h), ' ', theme.fg(ThemeToken::Text).bg(bg));
                if modal.text_input.is_empty() {
                    let placeholder = modal.payload.placeholder.as_deref().unwrap_or("");
                    ov.write_str(
                        3,
                        y,
                        box_w - 3,
                        &truncate_to_width(placeholder, inner_w.saturating_sub(2)),
                        theme.fg(ThemeToken::Dim).bg(bg),
                        None,
                    );
                    ov.write_str(3, y, box_w - 3, "▌", theme.fg(ThemeToken::Accent).bg(bg), None);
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
                    for (i, line) in all_lines
                        .iter()
                        .skip(modal.editor_scroll)
                        .take(vis_h)
                        .enumerate()
                    {
                        ov.write_str(
                            3,
                            y + i as u16,
                            box_w - 3,
                            &truncate_to_width(line, inner_w.saturating_sub(2)),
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
                ov.write_str(
                    2,
                    box_h - 2,
                    box_w - 2,
                    &truncate_to_width(hint, inner_w),
                    theme.fg(ThemeToken::Dim),
                    None,
                );
            }
            DecisionKind::Form | DecisionKind::Questionnaire => {}
        }
    }
    buf.composite(&ov, dest, buf.bounds());
    dest
}

pub(super) fn paint_selector(
    buf: &mut CellBuffer,
    content: Rect,
    selector: &mut ActiveSelector,
    theme: &Theme,
) -> Rect {
    match selector {
        ActiveSelector::Model(m) => {
            m.render(buf, content, theme);
            m.modal_rect(content)
        }
        ActiveSelector::Thinking(t) => {
            t.render(buf, content, theme);
            t.modal_rect(content)
        }
        ActiveSelector::ScopedModels(s) => {
            s.render(buf, content, theme);
            s.modal_rect(content)
        }
        ActiveSelector::Tree(t) => {
            t.render(buf, content, theme);
            t.modal_rect(content)
        }
        ActiveSelector::Resume(r) => {
            r.render_fullscreen(buf, content, theme);
            content
        }
        ActiveSelector::Settings(s) => {
            s.render(buf, content, theme);
            s.modal_rect(content)
        }
        ActiveSelector::AuthLogin(a) => {
            a.render(buf, content, theme);
            a.modal_rect(content)
        }
        ActiveSelector::Logout(l) => {
            l.render(buf, content, theme);
            l.modal_rect(content)
        }
        ActiveSelector::Hotkeys(h) => {
            h.render(buf, content, theme);
            h.modal_rect(content)
        }
        ActiveSelector::SessionStats(s) => {
            s.render(buf, content, theme);
            s.modal_rect(content)
        }
        ActiveSelector::Trust {
            cwd,
            current_trusted,
            selected,
        } => {
            let status = if *current_trusted { "trusted" } else { "untrusted" };
            let opts = [
                "Trust this project (remember)",
                "Trust for this session only",
                "Deny / revoke trust",
            ];
            let mut lines = vec![
                format!("Workspace: {cwd}"),
                format!("Current status: {status}"),
                String::new(),
            ];
            for (i, opt) in opts.iter().enumerate() {
                let mark = if i == *selected { "▸" } else { " " };
                lines.push(format!("{mark} {opt}"));
            }
            lines.push(String::new());
            lines.push("↑/↓ select · Enter apply · Esc cancel".to_string());
            paint_text_box_overlay(buf, content, "Project Trust", &lines, 0, (72, 12), theme)
        }
        ActiveSelector::Changelog { title, lines, scroll } => {
            paint_text_box_overlay(buf, content, title, lines, *scroll, (92, 24), theme)
        }
    }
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
        ActiveMetisPanel::ExtCustom(ov) => paint_ext_custom_overlay(buf, content, ov, theme),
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
    let line_count = overlay.lines.len().max(1);
    let box_w = if overlay.overlay {
        overlay.width.min(content.width).max(20).min(content.width)
    } else {
        content.width
    };
    let box_h = (line_count as u16).min(content.height.saturating_sub(2).max(1));
    let dest = if overlay.overlay {
        centered_rect(content, box_w, box_h)
    } else {
        Rect::new(
            content.x,
            content.bottom().saturating_sub(box_h + 1).max(content.y),
            box_w,
            box_h,
        )
    };
    overlay.last_rect = dest;
    let base_bg = theme.color(ThemeToken::UserMessageBg);
    let base_style = theme.fg(ThemeToken::Text).bg(base_bg);
    let mut ov = CellBuffer::new(dest.width, dest.height);
    ov.fill_rect(Rect::new(0, 0, dest.width, dest.height), ' ', base_style);
    let rows: Vec<StyledRow> = overlay
        .lines
        .iter()
        .take(usize::from(dest.height))
        .map(|l| parse_ansi_line_clipped(l, base_style, usize::from(dest.width), false))
        .collect();
    ov.paint_rows(&rows, Rect::new(0, 0, dest.width, dest.height), 0);
    buf.composite(&ov, dest, buf.bounds());
    dest
}

fn paint_overlay(buf: &mut CellBuffer, content: Rect, overlay: &NativeOverlayView, theme: &Theme) -> Rect {
    let title = format!("{} [{}]", overlay.title, overlay.kind.as_str());
    let lines = overlay.summary_lines();
    paint_text_box_overlay(buf, content, &title, &lines, overlay.scroll_y, (84, 22), theme)
}

fn paint_text_box_overlay(
    buf: &mut CellBuffer,
    content: Rect,
    title: &str,
    lines: &[String],
    scroll: usize,
    (max_w, max_h): (u16, u16),
    theme: &Theme,
) -> Rect {
    let box_w = content.width.clamp(36, max_w);
    let box_h = content.height.saturating_sub(4).clamp(8, max_h);
    let dest = centered_rect(content, box_w, box_h);
    let mut ov = build_box_buffer(box_w, box_h, title, theme, ThemeToken::BorderAccent);
    let inner_w = usize::from(box_w.saturating_sub(4));
    let body_h = usize::from(box_h.saturating_sub(3));
    for (dy, line) in lines.iter().skip(scroll).take(body_h).enumerate() {
        let row = parse_ansi_line_clipped(line, theme.fg(ThemeToken::Text), inner_w, false);
        ov.paint_rows(std::slice::from_ref(&row), Rect::new(2, 1 + dy as u16, inner_w as u16, 1), 0);
    }
    ov.write_str(
        2,
        box_h - 2,
        box_w - 2,
        &truncate_to_width("↑/↓ scroll · Esc close", inner_w),
        theme.fg(ThemeToken::Dim),
        None,
    );
    buf.composite(&ov, dest, buf.bounds());
    dest
}

fn build_box_buffer(width: u16, height: u16, title: &str, theme: &Theme, border_tok: ThemeToken) -> CellBuffer {
    let mut ov = CellBuffer::new(width, height);
    let bg = theme.color(ThemeToken::UserMessageBg);
    ov.fill_rect(Rect::new(0, 0, width, height), ' ', theme.fg(ThemeToken::Text).bg(bg));

    let bstyle = theme.fg(border_tok).bg(bg);
    let horiz = "─".repeat(usize::from(width.saturating_sub(2)));
    ov.write_str(0, 0, width, &format!("┌{horiz}┐"), bstyle, None);
    ov.write_str(0, height - 1, width, &format!("└{horiz}┘"), bstyle, None);
    for y in 1..height.saturating_sub(1) {
        ov.set_cell(0, y, "│", 1, bstyle, 0);
        ov.set_cell(width - 1, y, "│", 1, bstyle, 0);
    }
    if !title.is_empty() && width > 6 {
        let label = format!(" {} ", truncate_to_width(title, usize::from(width - 6)));
        ov.write_str(2, 0, width - 2, &label, theme.fg(border_tok).bg(bg).bold(), None);
    }
    ov
}
