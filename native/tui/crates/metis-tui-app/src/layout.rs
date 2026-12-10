mod composer_paint;
mod overlays;
mod selection;

use std::time::Instant;

use metis_tui_protocol::NotifyLevel;
use metis_tui_render::{
    CellBuffer, Rect, SearchMatch, SelectionHighlight, SelectionRange, Style, StyledRow, Theme,
    ThemeToken, display_width, parse_ansi_line_clipped,
    truncate_to_width as render_truncate_to_width,
};
use metis_tui_visual::{KittyImageCache, apply_kitty_slots_with_occlusion, compute_vertical_crop};
use metis_tui_widgets::paint_rows_clamped;

use crate::composer::Composer;
use crate::history::{ClickableTranscriptCard, PreparedViewport};
use crate::modals::ModalStack;
use crate::store::{AppStore, ConnectionState};

use composer_paint::{ComposerPaintCtx, paint_autocomplete_inline, paint_composer};
use overlays::{
    paint_boot_modal, paint_decision_modal, paint_metis_overlay, paint_selector,
};

pub use selection::{MouseSelectionState, SelectionDragMode, scrollbar_thumb_metrics};

const MAX_TOAST_ROWS: usize = 12;

fn truncate_to_width(text: &str, max_width: usize) -> String {
    render_truncate_to_width(text, max_width, "…")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollbarMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutConfig {
    pub max_content_width: Option<u16>,
    pub margin_x: u16,
    pub min_margin_width: u16,
    pub composer_surface: bool,
    pub composer_prompt_prefix: bool,
    pub footer_enabled: bool,
    pub scrollbar: ScrollbarMode,
    pub autocomplete_max_visible: usize,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            max_content_width: None,
            margin_x: 2,
            min_margin_width: 72,
            composer_surface: true,
            composer_prompt_prefix: true,
            footer_enabled: true,
            scrollbar: ScrollbarMode::Auto,
            autocomplete_max_visible: 5,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameGeometry {
    pub screen: Rect,
    pub content: Rect,
    pub sticky_header: Rect,
    pub transcript: Rect,
    pub jump_to_latest: Rect,
    pub scrollbar: Rect,
    pub dock: Rect,
    pub composer_box: Rect,
    pub composer_inner: Rect,
    pub autocomplete: Rect,
    pub auth_login: Rect,
    pub footer: Rect,
    pub hardware_cursor: Option<(u16, u16)>,
}

pub struct RenderedFrame {
    pub buffer: CellBuffer,
    pub geometry: FrameGeometry,
    pub transcript_rows: Vec<StyledRow>,
    pub visible_entry_range: std::ops::Range<usize>,
    pub total_transcript_rows: usize,
    pub scroll_top: usize,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
    pub kitty_deletions: String,
}

pub struct RenderedFrameMeta {
    pub geometry: FrameGeometry,
    pub visible_entry_range: std::ops::Range<usize>,
    pub total_transcript_rows: usize,
    pub scroll_top: usize,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
    pub sticky_prompt_entry_id: Option<String>,
    pub kitty_deletions: String,
    pub working_rect: Option<Rect>,
    pub shimmer_eligible: bool,
}

pub struct FrameRenderCtx<'a> {
    pub store: &'a mut AppStore,
    pub composer: &'a Composer,
    pub modals: &'a mut ModalStack,
    pub selection: &'a MouseSelectionState,
    pub kitty_cache: &'a mut KittyImageCache,
    pub theme: &'a Theme,
    pub cfg: &'a LayoutConfig,
    pub keybindings: &'a crate::keybindings::KeybindingsConfig,
    pub cwd_display: &'a str,
    pub show_hardware_cursor: bool,
}

pub fn render_fullscreen_frame(cols: u16, rows: u16, ctx: &mut FrameRenderCtx<'_>) -> RenderedFrame {
    let mut buf = CellBuffer::new(cols.max(1), rows.max(1));
    let (meta, transcript_rows) = render_fullscreen_frame_into(cols, rows, ctx, &mut buf, true);
    RenderedFrame {
        buffer: buf,
        geometry: meta.geometry,
        transcript_rows,
        visible_entry_range: meta.visible_entry_range,
        total_transcript_rows: meta.total_transcript_rows,
        scroll_top: meta.scroll_top,
        clickable_cards: meta.clickable_cards,
        kitty_deletions: meta.kitty_deletions,
    }
}

pub fn render_fullscreen_frame_into(
    cols: u16,
    rows: u16,
    ctx: &mut FrameRenderCtx<'_>,
    buf: &mut CellBuffer,
    collect_transcript_rows: bool,
) -> (RenderedFrameMeta, Vec<StyledRow>) {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let screen = Rect::new(0, 0, cols, rows);
    if buf.width() != cols || buf.height() != rows {
        *buf = CellBuffer::new(cols, rows);
    } else {
        buf.clear_reuse();
    }
    let theme = ctx.theme;
    let cfg = ctx.cfg;

    let margin = if cfg.margin_x > 0
        && cols >= cfg.min_margin_width.max(cfg.margin_x.saturating_mul(2).saturating_add(20))
    {
        cfg.margin_x
    } else {
        0
    };
    let avail_w = cols.saturating_sub(margin.saturating_mul(2)).max(1);
    let content_w = cfg
        .max_content_width
        .map_or(avail_w, |max_w| avail_w.min(max_w.max(20)))
        .min(cols);
    let content_x = (cols.saturating_sub(content_w)) / 2;
    let content = Rect::new(content_x, 0, content_w, rows);

    let prefix_w: u16 = if cfg.composer_prompt_prefix { 2 } else { 1 };
    let composer_inner_w = content_w.saturating_sub(prefix_w + 1).max(1);
    let (comp_lines, cursor_row, cursor_col) = ctx.composer.visual_lines_and_cursor_arc(usize::from(composer_inner_w));
    let max_composer_visible = ((usize::from(rows) * 30) / 100)
        .max(5)
        .min(usize::from(rows.saturating_sub(6)).max(1)) as u16;
    let composer_box_h = (comp_lines.len() as u16).clamp(1, max_composer_visible) + 2;

    if ctx.store.header.cwd.is_empty() {
        ctx.store.header.cwd = ctx.cwd_display.to_string();
    }
    if ctx.store.footer_snapshot.cwd.is_empty() {
        ctx.store.footer_snapshot.cwd = ctx.cwd_display.to_string();
    }
    let footer_snapshot = build_effective_footer_snapshot(ctx.store);
    let footer_rows = if cfg.footer_enabled {
        ctx.store
            .footer
            .render_rows_at(&footer_snapshot, content_x, 0, usize::from(content_w), theme)
    } else {
        Vec::new()
    };
    let footer_h = if cfg.footer_enabled {
        (footer_rows.len() as u16).clamp(1, rows.saturating_div(2).max(6))
    } else {
        0
    };

    let subagent_rows = ctx
        .store
        .subagent_widget
        .render_rows_at(content_x, 0, usize::from(content_w), theme);
    let subagent_h = (subagent_rows.len() as u16).min(6);
    let bg_shell_rows = ctx.store.bg_shell.render_rows(usize::from(content_w), theme);
    let bg_shell_h = (bg_shell_rows.len() as u16).min(10);

    let disconnected_h = u16::from(ctx.store.connection.is_disconnected());
    let toast_lines = ctx
        .store
        .notifications
        .back()
        .map(|n| wrap_notification_lines(&n.message, usize::from(content_w), MAX_TOAST_ROWS))
        .unwrap_or_default();
    let toast_h = toast_lines.len() as u16;
    let dequeue_keys = ctx.keybindings.display_keys("app.message.dequeue");
    let queue_lines = build_queued_preview_lines(
        &ctx.store.pending_steering,
        &ctx.store.pending_follow_up,
        usize::from(content_w),
        &dequeue_keys,
        usize::from(rows / 3).max(4),
    );
    let queue_h = queue_lines.len() as u16;
    let attach_h = u16::from(!ctx.composer.attached_images().is_empty());
    let working_h = u16::from(
        ctx.store.active_run_id.is_some()
            || ctx.store.working.visible
            || ctx.store.working_indicator.snapshot.active,
    );
    let condense_h = u16::from(ctx.store.condense_progress.active);
    let above_widget_h = ctx
        .store
        .widgets_above
        .iter()
        .map(|(_, lines)| lines.len().min(10) as u16)
        .sum::<u16>()
        .min(10);
    let below_widget_h = ctx
        .store
        .widgets_below
        .iter()
        .map(|(_, lines)| lines.len().min(10) as u16)
        .sum::<u16>()
        .min(10);

    let autocomplete_menu = if !ctx.modals.has_blocking_modal()
        && !ctx.modals.has_visible_overlay()
        && ctx.modals.search.is_none()
    {
        ctx.composer.autocomplete.as_ref().filter(|m| !m.items.is_empty())
    } else {
        None
    };
    let ac_max_visible = cfg.autocomplete_max_visible.clamp(3, 20);
    let autocomplete_h: u16 = autocomplete_menu.map_or(0, |menu| {
        let vis = menu.items.len().min(ac_max_visible);
        let scroll_row = usize::from(menu.items.len() > vis);
        (vis + scroll_row) as u16
    });

    let has_inline_auth = ctx.modals.boot.is_none()
        && !ctx.modals.questionnaire.as_ref().is_some_and(|q| !q.collapsed)
        && ctx.modals.decisions.is_empty()
        && matches!(ctx.modals.selector, Some(crate::modals::ActiveSelector::AuthLogin(_)));
    let max_auth_h = rows.saturating_sub(composer_box_h + footer_h + 4).clamp(4, 24);
    let auth_login_h: u16 = if has_inline_auth
        && let Some(crate::modals::ActiveSelector::AuthLogin(auth)) = &ctx.modals.selector
    {
        auth.desired_inline_height(content_w, max_auth_h, theme)
    } else {
        0
    };

    let raw_dock_h = disconnected_h
        + toast_h
        + queue_h
        + attach_h
        + working_h
        + condense_h
        + subagent_h
        + bg_shell_h
        + above_widget_h
        + composer_box_h
        + autocomplete_h
        + auth_login_h
        + below_widget_h
        + footer_h;
    let dock_h = raw_dock_h.min(rows.saturating_sub(2));
    let upper_h = rows.saturating_sub(dock_h);

    let reserve_scrollbar = cfg.scrollbar != ScrollbarMode::Never && content_w > 12;
    let has_sticky = upper_h >= 3 && ctx.store.doc.has_sticky_prompt(usize::from(upper_h));
    let show_startup_header = !has_sticky
        && !ctx.store.doc.has_more_older()
        && ctx.store.doc.is_at_document_top(usize::from(upper_h));
    let header_rows = if show_startup_header {
        ctx.store.header.render_rows(usize::from(content_w), theme)
    } else {
        Vec::new()
    };
    let top_chrome_h: u16 = if has_sticky {
        1
    } else if !header_rows.is_empty() && upper_h >= (header_rows.len() as u16 + 3) {
        header_rows.len() as u16
    } else {
        0
    };
    let transcript_h = upper_h.saturating_sub(top_chrome_h);

    let initial_transcript_w = if cfg.scrollbar == ScrollbarMode::Always && reserve_scrollbar {
        content_w - 1
    } else {
        content_w
    };
    let view = ctx.store.doc.prepare_viewport(
        initial_transcript_w,
        usize::from(transcript_h.max(1)),
        theme,
        ctx.store.tools_expanded,
        ctx.store.thinking_mode,
    );
    let scrollable = view.total_rows > usize::from(transcript_h) || ctx.store.doc.has_more_older();
    let has_scrollbar_hitbox = match cfg.scrollbar {
        ScrollbarMode::Never => false,
        ScrollbarMode::Always => reserve_scrollbar,
        ScrollbarMode::Auto => reserve_scrollbar && scrollable,
    };
    let paint_scrollbar_now = match cfg.scrollbar {
        ScrollbarMode::Never => false,
        ScrollbarMode::Always => reserve_scrollbar,
        ScrollbarMode::Auto => {
            reserve_scrollbar && scrollable && ctx.selection.is_scrollbar_auto_visible(Instant::now())
        }
    };
    let mut transcript_rows = Vec::new();
    if collect_transcript_rows {
        ctx.store.doc.collect_prepared_rows(&view, &mut transcript_rows);
    }

    let sticky_header = Rect::new(content_x, 0, content_w, top_chrome_h);
    let transcript = Rect::new(content_x, top_chrome_h, initial_transcript_w, transcript_h);
    let scrollbar = if has_scrollbar_hitbox {
        Rect::new(content_x + content_w.saturating_sub(1), top_chrome_h, 1, transcript_h)
    } else {
        Rect::default()
    };
    let dock = Rect::new(content_x, upper_h, content_w, dock_h);

    if has_sticky && let Some(prompt) = &view.sticky_prompt {
        let bg = theme.color(ThemeToken::UserMessageBg);
        let style = theme.fg(ThemeToken::UserMessageText).bg(bg);
        buf.fill_rect(sticky_header, ' ', style);
        let label = format!("↑ {}", truncate_to_width(prompt, usize::from(content_w.saturating_sub(2))));
        buf.write_str(sticky_header.x, sticky_header.y, sticky_header.right(), &label, style, None);
    } else if top_chrome_h > 0 {
        let _ = paint_rows_clamped(buf, sticky_header, &header_rows);
    }

    ctx.store.doc.paint_prepared_viewport(&view, buf, transcript);
    paint_transcript_selection(buf, transcript, view.scroll_top, ctx.selection.active_range);

    if paint_scrollbar_now && !scrollbar.is_empty() {
        paint_scrollbar(
            buf,
            scrollbar,
            view.total_rows,
            view.scroll_top,
            usize::from(transcript_h),
            ctx.selection.dragging_scrollbar || ctx.selection.scrollbar_hovered,
            theme,
        );
    }

    let jump_to_latest = paint_jump_or_banner_pill(buf, transcript, ctx);

    let mut y = dock.y;
    if disconnected_h > 0 && y < dock.bottom() {
        let banner_style = theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::Error)).bold();
        buf.fill_rect(Rect::new(content_x, y, content_w, 1), ' ', banner_style);
        let msg = " Backend disconnected — in-flight outcome unknown (read-only; select+Ctrl+C copy, Ctrl+C x2 quit)";
        buf.write_str(
            content_x,
            y,
            content.right(),
            &truncate_to_width(msg, usize::from(content_w)),
            banner_style,
            None,
        );
        y += 1;
    }

    if toast_h > 0
        && let Some(toast) = ctx.store.notifications.back()
    {
        let tok = match toast.level {
            NotifyLevel::Error => ThemeToken::Error,
            NotifyLevel::Warning => ThemeToken::Warning,
            NotifyLevel::Info | NotifyLevel::Unknown(_) => ThemeToken::Dim,
        };
        y = write_dock_lines(buf, content_x, y, content.right(), dock.bottom(), &toast_lines, theme.fg(tok));
    }

    if queue_h > 0 {
        y = write_dock_lines(
            buf,
            content_x,
            y,
            content.right(),
            dock.bottom(),
            &queue_lines,
            theme.fg(ThemeToken::Dim),
        );
    }

    if attach_h > 0 && y < dock.bottom() {
        let badges: Vec<String> = ctx
            .composer
            .attached_images()
            .iter()
            .enumerate()
            .map(|(i, img)| format!("[image #{} {}x{}]", i + 1, img.dimensions.width_px, img.dimensions.height_px))
            .collect();
        let line = format!("Attached: {}", badges.join(" "));
        buf.write_str(
            content_x,
            y,
            content.right(),
            &truncate_to_width(&line, usize::from(content_w)),
            theme.fg(ThemeToken::Accent),
            None,
        );
        y += 1;
    }

    let mut working_rect_drawn = None;
    if working_h > 0 && y < dock.bottom() {
        let working_rect = Rect::new(content_x, y, content_w, 1);
        if ctx.store.stopping_run {
            buf.write_str(
                content_x,
                y,
                content.right(),
                &truncate_to_width("• Stopping run… (waiting for host settle)", usize::from(content_w)),
                theme.fg(ThemeToken::Warning).bold(),
                None,
            );
        } else if !ctx.store.working_indicator.render(buf, working_rect, theme) {
            let label = ctx
                .store
                .working
                .message
                .as_deref()
                .unwrap_or("Working… (esc to interrupt)");
            buf.write_str(
                content_x,
                y,
                content.right(),
                &truncate_to_width(&format!("• {label}"), usize::from(content_w)),
                theme.fg(ThemeToken::Accent).bold(),
                None,
            );
        } else {
            working_rect_drawn = Some(working_rect);
        }
        y += 1;
    }

    if condense_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let _ = ctx
            .store
            .condense_progress
            .render(buf, Rect::new(content_x, y, content_w, 1), theme);
        y += 1;
    }
    let mut subagent_painted = false;
    if subagent_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let avail = dock.bottom().saturating_sub(y + footer_h + 1).min(subagent_h);
        if avail > 0 {
            y += ctx
                .store
                .subagent_widget
                .paint_precomputed(buf, Rect::new(content_x, y, content_w, avail), y, &subagent_rows);
            subagent_painted = true;
        }
    }
    if !subagent_painted {
        ctx.store.subagent_widget.clear_hits();
    }
    let mut bg_shell_painted = false;
    if bg_shell_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let avail = dock.bottom().saturating_sub(y + footer_h + 1).min(bg_shell_h);
        if avail > 0 {
            y += ctx
                .store
                .bg_shell
                .paint_precomputed(buf, Rect::new(content_x, y, content_w, avail), &bg_shell_rows);
            bg_shell_painted = true;
        }
    }
    if !bg_shell_painted {
        ctx.store.bg_shell.clear_area();
    }

    y = paint_extension_widgets(
        buf,
        content,
        y,
        dock.bottom().saturating_sub(1),
        above_widget_h,
        &ctx.store.widgets_above,
        theme.fg(ThemeToken::Muted),
    );

    let comp_y = y.min(rows.saturating_sub(1));
    let avail_for_composer = dock
        .bottom()
        .saturating_sub(comp_y + auth_login_h + below_widget_h + footer_h)
        .max(1)
        .min(rows.saturating_sub(comp_y).max(1));
    let actual_comp_h = composer_box_h.min(avail_for_composer);
    let composer_box = Rect::new(content_x, comp_y, content_w, actual_comp_h);
    let composer_inner = Rect::new(
        (content_x + prefix_w).min(cols.saturating_sub(1)),
        (comp_y + u16::from(actual_comp_h >= 3)).min(rows.saturating_sub(1)),
        content_w.saturating_sub(prefix_w + 1).max(1),
        actual_comp_h.saturating_sub(if actual_comp_h >= 3 { 2 } else { 0 }).max(1),
    );
    let hardware_cursor = paint_composer(
        buf,
        &ComposerPaintCtx {
            outer: composer_box,
            inner: composer_inner,
            composer: ctx.composer,
            visual_lines: &comp_lines,
            cursor_row,
            cursor_col,
            disconnected: ctx.store.connection.is_disconnected(),
            modal_blocks_focus: ctx.modals.has_blocking_modal()
                || ctx.modals.has_visible_overlay()
                || ctx.store.boot_resume_loading,
            surface: cfg.composer_surface,
            prompt_prefix: cfg.composer_prompt_prefix,
            show_hardware_cursor: ctx.show_hardware_cursor,
            theme,
        },
    );
    y = composer_box.bottom();

    let autocomplete = if let Some(menu) = autocomplete_menu {
        let avail_for_ac = dock.bottom().saturating_sub(y + below_widget_h + footer_h);
        let actual_ac_h = autocomplete_h.min(avail_for_ac);
        if actual_ac_h > 0 {
            let rect = Rect::new(content_x, y, content_w, actual_ac_h);
            paint_autocomplete_inline(buf, rect, menu, ac_max_visible, cfg.composer_surface, theme);
            y = rect.bottom();
            rect
        } else {
            Rect::default()
        }
    } else {
        Rect::default()
    };

    let (auth_login, auth_cursor) = if has_inline_auth
        && let Some(crate::modals::ActiveSelector::AuthLogin(auth)) = &mut ctx.modals.selector
    {
        let avail_for_auth = dock.bottom().saturating_sub(y + below_widget_h + footer_h);
        let actual_auth_h = auth_login_h.min(avail_for_auth);
        if actual_auth_h > 0 {
            let rect = Rect::new(content_x, y, content_w, actual_auth_h);
            let cur = auth.render_inline(buf, rect, theme);
            y = rect.bottom();
            (rect, cur)
        } else {
            auth.last_area = Rect::default();
            (Rect::default(), None)
        }
    } else {
        (Rect::default(), None)
    };
    let hardware_cursor = auth_cursor.or(hardware_cursor);

    y = paint_extension_widgets(
        buf,
        content,
        y,
        dock.bottom().saturating_sub(footer_h),
        below_widget_h,
        &ctx.store.widgets_below,
        theme.fg(ThemeToken::Dim),
    );

    let avail_footer = rows.saturating_sub(y);
    let footer = if cfg.footer_enabled && footer_h > 0 && avail_footer > 0 {
        let actual_footer_h = footer_h.min(avail_footer);
        let rect = Rect::new(content_x, rows.saturating_sub(actual_footer_h), content_w, actual_footer_h);
        let _ = ctx
            .store
            .footer
            .paint_precomputed(buf, rect, rect.y, &footer_rows);
        rect
    } else {
        Rect::default()
    };

    let overlay_rects = paint_active_overlays(
        buf,
        content,
        transcript,
        upper_h,
        view.scroll_top,
        jump_to_latest,
        ctx,
    );
    let kitty_deletions = apply_viewport_kitty_images(buf, transcript, &view, &overlay_rects, ctx.kitty_cache);
    let shimmer_eligible = working_rect_drawn.is_some()
        && !ctx.modals.has_blocking_modal()
        && !ctx.modals.has_visible_overlay()
        && ctx.modals.selector.is_none()
        && ctx.modals.search.is_none()
        && ctx.composer.autocomplete.is_none()
        && overlay_rects.is_empty();

    (
        RenderedFrameMeta {
            geometry: FrameGeometry {
                screen,
                content,
                sticky_header,
                transcript,
                jump_to_latest,
                scrollbar,
                dock,
                composer_box,
                composer_inner,
                autocomplete,
                auth_login,
                footer,
                hardware_cursor,
            },
            visible_entry_range: view.visible_entry_range,
            total_transcript_rows: view.total_rows,
            scroll_top: view.scroll_top,
            clickable_cards: view.clickable_cards,
            sticky_prompt_entry_id: if has_sticky { view.sticky_prompt_entry_id } else { None },
            kitty_deletions,
            working_rect: working_rect_drawn,
            shimmer_eligible,
        },
        transcript_rows,
    )
}

fn write_dock_lines(
    buf: &mut CellBuffer,
    x: u16,
    mut y: u16,
    right: u16,
    y_limit: u16,
    lines: &[String],
    style: Style,
) -> u16 {
    for line in lines {
        if y >= y_limit {
            break;
        }
        buf.write_str(x, y, right, line, style, None);
        y += 1;
    }
    y
}

fn paint_transcript_selection(
    buf: &mut CellBuffer,
    transcript: Rect,
    scroll_top: usize,
    active_range: Option<SelectionRange>,
) {
    let Some(sel_range) = active_range else {
        return;
    };
    let (s, e) = sel_range.normalized();
    let vp_start = scroll_top;
    let vp_end = scroll_top.saturating_add(usize::from(transcript.height));
    if e.row < vp_start || s.row >= vp_end {
        return;
    }
    let local_start_row = s.row.saturating_sub(vp_start);
    let local_start_col = if s.row < vp_start { 0 } else { s.col };
    let local_end_row = e.row.min(vp_end.saturating_sub(1)).saturating_sub(vp_start);
    let local_end_col = if e.row >= vp_end {
        usize::from(transcript.width)
    } else {
        e.col
    };
    let local_range = SelectionRange::new(local_start_row, local_start_col, local_end_row, local_end_col);
    buf.apply_selection_highlight(local_range, transcript, SelectionHighlight::ReverseVideo);
}

fn paint_jump_or_banner_pill(buf: &mut CellBuffer, transcript: Rect, ctx: &FrameRenderCtx<'_>) -> Rect {
    let theme = ctx.theme;
    let show_jump_pill = !ctx.store.doc.follow_tail()
        && transcript.height >= 2
        && transcript.width >= 16
        && !ctx.modals.has_blocking_modal()
        && !ctx.modals.has_visible_overlay()
        && ctx.modals.selector.is_none();
    if show_jump_pill {
        let unread = ctx.store.doc.unread_count();
        let bottom_key = ctx.keybindings.display_keys("tui.altScreen.bottom");
        let label = if unread > 0 {
            format!(" ↓ Jump to latest ({unread} new) · {bottom_key} ")
        } else {
            format!(" ↓ Jump to latest message · {bottom_key} ")
        };
        let pill_text = truncate_to_width(&label, usize::from(transcript.width));
        let pill_w = (display_width(&pill_text) as u16).min(transcript.width);
        let pill_x = transcript.x + transcript.width.saturating_sub(pill_w) / 2;
        let pill_y = transcript.bottom().saturating_sub(1);
        let pill_rect = Rect::new(pill_x, pill_y, pill_w, 1);
        let pill_style = Style::new()
            .fg(theme.color(ThemeToken::Text))
            .bg(theme.color(ThemeToken::SelectedBg));
        buf.fill_rect(pill_rect, ' ', pill_style);
        buf.write_str(pill_rect.x, pill_rect.y, pill_rect.right(), &pill_text, pill_style, None);
        return pill_rect;
    }

    if let Some((banner, _)) = &ctx.store.transient_banner
        && transcript.height >= 1
        && transcript.width >= 12
        && !ctx.modals.has_blocking_modal()
        && !ctx.modals.has_visible_overlay()
        && ctx.modals.selector.is_none()
    {
        let pill_text = truncate_to_width(&format!(" {banner} "), usize::from(transcript.width));
        let pill_w = (display_width(&pill_text) as u16).min(transcript.width);
        let pill_y = transcript.bottom().saturating_sub(1);
        let pill_rect = Rect::new(transcript.x, pill_y, pill_w, 1);
        let pill_style = Style::new()
            .fg(theme.color(ThemeToken::Dim))
            .bg(theme.color(ThemeToken::UserMessageBg));
        buf.fill_rect(pill_rect, ' ', pill_style);
        buf.write_str(pill_rect.x, pill_rect.y, pill_rect.right(), &pill_text, pill_style, None);
    }
    Rect::default()
}

fn paint_active_overlays(
    buf: &mut CellBuffer,
    content: Rect,
    transcript: Rect,
    upper_h: u16,
    scroll_top: usize,
    jump_to_latest: Rect,
    ctx: &mut FrameRenderCtx<'_>,
) -> Vec<Rect> {
    let theme = ctx.theme;
    let mut overlay_rects: Vec<Rect> = Vec::new();
    if !jump_to_latest.is_empty() {
        overlay_rects.push(jump_to_latest);
    }
    if let Some(search) = &mut ctx.modals.search
        && !transcript.is_empty()
    {
        let vis_end = scroll_top.saturating_add(usize::from(transcript.height));
        let vis_matches: Vec<SearchMatch> = search
            .matches
            .iter()
            .filter(|m| m.row >= scroll_top && m.row < vis_end)
            .map(|m| SearchMatch {
                row: m.row - scroll_top,
                col_start: m.col_start,
                col_end: m.col_end,
                is_current: m.is_current,
            })
            .collect();
        if !vis_matches.is_empty() {
            let match_s = Style::new()
                .fg(theme.color(ThemeToken::Text))
                .bg(theme.color(ThemeToken::SelectedBg));
            let cur_s = Style::new()
                .fg(theme.color(ThemeToken::UserMessageBg))
                .bg(theme.color(ThemeToken::Accent))
                .bold();
            buf.apply_search_highlights(&vis_matches, transcript, match_s, cur_s);
        }
        let bar = Rect::new(transcript.x, transcript.y, transcript.width, 1);
        search.render(buf, bar, theme);
        overlay_rects.push(bar);
    }

    if let Some(overlay) = ctx.modals.top_visible_overlay_mut() {
        overlay_rects.push(paint_metis_overlay(buf, content, overlay, theme));
    }
    if let Some(selector) = &mut ctx.modals.selector {
        let rect = paint_selector(buf, content, selector, theme);
        if !rect.is_empty() {
            overlay_rects.push(rect);
        }
    }
    if let Some(decision) = ctx.modals.active_decision_mut() {
        overlay_rects.push(paint_decision_modal(buf, content, decision, theme));
    }
    if let Some(q) = &mut ctx.modals.questionnaire {
        let q_area = if q.collapsed {
            Rect::new(content.x, 0, content.width, upper_h.max(1))
        } else {
            content
        };
        q.render(buf, q_area, theme);
        overlay_rects.push(q.modal_rect(q_area));
    }
    if let Some(boot) = &mut ctx.modals.boot {
        overlay_rects.push(paint_boot_modal(buf, content, boot, theme));
    } else if ctx.store.boot_resume_loading {
        let mut loading_sel = metis_tui_widgets::ResumeSelector::new(Vec::new()).with_capabilities(false, true);
        loading_sel.loading = true;
        loading_sel.render_fullscreen(buf, content, theme);
        overlay_rects.push(content);
    }
    overlay_rects
}

fn apply_viewport_kitty_images(
    buf: &mut CellBuffer,
    transcript: Rect,
    view: &PreparedViewport,
    overlay_rects: &[Rect],
    kitty_cache: &mut KittyImageCache,
) -> String {
    let mut prepared_slots = Vec::new();
    let mut visible_ids = Vec::new();
    let view_end = view.scroll_top.saturating_add(usize::from(transcript.height));
    for img in &view.images {
        let total_rows = usize::from(img.cell_size.rows.max(1));
        let abs_end = img.abs_start_row.saturating_add(total_rows);
        let vis_start = img.abs_start_row.max(view.scroll_top);
        let vis_end = abs_end.min(view_end);
        let visible_rows = vis_end.saturating_sub(vis_start);
        if visible_rows == 0 || transcript.is_empty() {
            continue;
        }
        let top_clipped = view.scroll_top.saturating_sub(img.abs_start_row);
        let crop = if top_clipped > 0 || visible_rows < total_rows {
            compute_vertical_crop(
                img.dims.height_px,
                img.cell_size.rows.max(1),
                top_clipped as u16,
                visible_rows as u16,
            )
        } else {
            None
        };
        let slot_y = transcript.y.saturating_add((vis_start - view.scroll_top) as u16);
        let slot_w = img.cell_size.columns.min(transcript.width).max(1);
        let slot_area = Rect::new(transcript.x, slot_y, slot_w, visible_rows as u16);
        let prepared = kitty_cache.prepare_slot(metis_tui_visual::KittySlotRequest {
            image_id: img.image_id,
            generation: img.generation,
            png_bytes: &img.png_bytes,
            dims: img.dims,
            cell_size: img.cell_size,
            area: slot_area,
            crop,
        });
        visible_ids.push(prepared.slot.image_id);
        prepared_slots.push(prepared.slot);
    }
    apply_kitty_slots_with_occlusion(buf, &prepared_slots, overlay_rects);
    kitty_cache.evict_offscreen(&visible_ids)
}

pub fn paint_working_shimmer_only(
    buf: &mut CellBuffer,
    working_rect: Rect,
    store: &AppStore,
    theme: &Theme,
    details_scratch: &mut String,
    spans_scratch: &mut Vec<metis_tui_render::StyledSpan>,
) -> bool {
    if working_rect.is_empty() || store.stopping_run || !store.working_indicator.snapshot.active {
        return false;
    }
    let Some(row) = store
        .working_indicator
        .render_row_with_scratch(usize::from(working_rect.width), theme, details_scratch, spans_scratch)
    else {
        return false;
    };
    buf.fill_rect(working_rect, ' ', Style::new());
    buf.paint_rows(std::slice::from_ref(&row), working_rect, 0);
    true
}

fn paint_extension_widgets(
    buf: &mut CellBuffer,
    content: Rect,
    mut y: u16,
    y_limit: u16,
    max_rows: u16,
    widgets: &[(String, Vec<String>)],
    style: Style,
) -> u16 {
    let total_lines: usize = widgets.iter().map(|(_, lines)| lines.len()).sum();
    let cap = usize::from(max_rows).min(usize::from(y_limit.saturating_sub(y)));
    let truncated = total_lines > cap && cap >= 2;
    let body_cap = if truncated { cap - 1 } else { cap };
    let mut painted = 0usize;
    let width = usize::from(content.width);
    'outer: for (_, lines) in widgets {
        for line in lines {
            if painted >= body_cap || y >= y_limit {
                break 'outer;
            }
            let row = parse_ansi_line_clipped(line, style, width, false);
            buf.paint_rows(std::slice::from_ref(&row), Rect::new(content.x, y, content.width, 1), 0);
            y += 1;
            painted += 1;
        }
    }
    if truncated && y < y_limit {
        let row = parse_ansi_line_clipped("... (widget truncated)", style, width, false);
        buf.paint_rows(std::slice::from_ref(&row), Rect::new(content.x, y, content.width, 1), 0);
        y += 1;
    }
    y
}

fn paint_scrollbar(
    buf: &mut CellBuffer,
    area: Rect,
    total_rows: usize,
    scroll_top: usize,
    viewport_h: usize,
    dragging: bool,
    theme: &Theme,
) {
    let track_h = usize::from(area.height);
    if track_h == 0 {
        return;
    }
    let track_style = theme.fg(ThemeToken::ScrollbarTrack);
    let thumb_style = theme.fg(ThemeToken::ScrollbarThumb);
    let (thumb_top, thumb_h) = scrollbar_thumb_metrics(total_rows, scroll_top, viewport_h, track_h);
    let thumb_glyph = if dragging { "█" } else { "┃" };

    for dy in 0..track_h {
        let y = area.y + dy as u16;
        let is_thumb = dy >= thumb_top && dy < thumb_top + thumb_h;
        let (glyph, style) = if is_thumb {
            (thumb_glyph, thumb_style)
        } else {
            ("│", track_style)
        };
        buf.set_cell(area.x, y, glyph, 1, style, 0);
    }
}

fn wrap_notification_lines(message: &str, max_width: usize, max_rows: usize) -> Vec<String> {
    if max_width == 0 || max_rows == 0 {
        return Vec::new();
    }
    let body_w = max_width.saturating_sub(2).max(1);
    let mut out = Vec::new();
    for (line_idx, raw_line) in message.lines().enumerate() {
        let trimmed_end = raw_line.trim_end();
        let prefix = if line_idx == 0 { "• " } else { "  " };
        if trimmed_end.is_empty() {
            if out.len() < max_rows {
                out.push(prefix.trim_end().to_string());
            }
            continue;
        }
        let mut rest = trimmed_end;
        let mut first_wrap = true;
        while !rest.is_empty() && out.len() < max_rows {
            let pfx = if first_wrap { prefix } else { "  " };
            first_wrap = false;
            if display_width(rest) <= body_w {
                out.push(format!("{pfx}{rest}"));
                break;
            }
            let mut split_at = 0usize;
            let mut w = 0usize;
            for (i, ch) in rest.char_indices() {
                let mut b = [0u8; 4];
                let cw = display_width(ch.encode_utf8(&mut b));
                if w + cw > body_w && split_at > 0 {
                    break;
                }
                w += cw;
                split_at = i + ch.len_utf8();
            }
            if split_at == 0 {
                split_at = rest.chars().next().map_or(rest.len(), char::len_utf8);
            }
            out.push(format!("{pfx}{}", &rest[..split_at]));
            rest = &rest[split_at..];
        }
    }
    if out.is_empty() {
        out.push("•".to_string());
    }
    out
}

fn build_queued_preview_lines(
    steering: &[String],
    follow_up: &[String],
    max_width: usize,
    dequeue_key: &str,
    max_item_rows: usize,
) -> Vec<String> {
    if steering.is_empty() && follow_up.is_empty() {
        return Vec::new();
    }
    let total = steering.len() + follow_up.len();
    let cap = max_item_rows.max(1);
    let mut out = Vec::new();
    let mut shown = 0usize;
    for (prefix, items) in [("Steering: ", steering), ("Follow-up: ", follow_up)] {
        for msg in items {
            if shown >= cap {
                break;
            }
            let single = msg
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            out.push(truncate_to_width(&format!("{prefix}{single}"), max_width));
            shown += 1;
        }
    }
    let hidden = total.saturating_sub(shown);
    let hint = if hidden > 0 {
        format!("  ↳ +{hidden} more · {dequeue_key} to edit queued messages")
    } else {
        format!("  ↳ {dequeue_key} to edit queued messages")
    };
    out.push(truncate_to_width(&hint, max_width));
    out
}

fn build_effective_footer_snapshot(store: &AppStore) -> metis_tui_widgets::FooterSnapshot {
    let mut snap = store.footer_snapshot.clone();
    let mut status_badges = Vec::new();
    match &store.connection {
        ConnectionState::Dormant { hibernated } => {
            status_badges.push(if *hibernated {
                "[hibernated · 0 MiB]".to_string()
            } else {
                "[dormant · 0 MiB]".to_string()
            });
        }
        ConnectionState::Connecting => status_badges.push("[connecting…]".to_string()),
        ConnectionState::Negotiated { .. } => status_badges.push("[bootstrapping…]".to_string()),
        ConnectionState::Ready {
            project_trusted,
            needs_login,
            ..
        } => {
            if !*project_trusted {
                status_badges.push("[untrusted]".to_string());
            }
            if *needs_login {
                status_badges.push("[login required]".to_string());
            }
        }
        ConnectionState::Disconnected { .. } => status_badges.push("[DISCONNECTED]".to_string()),
    }
    if !store.doc.follow_tail() && store.doc.unread_count() > 0 {
        status_badges.push(format!("↓ {} new", store.doc.unread_count()));
    }
    if !status_badges.is_empty() {
        snap.extension_statuses.push(metis_tui_widgets::ExtensionStatus {
            key: "metis-state".to_string(),
            text: status_badges.join(" · "),
        });
    }
    snap
}

#[cfg(test)]
mod tests {
    use super::*;
    use composer_paint::DARK_SURFACE_BG;

    #[test]
    fn default_layout_uses_full_terminal_width_on_wide_screens() {
        let mut store = AppStore::default();
        let composer = Composer::default();
        let mut modals = ModalStack::default();
        let selection = MouseSelectionState::default();
        let mut kitty_cache = KittyImageCache::default();
        let theme = Theme::metis_default();
        let cfg = LayoutConfig::default();
        let keybindings = crate::keybindings::KeybindingsConfig::with_platform_defaults(false, false, false);
        let mut ctx = FrameRenderCtx {
            store: &mut store,
            composer: &composer,
            modals: &mut modals,
            selection: &selection,
            kitty_cache: &mut kitty_cache,
            theme: &theme,
            cfg: &cfg,
            keybindings: &keybindings,
            cwd_display: "~/repo",
            show_hardware_cursor: true,
        };
        let frame = render_fullscreen_frame(180, 40, &mut ctx);
        assert_eq!(frame.geometry.content.x, 2);
        assert_eq!(frame.geometry.content.width, 176);
        assert_eq!(frame.geometry.dock.x, 2);
        assert_eq!(frame.geometry.dock.width, 176);
        assert_eq!(frame.geometry.composer_box.width, 176);

        let zero_margin = LayoutConfig {
            margin_x: 0,
            ..LayoutConfig::default()
        };
        let mut ctx0 = FrameRenderCtx {
            cfg: &zero_margin,
            ..ctx
        };
        let frame0 = render_fullscreen_frame(180, 40, &mut ctx0);
        assert_eq!(frame0.geometry.content.x, 0);
        assert_eq!(frame0.geometry.content.width, 180);
    }

    #[test]
    fn composer_surface_fills_dark_gray_and_multiline_notifications_wrap() {
        let mut store = AppStore::default();
        store.push_notification(NotifyLevel::Info, "line1\nline2\nline3");
        let composer = Composer::default();
        let mut modals = ModalStack::default();
        let selection = MouseSelectionState::default();
        let mut kitty_cache = KittyImageCache::default();
        let theme = Theme::metis_default();
        let cfg = LayoutConfig::default();
        let keybindings = crate::keybindings::KeybindingsConfig::with_platform_defaults(false, false, false);
        let mut ctx = FrameRenderCtx {
            store: &mut store,
            composer: &composer,
            modals: &mut modals,
            selection: &selection,
            kitty_cache: &mut kitty_cache,
            theme: &theme,
            cfg: &cfg,
            keybindings: &keybindings,
            cwd_display: "~/repo",
            show_hardware_cursor: true,
        };
        let frame = render_fullscreen_frame(100, 30, &mut ctx);
        let cell = frame
            .buffer
            .get(frame.geometry.composer_box.x, frame.geometry.composer_box.y)
            .unwrap();
        assert_eq!(cell.style().bg, DARK_SURFACE_BG);
        assert_eq!(cell.grapheme, " ");
        let plain: String = (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| frame.buffer.get(x, y).unwrap().grapheme.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("line1"));
        assert!(plain.contains("line2"));
        assert!(plain.contains("line3"));
    }
}
