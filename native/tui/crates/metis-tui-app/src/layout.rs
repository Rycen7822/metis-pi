use std::time::{Duration, Instant};

use metis_tui_protocol::{BootDecisionKind, DecisionKind, NotifyLevel};
use metis_tui_render::{
    CellBuffer, Color, MarkdownOptions, Rect, SearchMatch, SelectionExtractor, SelectionHighlight,
    SelectionPoint, SelectionRange, Style, StyledRow, Theme, ThemeToken, display_width,
    parse_ansi_line_clipped, render_markdown, truncate_to_width as render_truncate_to_width,
};
use metis_tui_visual::{
    KittyImageCache, VisualMarkdownHooks, apply_kitty_slots_with_occlusion, compute_vertical_crop,
};
use metis_tui_widgets::{centered_rect, paint_rows_clamped};

use crate::composer::{AutocompleteMenu, Composer};
use crate::history::ClickableTranscriptCard;
use crate::modals::{
    ActiveSelector, BootDecisionModal, DecisionModal, ExtCustomOverlay, LoginModal, ModalStack,
    NativeOverlayView,
};
use crate::panels::{ActiveMetisPanel, MetisOverlayEntry};
use crate::store::{AppStore, ConnectionState};

const MAX_TOAST_ROWS: usize = 12;
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(500);
const DARK_SURFACE_BG: Color = Color::Rgb(31, 31, 31);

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
    pub footer: Rect,
    pub hardware_cursor: Option<(u16, u16)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionDragMode {
    #[default]
    Char,
    Word,
    Line,
}

#[derive(Debug, Default)]
pub struct MouseSelectionState {
    pub dragging: bool,
    pub dragging_scrollbar: bool,
    pub scrollbar_grab_offset: Option<usize>,
    pub scrollbar_hovered: bool,
    pub scrollbar_visible_until: Option<Instant>,
    pub dragging_composer: bool,
    pub composer_anchor_byte: Option<usize>,
    pub drag_mode: SelectionDragMode,
    pub was_multi_click: bool,
    pub auto_scroll_dir: i8,
    pub auto_scroll_col: usize,
    anchor: Option<SelectionPoint>,
    anchor_span: Option<SelectionRange>,
    pub active_range: Option<SelectionRange>,
    last_click: Option<(Instant, u16, usize, u8)>,
    last_composer_click: Option<(Instant, u16, u16, u8)>,
}

impl MouseSelectionState {
    pub fn clear(&mut self) {
        self.dragging = false;
        self.dragging_scrollbar = false;
        self.scrollbar_grab_offset = None;
        self.dragging_composer = false;
        self.composer_anchor_byte = None;
        self.drag_mode = SelectionDragMode::Char;
        self.was_multi_click = false;
        self.auto_scroll_dir = 0;
        self.anchor = None;
        self.anchor_span = None;
        self.active_range = None;
    }

    pub fn reveal_scrollbar(&mut self, now: Instant) {
        self.scrollbar_visible_until = Some(now + Duration::from_millis(1000));
    }

    pub fn scrollbar_remaining(&self, now: Instant) -> Option<Duration> {
        let until = self.scrollbar_visible_until?;
        if self.dragging_scrollbar || self.scrollbar_hovered {
            return None;
        }
        Some(until.saturating_duration_since(now).max(Duration::from_millis(16)))
    }

    pub fn expire_scrollbar(&mut self, now: Instant) -> bool {
        if self.dragging_scrollbar || self.scrollbar_hovered {
            return false;
        }
        if let Some(until) = self.scrollbar_visible_until
            && now >= until
        {
            self.scrollbar_visible_until = None;
            return true;
        }
        false
    }

    pub fn is_scrollbar_auto_visible(&self, now: Instant) -> bool {
        self.dragging_scrollbar
            || self.scrollbar_hovered
            || self.scrollbar_visible_until.is_some_and(|until| now < until)
    }

    pub fn next_composer_click_count(&mut self, x: u16, y: u16, now: Instant) -> u8 {
        let count = match self.last_composer_click {
            Some((at, lx, ly, prev))
                if now.duration_since(at) <= MULTI_CLICK_WINDOW && lx == x && ly == y =>
            {
                (prev % 3) + 1
            }
            _ => 1,
        };
        self.last_composer_click = Some((now, x, y, count));
        count
    }

    pub fn has_selection(&self) -> bool {
        self.active_range.is_some()
    }

    pub fn on_transcript_press(
        &mut self,
        col: usize,
        local_row: usize,
        scroll_top: usize,
        rows: &[StyledRow],
        now: Instant,
    ) {
        let abs_row = scroll_top + local_row;
        let click_count = match self.last_click {
            Some((at, lx, l_abs_row, count))
                if now.duration_since(at) <= MULTI_CLICK_WINDOW
                    && l_abs_row == abs_row
                    && usize::from(lx).abs_diff(col) <= 2 =>
            {
                (count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some((now, col as u16, abs_row, click_count));
        self.auto_scroll_dir = 0;

        match click_count {
            2 => {
                self.dragging = true;
                self.drag_mode = SelectionDragMode::Word;
                self.was_multi_click = true;
                let span = word_range_at(rows, local_row, col).map(|r| {
                    SelectionRange::new(abs_row, r.start.col, abs_row, r.end.col)
                });
                self.anchor = Some(SelectionPoint { row: abs_row, col });
                self.anchor_span = span;
                self.active_range = span;
            }
            3 => {
                self.dragging = true;
                self.drag_mode = SelectionDragMode::Line;
                self.was_multi_click = true;
                let span = rows
                    .get(local_row)
                    .map(|r| SelectionRange::new(abs_row, 0, abs_row, r.display_width().max(1)));
                self.anchor = Some(SelectionPoint { row: abs_row, col: 0 });
                self.anchor_span = span;
                self.active_range = span;
            }
            _ => {
                self.dragging = true;
                self.drag_mode = SelectionDragMode::Char;
                self.was_multi_click = false;
                self.anchor = Some(SelectionPoint { row: abs_row, col });
                self.anchor_span = None;
                self.active_range = None;
            }
        }
    }

    pub fn on_transcript_drag(
        &mut self,
        col: usize,
        local_row: usize,
        scroll_top: usize,
        rows: &[StyledRow],
    ) {
        if !self.dragging {
            return;
        }
        let abs_row = scroll_top + local_row;
        match self.drag_mode {
            SelectionDragMode::Char => {
                if let Some(anchor) = self.anchor {
                    let end = SelectionPoint { row: abs_row, col };
                    if anchor != end {
                        self.active_range = Some(SelectionRange { start: anchor, end });
                    }
                }
            }
            SelectionDragMode::Word => {
                let Some(a_span) = self.anchor_span else {
                    return;
                };
                let cur_span = word_range_at(rows, local_row, col)
                    .map(|r| SelectionRange::new(abs_row, r.start.col, abs_row, r.end.col))
                    .unwrap_or_else(|| SelectionRange::new(abs_row, col, abs_row, col + 1));
                let (a_s, a_e) = a_span.normalized();
                let (c_s, c_e) = cur_span.normalized();
                let start = if c_s <= a_s { c_s } else { a_s };
                let end = if c_e >= a_e { c_e } else { a_e };
                self.active_range = Some(SelectionRange { start, end });
            }
            SelectionDragMode::Line => {
                let Some(a_span) = self.anchor_span else {
                    return;
                };
                let cur_w = rows
                    .get(local_row)
                    .map_or(1, |r| r.display_width().max(1));
                let cur_span = SelectionRange::new(abs_row, 0, abs_row, cur_w);
                let (a_s, a_e) = a_span.normalized();
                let (c_s, c_e) = cur_span.normalized();
                let start = if c_s <= a_s { c_s } else { a_s };
                let end = if c_e >= a_e { c_e } else { a_e };
                self.active_range = Some(SelectionRange { start, end });
            }
        }
    }

    pub fn on_release(&mut self) {
        self.dragging = false;
        self.dragging_scrollbar = false;
        self.scrollbar_grab_offset = None;
        self.dragging_composer = false;
        self.composer_anchor_byte = None;
        self.auto_scroll_dir = 0;
    }

    pub fn extract_text_from_abs_rows(&self, abs_start_row: usize, rows: &[StyledRow]) -> Option<String> {
        let range = self.active_range?;
        let (s, e) = range.normalized();
        if s.row < abs_start_row {
            return None;
        }
        let local_range = SelectionRange {
            start: SelectionPoint {
                row: s.row - abs_start_row,
                col: s.col,
            },
            end: SelectionPoint {
                row: e.row - abs_start_row,
                col: e.col,
            },
        };
        SelectionExtractor::extract(rows, local_range)
    }

    pub fn extract_text(&self, rows: &[StyledRow]) -> Option<String> {
        let range = self.active_range?;
        SelectionExtractor::extract(rows, range)
    }
}

fn is_cjk_selection_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2FA1F
    )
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
    let target = cols[idx].2;
    if is_cjk_selection_char(target) {
        return Some(SelectionRange::new(row, cols[idx].0, row, cols[idx].1));
    }
    let is_word = |c: char| {
        !is_cjk_selection_char(c)
            && (c.is_alphanumeric() || matches!(c, '_' | '/' | '-' | '+' | '\\' | '~' | '.'))
    };
    if !is_word(target) {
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

pub fn scrollbar_thumb_metrics(
    total_rows: usize,
    scroll_top: usize,
    viewport_h: usize,
    track_h: usize,
) -> (usize, usize) {
    if track_h == 0 {
        return (0, 0);
    }
    let effective_total = total_rows.max(viewport_h).max(1);
    let min_thumb = 2.min(track_h);
    let thumb_h = ((viewport_h * track_h) + effective_total / 2)
        .checked_div(effective_total)
        .unwrap_or(min_thumb)
        .clamp(min_thumb, track_h);
    let max_scroll = total_rows.saturating_sub(viewport_h);
    let max_thumb_top = track_h.saturating_sub(thumb_h);
    let thumb_top = if max_scroll == 0 {
        max_thumb_top
    } else {
        ((scroll_top * max_thumb_top) + max_scroll / 2) / max_scroll
    }
    .min(max_thumb_top);
    (thumb_top, thumb_h)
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
    let mut buf = CellBuffer::new(cols.max(16), rows.max(6));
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

    let margin = if cfg.margin_x > 0
        && cols >= cfg.min_margin_width.max(cfg.margin_x.saturating_mul(2).saturating_add(20))
    {
        cfg.margin_x
    } else {
        0
    };
    let avail_w = cols.saturating_sub(margin.saturating_mul(2)).max(16);
    let content_w = cfg.max_content_width.map_or(avail_w, |max_w| avail_w.min(max_w.max(20)));
    let content_x = (cols.saturating_sub(content_w)) / 2;
    let content = Rect::new(content_x, 0, content_w, rows);

    let prefix_w: u16 = if cfg.composer_prompt_prefix { 2 } else { 1 };
    let composer_inner_w = content_w.saturating_sub(prefix_w + 1).max(4);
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
        && ctx.modals.overlays.is_empty()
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
    let transcript = Rect::new(
        content_x,
        top_chrome_h,
        if cfg.scrollbar == ScrollbarMode::Always && reserve_scrollbar {
            content_w - 1
        } else {
            content_w
        },
        transcript_h,
    );
    let scrollbar = if has_scrollbar_hitbox {
        Rect::new(
            content_x + content_w.saturating_sub(1),
            top_chrome_h,
            1,
            transcript_h,
        )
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
    if let Some(sel_range) = ctx.selection.active_range {
        let (s, e) = sel_range.normalized();
        let vp_start = view.scroll_top;
        let vp_end = view.scroll_top.saturating_add(usize::from(transcript.height));
        if e.row >= vp_start && s.row < vp_end {
            let local_start_row = s.row.saturating_sub(vp_start);
            let local_start_col = if s.row < vp_start { 0 } else { s.col };
            let local_end_row = e.row.min(vp_end.saturating_sub(1)).saturating_sub(vp_start);
            let local_end_col = if e.row >= vp_end {
                usize::from(transcript.width)
            } else {
                e.col
            };
            let local_range = SelectionRange::new(
                local_start_row,
                local_start_col,
                local_end_row,
                local_end_col,
            );
            buf.apply_selection_highlight(local_range, transcript, SelectionHighlight::ReverseVideo);
        }
    }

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

    let show_jump_pill = !ctx.store.doc.follow_tail()
        && transcript.height >= 2
        && transcript.width >= 16
        && !ctx.modals.has_blocking_modal()
        && !ctx.modals.has_visible_overlay()
        && ctx.modals.selector.is_none();
    let jump_to_latest = if show_jump_pill {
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
        pill_rect
    } else {
        Rect::default()
    };

    if !show_jump_pill
        && let Some((banner, _)) = &ctx.store.transient_banner
        && transcript.height >= 1
        && transcript.width >= 12
        && !ctx.modals.has_blocking_modal()
        && ctx.modals.overlays.is_empty()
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

    let mut y = dock.y;
    if disconnected_h > 0 && y < dock.bottom() {
        let banner_style = theme.fg(ThemeToken::Text).bg(theme.color(ThemeToken::Error)).bold();
        buf.fill_rect(Rect::new(content_x, y, content_w, 1), ' ', banner_style);
        let msg = " Backend disconnected — in-flight outcome unknown (read-only; select+Ctrl+C copy, Ctrl+C x2 quit)";
        buf.write_str(content_x, y, content.right(), &truncate_to_width(msg, usize::from(content_w)), banner_style, None);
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
        let style = theme.fg(tok);
        for line in &toast_lines {
            if y >= dock.bottom() {
                break;
            }
            buf.write_str(content_x, y, content.right(), line, style, None);
            y += 1;
        }
    }

    if queue_h > 0 {
        let style = theme.fg(ThemeToken::Dim);
        for line in &queue_lines {
            if y >= dock.bottom() {
                break;
            }
            buf.write_str(content_x, y, content.right(), line, style, None);
            y += 1;
        }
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
        content_x + prefix_w,
        y + u16::from(actual_comp_h >= 3),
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
                || !ctx.modals.overlays.is_empty()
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

    y = paint_extension_widgets(
        buf,
        content,
        y,
        dock.bottom().saturating_sub(footer_h),
        below_widget_h,
        &ctx.store.widgets_below,
        theme.fg(ThemeToken::Dim),
    );

    let footer = if cfg.footer_enabled && footer_h > 0 {
        let actual_footer_h = footer_h.min(rows.saturating_sub(y).max(1));
        let rect = Rect::new(content_x, rows.saturating_sub(actual_footer_h), content_w, actual_footer_h);
        let _ = ctx
            .store
            .footer
            .paint_precomputed(buf, rect, rect.y, &footer_rows);
        rect
    } else {
        Rect::default()
    };

    let mut overlay_rects: Vec<Rect> = Vec::new();
    if !jump_to_latest.is_empty() {
        overlay_rects.push(jump_to_latest);
    }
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

    if let Some(overlay) = ctx.modals.overlays.last_mut() {
        overlay_rects.push(paint_metis_overlay(buf, content, overlay, theme));
    }
    if let Some(selector) = &mut ctx.modals.selector {
        overlay_rects.push(paint_selector(buf, content, selector, theme));
    }
    if let Some(decision) = ctx.modals.active_decision_mut() {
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
    if let Some(boot) = &mut ctx.modals.boot {
        overlay_rects.push(paint_boot_modal(buf, content, boot, theme));
    } else if ctx.store.boot_resume_loading {
        let mut loading_sel = metis_tui_widgets::ResumeSelector::new(Vec::new()).with_capabilities(false, true);
        loading_sel.loading = true;
        loading_sel.render_fullscreen(buf, content, theme);
        overlay_rects.push(content);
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
                jump_to_latest,
                scrollbar,
                dock,
                composer_box,
                composer_inner,
                autocomplete,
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
    for msg in steering {
        if shown >= cap {
            break;
        }
        let single = msg.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        out.push(truncate_to_width(&format!("Steering: {single}"), max_width));
        shown += 1;
    }
    for msg in follow_up {
        if shown >= cap {
            break;
        }
        let single = msg.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        out.push(truncate_to_width(&format!("Follow-up: {single}"), max_width));
        shown += 1;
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

struct ComposerPaintCtx<'a> {
    outer: Rect,
    inner: Rect,
    composer: &'a Composer,
    visual_lines: &'a [String],
    cursor_row: usize,
    cursor_col: usize,
    disconnected: bool,
    modal_blocks_focus: bool,
    surface: bool,
    prompt_prefix: bool,
    show_hardware_cursor: bool,
    theme: &'a Theme,
}

fn paint_composer(buf: &mut CellBuffer, ctx: &ComposerPaintCtx<'_>) -> Option<(u16, u16)> {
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
                buf.write_str(ctx.outer.x, ctx.outer.y, ctx.outer.right(), &truncate_to_width(&top_hint, usize::from(ctx.outer.width)), dim_bg, None);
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
        buf.write_str(ctx.outer.x, ctx.outer.bottom() - 1, ctx.outer.right(), &rule, border_style, None);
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
        let cy = ctx.inner.y + (ctx.cursor_row.saturating_sub(scroll_y) as u16).min(ctx.inner.height.saturating_sub(1));
        let cx = ctx.inner.x + (ctx.cursor_col as u16).min(ctx.inner.width.saturating_sub(1));
        if !ctx.show_hardware_cursor
            && let Some(cell) = buf.get(cx, cy).cloned()
            && cell.width > 0
        {
            buf.set_cell(cx, cy, cell.grapheme.as_str(), cell.width, cell.style().reverse(), cell.hyperlink_id);
        }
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

fn paint_autocomplete_inline(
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

fn paint_boot_modal(buf: &mut CellBuffer, content: Rect, modal: &mut BootDecisionModal, theme: &Theme) -> Rect {
    if let Some(resume) = &mut modal.resume {
        resume.render_fullscreen(buf, content, theme);
        return content;
    }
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

fn paint_decision_modal(buf: &mut CellBuffer, content: Rect, modal: &mut DecisionModal, theme: &Theme) -> Rect {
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

        let zero_margin = LayoutConfig { margin_x: 0, ..LayoutConfig::default() };
        let mut ctx0 = FrameRenderCtx { cfg: &zero_margin, ..ctx };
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
        let cell = frame.buffer.get(frame.geometry.composer_box.x, frame.geometry.composer_box.y).unwrap();
        assert_eq!(cell.style().bg, DARK_SURFACE_BG);
        assert_eq!(cell.grapheme, " ");
        let plain: String = (0..30)
            .map(|y| (0..100).map(|x| frame.buffer.get(x, y).unwrap().grapheme.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("line1"));
        assert!(plain.contains("line2"));
        assert!(plain.contains("line3"));
    }
}
