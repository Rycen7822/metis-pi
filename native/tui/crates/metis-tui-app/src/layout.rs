use std::time::{Duration, Instant};

use metis_tui_protocol::{BootDecisionKind, DecisionKind, NotifyLevel};
use metis_tui_render::{
    CellBuffer, MarkdownOptions, Rect, SearchMatch, SelectionExtractor, SelectionHighlight,
    SelectionPoint, SelectionRange, Style, StyledRow, Theme, ThemeToken, display_width,
    render_markdown, truncate_to_width as render_truncate_to_width,
};
use metis_tui_visual::{
    KittyImageCache, VisualMarkdownHooks, apply_kitty_slots_with_occlusion, compute_vertical_crop,
};
use metis_tui_widgets::{centered_rect, paint_rows_clamped};

use crate::composer::{AutocompleteMenu, Composer};
use crate::history::ClickableTranscriptCard;
use crate::modals::{
    ActiveSelector, BootDecisionModal, DecisionModal, LoginModal, ModalStack, NativeOverlayView,
};
use crate::panels::{ActiveMetisPanel, MetisOverlayEntry};
use crate::store::{AppStore, ConnectionState};

const MAX_COMPOSER_VISIBLE_LINES: u16 = 8;
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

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
    pub scrollbar: ScrollbarMode,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            max_content_width: None,
            scrollbar: ScrollbarMode::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameGeometry {
    pub screen: Rect,
    pub content: Rect,
    pub sticky_header: Rect,
    pub transcript: Rect,
    pub scrollbar: Rect,
    pub dock: Rect,
    pub composer_box: Rect,
    pub composer_inner: Rect,
    pub footer: Rect,
    pub hardware_cursor: Option<(u16, u16)>,
}

#[derive(Debug, Default)]
pub struct MouseSelectionState {
    pub dragging: bool,
    pub dragging_scrollbar: bool,
    anchor: Option<SelectionPoint>,
    pub active_range: Option<SelectionRange>,
    last_click: Option<(Instant, u16, u16, u8)>,
}

impl MouseSelectionState {
    pub fn clear(&mut self) {
        self.dragging = false;
        self.dragging_scrollbar = false;
        self.anchor = None;
        self.active_range = None;
    }

    pub fn has_selection(&self) -> bool {
        self.active_range.is_some()
    }

    pub fn on_transcript_press(&mut self, col: usize, row: usize, rows: &[StyledRow], now: Instant) {
        let click_count = match self.last_click {
            Some((at, lx, ly, count))
                if now.duration_since(at) <= MULTI_CLICK_WINDOW
                    && usize::from(lx) == col
                    && usize::from(ly) == row =>
            {
                (count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some((now, col as u16, row as u16, click_count));

        match click_count {
            2 => {
                self.dragging = false;
                self.anchor = None;
                self.active_range = word_range_at(rows, row, col);
            }
            3 => {
                self.dragging = false;
                self.anchor = None;
                self.active_range = rows
                    .get(row)
                    .map(|r| SelectionRange::new(row, 0, row, r.display_width().max(1)));
            }
            _ => {
                self.dragging = true;
                self.anchor = Some(SelectionPoint { row, col });
                self.active_range = None;
            }
        }
    }

    pub fn on_transcript_drag(&mut self, col: usize, row: usize) {
        if !self.dragging {
            return;
        }
        if let Some(anchor) = self.anchor {
            let end = SelectionPoint { row, col };
            if anchor != end {
                self.active_range = Some(SelectionRange { start: anchor, end });
            }
        }
    }

    pub fn on_release(&mut self) {
        self.dragging = false;
        self.dragging_scrollbar = false;
    }

    pub fn extract_text(&self, rows: &[StyledRow]) -> Option<String> {
        let range = self.active_range?;
        SelectionExtractor::extract(rows, range)
    }
}

fn word_range_at(rows: &[StyledRow], row: usize, col: usize) -> Option<SelectionRange> {
    let plain = rows.get(row)?.plain_text();
    let mut cols: Vec<(usize, usize, char)> = Vec::new();
    let mut cur_col = 0usize;
    for ch in plain.chars() {
        let mut buf = [0u8; 4];
        let w = display_width(ch.encode_utf8(&mut buf)).max(1);
        cols.push((cur_col, cur_col + w, ch));
        cur_col += w;
    }
    let idx = cols.iter().position(|(s, e, _)| col >= *s && col < *e)?;
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    if !is_word(cols[idx].2) {
        return Some(SelectionRange::new(row, cols[idx].0, row, cols[idx].1));
    }
    let mut start = idx;
    while start > 0 && is_word(cols[start - 1].2) {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < cols.len() && is_word(cols[end + 1].2) {
        end += 1;
    }
    Some(SelectionRange::new(row, cols[start].0, row, cols[end].1))
}

pub struct RenderedFrame {
    pub buffer: CellBuffer,
    pub geometry: FrameGeometry,
    pub transcript_rows: Vec<StyledRow>,
    pub visible_entry_range: std::ops::Range<usize>,
    pub total_transcript_rows: usize,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
    pub kitty_deletions: String,
}

pub struct RenderedFrameMeta {
    pub geometry: FrameGeometry,
    pub visible_entry_range: std::ops::Range<usize>,
    pub total_transcript_rows: usize,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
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
    pub cwd_display: &'a str,
}

pub fn render_fullscreen_frame(cols: u16, rows: u16, ctx: &mut FrameRenderCtx<'_>) -> RenderedFrame {
    let mut buf = CellBuffer::new(cols.max(16), rows.max(6));
    let (meta, transcript_rows) = render_fullscreen_frame_into(cols, rows, ctx, &mut buf, true);
    RenderedFrame {
        buffer: buf,
        geometry: meta.geometry,
        transcript_rows,
        visible_entry_range: meta.visible_entry_range,
        total_transcript_rows: meta.total_transcript_rows,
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
    let cols = cols.max(16);
    let rows = rows.max(6);
    let screen = Rect::new(0, 0, cols, rows);
    if buf.width() != cols || buf.height() != rows {
        *buf = CellBuffer::new(cols, rows);
    } else {
        buf.clear_reuse();
    }
    let theme = ctx.theme;
    let cfg = ctx.cfg;

    let content_w = cfg.max_content_width.map_or(cols, |max_w| cols.min(max_w.max(20)));
    let content_x = (cols - content_w) / 2;
    let content = Rect::new(content_x, 0, content_w, rows);

    let composer_inner_w = content_w.saturating_sub(4).max(4);
    let (comp_lines, cursor_row, cursor_col) = ctx.composer.visual_lines_and_cursor_arc(usize::from(composer_inner_w));
    let composer_box_h = (comp_lines.len() as u16).clamp(1, MAX_COMPOSER_VISIBLE_LINES) + 2;

    if ctx.store.header.cwd.is_empty() {
        ctx.store.header.cwd = ctx.cwd_display.to_string();
    }
    if ctx.store.footer_snapshot.cwd.is_empty() {
        ctx.store.footer_snapshot.cwd = ctx.cwd_display.to_string();
    }
    let footer_snapshot = build_effective_footer_snapshot(ctx.store);
    let footer_rows = ctx
        .store
        .footer
        .render_rows_at(&footer_snapshot, content_x, 0, usize::from(content_w), theme);
    let footer_h = (footer_rows.len() as u16).clamp(1, 4);

    let subagent_rows = ctx
        .store
        .subagent_widget
        .render_rows_at(content_x, 0, usize::from(content_w), theme);
    let subagent_h = (subagent_rows.len() as u16).min(6);
    let bg_shell_rows = ctx.store.bg_shell.render_rows(usize::from(content_w), theme);
    let bg_shell_h = (bg_shell_rows.len() as u16).min(8);

    let disconnected_h = u16::from(ctx.store.connection.is_disconnected());
    let toast_h = u16::from(!ctx.store.notifications.is_empty());
    let queue_h = u16::from(!ctx.store.pending_steering.is_empty() || !ctx.store.pending_follow_up.is_empty());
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
        .map(|(_, lines)| lines.len() as u16)
        .sum::<u16>()
        .min(4);
    let below_widget_h = ctx
        .store
        .widgets_below
        .iter()
        .map(|(_, lines)| lines.len() as u16)
        .sum::<u16>()
        .min(3);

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
        + below_widget_h
        + footer_h;
    let dock_h = raw_dock_h.min(rows.saturating_sub(2));
    let upper_h = rows.saturating_sub(dock_h);

    let reserve_scrollbar = cfg.scrollbar != ScrollbarMode::Never && content_w > 12;
    let transcript_w = if reserve_scrollbar { content_w - 1 } else { content_w };

    let header_rows = ctx.store.header.render_rows(usize::from(content_w), theme);
    let has_sticky = upper_h >= 3 && ctx.store.doc.has_sticky_prompt(usize::from(upper_h));
    let top_chrome_h: u16 = if has_sticky {
        1
    } else if !header_rows.is_empty() && upper_h >= (header_rows.len() as u16 + 3) {
        header_rows.len() as u16
    } else {
        0
    };
    let transcript_h = upper_h.saturating_sub(top_chrome_h);

    let view = ctx.store.doc.prepare_viewport(
        transcript_w,
        usize::from(transcript_h.max(1)),
        theme,
        ctx.store.tools_expanded,
        ctx.store.thinking_mode,
    );
    let mut transcript_rows = Vec::new();
    if collect_transcript_rows {
        ctx.store.doc.collect_prepared_rows(&view, &mut transcript_rows);
    }

    let show_scrollbar = match cfg.scrollbar {
        ScrollbarMode::Never => false,
        ScrollbarMode::Always => reserve_scrollbar,
        ScrollbarMode::Auto => {
            reserve_scrollbar
                && (view.total_rows > usize::from(transcript_h) || ctx.store.doc.has_more_older())
        }
    };

    let sticky_header = Rect::new(content_x, 0, content_w, top_chrome_h);
    let transcript = Rect::new(
        content_x,
        top_chrome_h,
        if show_scrollbar { content_w - 1 } else { content_w },
        transcript_h,
    );
    let scrollbar = Rect::new(transcript.right(), top_chrome_h, u16::from(show_scrollbar), transcript_h);
    let dock = Rect::new(content_x, upper_h, content_w, dock_h);

    if has_sticky && let Some(prompt) = &view.sticky_prompt {
        let bg = theme.color(ThemeToken::UserMessageBg);
        let style = theme.fg(ThemeToken::Muted).bg(bg);
        buf.fill_rect(sticky_header, ' ', style);
        let label = format!("› {}", truncate_to_width(prompt, usize::from(content_w.saturating_sub(4))));
        buf.write_str(sticky_header.x + 1, sticky_header.y, sticky_header.right(), &label, style, None);
    } else if top_chrome_h > 0 {
        let _ = paint_rows_clamped(buf, sticky_header, &header_rows);
    }

    ctx.store.doc.paint_prepared_viewport(&view, buf, transcript);
    if let Some(sel_range) = ctx.selection.active_range {
        buf.apply_selection_highlight(
            sel_range,
            transcript,
            SelectionHighlight::ThemeBg {
                bg: theme.color(ThemeToken::SelectedBg),
                fg: None,
            },
        );
    }

    if !scrollbar.is_empty() {
        paint_scrollbar(buf, scrollbar, view.total_rows, view.scroll_top, usize::from(transcript_h), theme);
    }

    let mut y = dock.y;
    if disconnected_h > 0 && y < dock.bottom() {
        let banner_style = theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::Error)).bold();
        buf.fill_rect(Rect::new(content_x, y, content_w, 1), ' ', banner_style);
        let msg = " Backend disconnected — in-flight outcome unknown (read-only; select+Ctrl+C copy, Ctrl+C x2 quit)";
        buf.write_str(content_x, y, content.right(), &truncate_to_width(msg, usize::from(content_w)), banner_style, None);
        y += 1;
    }

    if toast_h > 0
        && y < dock.bottom()
        && let Some(toast) = ctx.store.notifications.back()
    {
        let tok = match toast.level {
            NotifyLevel::Error => ThemeToken::Error,
            NotifyLevel::Warning => ThemeToken::Warning,
            NotifyLevel::Info | NotifyLevel::Unknown(_) => ThemeToken::Accent,
        };
        let line = format!("● {}", toast.message);
        buf.write_str(content_x, y, content.right(), &truncate_to_width(&line, usize::from(content_w)), theme.fg(tok), None);
        y += 1;
    }

    if queue_h > 0 && y < dock.bottom() {
        let q_text = format!(
            "Queued: {} steer · {} follow-up",
            ctx.store.pending_steering.len(),
            ctx.store.pending_follow_up.len()
        );
        buf.write_str(
            content_x,
            y,
            content.right(),
            &truncate_to_width(&q_text, usize::from(content_w)),
            theme.fg(ThemeToken::Warning),
            None,
        );
        y += 1;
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
    if subagent_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let avail = dock.bottom().saturating_sub(y + footer_h + 1).min(subagent_h);
        if avail > 0 {
            y += ctx
                .store
                .subagent_widget
                .paint_precomputed(buf, Rect::new(content_x, y, content_w, avail), y, &subagent_rows);
        }
    }
    if bg_shell_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let avail = dock.bottom().saturating_sub(y + footer_h + 1).min(bg_shell_h);
        if avail > 0 {
            y += ctx
                .store
                .bg_shell
                .paint_precomputed(buf, Rect::new(content_x, y, content_w, avail), &bg_shell_rows);
        }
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

    let avail_for_composer = dock.bottom().saturating_sub(y + below_widget_h + footer_h).max(1);
    let actual_comp_h = composer_box_h.min(avail_for_composer);
    let composer_box = Rect::new(content_x, y, content_w, actual_comp_h);
    let composer_inner = Rect::new(
        content_x + 2,
        y + u16::from(actual_comp_h >= 3),
        content_w.saturating_sub(3),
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
            modal_blocks_focus: ctx.modals.has_blocking_modal() || !ctx.modals.overlays.is_empty(),
            theme,
        },
    );
    y = composer_box.bottom();

    y = paint_extension_widgets(
        buf,
        content,
        y,
        dock.bottom().saturating_sub(footer_h),
        below_widget_h,
        &ctx.store.widgets_below,
        theme.fg(ThemeToken::Dim),
    );

    let actual_footer_h = footer_h.min(rows.saturating_sub(y).max(1));
    let footer = Rect::new(content_x, rows.saturating_sub(actual_footer_h), content_w, actual_footer_h);
    let _ = ctx
        .store
        .footer
        .paint_precomputed(buf, footer, footer.y, &footer_rows);

    let mut overlay_rects: Vec<Rect> = Vec::new();
    if let Some(search) = &mut ctx.modals.search
        && !transcript.is_empty()
    {
        let vis_end = view.scroll_top.saturating_add(usize::from(transcript.height));
        let vis_matches: Vec<SearchMatch> = search
            .matches
            .iter()
            .filter(|m| m.row >= view.scroll_top && m.row < vis_end)
            .map(|m| SearchMatch {
                row: m.row - view.scroll_top,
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

    if !ctx.modals.has_blocking_modal()
        && ctx.modals.overlays.is_empty()
        && ctx.modals.search.is_none()
        && let Some(menu) = &ctx.composer.autocomplete
        && let Some(r) = paint_autocomplete(buf, composer_box, menu, theme)
    {
        overlay_rects.push(r);
    }

    if let Some(overlay) = ctx.modals.overlays.last_mut() {
        overlay_rects.push(paint_metis_overlay(buf, content, overlay, theme));
    }
    if let Some(selector) = &mut ctx.modals.selector {
        overlay_rects.push(paint_selector(buf, content, selector, theme));
    }
    if let Some(decision) = ctx.modals.active_decision() {
        overlay_rects.push(paint_decision_modal(buf, content, decision, theme));
    }
    if let Some(q) = &mut ctx.modals.questionnaire {
        let q_area = if q.collapsed {
            Rect::new(content_x, 0, content_w, upper_h.max(1))
        } else {
            content
        };
        q.render(buf, q_area, theme);
        overlay_rects.push(q.modal_rect(q_area));
    }
    if let Some(login) = &ctx.modals.login {
        overlay_rects.push(paint_login_modal(buf, content, login, theme));
    }
    if let Some(boot) = &ctx.modals.boot {
        overlay_rects.push(paint_boot_modal(buf, content, boot, theme));
    }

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
        let prepared = ctx.kitty_cache.prepare_slot(metis_tui_visual::KittySlotRequest {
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
    apply_kitty_slots_with_occlusion(buf, &prepared_slots, &overlay_rects);
    let kitty_deletions = ctx.kitty_cache.evict_offscreen(&visible_ids);
    let shimmer_eligible = working_rect_drawn.is_some()
        && !ctx.modals.has_blocking_modal()
        && ctx.modals.overlays.is_empty()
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
                scrollbar,
                dock,
                composer_box,
                composer_inner,
                footer,
                hardware_cursor,
            },
            visible_entry_range: view.visible_entry_range,
            total_transcript_rows: view.total_rows,
            clickable_cards: view.clickable_cards,
            kitty_deletions,
            working_rect: working_rect_drawn,
            shimmer_eligible,
        },
        transcript_rows,
    )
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
    let mut painted = 0u16;
    for (_, lines) in widgets {
        for line in lines {
            if painted >= max_rows || y >= y_limit {
                return y;
            }
            buf.write_str(
                content.x,
                y,
                content.right(),
                &truncate_to_width(line, usize::from(content.width)),
                style,
                None,
            );
            y += 1;
            painted += 1;
        }
    }
    y
}

fn paint_scrollbar(
    buf: &mut CellBuffer,
    area: Rect,
    total_rows: usize,
    scroll_top: usize,
    viewport_h: usize,
    theme: &Theme,
) {
    let track_h = usize::from(area.height);
    if track_h == 0 {
        return;
    }
    let track_style = theme.fg(ThemeToken::ScrollbarTrack);
    let thumb_style = theme.fg(ThemeToken::ScrollbarThumb);

    let effective_total = total_rows.max(viewport_h).max(1);
    let thumb_h = ((viewport_h * track_h) / effective_total).clamp(1, track_h);
    let max_scroll = total_rows.saturating_sub(viewport_h);
    let max_thumb_top = track_h.saturating_sub(thumb_h);
    let thumb_top = (scroll_top * max_thumb_top)
        .checked_div(max_scroll)
        .unwrap_or(max_thumb_top);

    for dy in 0..track_h {
        let y = area.y + dy as u16;
        let is_thumb = dy >= thumb_top && dy < thumb_top + thumb_h;
        let (glyph, style) = if is_thumb {
            ("█", thumb_style)
        } else {
            ("│", track_style)
        };
        buf.set_cell(area.x, y, glyph, 1, style, 0);
    }
}

struct ComposerPaintCtx<'a> {
    outer: Rect,
    inner: Rect,
    composer: &'a Composer,
    visual_lines: &'a [String],
    cursor_row: usize,
    cursor_col: usize,
    disconnected: bool,
    modal_blocks_focus: bool,
    theme: &'a Theme,
}

fn paint_composer(buf: &mut CellBuffer, ctx: &ComposerPaintCtx<'_>) -> Option<(u16, u16)> {
    let border_tok = if ctx.disconnected {
        ThemeToken::Error
    } else if ctx.modal_blocks_focus {
        ThemeToken::BorderMuted
    } else {
        ThemeToken::BorderAccent
    };
    let border_style = ctx.theme.fg(border_tok);
    if ctx.outer.height >= 3 {
        let rule = "─".repeat(usize::from(ctx.outer.width));
        buf.write_str(ctx.outer.x, ctx.outer.y, ctx.outer.right(), &rule, border_style, None);
        buf.write_str(ctx.outer.x, ctx.outer.bottom() - 1, ctx.outer.right(), &rule, border_style, None);
    }

    let visible_h = usize::from(ctx.inner.height.max(1));
    let scroll_y = if ctx.cursor_row >= visible_h {
        ctx.cursor_row + 1 - visible_h
    } else {
        0
    };

    buf.write_str(
        ctx.outer.x,
        ctx.inner.y,
        ctx.inner.x,
        "› ",
        ctx.theme.fg(ThemeToken::Accent).bold(),
        None,
    );

    if ctx.composer.is_empty() {
        let placeholder = if ctx.disconnected {
            "Disconnected (read-only)"
        } else {
            "Message Metis… (/ commands, @ files, Shift+Enter newline, Ctrl+G $EDITOR)"
        };
        buf.write_str(
            ctx.inner.x,
            ctx.inner.y,
            ctx.inner.right(),
            &truncate_to_width(placeholder, usize::from(ctx.inner.width)),
            ctx.theme.fg(ThemeToken::Dim),
            None,
        );
    } else {
        let text_style = ctx.theme.fg(ThemeToken::Text);
        for dy in 0..visible_h {
            if let Some(line) = ctx.visual_lines.get(scroll_y + dy) {
                buf.write_str(ctx.inner.x, ctx.inner.y + dy as u16, ctx.inner.right(), line, text_style, None);
            }
        }
    }

    if ctx.modal_blocks_focus || ctx.disconnected {
        None
    } else {
        let cy = ctx.inner.y + (ctx.cursor_row.saturating_sub(scroll_y) as u16).min(ctx.inner.height.saturating_sub(1));
        let cx = ctx.inner.x + (ctx.cursor_col as u16).min(ctx.inner.width.saturating_sub(1));
        Some((cx, cy))
    }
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
        ConnectionState::Ready { project_trusted, needs_login, .. } => {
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

fn paint_autocomplete(buf: &mut CellBuffer, composer_box: Rect, menu: &AutocompleteMenu, theme: &Theme) -> Option<Rect> {
    if menu.items.is_empty() || composer_box.y < 3 {
        return None;
    }
    let max_items = menu.items.len().min(6).min(usize::from(composer_box.y.saturating_sub(2)));
    if max_items == 0 {
        return None;
    }
    let box_h = max_items as u16 + 2;
    let box_w = composer_box.width.clamp(16, 64);
    let dest = Rect::new(composer_box.x, composer_box.y - box_h, box_w, box_h);
    let mut overlay = build_box_buffer(box_w, box_h, "Completions (Tab/Enter)", theme, ThemeToken::BorderAccent);

    let scroll = if menu.selected >= max_items {
        menu.selected + 1 - max_items
    } else {
        0
    };
    for idx in 0..max_items {
        let item_idx = scroll + idx;
        let Some(item) = menu.items.get(item_idx) else {
            break;
        };
        let row_style = if item_idx == menu.selected {
            theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::SelectedBg)).bold()
        } else {
            theme.fg(ThemeToken::Text)
        };
        let y = 1 + idx as u16;
        overlay.fill_rect(Rect::new(1, y, box_w - 2, 1), ' ', row_style);
        let text = match &item.description {
            Some(desc) => format!("{} — {desc}", item.label),
            None => item.label.clone(),
        };
        overlay.write_str(
            2,
            y,
            box_w - 1,
            &truncate_to_width(&text, usize::from(box_w.saturating_sub(3))),
            row_style,
            None,
        );
    }
    buf.composite(&overlay, dest, buf.bounds());
    Some(dest)
}

fn paint_boot_modal(buf: &mut CellBuffer, content: Rect, modal: &BootDecisionModal, theme: &Theme) -> Rect {
    let box_w = content.width.clamp(36, 78);
    let box_h = (8 + modal.payload.options.len() as u16).min(content.height.saturating_sub(2)).max(8);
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
    ov.write_str(2, y, box_w - 2, &truncate_to_width(&cwd_line, inner_w), theme.fg(ThemeToken::Accent).bold(), None);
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

    for (idx, opt) in modal.payload.options.iter().enumerate() {
        if y >= box_h.saturating_sub(2) {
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
        ov.fill_rect(Rect::new(1, y, box_w - 2, 1), ' ', style);
        let prefix = if is_sel { "▸ " } else { "  " };
        let label = format!("{prefix}{}. {}", idx + 1, opt.label);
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

fn paint_login_modal(buf: &mut CellBuffer, content: Rect, modal: &LoginModal, theme: &Theme) -> Rect {
    let box_w = content.width.clamp(36, 72);
    let box_h = 8u16.min(content.height.saturating_sub(2)).max(6);
    let dest = centered_rect(content, box_w, box_h);
    let title = format!("Restricted Login ({})", modal.provider);
    let mut ov = build_box_buffer(box_w, box_h, &title, theme, ThemeToken::Warning);
    let inner_w = usize::from(box_w.saturating_sub(4));

    ov.write_str(2, 1, box_w - 2, &truncate_to_width(&modal.prompt, inner_w), theme.fg(ThemeToken::Muted), None);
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

fn paint_decision_modal(buf: &mut CellBuffer, content: Rect, modal: &DecisionModal, theme: &Theme) -> Rect {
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
        12
    } else {
        9
    };
    let box_h = desired_h.min(content.height.saturating_sub(2)).max(7);
    let dest = centered_rect(content, box_w, box_h);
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
                for (idx, opt) in modal.payload.options.iter().enumerate() {
                    let row_y = y + idx as u16;
                    if row_y >= box_h.saturating_sub(2) {
                        break;
                    }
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
                ov.write_str(
                    2,
                    box_h - 2,
                    box_w - 2,
                    &truncate_to_width("↑/↓ select · Enter choose · Esc cancel", inner_w),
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
                let display = if modal.text_input.is_empty() {
                    modal.payload.placeholder.as_deref().unwrap_or("")
                } else {
                    modal.text_input.as_str()
                };
                let fg = if modal.text_input.is_empty() {
                    ThemeToken::Dim
                } else {
                    ThemeToken::Text
                };
                for (i, line) in display.lines().take(usize::from(area_h)).enumerate() {
                    ov.write_str(
                        3,
                        y + i as u16,
                        box_w - 3,
                        &truncate_to_width(line, inner_w.saturating_sub(2)),
                        theme.fg(fg).bg(bg),
                        None,
                    );
                }
                let hint = if modal.payload.kind == DecisionKind::Editor {
                    "Ctrl+S submit · Enter newline · Esc cancel"
                } else {
                    "Enter submit · Esc cancel"
                };
                ov.write_str(2, box_h - 2, box_w - 2, &truncate_to_width(hint, inner_w), theme.fg(ThemeToken::Dim), None);
            }
            DecisionKind::Form | DecisionKind::Questionnaire => {}
        }
    }
    buf.composite(&ov, dest, buf.bounds());
    dest
}

fn paint_selector(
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
            r.render(buf, content, theme);
            r.modal_rect(content)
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
        ActiveSelector::Changelog { title, lines, scroll } => {
            paint_text_box_overlay(buf, content, title, lines, *scroll, (92, 24), theme)
        }
    }
}

fn paint_metis_overlay(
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
        ActiveMetisPanel::Generic(ov) => paint_overlay(buf, content, ov, theme),
    }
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
        ov.write_str(
            2,
            1 + dy as u16,
            box_w - 2,
            &truncate_to_width(line, inner_w),
            theme.fg(ThemeToken::Text),
            None,
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_layout_uses_full_terminal_width_on_wide_screens() {
        let mut store = AppStore::default();
        let composer = Composer::default();
        let mut modals = ModalStack::default();
        let selection = MouseSelectionState::default();
        let mut kitty_cache = KittyImageCache::default();
        let theme = Theme::metis_default();
        let cfg = LayoutConfig::default();
        let mut ctx = FrameRenderCtx {
            store: &mut store,
            composer: &composer,
            modals: &mut modals,
            selection: &selection,
            kitty_cache: &mut kitty_cache,
            theme: &theme,
            cfg: &cfg,
            cwd_display: "~/repo",
        };
        let frame = render_fullscreen_frame(180, 40, &mut ctx);
        assert_eq!(frame.geometry.content.x, 0);
        assert_eq!(frame.geometry.content.width, 180);
        assert_eq!(frame.geometry.dock.x, 0);
        assert_eq!(frame.geometry.dock.width, 180);
        assert_eq!(frame.geometry.composer_box.width, 180);
    }
}
