//! Fullscreen Alt-Screen layout engine, scrollbar, mouse semantic selection, pinned bottom dock,
//! floating autocomplete menu, and composited modal/overlay renderer.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use metis_tui_protocol::{BootDecisionKind, DecisionKind, NotifyLevel};
use metis_tui_render::{
    CellBuffer, Color, CopySpanKind, MarkdownOptions, Rect, SearchMatch, SelectionExtractor,
    SelectionHighlight, SelectionPoint, SelectionRange, Style, StyledRow, StyledSpan, Theme,
    ThemeToken, display_width, render_markdown, truncate_to_width as render_truncate_to_width,
};
use metis_tui_visual::{
    KittyImageCache, VisualMarkdownHooks, apply_kitty_slots_with_occlusion, compute_vertical_crop,
};

fn truncate_to_width(text: &str, max_width: usize) -> String {
    render_truncate_to_width(text, max_width, "…")
}

use crate::composer::{AutocompleteMenu, Composer};
use crate::history::{ClickableTranscriptCard, RenderedTranscriptView};
use crate::modals::{
    ActiveSelector, BootDecisionModal, DecisionModal, LoginModal, ModalStack, NativeOverlayView,
};
use crate::panels::{ActiveMetisPanel, MetisOverlayEntry};
use crate::store::{AppStore, ConnectionState};

const MAX_COMPOSER_VISIBLE_LINES: u16 = 8;
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Scrollbar visibility policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollbarMode {
    #[default]
    Auto,
    Always,
    Never,
}

/// Visual layout configuration (horizontal margins + scrollbar mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutConfig {
    /// Optional horizontal max width for centered margins on wide terminals (e.g. `Some(120)`).
    pub max_content_width: Option<u16>,
    pub scrollbar: ScrollbarMode,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            max_content_width: Some(120),
            scrollbar: ScrollbarMode::Auto,
        }
    }
}

/// Computed screen regions for the current frame.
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

/// Tracks active mouse drag / double-click / triple-click selection over rendered transcript rows.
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

    /// Begin a mouse press at transcript-local `(col, row)`, handling double/triple-click expansion.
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
                self.active_range = rows.get(row).map(|r| {
                    SelectionRange::new(row, 0, row, r.display_width().max(1))
                });
            }
            _ => {
                let pt = SelectionPoint { row, col };
                self.dragging = true;
                self.anchor = Some(pt);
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

    /// Extract exact semantic text using `metis_tui_render::SelectionExtractor`.
    /// Returns `None` if empty or covering only decorative chrome.
    pub fn extract_text(&self, rows: &[StyledRow]) -> Option<String> {
        let range = self.active_range?;
        SelectionExtractor::extract(rows, range)
    }
}

fn word_range_at(rows: &[StyledRow], row: usize, col: usize) -> Option<SelectionRange> {
    let styled = rows.get(row)?;
    let plain = styled.plain_text();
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

/// Complete render output for a frame.
pub struct RenderedFrame {
    pub buffer: CellBuffer,
    pub geometry: FrameGeometry,
    pub transcript_rows: Vec<StyledRow>,
    pub visible_entry_range: std::ops::Range<usize>,
    pub total_transcript_rows: usize,
    pub clickable_cards: Vec<ClickableTranscriptCard>,
    pub kitty_deletions: String,
}

/// Render the full fullscreen TUI frame into a `CellBuffer`.
#[allow(clippy::too_many_arguments)]
pub fn render_fullscreen_frame(
    cols: u16,
    rows: u16,
    store: &mut AppStore,
    composer: &Composer,
    modals: &mut ModalStack,
    selection: &MouseSelectionState,
    kitty_cache: &mut KittyImageCache,
    theme: &Theme,
    cfg: &LayoutConfig,
    cwd_display: &str,
) -> RenderedFrame {
    let cols = cols.max(16);
    let rows = rows.max(6);
    let screen = Rect::new(0, 0, cols, rows);
    let mut buf = CellBuffer::new(cols, rows);

    // Optional centered horizontal margins on wide terminals.
    let content_w = cfg.max_content_width.map_or(cols, |max_w| cols.min(max_w.max(20)));
    let content_x = (cols - content_w) / 2;
    let content = Rect::new(content_x, 0, content_w, rows);

    // Compute pinned bottom dock height.
    let composer_inner_w = content_w.saturating_sub(4).max(4);
    let (comp_lines, cursor_row, cursor_col) = composer.visual_lines_and_cursor(usize::from(composer_inner_w));
    let composer_text_h = (comp_lines.len() as u16).clamp(1, MAX_COMPOSER_VISIBLE_LINES);
    let composer_box_h = composer_text_h + 2; // top + bottom borders

    // Sync CodexHeader/CodexFooter snapshots with latest cwd & connection status.
    if store.header.cwd.is_empty() {
        store.header.cwd = cwd_display.to_string();
    }
    if store.footer_snapshot.cwd.is_empty() {
        store.footer_snapshot.cwd = cwd_display.to_string();
    }
    let footer_snapshot = build_effective_footer_snapshot(store);
    let footer_h: u16 = (store
        .footer
        .render_rows_at(&footer_snapshot, content_x, 0, usize::from(content_w), theme)
        .len() as u16)
        .clamp(1, 4);

    let disconnected_h: u16 = u16::from(store.connection.is_disconnected());
    let toast_h: u16 = u16::from(!store.notifications.is_empty());
    let queue_h: u16 = u16::from(!store.pending_steering.is_empty() || !store.pending_follow_up.is_empty());
    let attach_h: u16 = u16::from(!composer.attached_images().is_empty());
    let working_h: u16 = u16::from(
        store.active_run_id.is_some() || store.working.visible || store.working_indicator.snapshot.active,
    );
    let condense_h: u16 = u16::from(store.condense_progress.active);
    let subagent_h: u16 = (store
        .subagent_widget
        .render_rows_at(content_x, 0, usize::from(content_w), theme)
        .len() as u16)
        .min(6);
    let bg_shell_h: u16 = (store
        .bg_shell
        .render_rows(usize::from(content_w), theme)
        .len() as u16)
        .min(8);
    let above_widget_h: u16 = store
        .widgets_above
        .iter()
        .map(|(_, lines)| lines.len() as u16)
        .sum::<u16>()
        .min(4);
    let below_widget_h: u16 = store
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

    // Reserve 1 column for scrollbar when configured.
    let reserve_scrollbar = cfg.scrollbar != ScrollbarMode::Never && content_w > 12;
    let transcript_w = if reserve_scrollbar { content_w - 1 } else { content_w };

    // Build transcript viewport once (we adjust top rows for sticky prompt header or CodexHeader).
    let pinned = HashSet::new();
    let header_rows = store.header.render_rows(usize::from(content_w), theme);
    let tentative_view = store.doc.build_viewport(
        transcript_w,
        usize::from(upper_h.max(1)),
        theme,
        store.tools_expanded,
        store.thinking_mode,
        &pinned,
    );
    let has_sticky = tentative_view.sticky_prompt.is_some() && upper_h >= 3;
    let top_chrome_h: u16 = if has_sticky {
        1
    } else if !header_rows.is_empty() && upper_h >= (header_rows.len() as u16 + 3) {
        header_rows.len() as u16
    } else {
        0
    };
    let transcript_h = upper_h.saturating_sub(top_chrome_h);

    let view: RenderedTranscriptView = if top_chrome_h > 0 {
        store.doc.build_viewport(
            transcript_w,
            usize::from(transcript_h.max(1)),
            theme,
            store.tools_expanded,
            store.thinking_mode,
            &pinned,
        )
    } else {
        tentative_view
    };

    let show_scrollbar = match cfg.scrollbar {
        ScrollbarMode::Never => false,
        ScrollbarMode::Always => reserve_scrollbar,
        ScrollbarMode::Auto => {
            reserve_scrollbar
                && (view.total_rows > usize::from(transcript_h) || store.doc.has_more_older())
        }
    };

    let sticky_header = Rect::new(content_x, 0, content_w, top_chrome_h);
    let transcript = Rect::new(
        content_x,
        top_chrome_h,
        if show_scrollbar { content_w - 1 } else { content_w },
        transcript_h,
    );
    let scrollbar = if show_scrollbar {
        Rect::new(transcript.right(), top_chrome_h, 1, transcript_h)
    } else {
        Rect::new(transcript.right(), top_chrome_h, 0, transcript_h)
    };
    let dock = Rect::new(content_x, upper_h, content_w, dock_h);

    // 1. Sticky prompt header or CodexHeader at top of viewport.
    if has_sticky
        && let Some(prompt) = &view.sticky_prompt
    {
        let bg = theme.color(ThemeToken::UserMessageBg);
        let style = theme.fg(ThemeToken::Muted).bg(bg);
        buf.fill_rect(sticky_header, ' ', style);
        let label = format!("› {}", truncate_to_width(prompt, usize::from(content_w.saturating_sub(4))));
        buf.write_str(sticky_header.x + 1, sticky_header.y, sticky_header.right(), &label, style, None);
    } else if top_chrome_h > 0 {
        let _ = store.header.render(&mut buf, sticky_header, theme);
    }

    // 2. Transcript rows + selection highlight.
    buf.paint_rows(&view.rows, transcript, 0);
    if let Some(sel_range) = selection.active_range {
        buf.apply_selection_highlight(
            sel_range,
            transcript,
            SelectionHighlight::ThemeBg {
                bg: theme.color(ThemeToken::SelectedBg),
                fg: None,
            },
        );
    }

    // 3. Scrollbar.
    if !scrollbar.is_empty() {
        paint_scrollbar(
            &mut buf,
            scrollbar,
            view.total_rows,
            view.scroll_top,
            usize::from(transcript_h),
            theme,
        );
    }

    // 4. Pinned bottom dock.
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
        && y < dock.bottom()
        && let Some(toast) = store.notifications.back()
    {
        let tok = match toast.level {
            NotifyLevel::Error => ThemeToken::Error,
            NotifyLevel::Warning => ThemeToken::Warning,
            NotifyLevel::Info | NotifyLevel::Unknown(_) => ThemeToken::Accent,
        };
        let line = format!("● {}", toast.message);
        buf.write_str(
            content_x,
            y,
            content.right(),
            &truncate_to_width(&line, usize::from(content_w)),
            theme.fg(tok),
            None,
        );
        y += 1;
    }

    if queue_h > 0 && y < dock.bottom() {
        let q_text = format!(
            "Queued: {} steer · {} follow-up",
            store.pending_steering.len(),
            store.pending_follow_up.len()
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
        let badges: Vec<String> = composer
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

    if working_h > 0 && y < dock.bottom() {
        let working_rect = Rect::new(content_x, y, content_w, 1);
        if store.stopping_run {
            buf.write_str(
                content_x,
                y,
                content.right(),
                &truncate_to_width("• Stopping run… (waiting for host settle)", usize::from(content_w)),
                theme.fg(ThemeToken::Warning).bold(),
                None,
            );
        } else if !store.working_indicator.render(&mut buf, working_rect, theme) {
            let label = store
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
        }
        y += 1;
    }

    // Live Metis dock widgets above Composer: CondenseProgress, SubagentWidget, BackgroundShellWidget.
    if condense_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let _ = store
            .condense_progress
            .render(&mut buf, Rect::new(content_x, y, content_w, 1), theme);
        y += 1;
    }
    if subagent_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let avail = dock.bottom().saturating_sub(y + footer_h + 1).min(subagent_h);
        if avail > 0 {
            let painted = store
                .subagent_widget
                .render(&mut buf, Rect::new(content_x, y, content_w, avail), theme);
            y += painted;
        }
    }
    if bg_shell_h > 0 && y < dock.bottom().saturating_sub(footer_h + 1) {
        let avail = dock.bottom().saturating_sub(y + footer_h + 1).min(bg_shell_h);
        if avail > 0 {
            let painted = store
                .bg_shell
                .render(&mut buf, Rect::new(content_x, y, content_w, avail), theme);
            y += painted;
        }
    }

    // Above-editor widgets.
    let mut painted_above = 0u16;
    for (_, lines) in &store.widgets_above {
        for line in lines {
            if painted_above >= above_widget_h || y >= dock.bottom().saturating_sub(1) {
                break;
            }
            buf.write_str(
                content_x,
                y,
                content.right(),
                &truncate_to_width(line, usize::from(content_w)),
                theme.fg(ThemeToken::Muted),
                None,
            );
            y += 1;
            painted_above += 1;
        }
    }

    // Composer box.
    let composer_y = y;
    let avail_for_composer = dock
        .bottom()
        .saturating_sub(y + below_widget_h + footer_h)
        .max(1);
    let actual_comp_h = composer_box_h.min(avail_for_composer);
    let composer_box = Rect::new(content_x, composer_y, content_w, actual_comp_h);
    let composer_inner = Rect::new(
        content_x + 2,
        composer_y + u16::from(actual_comp_h >= 3),
        content_w.saturating_sub(3),
        actual_comp_h.saturating_sub(if actual_comp_h >= 3 { 2 } else { 0 }).max(1),
    );
    let hardware_cursor = paint_composer(
        &mut buf,
        composer_box,
        composer_inner,
        composer,
        &comp_lines,
        cursor_row,
        cursor_col,
        store.connection.is_disconnected(),
        modals.has_blocking_modal() || !modals.overlays.is_empty(),
        theme,
    );
    y = composer_box.bottom();

    // Below-editor widgets.
    let mut painted_below = 0u16;
    for (_, lines) in &store.widgets_below {
        for line in lines {
            if painted_below >= below_widget_h || y >= dock.bottom().saturating_sub(footer_h) {
                break;
            }
            buf.write_str(
                content_x,
                y,
                content.right(),
                &truncate_to_width(line, usize::from(content_w)),
                theme.fg(ThemeToken::Dim),
                None,
            );
            y += 1;
            painted_below += 1;
        }
    }

    // CodexFooter anchored at the bottom of the screen (1..=4 lines with clickable disclosures).
    let actual_footer_h = footer_h.min(rows.saturating_sub(y).max(1));
    let footer = Rect::new(content_x, rows.saturating_sub(actual_footer_h), content_w, actual_footer_h);
    let _ = store.footer.render(&mut buf, footer, &footer_snapshot, theme);

    // 5. Floating Autocomplete popup anchored directly above Composer.
    let mut overlay_rects: Vec<Rect> = Vec::new();
    if let Some(search) = &mut modals.search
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
        search.render(&mut buf, bar, theme);
        overlay_rects.push(bar);
    }

    if !modals.has_blocking_modal()
        && modals.overlays.is_empty()
        && modals.search.is_none()
        && let Some(menu) = &composer.autocomplete
        && let Some(r) = paint_autocomplete(&mut buf, composer_box, menu, theme)
    {
        overlay_rects.push(r);
    }

    // 6. Floating overlay / modal stack (strict focus priority order).
    if let Some(overlay) = modals.overlays.last_mut() {
        overlay_rects.push(paint_metis_overlay(&mut buf, content, overlay, theme));
    }
    if let Some(selector) = &mut modals.selector {
        overlay_rects.push(paint_selector(&mut buf, content, selector, theme));
    }
    if let Some(decision) = modals.active_decision() {
        overlay_rects.push(paint_decision_modal(&mut buf, content, decision, theme));
    }
    if let Some(q) = &mut modals.questionnaire {
        let q_area = if q.collapsed {
            Rect::new(content_x, 0, content_w, upper_h.max(1))
        } else {
            content
        };
        q.render(&mut buf, q_area, theme);
        let q_rect = if q.collapsed {
            Rect::new(q_area.x, q_area.bottom().saturating_sub(1), q_area.width, 1)
        } else {
            centered_rect(q_area, q_area.width.min(104), q_area.height.min(28))
        };
        overlay_rects.push(q_rect);
    }
    if let Some(login) = &modals.login {
        overlay_rects.push(paint_login_modal(&mut buf, content, login, theme));
    }
    if let Some(boot) = &modals.boot {
        overlay_rects.push(paint_boot_modal(&mut buf, content, boot, theme));
    }

    // 7. Prepare Kitty image slots with viewport top/bottom cropping & overlay occlusion stripping.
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
    apply_kitty_slots_with_occlusion(&mut buf, &prepared_slots, &overlay_rects);
    let kitty_deletions = kitty_cache.evict_offscreen(&visible_ids);

    let geometry = FrameGeometry {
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
    };

    RenderedFrame {
        buffer: buf,
        geometry,
        transcript_rows: view.rows,
        visible_entry_range: view.visible_entry_range,
        total_transcript_rows: view.total_rows,
        clickable_cards: view.clickable_cards,
        kitty_deletions,
    }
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

#[allow(clippy::too_many_arguments)]
fn paint_composer(
    buf: &mut CellBuffer,
    outer: Rect,
    inner: Rect,
    composer: &Composer,
    visual_lines: &[String],
    cursor_row: usize,
    cursor_col: usize,
    disconnected: bool,
    modal_blocks_focus: bool,
    theme: &Theme,
) -> Option<(u16, u16)> {
    let border_tok = if disconnected {
        ThemeToken::Error
    } else if modal_blocks_focus {
        ThemeToken::BorderMuted
    } else {
        ThemeToken::BorderAccent
    };
    let border_style = theme.fg(border_tok);
    if outer.height >= 3 {
        let rule = "─".repeat(usize::from(outer.width));
        buf.write_str(outer.x, outer.y, outer.right(), &rule, border_style, None);
        buf.write_str(outer.x, outer.bottom() - 1, outer.right(), &rule, border_style, None);
    }

    let visible_h = usize::from(inner.height.max(1));
    let scroll_y = if cursor_row >= visible_h {
        cursor_row + 1 - visible_h
    } else {
        0
    };

    let prompt_style = theme.fg(ThemeToken::Accent).bold();
    buf.write_str(outer.x, inner.y, inner.x, "› ", prompt_style, None);

    if composer.is_empty() {
        let placeholder = if disconnected {
            "Disconnected (read-only)"
        } else {
            "Message Metis… (/ commands, @ files, Shift+Enter newline, Ctrl+G $EDITOR)"
        };
        buf.write_str(
            inner.x,
            inner.y,
            inner.right(),
            &truncate_to_width(placeholder, usize::from(inner.width)),
            theme.fg(ThemeToken::Dim),
            None,
        );
    } else {
        let text_style = theme.fg(ThemeToken::Text);
        for dy in 0..visible_h {
            if let Some(line) = visual_lines.get(scroll_y + dy) {
                buf.write_str(inner.x, inner.y + dy as u16, inner.right(), line, text_style, None);
            }
        }
    }

    if modal_blocks_focus || disconnected {
        None
    } else {
        let cy = inner.y + (cursor_row.saturating_sub(scroll_y) as u16).min(inner.height.saturating_sub(1));
        let cx = inner.x + (cursor_col as u16).min(inner.width.saturating_sub(1));
        Some((cx, cy))
    }
}

fn build_effective_footer_snapshot(store: &AppStore) -> metis_tui_widgets::FooterSnapshot {
    let mut snap = store.footer_snapshot.clone();
    let mut status_badges = Vec::new();
    match &store.connection {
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
        let is_sel = item_idx == menu.selected;
        let row_style = if is_sel {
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
        ov.write_str(
            2,
            y,
            box_w - 2,
            &truncate_to_width(msg, inner_w),
            theme.fg(ThemeToken::Muted),
            None,
        );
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
            centered_rect(content, content.width.min(84), content.height.min(22))
        }
        ActiveSelector::Thinking(t) => {
            t.render(buf, content, theme);
            let h = (t.items.len() as u16 + 4).min(content.height);
            centered_rect(content, content.width.min(64), h)
        }
        ActiveSelector::ScopedModels(s) => {
            s.render(buf, content, theme);
            centered_rect(content, content.width.min(84), content.height.min(22))
        }
        ActiveSelector::Tree(t) => {
            t.render(buf, content, theme);
            centered_rect(content, content.width.min(96), content.height.min(24))
        }
        ActiveSelector::Resume(r) => {
            r.render(buf, content, theme);
            centered_rect(content, content.width.min(96), content.height.min(24))
        }
        ActiveSelector::Settings(s) => {
            s.render(buf, content, theme);
            centered_rect(content, content.width.min(86), content.height.min(22))
        }
        ActiveSelector::AuthLogin(a) => {
            a.render(buf, content, theme);
            centered_rect(content, content.width.min(76), content.height.min(12))
        }
        ActiveSelector::Logout(l) => {
            l.render(buf, content, theme);
            let h = (l.credentials.len() as u16 + 4).min(content.height);
            centered_rect(content, content.width.min(68), h)
        }
        ActiveSelector::Hotkeys(h) => {
            h.render(buf, content, theme);
            centered_rect(content, content.width.min(84), content.height.min(24))
        }
        ActiveSelector::SessionStats(s) => {
            s.render(buf, content, theme);
            let h = (s.lines().len() as u16 + 4).min(content.height);
            centered_rect(content, content.width.min(78), h)
        }
        ActiveSelector::Changelog { title, lines, scroll } => {
            let box_w = content.width.clamp(36, 92);
            let box_h = content.height.saturating_sub(4).clamp(8, 24);
            let dest = centered_rect(content, box_w, box_h);
            let mut ov = build_box_buffer(box_w, box_h, title, theme, ThemeToken::BorderAccent);
            let inner_w = usize::from(box_w.saturating_sub(4));
            let body_h = usize::from(box_h.saturating_sub(3));
            for (dy, line) in lines.iter().skip(*scroll).take(body_h).enumerate() {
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
            centered_rect(content, content.width.min(92), content.height.min(24))
        }
        ActiveMetisPanel::GoalJudge(viewer) => {
            viewer.render(buf, content, theme);
            centered_rect(content, content.width.min(92), content.height.min(24))
        }
        ActiveMetisPanel::SubagentViewer { viewer, .. } => {
            viewer.render(buf, content, theme);
            let w = ((u32::from(content.width) * 90) / 100).max(20) as u16;
            let h = ((u32::from(content.height) * 80) / 100).max(8) as u16;
            centered_rect(content, w, h)
        }
        ActiveMetisPanel::CondenseForm { form, .. } => {
            form.render(buf, content, theme);
            centered_rect(content, content.width.min(86), content.height.min(20))
        }
        ActiveMetisPanel::Mcp(panel) => {
            panel.render(buf, content, theme);
            centered_rect(content, content.width.min(92), content.height.min(22))
        }
        ActiveMetisPanel::Generic(ov) => paint_overlay(buf, content, ov, theme),
    }
}

fn paint_overlay(buf: &mut CellBuffer, content: Rect, overlay: &NativeOverlayView, theme: &Theme) -> Rect {
    let box_w = content.width.clamp(36, 84);
    let box_h = content.height.saturating_sub(4).clamp(8, 22);
    let dest = centered_rect(content, box_w, box_h);
    let title = format!("{} [{}]", overlay.title, overlay.kind.as_str());
    let mut ov = build_box_buffer(box_w, box_h, &title, theme, ThemeToken::BorderAccent);
    let inner_w = usize::from(box_w.saturating_sub(4));
    let body_h = usize::from(box_h.saturating_sub(3));
    let lines = overlay.summary_lines();
    for (dy, line) in lines.iter().skip(overlay.scroll_y).take(body_h).enumerate() {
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
    let fill_style = theme.fg(ThemeToken::Text).bg(bg);
    ov.fill_rect(Rect::new(0, 0, width, height), ' ', fill_style);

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

fn centered_rect(bounds: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(bounds.width);
    let h = height.min(bounds.height);
    let x = bounds.x + (bounds.width - w) / 2;
    let y = bounds.y + (bounds.height - h) / 2;
    Rect::new(x, y, w, h)
}

/// Format a non-copyable decoration helper row (re-exported for layout/tests).
#[allow(dead_code)]
pub fn decoration_label_row(label: &str, color: Color) -> StyledRow {
    StyledRow::from_parts(
        vec![(
            StyledSpan::new(label.to_string(), metis_tui_render::Style::new().fg(color)),
            CopySpanKind::Decoration,
        )],
        metis_tui_render::RowBreakKind::HardNewline,
    )
}
