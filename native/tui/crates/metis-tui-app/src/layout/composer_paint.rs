use metis_tui_render::{
    CellBuffer, Color, Rect, Style, Theme, ThemeToken, display_width,
    truncate_to_width as render_truncate_to_width,
};

use crate::composer::{AutocompleteMenu, Composer};

use super::truncate_to_width;

pub(super) const DARK_SURFACE_BG: Color = Color::Rgb(31, 31, 31);

pub(super) struct ComposerPaintCtx<'a> {
    pub outer: Rect,
    pub inner: Rect,
    pub composer: &'a Composer,
    pub visual_lines: &'a [String],
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub disconnected: bool,
    pub modal_blocks_focus: bool,
    pub surface: bool,
    pub prompt_prefix: bool,
    pub show_hardware_cursor: bool,
    pub theme: &'a Theme,
}

pub(super) fn paint_composer(buf: &mut CellBuffer, ctx: &ComposerPaintCtx<'_>) -> Option<(u16, u16)> {
    let is_bash = ctx.composer.text().trim_start().starts_with('!');
    let visible_h = usize::from(ctx.inner.height.max(1));
    let scroll_y = ctx
        .composer
        .visual_scroll_y(usize::from(ctx.inner.width.max(1)), visible_h);
    let below_more = ctx.visual_lines.len().saturating_sub(scroll_y + visible_h);
    let surface_bg = if ctx.surface { Some(DARK_SURFACE_BG) } else { None };
    let apply_bg = |st: Style| match surface_bg {
        Some(bg) => st.bg(bg),
        None => st,
    };

    if ctx.surface {
        buf.fill_rect(ctx.outer, ' ', Style::default().bg(DARK_SURFACE_BG));
        if ctx.outer.height >= 3 {
            let dim_bg = apply_bg(ctx.theme.fg(ThemeToken::Dim));
            if scroll_y > 0 {
                let top_hint = format!("  ↑ {scroll_y} more");
                buf.write_str(
                    ctx.outer.x,
                    ctx.outer.y,
                    ctx.outer.right(),
                    &truncate_to_width(&top_hint, usize::from(ctx.outer.width)),
                    dim_bg,
                    None,
                );
            }
            if below_more > 0 {
                let bot_hint = format!("  ↓ {below_more} more");
                buf.write_str(
                    ctx.outer.x,
                    ctx.outer.bottom() - 1,
                    ctx.outer.right(),
                    &truncate_to_width(&bot_hint, usize::from(ctx.outer.width)),
                    dim_bg,
                    None,
                );
            }
        }
    } else if ctx.outer.height >= 3 {
        let border_tok = if ctx.disconnected {
            ThemeToken::Error
        } else if ctx.modal_blocks_focus {
            ThemeToken::BorderMuted
        } else if is_bash {
            ThemeToken::BashMode
        } else {
            ThemeToken::Accent
        };
        let border_style = ctx.theme.fg(border_tok);
        let rule = "─".repeat(usize::from(ctx.outer.width));
        buf.write_str(ctx.outer.x, ctx.outer.y, ctx.outer.right(), &rule, border_style, None);
        buf.write_str(
            ctx.outer.x,
            ctx.outer.bottom() - 1,
            ctx.outer.right(),
            &rule,
            border_style,
            None,
        );
    }

    if ctx.prompt_prefix && ctx.surface {
        let prefix_tok = if ctx.disconnected {
            ThemeToken::Error
        } else if is_bash {
            ThemeToken::BashMode
        } else {
            ThemeToken::Accent
        };
        buf.write_str(
            ctx.outer.x,
            ctx.inner.y,
            ctx.inner.x,
            "> ",
            apply_bg(ctx.theme.fg(prefix_tok)),
            None,
        );
    }

    if ctx.composer.is_empty() {
        let placeholder = if ctx.disconnected {
            "Disconnected (read-only)"
        } else {
            "Ask anything..."
        };
        buf.write_str(
            ctx.inner.x,
            ctx.inner.y,
            ctx.inner.right(),
            &truncate_to_width(placeholder, usize::from(ctx.inner.width)),
            apply_bg(ctx.theme.fg(ThemeToken::Dim)),
            None,
        );
    } else {
        let text_style = apply_bg(ctx.theme.fg(ThemeToken::Text));
        let sel_bg = ctx.theme.color(ThemeToken::SelectedBg);
        let inner_w = usize::from(ctx.inner.width.max(1));
        for dy in 0..visible_h {
            let v_row = scroll_y + dy;
            if let Some(line) = ctx.visual_lines.get(v_row) {
                let row_y = ctx.inner.y + dy as u16;
                buf.write_str(ctx.inner.x, row_y, ctx.inner.right(), line, text_style, None);
                if let Some((col_start, col_end)) = ctx.composer.visual_selection_cols_for_row(inner_w, v_row) {
                    let x0 = ctx.inner.x.saturating_add(col_start as u16).min(ctx.inner.right());
                    let x1 = ctx.inner.x.saturating_add(col_end as u16).min(ctx.inner.right());
                    for x in x0..x1 {
                        if let Some(cell) = buf.get(x, row_y).cloned()
                            && cell.width > 0
                        {
                            buf.set_cell(
                                x,
                                row_y,
                                cell.grapheme.as_str(),
                                cell.width,
                                cell.style().bg(sel_bg),
                                cell.hyperlink_id,
                            );
                        }
                    }
                }
            }
        }
    }

    if ctx.modal_blocks_focus || ctx.disconnected {
        None
    } else {
        let cy = ctx.inner.y
            + (ctx.cursor_row.saturating_sub(scroll_y) as u16).min(ctx.inner.height.saturating_sub(1));
        let cx = ctx.inner.x + (ctx.cursor_col as u16).min(ctx.inner.width.saturating_sub(1));
        if !ctx.show_hardware_cursor
            && let Some(cell) = buf.get(cx, cy).cloned()
            && cell.width > 0
        {
            buf.set_cell(
                cx,
                cy,
                cell.grapheme.as_str(),
                cell.width,
                cell.style().reverse(),
                cell.hyperlink_id,
            );
        }
        Some((cx, cy))
    }
}

fn normalize_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_nl = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            if !prev_nl {
                out.push(' ');
                prev_nl = true;
            }
        } else {
            out.push(ch);
            prev_nl = false;
        }
    }
    out.trim().to_string()
}

fn autocomplete_display_label(item: &metis_tui_protocol::CompletionItem) -> &str {
    let raw = if item.label.is_empty() {
        item.value.as_str()
    } else {
        item.label.as_str()
    };
    if item.kind.as_deref() == Some("command") {
        raw.strip_prefix('/').unwrap_or(raw)
    } else {
        raw
    }
}

pub(super) fn paint_autocomplete_inline(
    buf: &mut CellBuffer,
    area: Rect,
    menu: &AutocompleteMenu,
    max_visible: usize,
    surface: bool,
    theme: &Theme,
) {
    if area.is_empty() || menu.items.is_empty() {
        return;
    }
    let apply_bg = |st: Style| if surface { st.bg(DARK_SURFACE_BG) } else { st };
    if surface {
        buf.fill_rect(area, ' ', Style::default().bg(DARK_SURFACE_BG));
    }

    let padding_x = 2u16.min(area.width.saturating_sub(1) / 2);
    let list_x = area.x + padding_x;
    let list_w = usize::from(area.width.saturating_sub(padding_x * 2)).max(1);
    let list_right = list_x + list_w as u16;

    let total = menu.items.len();
    let max_rows = usize::from(area.height);
    let item_rows = menu.visible_item_rows(max_visible, max_rows);
    let (start, end) = menu.visible_range(item_rows);
    let show_scroll = (start > 0 || end < total) && (end - start) < max_rows;

    let primary_col_w = if menu.is_slash_command {
        menu.items
            .iter()
            .map(|it| display_width(autocomplete_display_label(it)) + 2)
            .max()
            .unwrap_or(12)
            .clamp(12, 32)
    } else {
        32
    };

    let selected_style = apply_bg(theme.fg(ThemeToken::Accent));
    let normal_style = apply_bg(theme.fg(ThemeToken::Text));
    let muted_style = apply_bg(theme.fg(ThemeToken::Muted));

    for (row_idx, item_idx) in (start..end).enumerate() {
        let Some(item) = menu.items.get(item_idx) else {
            break;
        };
        let y = area.y + row_idx as u16;
        let is_selected = item_idx == menu.selected;
        let prefix = if is_selected { "→ " } else { "  " };
        let label = autocomplete_display_label(item);
        let desc = item
            .description
            .as_deref()
            .map(normalize_single_line)
            .filter(|d| !d.is_empty());

        if let Some(desc_text) = desc
            && list_w > 40
        {
            let eff_primary = primary_col_w.min(list_w.saturating_sub(6)).max(1);
            let max_primary = eff_primary.saturating_sub(2).max(1);
            let trunc_label = render_truncate_to_width(label, max_primary, "");
            let trunc_w = display_width(&trunc_label);
            let spacing = eff_primary.saturating_sub(trunc_w).max(1);
            let desc_start = 2 + trunc_w + spacing;
            let remaining = list_w.saturating_sub(desc_start + 2);
            if remaining > 10 {
                let trunc_desc = render_truncate_to_width(&desc_text, remaining, "");
                let pad = " ".repeat(spacing);
                if is_selected {
                    let full = format!("{prefix}{trunc_label}{pad}{trunc_desc}");
                    buf.write_str(list_x, y, list_right, &full, selected_style, None);
                } else {
                    let head = format!("{prefix}{trunc_label}");
                    let next_x = buf.write_str(list_x, y, list_right, &head, normal_style, None);
                    let tail = format!("{pad}{trunc_desc}");
                    buf.write_str(next_x, y, list_right, &tail, muted_style, None);
                }
                continue;
            }
        }

        let max_w = list_w.saturating_sub(4).max(1);
        let trunc_label = render_truncate_to_width(label, max_w, "");
        let line = format!("{prefix}{trunc_label}");
        let st = if is_selected { selected_style } else { normal_style };
        buf.write_str(list_x, y, list_right, &line, st, None);
    }

    if show_scroll {
        let scroll_y = area.y + (end - start) as u16;
        let scroll_text = format!("  ({}/{})", menu.selected + 1, total);
        let clipped = render_truncate_to_width(&scroll_text, list_w.saturating_sub(2).max(1), "");
        buf.write_str(list_x, scroll_y, list_right, &clipped, muted_style, None);
    }
}
