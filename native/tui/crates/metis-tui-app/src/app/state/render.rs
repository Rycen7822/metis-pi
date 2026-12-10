use metis_tui_render::{CellBuffer, DiffEmitter, Rect};

use crate::layout::{
    FrameRenderCtx, RenderedFrame, RenderedFrameMeta, paint_working_shimmer_only,
    render_fullscreen_frame, render_fullscreen_frame_into,
};

use super::AppState;

impl AppState {
    pub fn sync_last_transcript_rows(&mut self) {
        if !self.last_transcript_rows_stale {
            return;
        }
        let width = self.last_geometry.transcript.width.max(8);
        let height = usize::from(self.last_geometry.transcript.height.max(1));
        let prepared = self.store.doc.prepare_viewport(
            width,
            height,
            &self.theme,
            self.store.tools_expanded,
            self.store.thinking_mode,
        );
        self.last_scroll_top = prepared.scroll_top;
        self.last_total_transcript_rows = prepared.total_rows;
        self.store
            .doc
            .collect_prepared_rows(&prepared, &mut self.last_transcript_rows);
        self.last_transcript_rows_stale = false;
    }

    pub fn extract_transcript_selection(&mut self) -> Option<String> {
        let range = self.selection.active_range?;
        let (s, e) = range.normalized();
        let width = self.last_geometry.transcript.width.max(8);
        let rows = self.store.doc.collect_rows_range(
            s.row,
            e.row,
            width,
            &self.theme,
            self.store.tools_expanded,
            self.store.thinking_mode,
        );
        self.selection.extract_text_from_abs_rows(s.row, &rows)
    }

    fn append_cursor_escape(
        cursor: Option<(u16, u16)>,
        cols: u16,
        rows: u16,
        show_hardware_cursor: bool,
        ansi: &mut String,
    ) {
        if let Some((cx, cy)) = cursor {
            use std::fmt::Write as _;
            let vis = if show_hardware_cursor { "\x1b[?25h" } else { "\x1b[?25l" };
            let clamped_x = cx.min(cols.saturating_sub(1));
            let clamped_y = cy.min(rows.saturating_sub(1));
            let _ = write!(ansi, "\x1b[{};{}H{vis}", clamped_y + 1, clamped_x + 1);
        } else {
            ansi.push_str("\x1b[?25l");
        }
    }

    fn apply_frame_meta(&mut self, meta: RenderedFrameMeta, rows_stale: bool) -> (Option<(u16, u16)>, String) {
        let cursor = meta.geometry.hardware_cursor;
        let kitty_deletions = meta.kitty_deletions;
        self.last_geometry = meta.geometry;
        self.last_scroll_top = meta.scroll_top;
        self.last_total_transcript_rows = meta.total_transcript_rows;
        self.last_clickable_cards = meta.clickable_cards;
        self.last_sticky_entry_id = meta.sticky_prompt_entry_id;
        self.last_working_rect = meta.working_rect;
        self.last_shimmer_eligible = meta.shimmer_eligible;
        self.last_transcript_rows_stale = rows_stale;
        (cursor, kitty_deletions)
    }

    pub(super) fn can_shimmer_only(&self, cols: u16, rows: u16) -> Option<Rect> {
        let cols_c = cols.max(1);
        let rows_c = rows.max(1);
        if !self.has_front_buf
            || self.full_dirty
            || !self.shimmer_only_pending
            || !self.last_shimmer_eligible
            || self.last_geometry.screen.width != cols_c
            || self.last_geometry.screen.height != rows_c
            || self.front_buf.width() != cols_c
            || self.front_buf.height() != rows_c
            || self.modals.has_blocking_modal()
            || !self.modals.overlays.is_empty()
            || self.modals.selector.is_some()
            || self.modals.search.is_some()
            || self.composer.autocomplete.is_some()
            || self.store.stopping_run
            || !self.store.working_indicator.snapshot.active
        {
            return None;
        }
        let working_rect = self.last_working_rect?;
        if !self
            .front_buf
            .kitty_slots()
            .iter()
            .all(|s| working_rect.intersect(s.area).is_empty())
        {
            return None;
        }
        Some(working_rect)
    }

    fn render_ctx(&mut self) -> FrameRenderCtx<'_> {
        FrameRenderCtx {
            store: &mut self.store,
            composer: &self.composer,
            modals: &mut self.modals,
            selection: &self.selection,
            kitty_cache: &mut self.kitty_cache,
            theme: &self.theme,
            cfg: &self.layout_cfg,
            keybindings: &self.keybindings,
            cwd_display: &self.cwd_display,
            show_hardware_cursor: self.show_hardware_cursor,
        }
    }

    pub fn render_frame(&mut self, cols: u16, rows: u16) -> RenderedFrame {
        let rendered = {
            let mut ctx = self.render_ctx();
            render_fullscreen_frame(cols, rows, &mut ctx)
        };
        self.last_geometry = rendered.geometry;
        self.last_scroll_top = rendered.scroll_top;
        self.last_total_transcript_rows = rendered.total_transcript_rows;
        self.last_transcript_rows = rendered.transcript_rows.clone();
        self.last_clickable_cards = rendered.clickable_cards.clone();
        self.last_transcript_rows_stale = false;
        rendered
    }

    pub fn render_ansi(
        &mut self,
        prev: Option<&CellBuffer>,
        cols: u16,
        rows: u16,
        emitter: &DiffEmitter,
    ) -> (CellBuffer, String) {
        let mut buf = CellBuffer::new(cols.max(1), rows.max(1));
        let (meta, transcript_rows) = {
            let mut ctx = self.render_ctx();
            render_fullscreen_frame_into(cols, rows, &mut ctx, &mut buf, true)
        };
        self.last_transcript_rows = transcript_rows;
        let (cursor, kitty_deletions) = self.apply_frame_meta(meta, false);
        self.full_dirty = false;
        self.shimmer_only_pending = false;

        let mut ansi = String::new();
        if !kitty_deletions.is_empty() {
            ansi.push_str(&kitty_deletions);
        }
        ansi.push_str(&emitter.emit(prev, &buf));
        Self::append_cursor_escape(cursor, cols.max(1), rows.max(1), self.show_hardware_cursor, &mut ansi);
        (buf, ansi)
    }

    pub fn render_ansi_reused(&mut self, cols: u16, rows: u16, emitter: &DiffEmitter) -> &[u8] {
        if let Some(working_rect) = self.can_shimmer_only(cols, rows) {
            if !self.back_buf_synced
                || self.back_buf.width() != self.front_buf.width()
                || self.back_buf.height() != self.front_buf.height()
            {
                self.back_buf.clone_from(&self.front_buf);
                self.back_buf_synced = true;
            }
            if paint_working_shimmer_only(
                &mut self.back_buf,
                working_rect,
                &self.store,
                &self.theme,
                &mut self.shimmer_details_scratch,
                &mut self.shimmer_spans_scratch,
            ) {
                self.ansi_buf.clear();
                emitter.emit_into(&self.front_buf, &self.back_buf, false, &mut self.ansi_buf);
                if !self.ansi_buf.is_empty() {
                    Self::append_cursor_escape(
                        self.last_geometry.hardware_cursor,
                        cols.max(1),
                        rows.max(1),
                        self.show_hardware_cursor,
                        &mut self.ansi_buf,
                    );
                }
                std::mem::swap(&mut self.front_buf, &mut self.back_buf);
                self.shimmer_only_pending = false;
                return self.ansi_buf.as_bytes();
            }
        }

        let (meta, _) = {
            let mut ctx = FrameRenderCtx {
                store: &mut self.store,
                composer: &self.composer,
                modals: &mut self.modals,
                selection: &self.selection,
                kitty_cache: &mut self.kitty_cache,
                theme: &self.theme,
                cfg: &self.layout_cfg,
                keybindings: &self.keybindings,
                cwd_display: &self.cwd_display,
                show_hardware_cursor: self.show_hardware_cursor,
            };
            render_fullscreen_frame_into(cols, rows, &mut ctx, &mut self.back_buf, false)
        };
        let (cursor, kitty_deletions) = self.apply_frame_meta(meta, true);

        self.ansi_buf.clear();
        if !kitty_deletions.is_empty() {
            self.ansi_buf.push_str(&kitty_deletions);
        }
        let full_redraw = !self.has_front_buf;
        emitter.emit_append_into(&self.front_buf, &self.back_buf, full_redraw, &mut self.ansi_buf);
        Self::append_cursor_escape(cursor, cols.max(1), rows.max(1), self.show_hardware_cursor, &mut self.ansi_buf);

        std::mem::swap(&mut self.front_buf, &mut self.back_buf);
        self.has_front_buf = true;
        self.back_buf_synced = false;
        self.full_dirty = false;
        self.shimmer_only_pending = false;
        self.ansi_buf.as_bytes()
    }
}
