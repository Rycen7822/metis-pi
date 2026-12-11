use std::time::Instant;

use metis_tui_protocol::{DecisionKind, Message};
use metis_tui_tty::mouse::{MouseAction, MouseButton, MouseEvent, WheelScrollAccelerator};
use metis_tui_widgets::{
    FooterAction, MouseButton as WidgetMouseButton, MouseEvent as WidgetMouseEvent,
    MouseKind as WidgetMouseKind, ResumeSelectorAction, SelectorOutcome, SubagentWidgetAction,
};

use crate::app::AppCommand;
use crate::commands;
use crate::input_bridge::tty_mouse_to_widget_mouse;
use crate::modals::ActiveSelector;
use crate::panels;

use super::{AppState, boot_resume_confirm_cmd};

impl AppState {
    fn translate_widget_mouse(&mut self, event: MouseEvent) -> WidgetMouseEvent {
        let mut w_ev = tty_mouse_to_widget_mouse(event, None);
        if event.action == MouseAction::Press && event.button == MouseButton::Left {
            self.last_left_press = Some((event.x, event.y));
        } else if event.action == MouseAction::Release
            && self.last_left_press.take() == Some((event.x, event.y))
        {
            w_ev.button = WidgetMouseButton::Left;
            w_ev.kind = WidgetMouseKind::Click;
        }
        w_ev
    }

    fn composer_byte_at(&self, x: u16, y: u16) -> Option<usize> {
        let comp_inner = self.last_geometry.composer_inner;
        if comp_inner.is_empty() {
            return None;
        }
        let inner_w = usize::from(comp_inner.width.max(1));
        let inner_h = usize::from(comp_inner.height.max(1));
        let scroll_y = self.composer.visual_scroll_y(inner_w, inner_h);
        let local_y = usize::from(y.clamp(comp_inner.y, comp_inner.bottom().saturating_sub(1)) - comp_inner.y);
        let local_x = usize::from(x.clamp(comp_inner.x, comp_inner.right()) - comp_inner.x);
        Some(self.composer.byte_offset_at_visual(inner_w, scroll_y + local_y, local_x))
    }

    fn jump_scrollbar_to(&mut self, y: u16, view_h: usize, grab: usize) -> Vec<AppCommand> {
        let scrollbar = self.last_geometry.scrollbar;
        let track_h = usize::from(scrollbar.height);
        let clamped_y = usize::from(y.clamp(scrollbar.y, scrollbar.bottom().saturating_sub(1)) - scrollbar.y);
        let (_, thumb_h) = crate::layout::scrollbar_thumb_metrics(
            self.last_total_transcript_rows,
            self.last_scroll_top,
            view_h,
            track_h,
        );
        let max_thumb_top = track_h.saturating_sub(thumb_h).max(1);
        let target_top = clamped_y.saturating_sub(grab).min(max_thumb_top);
        let ratio = (target_top as f64) / (max_thumb_top as f64);
        self.store.doc.jump_to_ratio(ratio, view_h);
        self.sync_viewport_history_cmds(view_h)
    }

    fn maybe_copy_composer_selection(&mut self) -> Vec<AppCommand> {
        let text = self.composer.selected_text();
        self.maybe_copy_on_select(text)
    }

    pub fn handle_mouse(
        &mut self,
        event: MouseEvent,
        wheel: &mut WheelScrollAccelerator,
        now: Instant,
    ) -> Vec<AppCommand> {
        self.mark_full_dirty();
        if let Some(cmds) = self.try_handle_modal_mouse(event, now) {
            return cmds;
        }
        if let Some(cmds) = self.try_handle_autocomplete_mouse(event) {
            return cmds;
        }

        let sticky_header = self.last_geometry.sticky_header;
        if !sticky_header.is_empty()
            && sticky_header.contains(event.x, event.y)
            && self.last_sticky_entry_id.is_some()
        {
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = Some((event.x, event.y));
                return Vec::new();
            }
            if event.action == MouseAction::Release
                && self.last_left_press.take() == Some((event.x, event.y))
                && let Some(entry_id) = self.last_sticky_entry_id.clone()
            {
                self.selection.clear();
                self.store.doc.jump_to_entry_top(&entry_id);
                let view_h = self.transcript_view_h();
                return self.sync_viewport_history_cmds(view_h);
            }
        }

        let jump_pill = self.last_geometry.jump_to_latest;
        if !jump_pill.is_empty() && jump_pill.contains(event.x, event.y) {
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = None;
                self.selection.clear();
                self.store.doc.jump_to_bottom();
                let view_h = self.transcript_view_h();
                return self.maybe_rehydrate_visible_cmds(view_h);
            }
            if event.action == MouseAction::Release {
                return Vec::new();
            }
        }

        let transcript = self.last_geometry.transcript;
        if self.modals.search.is_some()
            && !transcript.is_empty()
            && event.y == transcript.y
            && event.x >= transcript.x
            && event.x < transcript.right()
        {
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = Some((event.x, event.y));
                return Vec::new();
            }
            if event.action == MouseAction::Release
                && self.last_left_press.take() == Some((event.x, event.y))
            {
                let click = tty_mouse_to_widget_mouse(event, Some(WidgetMouseKind::Click));
                let _ = commands::handle_search_mouse(
                    self,
                    WidgetMouseEvent {
                        button: WidgetMouseButton::Left,
                        ..click
                    },
                );
                let view_h = self.transcript_view_h();
                return self.maybe_rehydrate_visible_cmds(view_h);
            }
        }

        let scrollbar = self.last_geometry.scrollbar;
        let footer = self.last_geometry.footer;
        let view_h = usize::from(transcript.height.max(1));

        if !footer.is_empty() && footer.contains(event.x, event.y) {
            let w_ev = tty_mouse_to_widget_mouse(event, None);
            let mut cmds = Vec::new();
            match self.store.footer.handle_mouse(w_ev) {
                Some(FooterAction::OpenGoal) => {
                    cmds.push(panels::build_action_cmd(self, "goal", 0, "open", serde_json::json!({})));
                }
                Some(FooterAction::ToggledLocation(_)) | Some(FooterAction::ToggledPrune(_)) => {
                    self.mark_full_dirty();
                }
                None => {}
            }
            if !cmds.is_empty() || matches!(event.action, MouseAction::Press | MouseAction::Release) {
                return cmds;
            }
        } else if matches!(event.action, MouseAction::Drag | MouseAction::Release) {
            self.store.footer.clear_pressed();
        }

        if event.action == MouseAction::Move {
            let hovering_sb = !scrollbar.is_empty() && scrollbar.contains(event.x, event.y);
            if hovering_sb || self.selection.scrollbar_hovered {
                self.selection.scrollbar_hovered = hovering_sb;
                self.selection.reveal_scrollbar(now);
            }
            return Vec::new();
        }

        let now_ms = now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0;
        if let Some(delta) = wheel.signed_delta(&event, now_ms) {
            if transcript.contains(event.x, event.y)
                && let Some(card) = self.find_thinking_card_at(event.y)
                && self.store.doc.scroll_thinking_peek(&card.entry_id, card.run_index, delta)
            {
                return Vec::new();
            }
            self.selection.reveal_scrollbar(now);
            let scaled = if self.wheel_scroll_lines != 3 {
                let mag = (delta.abs() * self.wheel_scroll_lines + 1) / 3;
                delta.signum() * mag.max(1)
            } else {
                delta
            };
            self.store.doc.scroll_by(scaled, view_h);
            return self.history_cmds_after_scroll(scaled < 0, view_h);
        }

        match event.action {
            MouseAction::Press if event.button == MouseButton::Right => {
                if !cfg!(windows)
                    && transcript.contains(event.x, event.y)
                    && let Some(card) = self.find_thinking_card_at(event.y)
                {
                    self.selection.clear();
                    self.last_right_press = None;
                    self.store.doc.click_thinking_entry(&card.entry_id, card.run_index, true);
                    return Vec::new();
                }
                self.last_right_press = Some((event.x, event.y));
            }
            MouseAction::Press if event.button == MouseButton::Left => {
                return self.handle_left_press(event, view_h, now);
            }
            MouseAction::Drag if event.button == MouseButton::Left => {
                return self.handle_left_drag(event, view_h, now);
            }
            MouseAction::Release => {
                return self.handle_mouse_release(event);
            }
            _ => {}
        }
        Vec::new()
    }

    fn try_handle_modal_mouse(&mut self, event: MouseEvent, now: Instant) -> Option<Vec<AppCommand>> {
        if matches!(event.action, MouseAction::WheelUp | MouseAction::WheelDown)
            && !self.last_geometry.inline_panel.is_empty()
            && !self.last_geometry.inline_panel.contains(event.x, event.y)
            && self.last_geometry.transcript.contains(event.x, event.y)
        {
            return None;
        }
        if self.modals.boot.as_ref().is_some_and(|b| b.resume.is_some()) {
            let w_ev = self.translate_widget_mouse(event);
            let outcome = self
                .modals
                .boot
                .as_mut()
                .and_then(|b| b.resume.as_mut())
                .map(|r| r.handle_mouse(w_ev));
            if let Some(SelectorOutcome::Action(ResumeSelectorAction::Resume { session_id })) = outcome
                && let Some(modal) = self.modals.boot.take()
            {
                return Some(vec![boot_resume_confirm_cmd(modal, session_id)]);
            }
            return Some(Vec::new());
        }
        if let Some(boot) = &mut self.modals.boot {
            if event.action == MouseAction::WheelUp {
                boot.move_up();
            } else if event.action == MouseAction::WheelDown {
                boot.move_down();
            }
            return Some(Vec::new());
        }
        if let Some(q) = &self.modals.questionnaire {
            let collapsed_bar_y = self.last_geometry.dock.y.saturating_sub(1);
            if !q.collapsed || event.y == collapsed_bar_y {
                let w_ev = self.translate_widget_mouse(event);
                let (req_id, outcome) = {
                    let q_mut = self.modals.questionnaire.as_mut().unwrap();
                    (q_mut.request_id.clone(), q_mut.handle_mouse(w_ev))
                };
                return Some(panels::apply_questionnaire_outcome(self, req_id, outcome));
            }
        }
        if let Some(decision) = self.modals.active_decision_mut() {
            if event.action == MouseAction::WheelUp {
                decision.move_up();
            } else if event.action == MouseAction::WheelDown {
                decision.move_down();
            } else if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = Some((event.x, event.y));
            } else if event.action == MouseAction::Release
                && self.last_left_press.take() == Some((event.x, event.y))
            {
                let rect = decision.last_modal_rect;
                if rect.contains(event.x, event.y) {
                    let in_list = event.y >= decision.last_list_y
                        && event.y < decision.last_list_y.saturating_add(decision.last_list_h);
                    if decision.is_form_like() && in_list {
                        let idx = usize::from(event.y - decision.last_list_y);
                        if idx < decision.payload.fields.len() {
                            decision.active_field = idx;
                        }
                    } else if matches!(decision.payload.kind, DecisionKind::Select) && in_list {
                        let idx = decision.select_scroll + usize::from(event.y - decision.last_list_y);
                        if idx < decision.payload.options.len() {
                            decision.selected_option = idx;
                            if let Ok(reply) = decision.submit() {
                                self.modals.decisions.pop();
                                return Some(vec![AppCommand::control(None, Message::DecisionReply(reply))]);
                            }
                        }
                    } else if matches!(decision.payload.kind, DecisionKind::Confirm | DecisionKind::Permission)
                        && event.y == decision.last_confirm_y
                    {
                        let rel_x = event.x.saturating_sub(rect.x);
                        let choice = if (4..=11).contains(&rel_x) {
                            Some(false)
                        } else if (15..=23).contains(&rel_x) {
                            Some(true)
                        } else {
                            None
                        };
                        if let Some(yes) = choice {
                            decision.confirm_yes = yes;
                            if let Ok(reply) = decision.submit() {
                                self.modals.decisions.pop();
                                return Some(vec![AppCommand::control(None, Message::DecisionReply(reply))]);
                            }
                        }
                    }
                }
            }
            return Some(Vec::new());
        }
        if matches!(self.modals.selector, Some(ActiveSelector::AuthLogin(_))) {
            return self.try_handle_auth_login_mouse(event, now);
        }
        if self.modals.selector.is_some() {
            let w_ev = self.translate_widget_mouse(event);
            return Some(commands::handle_selector_mouse(self, w_ev));
        }
        if self.modals.has_visible_overlay() {
            let w_ev = self.translate_widget_mouse(event);
            return Some(panels::handle_metis_overlay_mouse(self, w_ev));
        }
        None
    }

    fn auth_login_mut(&mut self) -> Option<&mut metis_tui_widgets::AuthLoginModal> {
        match &mut self.modals.selector {
            Some(ActiveSelector::AuthLogin(a)) => Some(a),
            _ => None,
        }
    }

    fn maybe_copy_on_select(&mut self, text: Option<String>) -> Vec<AppCommand> {
        if self.appearance.selection_copy_enabled
            && self.copy_on_select
            && let Some(text) = text
        {
            return self.copy_with_toast(text);
        }
        Vec::new()
    }

    fn try_handle_auth_login_mouse(&mut self, event: MouseEvent, now: Instant) -> Option<Vec<AppCommand>> {
        let auth_rect = self.last_geometry.auth_login;
        let is_dragging = self.auth_login_mut().is_some_and(|a| a.is_dragging());
        let in_rect = !auth_rect.is_empty() && auth_rect.contains(event.x, event.y);
        if !in_rect && !is_dragging {
            if matches!(event.action, MouseAction::WheelUp | MouseAction::WheelDown) {
                return None;
            }
            if event.action == MouseAction::Press && event.button == MouseButton::Left
                && let Some(a) = self.auth_login_mut()
            {
                a.clear_selection();
            }
            return Some(Vec::new());
        }

        match event.action {
            MouseAction::WheelUp => {
                if let Some(a) = self.auth_login_mut() { let _ = a.scroll_providers(-1); }
                Some(Vec::new())
            }
            MouseAction::WheelDown => {
                if let Some(a) = self.auth_login_mut() { let _ = a.scroll_providers(1); }
                Some(Vec::new())
            }
            MouseAction::Press if event.button == MouseButton::Right => {
                self.last_right_press = Some((event.x, event.y));
                Some(Vec::new())
            }
            MouseAction::Release if self.last_right_press.take() == Some((event.x, event.y)) => {
                let can_paste = in_rect && self.auth_login_mut().is_some_and(|a| a.accepts_text_input());
                Some(if can_paste { vec![AppCommand::PasteFromClipboard] } else { Vec::new() })
            }
            MouseAction::Press if event.button == MouseButton::Left => {
                self.last_left_press = Some((event.x, event.y));
                let click_count = self.selection.next_auth_click_count(event.x, event.y, now);
                self.selection.was_multi_click = click_count >= 2;
                let copied = self.auth_login_mut().and_then(|a| a.on_mouse_press(event.x, event.y, click_count));
                Some(self.maybe_copy_on_select(copied))
            }
            MouseAction::Drag if event.button == MouseButton::Left => {
                if let Some(a) = self.auth_login_mut() { a.on_mouse_drag(event.x, event.y); }
                Some(Vec::new())
            }
            MouseAction::Release => {
                let clicked_pos = self.last_left_press.take();
                let was_multi = std::mem::take(&mut self.selection.was_multi_click);
                let is_click = !was_multi && clicked_pos == Some((event.x, event.y)) && in_rect;
                let (extracted, clicked_provider, clicked_url) = self.auth_login_mut().map_or((None, None, None), |a| {
                    let wd = a.on_mouse_release();
                    let ext = (wd && clicked_pos != Some((event.x, event.y))).then(|| a.extract_selection()).flatten();
                    let prov = is_click.then(|| a.provider_at_point(event.x, event.y)).flatten();
                    let url = (is_click && prov.is_none())
                        .then(|| a.hyperlink_at_point(event.x, event.y).map(ToString::to_string))
                        .flatten();
                    if url.is_some() { a.clear_selection(); }
                    (ext, prov, url)
                });
                if let Some(idx) = clicked_provider {
                    return Some(commands::select_auth_provider_by_index(self, idx));
                }
                if let Some(url) = clicked_url {
                    return Some(vec![AppCommand::OpenUrl(url)]);
                }
                Some(self.maybe_copy_on_select(extracted))
            }
            _ => Some(Vec::new()),
        }
    }

    fn try_handle_autocomplete_mouse(&mut self, event: MouseEvent) -> Option<Vec<AppCommand>> {
        let ac_rect = self.last_geometry.autocomplete;
        let item_rows = self
            .composer
            .autocomplete
            .as_ref()
            .filter(|_| !ac_rect.is_empty() && ac_rect.contains(event.x, event.y))
            .map(|m| m.visible_item_rows(self.layout_cfg.autocomplete_max_visible, usize::from(ac_rect.height)))?;
        match event.action {
            MouseAction::WheelUp => {
                if let Some(m) = &mut self.composer.autocomplete { m.scroll_by(-1); }
            }
            MouseAction::WheelDown => {
                if let Some(m) = &mut self.composer.autocomplete { m.scroll_by(1); }
            }
            MouseAction::Press if event.button == MouseButton::Left => {
                let local_row = usize::from(event.y - ac_rect.y);
                if let Some(m) = &mut self.composer.autocomplete {
                    let (start, end) = m.visible_range(item_rows);
                    let item_idx = start + local_row;
                    if item_idx < end {
                        m.selected = item_idx;
                        self.last_left_press = Some((event.x, event.y));
                    }
                }
            }
            MouseAction::Release if self.last_left_press.take() == Some((event.x, event.y)) => {
                let local_row = usize::from(event.y - ac_rect.y);
                let clicked = self.composer.autocomplete.as_mut().and_then(|m| {
                    let (start, end) = m.visible_range(item_rows);
                    let item_idx = start + local_row;
                    (item_idx < end).then(|| {
                        m.selected = item_idx;
                        m.is_slash_command
                    })
                });
                if let Some(was_slash_name) = clicked {
                    self.composer.accept_completion();
                    if was_slash_name {
                        return Some(self.maybe_completion_query_cmd());
                    }
                }
            }
            _ => {}
        }
        Some(Vec::new())
    }

    fn handle_left_press(&mut self, event: MouseEvent, view_h: usize, now: Instant) -> Vec<AppCommand> {
        self.last_left_press = Some((event.x, event.y));
        let comp_box = self.last_geometry.composer_box;
        let comp_inner = self.last_geometry.composer_inner;
        let in_composer_rows = event.y >= comp_inner.y && event.y < comp_inner.bottom();
        if !self.store.connection.is_disconnected()
            && comp_box.contains(event.x, event.y)
            && in_composer_rows
            && let Some(byte_off) = self.composer_byte_at(event.x, event.y)
        {
            self.selection.clear();
            let had_autocomplete = self.composer.autocomplete.is_some();
            match self.selection.next_composer_click_count(event.x, event.y, now) {
                2 => {
                    let range = self.composer.word_range_at_byte(byte_off);
                    self.composer.set_selection(range.start, range.end);
                    return self.maybe_copy_composer_selection();
                }
                3 => {
                    let range = self.composer.line_range_at_byte(byte_off);
                    self.composer.set_selection(range.start, range.end);
                    return self.maybe_copy_composer_selection();
                }
                _ => {
                    self.composer.set_cursor_at_byte(byte_off);
                    self.selection.dragging_composer = true;
                    self.selection.composer_anchor_byte = Some(byte_off);
                    if had_autocomplete {
                        return self.maybe_completion_query_cmd();
                    }
                }
            }
            return Vec::new();
        }
        self.composer.clear_selection();

        let scrollbar = self.last_geometry.scrollbar;
        if !scrollbar.is_empty() && scrollbar.contains(event.x, event.y) {
            self.selection.clear();
            self.selection.dragging_scrollbar = true;
            self.selection.reveal_scrollbar(now);
            let track_h = usize::from(scrollbar.height);
            let click_y = usize::from(event.y.saturating_sub(scrollbar.y));
            let (thumb_top, thumb_h) = crate::layout::scrollbar_thumb_metrics(
                self.last_total_transcript_rows,
                self.last_scroll_top,
                view_h,
                track_h,
            );
            if click_y >= thumb_top && click_y < thumb_top + thumb_h {
                self.selection.scrollbar_grab_offset = Some(click_y - thumb_top);
                return Vec::new();
            }
            let grab = thumb_h / 2;
            self.selection.scrollbar_grab_offset = Some(grab);
            return self.jump_scrollbar_to(event.y, view_h, grab);
        }

        let transcript = self.last_geometry.transcript;
        if transcript.contains(event.x, event.y) {
            let col = usize::from(event.x - transcript.x);
            let row = usize::from(event.y - transcript.y);
            self.sync_last_transcript_rows();
            self.selection.on_transcript_press(
                col,
                row,
                self.last_scroll_top,
                &self.last_transcript_rows,
                now,
            );
        } else {
            self.selection.clear();
        }
        Vec::new()
    }

    fn handle_left_drag(&mut self, event: MouseEvent, view_h: usize, now: Instant) -> Vec<AppCommand> {
        if self.selection.dragging_composer
            && let Some(anchor) = self.selection.composer_anchor_byte
        {
            if let Some(cur_off) = self.composer_byte_at(event.x, event.y) {
                self.composer.set_selection(anchor, cur_off);
            }
            return Vec::new();
        }
        if self.selection.dragging_scrollbar && !self.last_geometry.scrollbar.is_empty() {
            self.selection.reveal_scrollbar(now);
            let grab = self.selection.scrollbar_grab_offset.unwrap_or(0);
            return self.jump_scrollbar_to(event.y, view_h, grab);
        }
        let transcript = self.last_geometry.transcript;
        if self.selection.dragging && !transcript.is_empty() {
            let cx = event.x.clamp(transcript.x, transcript.right().saturating_sub(1));
            let cy = event.y.clamp(transcript.y, transcript.bottom().saturating_sub(1));
            let local_col = usize::from(cx - transcript.x);
            let local_row = usize::from(cy - transcript.y);
            self.selection.auto_scroll_col = local_col;
            self.selection.auto_scroll_dir = if event.y < transcript.y {
                -1
            } else if event.y >= transcript.bottom() {
                1
            } else {
                0
            };
            self.sync_last_transcript_rows();
            self.selection.on_transcript_drag(
                local_col,
                local_row,
                self.last_scroll_top,
                &self.last_transcript_rows,
            );
        }
        Vec::new()
    }

    fn handle_mouse_release(&mut self, event: MouseEvent) -> Vec<AppCommand> {
        let transcript = self.last_geometry.transcript;
        if self.last_right_press.take() == Some((event.x, event.y)) {
            if cfg!(windows)
                && transcript.contains(event.x, event.y)
                && let Some(card) = self.find_thinking_card_at(event.y)
            {
                self.selection.clear();
                self.store.doc.click_thinking_entry(&card.entry_id, card.run_index, true);
                return Vec::new();
            }
            if !self.store.connection.is_disconnected()
                && self.last_geometry.composer_box.contains(event.x, event.y)
            {
                return vec![AppCommand::PasteFromClipboard];
            }
        }
        let clicked_pos = self.last_left_press.take();
        let was_composer_drag = self.selection.dragging_composer;
        let was_multi_click = self.selection.was_multi_click;
        self.selection.on_release();
        if was_composer_drag {
            if clicked_pos != Some((event.x, event.y)) {
                return self.maybe_copy_composer_selection();
            }
            return Vec::new();
        }
        let has_drag_or_multi_selection =
            (clicked_pos != Some((event.x, event.y)) || was_multi_click) && self.selection.has_selection();
        if has_drag_or_multi_selection
            && self.appearance.selection_copy_enabled
            && self.copy_on_select
            && let Some(text) = self.extract_transcript_selection()
        {
            return self.copy_with_toast(text);
        }
        if !was_multi_click && clicked_pos == Some((event.x, event.y)) {
            let click_ev = WidgetMouseEvent {
                x: event.x,
                y: event.y,
                button: WidgetMouseButton::Left,
                kind: WidgetMouseKind::Click,
                modifiers: tty_mouse_to_widget_mouse(event, None).modifiers,
            };
            if let Some(SubagentWidgetAction::OpenAgent(agent_id)) =
                self.store.subagent_widget.handle_mouse(click_ev)
            {
                return panels::open_subagent_viewer_for(self, agent_id);
            }
            if let Some(act) = self.store.bg_shell.handle_mouse(click_ev) {
                return panels::handle_bg_shell_action(self, act);
            }
            if transcript.contains(event.x, event.y) {
                if let Some(cell) = self.front_buf.get(event.x, event.y)
                    && cell.hyperlink_id != 0
                    && let Some(url) = self.front_buf.hyperlinks().get(cell.hyperlink_id)
                {
                    let url = url.to_string();
                    self.selection.clear();
                    return vec![AppCommand::OpenUrl(url)];
                }
                if !click_ev.is_plain_left() {
                    return Vec::new();
                }
                let local_row = usize::from(event.y - transcript.y);
                if let Some(card) = self
                    .last_clickable_cards
                    .iter()
                    .find(|c| local_row >= c.start_row_in_viewport && local_row < c.end_row_in_viewport)
                    .cloned()
                {
                    match card.target {
                        crate::history::TranscriptClickTarget::Thinking { run_index } => {
                            if self.store.doc.click_thinking_entry(&card.entry_id, run_index, false) {
                                self.selection.clear();
                            }
                            return Vec::new();
                        }
                        crate::history::TranscriptClickTarget::GoalJudgeSummary => {
                            self.selection.clear();
                            return panels::open_goal_judge_from_entry(self, &card.entry_id);
                        }
                        crate::history::TranscriptClickTarget::ToggleEntry => {
                            self.selection.clear();
                            let expanded = self
                                .store
                                .doc
                                .toggle_entry_expanded(&card.entry_id, self.store.tools_expanded);
                            let mut cmds = self.request_ext_render_entries_cmds(false);
                            if expanded {
                                cmds.extend(self.maybe_expand_truncated_tools_cmds());
                            }
                            return cmds;
                        }
                        crate::history::TranscriptClickTarget::ExplorationMember(member_id) => {
                            self.selection.clear();
                            let expanded = self.store.doc.toggle_exploration_member(
                                &card.entry_id,
                                &member_id,
                                self.store.tools_expanded,
                            );
                            if expanded {
                                return self.maybe_expand_truncated_tools_cmds();
                            }
                            return Vec::new();
                        }
                        crate::history::TranscriptClickTarget::CodemodeScript => {
                            self.selection.clear();
                            self.store
                                .doc
                                .toggle_codemode_script(&card.entry_id, self.store.tools_expanded);
                            return Vec::new();
                        }
                        crate::history::TranscriptClickTarget::CodemodeOutput => {
                            self.selection.clear();
                            let expanded = self
                                .store
                                .doc
                                .toggle_codemode_output(&card.entry_id, self.store.tools_expanded);
                            if expanded {
                                return self.maybe_expand_truncated_tools_cmds();
                            }
                            return Vec::new();
                        }
                        crate::history::TranscriptClickTarget::CodemodeEarlierCalls => {
                            self.selection.clear();
                            self.store.doc.toggle_codemode_earlier_calls(
                                &card.entry_id,
                                self.store.tools_expanded,
                            );
                            return Vec::new();
                        }
                        crate::history::TranscriptClickTarget::CodemodeChild(child_id) => {
                            self.selection.clear();
                            let expanded = self.store.doc.toggle_codemode_child(
                                &card.entry_id,
                                &child_id,
                                self.store.tools_expanded,
                            );
                            if expanded {
                                return self.maybe_expand_truncated_tools_cmds();
                            }
                            return Vec::new();
                        }
                    }
                }
            }
        }
        Vec::new()
    }
}
