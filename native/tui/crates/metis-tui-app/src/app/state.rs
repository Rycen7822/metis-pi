use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use metis_tui_protocol::{
    AckPayload, AuthLoginCancelPayload, AuthLoginReplyPayload, BodyPartRequestPayload,
    CompletionItem, CompletionResultPayload, CompletionTrigger, CoordUnit, CreditPayload,
    CycleDirection, DEFAULT_MAX_PAGE_BYTES, DEFAULT_MAX_PAGE_ITEMS, DecisionKind,
    EditorReadTextReplyPayload, HelloPayload, HistoryOpenPayload, HistoryPageRequestPayload,
    HistoryViewKind, Lane, Message, NativeViewKind, NotifyLevel, OpCancelPayload, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, SessionOpPayload, ShortcutInvokePayload, TurnAbortPayload, TurnDisposition,
    TurnPromptPayload, WireEnvelope, WireLimits,
};
use metis_tui_render::{CellBuffer, DiffEmitter, Rect, StyledRow, StyledSpan, Theme};
use metis_tui_tty::keys::{KeyContext, is_key_release, matches_key};
use metis_tui_tty::mouse::{MouseAction, MouseButton, MouseEvent, WheelScrollAccelerator};
use metis_tui_visual::{CellDimensions, KittyImageCache, PastedImageFile};
use metis_tui_widgets::{
    ActivityPhase, FileAutocompleteResult, FooterAction, GitChangeSummary,
    MouseButton as WidgetMouseButton, MouseEvent as WidgetMouseEvent, MouseKind as WidgetMouseKind,
    QuestionnaireOutcome, ServiceOutcome, SubagentWidgetAction, find_git_root_and_branch,
};

use crate::appearance_config::AppearanceConfig;
use crate::commands::{self, PendingControlOp};
use crate::composer::{Composer, EnterOutcome};
use crate::history::{ClickableTranscriptCard, DocStore, EntryImage, EntryKind, PageDirection};
use crate::input_bridge::{extract_plain_char, tty_mouse_to_widget_mouse, tty_seq_to_widget_key};
use crate::layout::{
    FrameGeometry, FrameRenderCtx, LayoutConfig, MouseSelectionState, RenderedFrame,
    paint_working_shimmer_only, render_fullscreen_frame, render_fullscreen_frame_into,
};
use crate::modals::{
    ActiveSelector, BootDecisionModal, DecisionModal, FocusTarget, ModalStack,
};
use crate::panels::{self, ActiveMetisPanel, MetisOverlayEntry};
use crate::store::{AppStore, StoreEffect};

use super::AppCommand;

const DOUBLE_CTRL_C_WINDOW: Duration = Duration::from_millis(500);
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(500);

const DORMANT_SLASH_CATALOG: &[(&str, &str)] = &[
    ("/settings", "Open settings menu"),
    ("/model", "<provider/model> — Select model (opens selector UI)"),
    ("/tree", "Navigate session tree (switch branches)"),
    ("/thinking", "<level> — Set thinking level"),
    ("/scoped-models", "Enable/disable models for Ctrl+P cycling"),
    ("/export", "Export session (HTML default, or specify path: .html/.jsonl)"),
    ("/import", "Import a JSONL session, preserving its ID and working directory"),
    ("/share", "Share session info / export path"),
    ("/bug", "<description> — Report an issue or inspect diagnostics"),
    ("/copy", "Copy last agent message to clipboard"),
    ("/name", "Set session display name"),
    ("/session", "Show session info and stats"),
    ("/changelog", "Show changelog entries"),
    ("/hotkeys", "Show all keyboard shortcuts"),
    ("/fork", "Create a new fork from a previous user message"),
    ("/clone", "Duplicate the current session at the current position"),
    ("/trust", "Save project trust decision for future sessions"),
    ("/login", "<provider> — Configure provider authentication"),
    ("/logout", "Remove provider authentication"),
    ("/new", "Start a new session"),
    ("/compact", "Manually compact the session context"),
    ("/resume", "Resume another session"),
    ("/reload", "Reload keybindings, extensions, skills, prompts, themes, and context files"),
    ("/hibernate", "Hibernate Node backend (0 MiB idle RAM)"),
    ("/debug", "Show native TUI and session diagnostics"),
    ("/quit", "Quit metis"),
    ("/exit", "Quit metis"),
];

#[derive(Debug, Clone)]
struct PendingSearchQuery {
    daemon_gen: Option<u64>,
    draft_rev: u64,
    replace_start: u32,
    replace_end: u32,
    fallback_envelope: WireEnvelope,
}

pub struct AppState {
    pub store: AppStore,
    pub composer: Composer,
    pub modals: ModalStack,
    pub selection: MouseSelectionState,
    pub kitty_cache: KittyImageCache,
    pub theme: Theme,
    pub appearance: AppearanceConfig,
    pub layout_cfg: LayoutConfig,
    pub cwd_display: String,
    pub cwd_path: PathBuf,
    pub exit_dump: bool,
    pub should_quit: bool,
    pub boot_resume_cancelling: bool,
    pub boot_exit_message: Option<String>,
    pub search_daemon_enabled: bool,
    pub double_escape_action: String,
    pub copy_on_select: bool,
    pub wheel_scroll_lines: i32,
    pub show_hardware_cursor: bool,
    pub external_editor: Option<String>,
    pub available_thinking_levels: Vec<String>,
    pub extension_shortcuts: Vec<(String, String)>,
    pub keybindings: crate::keybindings::KeybindingsConfig,

    pub last_geometry: FrameGeometry,
    pub last_scroll_top: usize,
    pub last_total_transcript_rows: usize,
    pub last_transcript_rows: Vec<StyledRow>,
    pub last_clickable_cards: Vec<ClickableTranscriptCard>,
    pub last_sticky_entry_id: Option<String>,
    pub pending_ops: HashMap<String, PendingControlOp>,
    pub active_bash_entry_id: Option<String>,
    last_left_press: Option<(u16, u16)>,
    last_right_press: Option<(u16, u16)>,
    last_ctrl_c_at: Option<Instant>,
    last_esc_at: Option<Instant>,
    last_anim_tick: Option<Instant>,
    started_at: Instant,
    pending_prompts: VecDeque<(String, String, Vec<PastedImageFile>)>,
    pending_search: Option<PendingSearchQuery>,
    btw_stream_tail: String,
    btw_stream_row_count: usize,
    req_seq: u64,
    front_buf: CellBuffer,
    back_buf: CellBuffer,
    has_front_buf: bool,
    back_buf_synced: bool,
    ansi_buf: String,
    full_dirty: bool,
    shimmer_only_pending: bool,
    last_shimmer_eligible: bool,
    last_working_rect: Option<Rect>,
    shimmer_details_scratch: String,
    shimmer_spans_scratch: Vec<StyledSpan>,
    last_transcript_rows_stale: bool,
    pending_char_jump: Option<bool>,
    tab_auto_apply_draft_rev: Option<u64>,
    history_seeded_for_epoch: u64,
}

fn boot_resume_confirm_cmd(modal: BootDecisionModal, session_id: String) -> AppCommand {
    if modal.local_native {
        let chosen = modal.resume.as_ref().and_then(|r| {
            r.sessions
                .iter()
                .find(|s| s.session_id == session_id || s.path == session_id)
        });
        let session_path = std::path::PathBuf::from(
            chosen.map(|s| s.path.as_str()).unwrap_or(session_id.as_str()),
        );
        let session_cwd = chosen.map(|s| s.cwd.clone()).filter(|c| !c.is_empty());
        return AppCommand::LocalBootResumeSelect {
            session_path,
            session_cwd,
        };
    }
    let reply = modal.confirm_choice_id(session_id);
    AppCommand::control(None, Message::BootReply(reply))
}

impl AppState {
    pub fn new(cwd_display: String, exit_dump: bool) -> Self {
        let cwd_path = PathBuf::from(&cwd_display);
        let initial_git = find_git_root_and_branch(&cwd_path).map(|(_, branch)| GitChangeSummary {
            branch,
            ..GitChangeSummary::default()
        });
        let mut store = AppStore::new(DocStore::default());
        store.set_cwd(&cwd_display, initial_git);
        Self {
            store,
            composer: Composer::new(),
            modals: ModalStack::default(),
            selection: MouseSelectionState::default(),
            kitty_cache: KittyImageCache::default(),
            theme: Theme::metis_default(),
            appearance: AppearanceConfig::default(),
            layout_cfg: LayoutConfig::default(),
            cwd_display,
            cwd_path,
            exit_dump,
            should_quit: false,
            boot_resume_cancelling: false,
            boot_exit_message: None,
            search_daemon_enabled: false,
            double_escape_action: "tree".to_string(),
            copy_on_select: true,
            wheel_scroll_lines: 3,
            show_hardware_cursor: true,
            external_editor: None,
            available_thinking_levels: Vec::new(),
            extension_shortcuts: Vec::new(),
            keybindings: crate::keybindings::KeybindingsConfig::load(),
            last_geometry: FrameGeometry::default(),
            last_scroll_top: 0,
            last_total_transcript_rows: 0,
            last_transcript_rows: Vec::new(),
            last_clickable_cards: Vec::new(),
            last_sticky_entry_id: None,
            pending_ops: HashMap::new(),
            active_bash_entry_id: None,
            last_left_press: None,
            last_right_press: None,
            last_ctrl_c_at: None,
            last_esc_at: None,
            last_anim_tick: None,
            started_at: Instant::now(),
            pending_prompts: VecDeque::new(),
            pending_search: None,
            btw_stream_tail: String::new(),
            btw_stream_row_count: 0,
            req_seq: 1,
            front_buf: CellBuffer::new(0, 0),
            back_buf: CellBuffer::new(0, 0),
            has_front_buf: false,
            back_buf_synced: false,
            ansi_buf: String::with_capacity(8192),
            full_dirty: true,
            shimmer_only_pending: false,
            last_shimmer_eligible: false,
            last_working_rect: None,
            shimmer_details_scratch: String::with_capacity(64),
            shimmer_spans_scratch: Vec::with_capacity(32),
            last_transcript_rows_stale: false,
            pending_char_jump: None,
            tab_auto_apply_draft_rev: None,
            history_seeded_for_epoch: u64::MAX,
        }
    }

    pub fn handle_focus_out(&mut self) {
        self.selection.dragging = false;
        self.selection.dragging_scrollbar = false;
        self.selection.dragging_composer = false;
        self.selection.composer_anchor_byte = None;
        self.last_left_press = None;
        self.last_right_press = None;
        self.store.footer.clear_pressed();
        self.mark_full_dirty();
    }

    pub fn apply_appearance(&mut self, cfg: AppearanceConfig, theme: Theme, color_cap: metis_tui_render::ColorCapability) {
        self.theme = theme;
        self.layout_cfg.margin_x = if cfg.enabled { cfg.fullscreen_margin_x } else { 0 };
        self.layout_cfg.min_margin_width = cfg.fullscreen_min_width;
        self.layout_cfg.composer_surface = cfg.enabled && cfg.composer_surface;
        self.layout_cfg.composer_prompt_prefix = cfg.composer_prompt_prefix;
        self.layout_cfg.footer_enabled = !cfg.enabled || cfg.footer_enabled;
        self.store.footer.location_expanded = cfg.footer_location_expanded;
        self.store.footer.prune_expanded = cfg.footer_prune_expanded;
        self.store.footer.show.metadata = cfg.composer_metadata;
        self.store.footer.show.details = cfg.footer_details;
        self.store.footer.show.show_cache = cfg.footer_show_cache;
        self.store.footer.show.show_changes = cfg.footer_show_changes;
        self.store.footer.show.show_speed = cfg.footer_show_speed;
        self.store.footer.show.show_cost = false;
        self.store.working_indicator.show.elapsed = cfg.working_elapsed;
        self.store.working_indicator.show.thought = cfg.working_thought;
        self.store.working_indicator.show.tool = cfg.working_tool;
        self.store.working_indicator.show.tokens = cfg.working_tokens;
        self.store.working_indicator.show.speed = false;
        self.store.working_indicator.reduced_motion = !cfg.working_animation;
        self.store.working_indicator.tick_interval =
            Duration::from_millis(cfg.working_animation_interval_ms.max(32));
        self.store.working_indicator.color_cap = color_cap;
        self.store.doc.configure_appearance(&cfg, color_cap);
        self.appearance = cfg;
        self.mark_full_dirty();
    }

    pub fn next_animation_interval(&self) -> Option<Duration> {
        let q_tick = self
            .modals
            .questionnaire
            .as_ref()
            .and_then(|q| q.remaining_skip_ms().map(|_| Duration::from_secs(1)));
        let thinking_tick = self
            .store
            .doc
            .has_active_thinking()
            .then_some(Duration::from_millis(250));
        let auto_scroll_tick = (self.selection.dragging && self.selection.auto_scroll_dir != 0)
            .then_some(Duration::from_millis(50));
        let now = Instant::now();
        [
            self.store.working_indicator.next_tick_interval(),
            self.store.subagent_widget.next_tick_interval(),
            self.store.transient_banner_remaining(now),
            self.store.notification_remaining(now),
            self.selection.scrollbar_remaining(now),
            q_tick,
            thinking_tick,
            auto_scroll_tick,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn reset_animation_clock(&mut self, now: Instant) {
        self.last_anim_tick = Some(now);
    }

    pub fn tick_animations(&mut self, now: Instant) -> (bool, Vec<AppCommand>) {
        if self.next_animation_interval().is_none() {
            self.last_anim_tick = None;
            return (false, Vec::new());
        }
        let delta = self
            .last_anim_tick
            .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
        self.last_anim_tick = Some(now);
        let working_dirty = self.store.advance_working_animation(now);
        let mut other_dirty = false;
        if self.store.subagent_widget.tick(delta) {
            other_dirty = true;
        }
        if self.store.expire_transient_banner(now) {
            other_dirty = true;
        }
        if self.store.expire_notifications(now) {
            other_dirty = true;
        }
        if self.store.doc.tick_active_thinking(now) {
            other_dirty = true;
        }
        if self.selection.expire_scrollbar(now) {
            other_dirty = true;
        }
        let mut cmds = Vec::new();
        if self.selection.dragging && self.selection.auto_scroll_dir != 0 {
            let transcript = self.last_geometry.transcript;
            let view_h = usize::from(transcript.height.max(1));
            let dir = self.selection.auto_scroll_dir;
            self.store.doc.scroll_by(i32::from(dir), view_h);
            self.selection.reveal_scrollbar(now);
            let width = transcript.width.max(1);
            let prepared = self.store.doc.prepare_viewport(
                width,
                view_h,
                &self.theme,
                self.store.tools_expanded,
                self.store.thinking_mode,
            );
            self.last_scroll_top = prepared.scroll_top;
            self.last_total_transcript_rows = prepared.total_rows;
            self.store.doc.collect_prepared_rows(&prepared, &mut self.last_transcript_rows);
            self.last_transcript_rows_stale = false;
            let local_row = if dir < 0 { 0 } else { view_h.saturating_sub(1) };
            self.selection.on_transcript_drag(
                self.selection.auto_scroll_col,
                local_row,
                self.last_scroll_top,
                &self.last_transcript_rows,
            );
            if dir < 0 {
                cmds.extend(self.sync_viewport_history_cmds(view_h));
            } else {
                cmds.extend(self.maybe_rehydrate_visible_cmds(view_h));
            }
            other_dirty = true;
        }
        if let Some(q) = &mut self.modals.questionnaire {
            let req_id = q.request_id.clone();
            let outcome = q.tick(delta);
            if !matches!(outcome, QuestionnaireOutcome::Ignored) {
                other_dirty = true;
                cmds.extend(panels::apply_questionnaire_outcome(self, req_id, outcome));
            }
        }
        if other_dirty {
            self.mark_full_dirty();
        } else if working_dirty && !self.full_dirty {
            self.shimmer_only_pending = true;
        }
        let dirty = working_dirty || other_dirty;
        if self.next_animation_interval().is_none() {
            self.last_anim_tick = None;
        }
        (dirty, cmds)
    }

    pub fn apply_git_changes(&mut self, outcome: ServiceOutcome<GitChangeSummary>) {
        if let ServiceOutcome::Ready(summary) = outcome {
            self.store.set_git_summary(summary);
            self.mark_full_dirty();
        }
    }

    pub fn set_pending_search_daemon_gen(&mut self, daemon_gen: u64) {
        if let Some(pending) = &mut self.pending_search {
            pending.daemon_gen = Some(daemon_gen);
        }
    }

    pub fn has_pending_search(&self) -> bool {
        self.pending_search.is_some()
    }

    pub fn has_pending_prompts(&self) -> bool {
        !self.pending_prompts.is_empty()
    }

    pub fn apply_search_daemon_result(
        &mut self,
        outcome: ServiceOutcome<FileAutocompleteResult>,
    ) -> Option<AppCommand> {
        self.mark_full_dirty();
        let pending = self.pending_search.take()?;
        if pending.draft_rev != self.composer.draft_rev() {
            return None;
        }
        match outcome {
            ServiceOutcome::Ready(res) => {
                if let Some(expected_gen) = pending.daemon_gen
                    && res.generation < expected_gen
                {
                    self.pending_search = Some(pending);
                    return None;
                }
                if !res.items.is_empty() {
                    let items: Vec<CompletionItem> = res
                        .items
                        .into_iter()
                        .map(|c| {
                            let is_dir = c.relative_path.ends_with('/');
                            let needs_quotes = c.relative_path.contains(char::is_whitespace);
                            let label = c
                                .relative_path
                                .trim_end_matches('/')
                                .rsplit('/')
                                .next()
                                .unwrap_or(&c.relative_path);
                            let value = if needs_quotes {
                                if is_dir {
                                    format!("@\"{}\"", c.relative_path)
                                } else {
                                    format!("@\"{}\" ", c.relative_path)
                                }
                            } else if is_dir {
                                format!("@{}", c.relative_path)
                            } else {
                                format!("@{} ", c.relative_path)
                            };
                            CompletionItem {
                                value,
                                label: if is_dir { format!("{label}/") } else { label.to_string() },
                                description: Some(c.relative_path),
                                kind: Some(if is_dir { "directory" } else { "file" }.to_string()),
                            }
                        })
                        .collect();
                    let single_match = items.len() == 1;
                    self.composer.apply_completion_result(CompletionResultPayload {
                        draft_rev: pending.draft_rev,
                        replace_start: pending.replace_start,
                        replace_end: pending.replace_end,
                        coord_unit: CoordUnit::Utf16CodeUnit,
                        items,
                    });
                    if single_match && self.tab_auto_apply_draft_rev == Some(pending.draft_rev) {
                        self.tab_auto_apply_draft_rev = None;
                        self.composer.accept_completion();
                    }
                    return None;
                }
                Some(AppCommand::SendEnvelope(Box::new(pending.fallback_envelope)))
            }
            ServiceOutcome::Unavailable(_) => {
                Some(AppCommand::SendEnvelope(Box::new(pending.fallback_envelope)))
            }
        }
    }

    pub(crate) fn restore_pending_prompt_on_error(&mut self, request_id: &str) {
        if let Some(idx) = self.pending_prompts.iter().position(|(id, _, _)| id == request_id)
            && let Some((_, submitted, attached)) = self.pending_prompts.remove(idx)
        {
            self.restore_submitted_prompt(submitted, attached);
        }
    }

    pub(crate) fn clear_pending_prompt(&mut self, request_id: &str) {
        if let Some(idx) = self.pending_prompts.iter().position(|(id, _, _)| id == request_id) {
            self.pending_prompts.remove(idx);
        }
    }

    fn restore_submitted_prompt(&mut self, submitted: String, attached: Vec<PastedImageFile>) {
        if submitted.is_empty() && attached.is_empty() {
            return;
        }
        if self.composer.is_empty() {
            self.composer.restore_draft(submitted, attached);
        } else {
            self.composer.record_history_with_images(&submitted, attached);
        }
    }

    pub fn update_cell_dimensions(&mut self, dims: CellDimensions) {
        self.store.doc.set_cell_dims(dims);
        self.mark_full_dirty();
    }

    pub fn attach_pasted_image(&mut self, file: PastedImageFile) {
        let msg = format!(
            "Attached image ({}x{}, {} bytes)",
            file.dimensions.width_px, file.dimensions.height_px, file.byte_len
        );
        self.composer.attach_image(file);
        self.store.push_notification(NotifyLevel::Info, msg);
        self.mark_full_dirty();
    }

    pub fn apply_loaded_turn_images(&mut self, local_entry_id: &str, images: Vec<EntryImage>) {
        if self.store.doc.apply_loaded_turn_images(local_entry_id, images) {
            self.mark_full_dirty();
        }
    }

    pub fn mark_full_dirty(&mut self) {
        self.full_dirty = true;
        self.shimmer_only_pending = false;
    }

    pub fn invalidate_frame_cache(&mut self) {
        self.has_front_buf = false;
        self.back_buf_synced = false;
        self.mark_full_dirty();
    }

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

    pub fn next_req_id(&mut self, prefix: &str) -> String {
        let n = self.req_seq;
        self.req_seq = self.req_seq.saturating_add(1);
        format!("{prefix}-{n}")
    }

    pub fn build_hello_envelope(&mut self, release: String) -> WireEnvelope {
        let id = self.next_req_id("hello");
        WireEnvelope::control(
            Some(id),
            None,
            Message::Hello(HelloPayload {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                release,
                client_name: "metis".to_string(),
                capabilities: vec![
                    "dialogs".into(),
                    "forms".into(),
                    "actions".into(),
                    "completions".into(),
                    "views".into(),
                    metis_tui_protocol::BINARY_BLOCK_DELTA_CAPABILITY.into(),
                ],
                limits: WireLimits::default(),
            }),
        )
    }

    pub fn focus_target(&self) -> FocusTarget {
        self.modals.active_focus(self.composer.autocomplete.is_some())
    }

    fn render_frame_raw(&mut self, cols: u16, rows: u16) -> RenderedFrame {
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
        render_fullscreen_frame(cols, rows, &mut ctx)
    }

    fn append_cursor_escape(cursor: Option<(u16, u16)>, show_hardware_cursor: bool, ansi: &mut String) {
        if let Some((cx, cy)) = cursor {
            use std::fmt::Write as _;
            let vis = if show_hardware_cursor { "\x1b[?25h" } else { "\x1b[?25l" };
            let _ = write!(ansi, "\x1b[{};{}H{vis}", cy + 1, cx + 1);
        } else {
            ansi.push_str("\x1b[?25l");
        }
    }

    fn can_shimmer_only(&self, cols: u16, rows: u16) -> Option<Rect> {
        let cols_c = cols.max(16);
        let rows_c = rows.max(6);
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

    pub fn render_frame(&mut self, cols: u16, rows: u16) -> RenderedFrame {
        let rendered = self.render_frame_raw(cols, rows);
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
        let mut buf = CellBuffer::new(cols.max(16), rows.max(6));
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
        let (meta, transcript_rows) = render_fullscreen_frame_into(cols, rows, &mut ctx, &mut buf, true);
        self.last_geometry = meta.geometry;
        self.last_scroll_top = meta.scroll_top;
        self.last_total_transcript_rows = meta.total_transcript_rows;
        self.last_transcript_rows = transcript_rows;
        self.last_clickable_cards = meta.clickable_cards;
        self.last_sticky_entry_id = meta.sticky_prompt_entry_id;
        self.last_working_rect = meta.working_rect;
        self.last_shimmer_eligible = meta.shimmer_eligible;
        self.last_transcript_rows_stale = false;
        self.full_dirty = false;
        self.shimmer_only_pending = false;

        let mut ansi = String::new();
        if !meta.kitty_deletions.is_empty() {
            ansi.push_str(&meta.kitty_deletions);
        }
        ansi.push_str(&emitter.emit(prev, &buf));
        Self::append_cursor_escape(meta.geometry.hardware_cursor, self.show_hardware_cursor, &mut ansi);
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
                        self.show_hardware_cursor,
                        &mut self.ansi_buf,
                    );
                }
                std::mem::swap(&mut self.front_buf, &mut self.back_buf);
                self.shimmer_only_pending = false;
                return self.ansi_buf.as_bytes();
            }
        }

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
        let (meta, _) = render_fullscreen_frame_into(cols, rows, &mut ctx, &mut self.back_buf, false);
        self.last_geometry = meta.geometry;
        self.last_scroll_top = meta.scroll_top;
        self.last_total_transcript_rows = meta.total_transcript_rows;
        self.last_clickable_cards = meta.clickable_cards;
        self.last_sticky_entry_id = meta.sticky_prompt_entry_id;
        self.last_working_rect = meta.working_rect;
        self.last_shimmer_eligible = meta.shimmer_eligible;
        self.last_transcript_rows_stale = true;

        self.ansi_buf.clear();
        if !meta.kitty_deletions.is_empty() {
            self.ansi_buf.push_str(&meta.kitty_deletions);
        }
        let full_redraw = !self.has_front_buf;
        emitter.emit_into(&self.front_buf, &self.back_buf, full_redraw, &mut self.ansi_buf);
        Self::append_cursor_escape(meta.geometry.hardware_cursor, self.show_hardware_cursor, &mut self.ansi_buf);

        std::mem::swap(&mut self.front_buf, &mut self.back_buf);
        self.has_front_buf = true;
        self.back_buf_synced = false;
        self.full_dirty = false;
        self.shimmer_only_pending = false;
        self.ansi_buf.as_bytes()
    }

    pub fn handle_host_envelope(&mut self, env: WireEnvelope) -> Vec<AppCommand> {
        self.mark_full_dirty();
        let was_idle = self.next_animation_interval().is_none();
        let seed_history_page = matches!(&env.message, Message::HistoryPage(_));
        let session_replaced = matches!(&env.message, Message::SessionReplaced(_));
        let continue_rehydration = matches!(
            &env.message,
            Message::BodyPartResult(_) | Message::HistoryPage(_) | Message::EntryLink(_)
        ) || matches!(&env.message, Message::Response(r) if !r.ok);
        let body_part_target = match &env.message {
            Message::BodyPartResult(part) if !part.eof => {
                Some((part.entry_id.clone(), part.block_id.clone()))
            }
            _ => None,
        };
        let effects = self.store.reduce_envelope(env);
        if session_replaced {
            self.pending_prompts.clear();
        }
        let mut cmds = Vec::new();
        for effect in effects {
            match effect {
                StoreEffect::OpenBootDecision(payload) => {
                    self.modals.boot = Some(BootDecisionModal::new(payload));
                }
                StoreEffect::OpenRestrictedLogin => {
                    if self.modals.login.is_none() && self.modals.selector.is_none() {
                        cmds.extend(commands::open_login_flow(self, ""));
                    }
                }
                StoreEffect::RequestHistoryOpen { view_kind } => {
                    cmds.extend(self.build_ext_viewport_cmd());
                    cmds.push(self.build_history_open_cmd(view_kind));
                }
                StoreEffect::SyncHostSettings => {
                    cmds.extend(self.build_ext_viewport_cmd());
                    cmds.extend(self.request_ext_render_entries_cmds(true));
                    cmds.extend(commands::request_startup_settings_sync(self));
                }
                StoreEffect::CancelOps(req_ids) => {
                    for target_request_id in req_ids {
                        cmds.push(AppCommand::control(
                            None,
                            Message::OpCancel(OpCancelPayload {
                                target_request_id,
                                reason: Some("viewport_superseded".into()),
                            }),
                        ));
                    }
                }
                StoreEffect::AckDataReset { through_seq } => {
                    if let Some(seq) = through_seq {
                        cmds.push(AppCommand::control(
                            None,
                            Message::Ack(AckPayload {
                                lane: Lane::Data,
                                through_seq: seq,
                            }),
                        ));
                    }
                }
                StoreEffect::ReplenishDataCredit(bytes) => {
                    cmds.push(AppCommand::control(
                        None,
                        Message::Credit(CreditPayload {
                            lane: Lane::Data,
                            bytes,
                        }),
                    ));
                }
                StoreEffect::OpenDecision(payload) => {
                    if payload.kind == DecisionKind::Questionnaire
                        && let Some(mut modal) = panels::try_build_questionnaire(&payload)
                    {
                        if modal.take_bell_flag() {
                            cmds.push(AppCommand::WriteTerminalRaw("\x07".to_string()));
                        }
                        self.modals.open_questionnaire(modal);
                        self.last_anim_tick = Some(Instant::now());
                    } else if payload.kind == DecisionKind::Form
                        && panels::is_pruner_form_decision(&payload)
                    {
                        let form = panels::build_condense_form_from_decision(&payload);
                        let req_id = payload.request_id.clone();
                        self.modals.open_metis_overlay(MetisOverlayEntry {
                            view_id: format!("pruner-{req_id}"),
                            generation: 1,
                            kind: NativeViewKind::Unknown("pruner".into()),
                            panel: ActiveMetisPanel::CondenseForm {
                                form,
                                decision_request_id: Some(req_id),
                            },
                        });
                    } else {
                        self.modals.decisions.push(DecisionModal::new(payload));
                    }
                }
                StoreEffect::CloseDecision(close) => {
                    self.modals.close_decision(&close.request_id);
                }
                StoreEffect::OpenView(payload) => {
                    if payload.kind == NativeViewKind::BgShell || payload.view_id == "bg_shell" {
                        panels::apply_bg_shell_state(&mut self.store.bg_shell, &payload.state);
                    } else {
                        self.modals.open_overlay(payload, &self.theme);
                    }
                }
                StoreEffect::PatchView(patch) => {
                    if patch.view_id == "bg_shell" {
                        panels::apply_bg_shell_state(&mut self.store.bg_shell, &patch.patch);
                    } else if self.modals.overlays.iter().any(|v| v.view_id == patch.view_id) {
                        if patch.view_id == "btw"
                            && (patch.patch.get("busy").and_then(|v| v.as_bool()) == Some(false)
                                || patch.patch.get("rows").is_some()
                                || patch.patch.get("lines").is_some()
                                || patch.patch.get("messages").is_some()
                                || patch.patch.get("thread").is_some()
                                || patch.patch.get("pendingQuestion").is_some())
                        {
                            self.btw_stream_tail.clear();
                            self.btw_stream_row_count = 0;
                        }
                        if patch.view_id == "context_view"
                            && let Some(copy) = patch.patch.get("copyText").and_then(|v| v.as_str())
                            && !copy.is_empty()
                        {
                            cmds.push(AppCommand::CopyToClipboard(copy.to_string()));
                        }
                        self.modals.patch_overlay(patch, &self.theme);
                    } else if patch.patch.get("sessions").is_some() {
                        panels::apply_bg_shell_state(&mut self.store.bg_shell, &patch.patch);
                    }
                }
                StoreEffect::CloseView(close) => {
                    if close.view_id == "bg_shell" {
                        self.store.bg_shell.sessions.clear();
                        self.store.bg_shell.active_session_id = None;
                        self.store.bg_shell.folded = true;
                    } else {
                        if close.view_id == "btw" {
                            self.btw_stream_tail.clear();
                            self.btw_stream_row_count = 0;
                        }
                        self.modals.close_overlay(&close.view_id);
                    }
                }
                StoreEffect::ReadEditorText(req) => {
                    let reply = EditorReadTextReplyPayload {
                        request_id: req.request_id,
                        draft_rev: self.composer.draft_rev(),
                        text: self.composer.expand_text(),
                        cancelled: false,
                    };
                    cmds.push(AppCommand::control(None, Message::EditorReadTextReply(reply)));
                }
                StoreEffect::SetEditorText(set) => {
                    if set.paste {
                        self.composer.insert_paste(&set.text);
                    } else {
                        self.composer.set_text(set.text);
                    }
                }
                StoreEffect::ApplyCompletionResult(res) => {
                    let single_match = res.items.len() == 1;
                    let rev = res.draft_rev;
                    if self.composer.apply_completion_result(res)
                        && single_match
                        && self.tab_auto_apply_draft_rev == Some(rev)
                    {
                        self.tab_auto_apply_draft_rev = None;
                        self.composer.accept_completion();
                    }
                }
                StoreEffect::HandleTurnAck { request_id, ack } => {
                    let matched_entry = match request_id.as_deref() {
                        Some(rid) => self
                            .pending_prompts
                            .iter()
                            .position(|(pending_id, _, _)| pending_id == rid)
                            .and_then(|idx| self.pending_prompts.remove(idx)),
                        None => self.pending_prompts.pop_front(),
                    };
                    if let Some((req_id, submitted, attached)) = matched_entry {
                        match ack.disposition {
                            TurnDisposition::Started | TurnDisposition::Queued | TurnDisposition::Handled => {
                                if ack.disposition == TurnDisposition::Started
                                    || ack.disposition == TurnDisposition::Queued
                                {
                                    let entry_id = format!("local-{req_id}");
                                    let mut entry_images = Vec::with_capacity(attached.len());
                                    let mut to_load = Vec::new();
                                    for img in attached {
                                        let id = self.store.doc.allocate_image_id();
                                        let path_str = img.path.display().to_string();
                                        entry_images.push(EntryImage {
                                            image_id: id,
                                            generation: 1,
                                            mime_type: "image/png".to_string(),
                                            path: Some(path_str),
                                            png_bytes: None,
                                            dims: Some(img.dimensions),
                                            accounted_bytes: 128,
                                        });
                                        to_load.push((id, img.path));
                                    }
                                    if ack.disposition == TurnDisposition::Started {
                                        self.store.doc.push_local_entry_with_images(
                                            entry_id.clone(),
                                            EntryKind::User,
                                            submitted,
                                            entry_images,
                                            false,
                                        );
                                        self.store.doc.jump_to_bottom();
                                    } else {
                                        self.store.doc.queue_pending_user_prompt(
                                            entry_id.clone(),
                                            submitted,
                                            entry_images,
                                        );
                                    }
                                    if !to_load.is_empty() {
                                        cmds.push(AppCommand::LoadTurnImages {
                                            local_entry_id: entry_id,
                                            images: to_load,
                                        });
                                    }
                                }
                            }
                            TurnDisposition::Error | TurnDisposition::Unknown(_) => {
                                self.restore_submitted_prompt(submitted, attached);
                                if let Some(err) = ack.error {
                                    self.store.push_notification(NotifyLevel::Error, err);
                                }
                            }
                        }
                    } else if let Some(err) = ack.error {
                        self.store.push_notification(NotifyLevel::Error, err);
                    }
                }
                StoreEffect::HandleResponse { response } => {
                    cmds.extend(commands::handle_control_response(self, response));
                }
                StoreEffect::HandleTreeChildren(res) => {
                    cmds.extend(commands::handle_tree_children(self, res));
                }
                StoreEffect::BtwStreamUpdate { delta, status, clear } => {
                    self.apply_btw_stream_update(delta, status, clear);
                }
                StoreEffect::RefreshGitChanges => {
                    cmds.push(AppCommand::RefreshGitChanges);
                }
                StoreEffect::SessionCwdChanged(cwd) => {
                    self.cwd_path = PathBuf::from(&cwd);
                    self.cwd_display = cwd;
                    let git = find_git_root_and_branch(&self.cwd_path).map(|(_, branch)| GitChangeSummary {
                        branch,
                        ..GitChangeSummary::default()
                    });
                    self.store.set_cwd(&self.cwd_display, git);
                    cmds.push(AppCommand::SetTitle(self.store.formatted_window_title()));
                    cmds.push(AppCommand::RefreshGitChanges);
                }
                StoreEffect::SetTerminalTitle(title) => {
                    cmds.push(AppCommand::SetTitle(title));
                }
                StoreEffect::BashOutputChunk(chunk) => {
                    if let Some(id) = self.active_bash_entry_id.clone() {
                        self.store.doc.append_bash_chunk(&id, &chunk);
                    }
                }
                StoreEffect::SyncExtRender => {
                    cmds.extend(self.request_ext_render_entries_cmds(true));
                }
                StoreEffect::BootCancelledExit(msg) => {
                    self.modals.boot = None;
                    self.store.boot_resume_loading = false;
                    self.boot_resume_cancelling = true;
                    self.boot_exit_message = Some(msg);
                    self.should_quit = true;
                }
            }
        }
        if let Some((entry_id, block_id)) = body_part_target
            && let Some(byte_offset) = self.store.doc.pending_body_chunk_offset(&entry_id)
            && !self.store.connection.is_disconnected()
            && let Some(snapshot) = self.store.doc.snapshot().cloned()
        {
            let max_bytes = self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES);
            let req_id = self.next_req_id("bpart");
            self.store
                .doc
                .register_body_request(req_id.clone(), entry_id.clone());
            cmds.push(AppCommand::control(
                Some(req_id),
                Message::BodyPart(BodyPartRequestPayload {
                    snapshot,
                    entry_id,
                    block_id,
                    byte_offset,
                    max_bytes,
                }),
            ));
        }
        if seed_history_page && self.history_seeded_for_epoch != self.store.session_epoch {
            let prompts = self.store.doc.user_prompt_texts();
            if !prompts.is_empty() {
                self.composer.seed_history_from_messages(&prompts, false);
                self.history_seeded_for_epoch = self.store.session_epoch;
            }
        }
        if continue_rehydration {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            cmds.extend(self.maybe_rehydrate_visible_cmds(view_h));
        }
        let now_active = self.next_animation_interval().is_some();
        if was_idle && now_active {
            self.last_anim_tick = Some(Instant::now());
        } else if !now_active {
            self.last_anim_tick = None;
        }
        cmds
    }

    pub fn handle_host_disconnected(&mut self, reason: String, diagnostics: String) {
        self.mark_full_dirty();
        self.store.boot_resume_loading = false;
        if self.boot_resume_cancelling {
            self.boot_exit_message
                .get_or_insert_with(|| "No session selected".to_string());
            self.should_quit = true;
            return;
        }
        self.pending_prompts.clear();
        self.pending_ops.clear();
        self.active_bash_entry_id = None;
        self.btw_stream_tail.clear();
        self.btw_stream_row_count = 0;
        self.modals.clear_on_disconnect();
        self.store.mark_disconnected(reason, diagnostics);
    }

    fn push_btw_stream_rows(
        btw_rows: &mut Vec<StyledRow>,
        text: &str,
        style: metis_tui_render::Style,
    ) -> usize {
        let mut count = 0usize;
        for line in text.split('\n') {
            btw_rows.push(StyledRow::from_parts(
                vec![(
                    metis_tui_render::StyledSpan::new(line, style),
                    metis_tui_render::CopySpanKind::Literal(line.to_string()),
                )],
                metis_tui_render::RowBreakKind::HardNewline,
            ));
            count += 1;
        }
        count
    }

    fn apply_btw_stream_update(&mut self, delta: Option<String>, status: Option<String>, clear: bool) {
        if clear {
            self.btw_stream_tail.clear();
            self.btw_stream_row_count = 0;
            return;
        }
        let Some(overlay) = self
            .modals
            .overlays
            .iter_mut()
            .rev()
            .find(|ov| matches!(ov.panel, ActiveMetisPanel::Btw(_)))
        else {
            return;
        };
        let ActiveMetisPanel::Btw(btw) = &mut overlay.panel else {
            return;
        };
        if let Some(st) = status {
            btw.status = st;
        }
        if let Some(chunk) = delta {
            let style = self.theme.fg(metis_tui_render::ThemeToken::Text);
            if self.btw_stream_row_count == 0
                && btw.rows.last().is_some_and(|r| r.plain_text() == "…")
            {
                btw.rows.pop();
            }
            if self.btw_stream_row_count > 0
                && btw.rows.last().is_some_and(|r| r.plain_text() == self.btw_stream_tail)
            {
                btw.rows.pop();
                self.btw_stream_row_count -= 1;
                self.btw_stream_tail.push_str(&chunk);
                self.btw_stream_row_count += Self::push_btw_stream_rows(&mut btw.rows, &self.btw_stream_tail, style);
            } else {
                if self.btw_stream_row_count > 0 {
                    let keep = btw.rows.len().saturating_sub(self.btw_stream_row_count);
                    btw.rows.truncate(keep);
                    self.btw_stream_row_count = 0;
                }
                self.btw_stream_tail.clear();
                self.btw_stream_tail.push_str(&chunk);
                self.btw_stream_row_count = Self::push_btw_stream_rows(&mut btw.rows, &self.btw_stream_tail, style);
            }
            if let Some(pos) = self.btw_stream_tail.rfind('\n') {
                self.btw_stream_tail.drain(..=pos);
            }
        }
    }

    fn content_width_for_cols(&self, cols: u16) -> u16 {
        let cfg = &self.layout_cfg;
        let margin = if cfg.margin_x > 0
            && cols >= cfg.min_margin_width.max(cfg.margin_x.saturating_mul(2).saturating_add(20))
        {
            cfg.margin_x
        } else {
            0
        };
        let avail_w = cols.saturating_sub(margin.saturating_mul(2)).max(16);
        cfg.max_content_width
            .map_or(avail_w, |max_w| avail_w.min(max_w.max(20)))
    }

    pub fn handle_resize_to(&mut self, cols: u16, rows: u16) -> Vec<AppCommand> {
        self.mark_full_dirty();
        self.selection.clear();
        if cols > 0 && rows > 0 {
            self.last_geometry.screen.width = cols;
            self.last_geometry.screen.height = rows;
            self.last_geometry.transcript.width = self.content_width_for_cols(cols);
        }
        let mut cmds: Vec<AppCommand> = self
            .store
            .doc
            .bump_viewport_generation()
            .into_iter()
            .map(|target_request_id| {
                AppCommand::control(
                    None,
                    Message::OpCancel(OpCancelPayload {
                        target_request_id,
                        reason: Some("resize".into()),
                    }),
                )
            })
            .collect();
        cmds.extend(self.build_ext_viewport_cmd());
        cmds.extend(self.request_ext_render_entries_cmds(false));
        cmds
    }

    fn effective_ext_render_width(&self) -> u16 {
        let w = if self.last_geometry.transcript.width >= 20 {
            self.last_geometry.transcript.width
        } else if self.last_geometry.screen.width >= 20 {
            self.content_width_for_cols(self.last_geometry.screen.width)
        } else {
            120
        };
        w.max(20)
    }

    pub(crate) fn build_ext_viewport_cmd(&mut self) -> Vec<AppCommand> {
        if !self.store.connection.is_ready() {
            return Vec::new();
        }
        let width = self.effective_ext_render_width();
        let widget_width = width;
        let height = self.last_geometry.screen.height.max(8);
        let req_id = self.next_req_id("extvp");
        vec![AppCommand::control(
            Some(req_id),
            Message::Action(metis_tui_protocol::ActionPayload {
                target: "ext_render".into(),
                generation: 0,
                kind: "set_viewport".into(),
                payload: serde_json::json!({
                    "width": width,
                    "widgetWidth": widget_width,
                    "height": height,
                    "toolsExpanded": self.store.tools_expanded,
                }),
            }),
        )]
    }

    pub(crate) fn request_ext_render_entries_cmds(&mut self, include_unrendered: bool) -> Vec<AppCommand> {
        if !self.store.connection.is_ready() {
            return Vec::new();
        }
        let ids = self.store.doc.custom_renderable_entry_ids(include_unrendered);
        if ids.is_empty() {
            return Vec::new();
        }
        let width = self.effective_ext_render_width();
        let items: Vec<serde_json::Value> = ids
            .into_iter()
            .take(64)
            .map(|id| serde_json::json!({ "id": id, "entryId": id }))
            .collect();
        let req_id = self.next_req_id("extren");
        self.pending_ops
            .insert(req_id.clone(), commands::PendingControlOp::ExtRender);
        vec![AppCommand::control(
            Some(req_id),
            Message::Action(metis_tui_protocol::ActionPayload {
                target: "ext_render".into(),
                generation: 0,
                kind: "render_entries".into(),
                payload: serde_json::json!({
                    "width": width,
                    "expanded": self.store.tools_expanded,
                    "items": items,
                }),
            }),
        )]
    }

    pub fn handle_paste(&mut self, text: &str) -> Vec<AppCommand> {
        self.mark_full_dirty();
        match self.focus_target() {
            FocusTarget::LoginModal => {
                if let Some(login) = &mut self.modals.login {
                    login.push_str(text);
                }
                Vec::new()
            }
            FocusTarget::DecisionModal => {
                if let Some(q) = &mut self.modals.questionnaire
                    && !q.collapsed
                {
                    let req_id = q.request_id.clone();
                    let outcome = q.handle_paste(text);
                    return panels::apply_questionnaire_outcome(self, req_id, outcome);
                }
                if let Some(modal) = self.modals.active_decision_mut() {
                    modal.push_str(text);
                }
                Vec::new()
            }
            FocusTarget::SelectorModal => {
                if let Some(sel) = &mut self.modals.selector {
                    match sel {
                        ActiveSelector::Model(m) => {
                            let _ = m.handle_paste(text);
                        }
                        ActiveSelector::ScopedModels(s) => {
                            let _ = s.handle_paste(text);
                        }
                        ActiveSelector::Tree(t) => {
                            let _ = t.handle_paste(text);
                        }
                        ActiveSelector::Resume(r) => {
                            let _ = r.handle_paste(text);
                        }
                        ActiveSelector::Settings(s) => {
                            let _ = s.handle_paste(text);
                        }
                        ActiveSelector::AuthLogin(a) => {
                            let _ = a.handle_paste(text);
                        }
                        ActiveSelector::Hotkeys(h) => {
                            let _ = h.handle_paste(text);
                        }
                        _ => {}
                    }
                }
                Vec::new()
            }
            FocusTarget::SearchOverlay => {
                commands::handle_search_paste(self, text);
                Vec::new()
            }
            FocusTarget::OverlayView => panels::handle_metis_overlay_paste(self, text),
            FocusTarget::BootModal => {
                if let Some(boot) = &mut self.modals.boot
                    && let Some(resume) = &mut boot.resume
                {
                    let _ = resume.handle_paste(text);
                }
                Vec::new()
            }
            FocusTarget::Autocomplete | FocusTarget::Composer => {
                self.composer.insert_paste(text);
                Vec::new()
            }
        }
    }

    pub fn handle_key_sequence(&mut self, seq: &str, ctx: KeyContext, now: Instant) -> Vec<AppCommand> {
        if seq.is_empty() || is_key_release(seq) {
            return Vec::new();
        }
        self.mark_full_dirty();

        if self.modals.boot.is_some() {
            return self.handle_boot_modal_key(seq, ctx);
        }
        if self.store.boot_resume_loading
            && (matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx))
        {
            self.store.boot_resume_loading = false;
            self.boot_resume_cancelling = true;
            self.boot_exit_message = Some("No session selected".to_string());
            self.should_quit = true;
            return vec![AppCommand::Quit { exit_dump: false }];
        }
        if self.modals.login.is_some() {
            return self.handle_login_modal_key(seq, ctx);
        }
        if self.modals.questionnaire.is_some()
            && let Some(wk) = tty_seq_to_widget_key(seq, ctx)
        {
            let collapsed = self.modals.questionnaire.as_ref().is_some_and(|q| q.collapsed);
            let is_esc = wk.code == metis_tui_widgets::KeyCode::Esc && wk.modifiers.is_empty();
            if !collapsed || wk.is_ctrl(']') || is_esc {
                let (req_id, outcome) = {
                    let q = self.modals.questionnaire.as_mut().unwrap();
                    (q.request_id.clone(), q.handle_key(wk))
                };
                return panels::apply_questionnaire_outcome(self, req_id, outcome);
            }
        }
        if !self.modals.decisions.is_empty() {
            return self.handle_decision_modal_key(seq, ctx);
        }
        if self.modals.selector.is_some() {
            return commands::handle_selector_key_seq(self, seq, ctx);
        }
        if self.modals.has_visible_overlay() {
            return tty_seq_to_widget_key(seq, ctx)
                .map_or_else(Vec::new, |wk| panels::handle_metis_overlay_key(self, wk));
        }

        if self.matches_action("tui.input.copy", seq, ctx)
            && (self.selection.has_selection() || self.composer.has_selection())
            && self.appearance.selection_copy_enabled
            && self.appearance.selection_copy_ctrl_c
        {
            let copied = if self.composer.has_selection() {
                let text = self.composer.selected_text();
                self.composer.clear_selection();
                text
            } else {
                let text = self.extract_transcript_selection();
                self.selection.clear();
                text
            };
            if let Some(text) = copied {
                let chars = text.chars().count();
                self.store
                    .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
                return vec![AppCommand::CopyToClipboard(text)];
            }
            return Vec::new();
        }

        if self.modals.search.is_some() {
            if self.matches_action("tui.altScreen.search", seq, ctx)
                || self.matches_action("tui.altScreen.searchClose", seq, ctx)
                || matches_key(seq, "ctrl+f", ctx)
            {
                self.modals.search = None;
                return Vec::new();
            }
            if self.matches_action("tui.altScreen.searchPrevious", seq, ctx) {
                commands::handle_search_key(self, metis_tui_widgets::KeyEvent::named(metis_tui_widgets::KeyCode::BackTab));
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
                return self.maybe_rehydrate_visible_cmds(view_h);
            }
            if self.matches_action("tui.altScreen.searchNext", seq, ctx) {
                commands::handle_search_key(self, metis_tui_widgets::KeyEvent::named(metis_tui_widgets::KeyCode::Enter));
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
                return self.maybe_rehydrate_visible_cmds(view_h);
            }
            if let Some(wk) = tty_seq_to_widget_key(seq, ctx) {
                commands::handle_search_key(self, wk);
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
                return self.maybe_rehydrate_visible_cmds(view_h);
            }
            return Vec::new();
        }

        if let Some(forward) = self.pending_char_jump.take() {
            if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
                return Vec::new();
            }
            if let Some(ch) = extract_plain_char(seq) {
                if forward {
                    self.composer.jump_char_forward(ch);
                } else {
                    self.composer.jump_char_backward(ch);
                }
                return Vec::new();
            }
        }

        if !self.extension_shortcuts.is_empty() {
            for (ext_key, _) in &self.extension_shortcuts {
                if matches_key(seq, ext_key, ctx) {
                    return vec![AppCommand::control(
                        None,
                        Message::ShortcutInvoke(ShortcutInvokePayload {
                            key: ext_key.clone(),
                            session_epoch: self.store.session_epoch,
                        }),
                    )];
                }
            }
        }

        if self.composer.autocomplete.is_some() {
            let page_size = self.layout_cfg.autocomplete_max_visible.clamp(3, 20);
            if self.matches_action("tui.select.up", seq, ctx) {
                if let Some(m) = &mut self.composer.autocomplete {
                    m.move_up();
                }
                return Vec::new();
            }
            if self.matches_action("tui.select.down", seq, ctx) {
                if let Some(m) = &mut self.composer.autocomplete {
                    m.move_down();
                }
                return Vec::new();
            }
            if self.matches_action("tui.select.pageUp", seq, ctx) {
                if let Some(m) = &mut self.composer.autocomplete {
                    m.page_up(page_size);
                }
                return Vec::new();
            }
            if self.matches_action("tui.select.pageDown", seq, ctx) {
                if let Some(m) = &mut self.composer.autocomplete {
                    m.page_down(page_size);
                }
                return Vec::new();
            }
            if self.matches_action("tui.select.cancel", seq, ctx) {
                self.composer.autocomplete = None;
                return Vec::new();
            }
            if self.matches_action("tui.input.tab", seq, ctx) {
                let was_slash_name = self
                    .composer
                    .autocomplete
                    .as_ref()
                    .is_some_and(|m| m.is_slash_command);
                self.composer.accept_completion();
                if was_slash_name {
                    return self.maybe_completion_query_cmd();
                }
                return Vec::new();
            }
            if self.matches_action("tui.select.confirm", seq, ctx)
                || self.matches_action("app.message.followUp", seq, ctx)
            {
                let is_follow_up = self.matches_action("app.message.followUp", seq, ctx);
                let submits_command = self
                    .composer
                    .autocomplete
                    .as_ref()
                    .is_some_and(|m| {
                        m.is_slash_command
                            && m.selected_item()
                                .is_some_and(|item| item.kind.as_deref() == Some("command"))
                    });
                self.composer.accept_completion();
                if !submits_command {
                    return Vec::new();
                }
                let text = self.composer.expand_text();
                return self.submit_composer_text(text, is_follow_up && self.store.active_run_id.is_some());
            }
        }

        if self.matches_action("app.clear", seq, ctx) {
            self.last_esc_at = None;
            return self.handle_ctrl_c(now);
        }
        self.last_ctrl_c_at = None;

        if self.matches_action("app.exit", seq, ctx) {
            self.last_esc_at = None;
            if self.composer.is_empty() {
                self.should_quit = true;
                return vec![AppCommand::Quit {
                    exit_dump: self.exit_dump,
                }];
            }
            return self.handle_composer_key(seq, ctx);
        }

        if self.matches_action("app.interrupt", seq, ctx) {
            if self.selection.has_selection() || self.composer.has_selection() {
                self.selection.clear();
                self.composer.clear_selection();
                self.last_esc_at = None;
                return Vec::new();
            }
            if self.composer.autocomplete.take().is_some() {
                self.last_esc_at = None;
                return Vec::new();
            }
            if self.store.retrying_active {
                self.last_esc_at = None;
                return vec![AppCommand::control(
                    None,
                    Message::TurnAbortRetry(SessionOpPayload {
                        params: serde_json::json!({}),
                    }),
                )];
            }
            if self.store.compacting_active
                || self.store.condense_progress.active
                || (self.store.working_indicator.snapshot.active
                    && self.store.working_indicator.snapshot.phase == ActivityPhase::Compacting)
            {
                self.last_esc_at = None;
                return vec![AppCommand::control(
                    None,
                    Message::TurnAbortCompaction(SessionOpPayload {
                        params: serde_json::json!({}),
                    }),
                )];
            }
            if let Some(run_id) = self.store.active_run_id.clone() {
                self.last_esc_at = None;
                self.store.stopping_run = true;
                let mut cmds = vec![AppCommand::control(
                    Some(self.next_req_id("abort")),
                    Message::TurnAbort(TurnAbortPayload {
                        target_run_id: Some(run_id),
                    }),
                )];
                if !self.store.pending_steering.is_empty()
                    || !self.store.pending_follow_up.is_empty()
                    || !self.pending_prompts.is_empty()
                {
                    let req_id = self.next_req_id("clearq");
                    self.pending_ops.insert(req_id.clone(), PendingControlOp::ClearQueue);
                    cmds.push(AppCommand::control(
                        Some(req_id),
                        Message::TurnClearQueue(SessionOpPayload {
                            params: serde_json::json!({}),
                        }),
                    ));
                }
                return cmds;
            }
            if self.active_bash_entry_id.is_some() {
                self.last_esc_at = None;
                let id = self.next_req_id("abortbash");
                return vec![AppCommand::control(
                    Some(id),
                    Message::AbortBash(SessionOpPayload {
                        params: serde_json::json!({}),
                    }),
                )];
            }
            if self.composer.text().trim_start().starts_with('!') {
                self.last_esc_at = None;
                self.composer.clear();
                return Vec::new();
            }
            if self.composer.text().trim().is_empty() && self.composer.attached_images().is_empty() {
                if self
                    .last_esc_at
                    .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_ESC_WINDOW)
                {
                    self.last_esc_at = None;
                    return match self.double_escape_action.as_str() {
                        "none" => Vec::new(),
                        "fork" => commands::dispatch_composer_command(self, "/fork").unwrap_or_default(),
                        _ => commands::open_tree_selector(self),
                    };
                }
                self.last_esc_at = Some(now);
            } else {
                self.last_esc_at = None;
            }
            return Vec::new();
        }
        self.last_esc_at = None;

        if self.matches_action("tui.editor.historyPrevious", seq, ctx) {
            self.composer.history_prev();
            return Vec::new();
        }
        if self.matches_action("tui.editor.historyNext", seq, ctx) {
            self.composer.history_next();
            return Vec::new();
        }

        if self.matches_action("app.model.select", seq, ctx) {
            return commands::open_model_selector(self);
        }
        if self.matches_action("app.model.cycleBackward", seq, ctx) {
            return commands::cycle_model(self, CycleDirection::Backward);
        }
        if self.matches_action("app.model.cycleForward", seq, ctx) {
            return commands::cycle_model(self, CycleDirection::Forward);
        }
        if self.matches_action("app.message.dequeue", seq, ctx) {
            if !self.store.pending_steering.is_empty() || !self.store.pending_follow_up.is_empty() {
                let req_id = self.next_req_id("clearq");
                self.pending_ops.insert(req_id.clone(), PendingControlOp::ClearQueue);
                return vec![AppCommand::control(
                    Some(req_id),
                    Message::TurnClearQueue(SessionOpPayload {
                        params: serde_json::json!({}),
                    }),
                )];
            }
            if matches_key(seq, "alt+up", ctx) || self.store.bg_shell.sessions.is_empty() {
                self.store
                    .push_notification(NotifyLevel::Info, "No queued messages to restore");
                return Vec::new();
            }
        }
        if self.matches_action("app.thinking.cycle", seq, ctx) {
            return commands::cycle_thinking_level(self);
        }
        if self.matches_action("app.message.copy", seq, ctx) {
            return commands::copy_selection_or_latest_assistant(self);
        }
        if self.matches_action("app.session.new", seq, ctx) {
            return commands::dispatch_composer_command(self, "/new").unwrap_or_default();
        }
        if self.matches_action("app.session.tree", seq, ctx) {
            return commands::open_tree_selector(self);
        }
        if self.matches_action("app.session.fork", seq, ctx) {
            return commands::dispatch_composer_command(self, "/fork").unwrap_or_default();
        }
        if self.matches_action("app.session.resume", seq, ctx) {
            return commands::dispatch_composer_command(self, "/resume").unwrap_or_default();
        }
        if self.matches_action("tui.altScreen.search", seq, ctx) {
            commands::open_search_overlay(self);
            return Vec::new();
        }
        if self.matches_action("tui.altScreen.previousPrompt", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.jump_to_prompt(-1, view_h);
            return self.sync_viewport_history_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.nextPrompt", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.jump_to_prompt(1, view_h);
            return self.sync_viewport_history_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.top", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.jump_to_ratio(0.0, view_h);
            return self.sync_viewport_history_cmds(view_h);
        }
        if self.matches_action("app.tools.expand", seq, ctx) {
            let expanded = self.store.toggle_tools_expanded();
            self.store.push_notification(
                NotifyLevel::Info,
                if expanded { "Tool output: expanded" } else { "Tool output: collapsed" },
            );
            let mut cmds = self.request_ext_render_entries_cmds(false);
            if expanded {
                cmds.extend(self.maybe_expand_truncated_tools_cmds());
            }
            return cmds;
        }
        if self.matches_action("app.thinking.toggle", seq, ctx) {
            let expanded = self.store.toggle_thinking_visible();
            self.store.push_notification(
                NotifyLevel::Info,
                if expanded { "Thinking blocks: visible" } else { "Thinking blocks: hidden" },
            );
            let mut cmds = Vec::new();
            if self.store.connection.is_ready() {
                let req_id = self.next_req_id("setthink");
                cmds.push(AppCommand::control(
                    Some(req_id),
                    Message::SettingsUpdate(metis_tui_protocol::SettingsUpdatePayload {
                        patch: serde_json::json!({ "hideThinkingBlock": !expanded }),
                    }),
                ));
            }
            return cmds;
        }
        if self.matches_action("app.clipboard.pasteImage", seq, ctx) {
            return vec![AppCommand::PasteFromClipboard];
        }
        if self.matches_action("app.editor.external", seq, ctx) {
            return vec![AppCommand::OpenExternalEditor];
        }
        if self.matches_action("app.suspend", seq, ctx) {
            return vec![AppCommand::Suspend];
        }
        if !self.store.bg_shell.sessions.is_empty() {
            let act = if matches_key(seq, &self.appearance.bg_shell_toggle_shortcut, ctx) {
                self.store.bg_shell.trigger_toggle()
            } else if matches_key(seq, &self.appearance.bg_shell_prev_shortcut, ctx) {
                self.store.bg_shell.trigger_step(-1)
            } else if matches_key(seq, &self.appearance.bg_shell_next_shortcut, ctx) {
                self.store.bg_shell.trigger_step(1)
            } else if matches_key(seq, &self.appearance.bg_shell_close_shortcut, ctx) {
                self.store.bg_shell.trigger_close()
            } else {
                None
            };
            if let Some(act) = act {
                return panels::handle_bg_shell_action(self, act);
            }
        }
        if self.extension_shortcuts.is_empty() {
            for ext_key in ["ctrl+shift+s", "ctrl+shift+w", "ctrl+shift+g", "ctrl+shift+b"] {
                if matches_key(seq, ext_key, ctx) {
                    return vec![AppCommand::control(
                        None,
                        Message::ShortcutInvoke(ShortcutInvokePayload {
                            key: ext_key.to_string(),
                            session_epoch: self.store.session_epoch,
                        }),
                    )];
                }
            }
        }
        if self.matches_action("tui.altScreen.pageUp", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            let step = view_h.saturating_sub(4).max(1);
            self.selection.reveal_scrollbar(now);
            self.store.doc.scroll_by(-(step as i32), view_h);
            return self.sync_viewport_history_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.pageDown", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            let step = view_h.saturating_sub(4).max(1);
            self.selection.reveal_scrollbar(now);
            self.store.doc.scroll_by(step as i32, view_h);
            return self.maybe_rehydrate_visible_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.halfPageUp", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            let step = (view_h / 2).max(1);
            self.store.doc.scroll_by(-(step as i32), view_h);
            return self.sync_viewport_history_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.halfPageDown", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            let step = (view_h / 2).max(1);
            self.store.doc.scroll_by(step as i32, view_h);
            return self.maybe_rehydrate_visible_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.lineUp", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.scroll_by(-1, view_h);
            return self.sync_viewport_history_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.lineDown", seq, ctx) {
            let view_h = usize::from(self.last_geometry.transcript.height.max(6));
            self.store.doc.scroll_by(1, view_h);
            return self.maybe_rehydrate_visible_cmds(view_h);
        }
        if self.matches_action("tui.altScreen.bottom", seq, ctx) {
            self.selection.clear();
            self.store.doc.jump_to_bottom();
            let step = usize::from(self.last_geometry.transcript.height.max(6));
            return self.maybe_rehydrate_visible_cmds(step);
        }

        self.handle_composer_key(seq, ctx)
    }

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

    pub fn handle_mouse(
        &mut self,
        event: MouseEvent,
        wheel: &mut WheelScrollAccelerator,
        now: Instant,
    ) -> Vec<AppCommand> {
        self.mark_full_dirty();
        if self.modals.boot.as_ref().is_some_and(|b| b.resume.is_some()) {
            let w_ev = self.translate_widget_mouse(event);
            let outcome = self
                .modals
                .boot
                .as_mut()
                .and_then(|b| b.resume.as_mut())
                .map(|r| r.handle_mouse(w_ev));
            if let Some(metis_tui_widgets::SelectorOutcome::Action(
                metis_tui_widgets::ResumeSelectorAction::Resume { session_id },
            )) = outcome
                && let Some(modal) = self.modals.boot.take()
            {
                return vec![boot_resume_confirm_cmd(modal, session_id)];
            }
            return Vec::new();
        }
        if let Some(boot) = &mut self.modals.boot {
            if event.action == MouseAction::WheelUp {
                boot.move_up();
            } else if event.action == MouseAction::WheelDown {
                boot.move_down();
            }
            return Vec::new();
        }
        if self.modals.login.is_some() {
            return Vec::new();
        }
        if let Some(q) = &self.modals.questionnaire {
            let collapsed_bar_y = self.last_geometry.dock.y.saturating_sub(1);
            if !q.collapsed || event.y == collapsed_bar_y {
                let w_ev = self.translate_widget_mouse(event);
                let (req_id, outcome) = {
                    let q_mut = self.modals.questionnaire.as_mut().unwrap();
                    (q_mut.request_id.clone(), q_mut.handle_mouse(w_ev))
                };
                return panels::apply_questionnaire_outcome(self, req_id, outcome);
            }
        }
        if let Some(decision) = self.modals.active_decision_mut() {
            if event.action == MouseAction::WheelUp {
                decision.move_up();
                return Vec::new();
            }
            if event.action == MouseAction::WheelDown {
                decision.move_down();
                return Vec::new();
            }
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = Some((event.x, event.y));
                return Vec::new();
            }
            if event.action == MouseAction::Release
                && self.last_left_press.take() == Some((event.x, event.y))
            {
                let rect = decision.last_modal_rect;
                if rect.contains(event.x, event.y) {
                    if decision.is_form_like() {
                        if event.y >= decision.last_list_y
                            && event.y < decision.last_list_y.saturating_add(decision.last_list_h)
                        {
                            let idx = usize::from(event.y - decision.last_list_y);
                            if idx < decision.payload.fields.len() {
                                decision.active_field = idx;
                            }
                        }
                    } else if matches!(decision.payload.kind, DecisionKind::Select) {
                        if event.y >= decision.last_list_y
                            && event.y < decision.last_list_y.saturating_add(decision.last_list_h)
                        {
                            let idx = decision.select_scroll + usize::from(event.y - decision.last_list_y);
                            if idx < decision.payload.options.len() {
                                decision.selected_option = idx;
                                if let Ok(reply) = decision.submit() {
                                    self.modals.decisions.pop();
                                    return vec![AppCommand::control(None, Message::DecisionReply(reply))];
                                }
                            }
                        }
                    } else if matches!(decision.payload.kind, DecisionKind::Confirm | DecisionKind::Permission)
                        && event.y == decision.last_confirm_y
                    {
                        let rel_x = event.x.saturating_sub(rect.x);
                        if (4..=11).contains(&rel_x) {
                            decision.confirm_yes = false;
                            if let Ok(reply) = decision.submit() {
                                self.modals.decisions.pop();
                                return vec![AppCommand::control(None, Message::DecisionReply(reply))];
                            }
                        } else if (15..=23).contains(&rel_x) {
                            decision.confirm_yes = true;
                            if let Ok(reply) = decision.submit() {
                                self.modals.decisions.pop();
                                return vec![AppCommand::control(None, Message::DecisionReply(reply))];
                            }
                        }
                    }
                }
            }
            return Vec::new();
        }
        if self.modals.selector.is_some() {
            let w_ev = self.translate_widget_mouse(event);
            return commands::handle_selector_mouse(self, w_ev);
        }
        if self.modals.has_visible_overlay() {
            let w_ev = self.translate_widget_mouse(event);
            return panels::handle_metis_overlay_mouse(self, w_ev);
        }

        let ac_rect = self.last_geometry.autocomplete;
        if let Some(item_rows) = self
            .composer
            .autocomplete
            .as_ref()
            .filter(|_| !ac_rect.is_empty() && ac_rect.contains(event.x, event.y))
            .map(|m| m.visible_item_rows(self.layout_cfg.autocomplete_max_visible, usize::from(ac_rect.height)))
        {
            match event.action {
                MouseAction::WheelUp => {
                    if let Some(m) = &mut self.composer.autocomplete {
                        m.scroll_by(-1);
                    }
                    return Vec::new();
                }
                MouseAction::WheelDown => {
                    if let Some(m) = &mut self.composer.autocomplete {
                        m.scroll_by(1);
                    }
                    return Vec::new();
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
                    return Vec::new();
                }
                MouseAction::Release => {
                    if self.last_left_press.take() == Some((event.x, event.y)) {
                        let local_row = usize::from(event.y - ac_rect.y);
                        let clicked = self.composer.autocomplete.as_mut().and_then(|m| {
                            let (start, end) = m.visible_range(item_rows);
                            let item_idx = start + local_row;
                            if item_idx < end {
                                m.selected = item_idx;
                                Some(m.is_slash_command)
                            } else {
                                None
                            }
                        });
                        if let Some(was_slash_name) = clicked {
                            self.composer.accept_completion();
                            if was_slash_name {
                                return self.maybe_completion_query_cmd();
                            }
                        }
                    }
                    return Vec::new();
                }
                _ => return Vec::new(),
            }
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
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
                return self.sync_viewport_history_cmds(view_h);
            }
        }

        let jump_pill = self.last_geometry.jump_to_latest;
        if !jump_pill.is_empty() && jump_pill.contains(event.x, event.y) {
            if event.action == MouseAction::Press && event.button == MouseButton::Left {
                self.last_left_press = None;
                self.selection.clear();
                self.store.doc.jump_to_bottom();
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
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
                let view_h = usize::from(self.last_geometry.transcript.height.max(6));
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
                    cmds.push(panels::build_action_cmd(
                        self,
                        "goal",
                        0,
                        "open",
                        serde_json::json!({}),
                    ));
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
            if hovering_sb {
                self.selection.scrollbar_hovered = true;
                self.selection.reveal_scrollbar(now);
            } else if self.selection.scrollbar_hovered {
                self.selection.scrollbar_hovered = false;
                self.selection.reveal_scrollbar(now);
            }
            return Vec::new();
        }

        let now_ms = now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0;
        if let Some(delta) = wheel.signed_delta(&event, now_ms) {
            if transcript.contains(event.x, event.y) {
                let local_row = usize::from(event.y - transcript.y);
                if let Some(card) = self
                    .last_clickable_cards
                    .iter()
                    .find(|c| {
                        c.custom_type == "thinking"
                            && local_row >= c.start_row_in_viewport
                            && local_row < c.end_row_in_viewport
                    })
                    .cloned()
                    && self.store.doc.scroll_thinking_peek(&card.entry_id, card.run_index, delta)
                {
                    return Vec::new();
                }
            }
            self.selection.reveal_scrollbar(now);
            let scaled = if self.wheel_scroll_lines != 3 {
                let sign = delta.signum();
                let mag = (delta.abs() * self.wheel_scroll_lines + 1) / 3;
                sign * mag.max(1)
            } else {
                delta
            };
            self.store.doc.scroll_by(scaled, view_h);
            return if scaled < 0 {
                self.sync_viewport_history_cmds(view_h)
            } else {
                self.maybe_rehydrate_visible_cmds(view_h)
            };
        }

        match event.action {
            MouseAction::Press if event.button == MouseButton::Right => {
                if !cfg!(windows) && transcript.contains(event.x, event.y) {
                    let local_row = usize::from(event.y - transcript.y);
                    if let Some(card) = self
                        .last_clickable_cards
                        .iter()
                        .find(|c| {
                            c.custom_type == "thinking"
                                && local_row >= c.start_row_in_viewport
                                && local_row < c.end_row_in_viewport
                        })
                        .cloned()
                    {
                        self.selection.clear();
                        self.last_right_press = None;
                        self.store.doc.click_thinking_entry(&card.entry_id, card.run_index, true);
                        return Vec::new();
                    }
                }
                self.last_right_press = Some((event.x, event.y));
            }
            MouseAction::Press if event.button == MouseButton::Left => {
                self.last_left_press = Some((event.x, event.y));
                let comp_box = self.last_geometry.composer_box;
                let comp_inner = self.last_geometry.composer_inner;
                let in_composer_rows = event.y >= comp_inner.y && event.y < comp_inner.bottom();
                if !self.store.connection.is_disconnected()
                    && comp_box.contains(event.x, event.y)
                    && !comp_inner.is_empty()
                    && in_composer_rows
                {
                    self.selection.clear();
                    let inner_w = usize::from(comp_inner.width.max(1));
                    let inner_h = usize::from(comp_inner.height.max(1));
                    let scroll_y = self.composer.visual_scroll_y(inner_w, inner_h);
                    let local_y = usize::from(
                        event.y.clamp(comp_inner.y, comp_inner.bottom().saturating_sub(1)) - comp_inner.y,
                    );
                    let local_x = usize::from(event.x.clamp(comp_inner.x, comp_inner.right()) - comp_inner.x);
                    let byte_off = self.composer.byte_offset_at_visual(inner_w, scroll_y + local_y, local_x);
                    let had_autocomplete = self.composer.autocomplete.is_some();
                    match self.selection.next_composer_click_count(event.x, event.y, now) {
                        2 => {
                            let range = self.composer.word_range_at_byte(byte_off);
                            self.composer.set_selection(range.start, range.end);
                            if self.appearance.selection_copy_enabled
                                && self.copy_on_select
                                && let Some(text) = self.composer.selected_text()
                            {
                                let chars = text.chars().count();
                                self.store
                                    .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
                                return vec![AppCommand::CopyToClipboard(text)];
                            }
                        }
                        3 => {
                            let range = self.composer.line_range_at_byte(byte_off);
                            self.composer.set_selection(range.start, range.end);
                            if self.appearance.selection_copy_enabled
                                && self.copy_on_select
                                && let Some(text) = self.composer.selected_text()
                            {
                                let chars = text.chars().count();
                                self.store
                                    .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
                                return vec![AppCommand::CopyToClipboard(text)];
                            }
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
                    let max_thumb_top = track_h.saturating_sub(thumb_h).max(1);
                    if click_y >= thumb_top && click_y < thumb_top + thumb_h {
                        self.selection.scrollbar_grab_offset = Some(click_y - thumb_top);
                        return Vec::new();
                    }
                    let grab = thumb_h / 2;
                    self.selection.scrollbar_grab_offset = Some(grab);
                    let target_top = click_y.saturating_sub(grab).min(max_thumb_top);
                    let ratio = (target_top as f64) / (max_thumb_top as f64);
                    self.store.doc.jump_to_ratio(ratio, view_h);
                    return self.sync_viewport_history_cmds(view_h);
                }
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
            }
            MouseAction::Drag if event.button == MouseButton::Left => {
                if self.selection.dragging_composer
                    && let Some(anchor) = self.selection.composer_anchor_byte
                {
                    let comp_inner = self.last_geometry.composer_inner;
                    if !comp_inner.is_empty() {
                        let inner_w = usize::from(comp_inner.width.max(1));
                        let inner_h = usize::from(comp_inner.height.max(1));
                        let scroll_y = self.composer.visual_scroll_y(inner_w, inner_h);
                        let local_y = usize::from(
                            event.y.clamp(comp_inner.y, comp_inner.bottom().saturating_sub(1)) - comp_inner.y,
                        );
                        let local_x =
                            usize::from(event.x.clamp(comp_inner.x, comp_inner.right()) - comp_inner.x);
                        let cur_off =
                            self.composer.byte_offset_at_visual(inner_w, scroll_y + local_y, local_x);
                        self.composer.set_selection(anchor, cur_off);
                    }
                    return Vec::new();
                }
                if self.selection.dragging_scrollbar && !scrollbar.is_empty() {
                    self.selection.reveal_scrollbar(now);
                    let track_h = usize::from(scrollbar.height);
                    let clamped_y = usize::from(
                        event.y.clamp(scrollbar.y, scrollbar.bottom().saturating_sub(1)) - scrollbar.y,
                    );
                    let (_, thumb_h) = crate::layout::scrollbar_thumb_metrics(
                        self.last_total_transcript_rows,
                        self.last_scroll_top,
                        view_h,
                        track_h,
                    );
                    let max_thumb_top = track_h.saturating_sub(thumb_h).max(1);
                    let grab = self.selection.scrollbar_grab_offset.unwrap_or(0);
                    let target_top = clamped_y.saturating_sub(grab).min(max_thumb_top);
                    let ratio = (target_top as f64) / (max_thumb_top as f64);
                    self.store.doc.jump_to_ratio(ratio, view_h);
                    return self.sync_viewport_history_cmds(view_h);
                }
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
            }
            MouseAction::Release => {
                let right_pos = self.last_right_press.take();
                if right_pos == Some((event.x, event.y)) {
                    if cfg!(windows) && transcript.contains(event.x, event.y) {
                        let local_row = usize::from(event.y - transcript.y);
                        if let Some(card) = self
                            .last_clickable_cards
                            .iter()
                            .find(|c| {
                                c.custom_type == "thinking"
                                    && local_row >= c.start_row_in_viewport
                                    && local_row < c.end_row_in_viewport
                            })
                            .cloned()
                        {
                            self.selection.clear();
                            self.store.doc.click_thinking_entry(&card.entry_id, card.run_index, true);
                            return Vec::new();
                        }
                    }
                    if self.last_geometry.composer_box.contains(event.x, event.y) {
                        return vec![AppCommand::PasteFromClipboard];
                    }
                }
                let clicked_pos = self.last_left_press.take();
                let was_composer_drag = self.selection.dragging_composer;
                let was_multi_click = self.selection.was_multi_click;
                self.selection.on_release();
                if was_composer_drag {
                    if clicked_pos != Some((event.x, event.y))
                        && self.appearance.selection_copy_enabled
                        && self.copy_on_select
                        && let Some(text) = self.composer.selected_text()
                    {
                        let chars = text.chars().count();
                        self.store
                            .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
                        return vec![AppCommand::CopyToClipboard(text)];
                    }
                    return Vec::new();
                }
                let has_drag_or_multi_selection =
                    (clicked_pos != Some((event.x, event.y)) || was_multi_click)
                        && self.selection.has_selection();
                if has_drag_or_multi_selection
                    && self.appearance.selection_copy_enabled
                    && self.copy_on_select
                    && let Some(text) = self.extract_transcript_selection()
                {
                    let chars = text.chars().count();
                    self.store
                        .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
                    return vec![AppCommand::CopyToClipboard(text)];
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
                        let local_row = usize::from(event.y - transcript.y);
                        if let Some(card) = self
                            .last_clickable_cards
                            .iter()
                            .find(|c| {
                                local_row >= c.start_row_in_viewport
                                    && local_row < c.end_row_in_viewport
                            })
                            .cloned()
                        {
                            if card.custom_type == "thinking" {
                                if event.x >= transcript.x.saturating_add(2)
                                    && self.store.doc.click_thinking_entry(&card.entry_id, card.run_index, false)
                                {
                                    self.selection.clear();
                                }
                                return Vec::new();
                            }
                            self.selection.clear();
                            if card.custom_type == "goal-judge-summary" {
                                return panels::open_goal_judge_from_entry(self, &card.entry_id);
                            }
                            if card.custom_type == "collapsible" {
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
                        }
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_ctrl_c(&mut self, now: Instant) -> Vec<AppCommand> {
        if self
            .last_ctrl_c_at
            .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_CTRL_C_WINDOW)
        {
            self.should_quit = true;
            return vec![AppCommand::Quit {
                exit_dump: self.exit_dump,
            }];
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.last_ctrl_c_at = Some(now);
            return Vec::new();
        }
        self.last_ctrl_c_at = Some(now);
        self.store
            .push_notification(NotifyLevel::Info, "Press Ctrl+C again to exit");
        Vec::new()
    }

    fn handle_boot_modal_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        if self.modals.boot.as_ref().is_some_and(|m| m.resume.is_some()) {
            let Some(key) = tty_seq_to_widget_key(seq, ctx) else {
                return Vec::new();
            };
            let local_native = self.modals.boot.as_ref().is_some_and(|m| m.local_native);
            let outcome = self
                .modals
                .boot
                .as_mut()
                .and_then(|m| m.resume.as_mut())
                .map(|r| r.handle_key(key));
            match outcome {
                Some(metis_tui_widgets::SelectorOutcome::Closed) => {
                    if let Some(modal) = self.modals.boot.take() {
                        if modal.local_native {
                            self.store.boot_resume_loading = false;
                            self.boot_resume_cancelling = true;
                            self.boot_exit_message = Some("No session selected".to_string());
                            self.should_quit = true;
                            return Vec::new();
                        }
                        self.boot_resume_cancelling = true;
                        let reply = modal.cancel("user_cancelled");
                        return vec![AppCommand::control(None, Message::BootReply(reply))];
                    }
                }
                Some(metis_tui_widgets::SelectorOutcome::Action(action)) => {
                    use metis_tui_widgets::{ResumeScope, ResumeSelectorAction};
                    match action {
                        ResumeSelectorAction::Resume { session_id } => {
                            if let Some(modal) = self.modals.boot.take() {
                                return vec![boot_resume_confirm_cmd(modal, session_id)];
                            }
                        }
                        ResumeSelectorAction::ScopeChanged(scope) => {
                            if local_native {
                                if let Some(resume) =
                                    self.modals.boot.as_mut().and_then(|m| m.resume.as_mut())
                                {
                                    let loaded = match scope {
                                        ResumeScope::Local => resume.local_loaded,
                                        ResumeScope::Global => resume.global_loaded,
                                    };
                                    if loaded {
                                        resume.loading = false;
                                        return Vec::new();
                                    }
                                    resume.loading = true;
                                    return vec![AppCommand::LocalBootResumeScope { scope }];
                                }
                                return Vec::new();
                            }
                            if let Some(modal) = self.modals.boot.take() {
                                self.store.boot_resume_loading = true;
                                let tag = match scope {
                                    ResumeScope::Local => "__scope__:local",
                                    ResumeScope::Global => "__scope__:all",
                                };
                                let reply = modal.confirm_choice_id(tag.to_string());
                                return vec![AppCommand::control(None, Message::BootReply(reply))];
                            }
                        }
                        ResumeSelectorAction::Delete { session_id } => {
                            if local_native {
                                if let Some(resume) =
                                    self.modals.boot.as_mut().and_then(|m| m.resume.as_mut())
                                    && let Some(idx) = resume
                                        .sessions
                                        .iter()
                                        .position(|s| s.session_id == session_id || s.path == session_id)
                                {
                                    let removed = resume.sessions.remove(idx);
                                    return vec![AppCommand::LocalBootResumeDelete {
                                        session_path: std::path::PathBuf::from(removed.path),
                                    }];
                                }
                                return Vec::new();
                            }
                            if !session_id.starts_with("__")
                                && let Some(modal) = self.modals.boot.take()
                            {
                                let reply = modal.confirm_choice_id(format!("__delete__:{session_id}"));
                                return vec![AppCommand::control(None, Message::BootReply(reply))];
                            }
                        }
                        ResumeSelectorAction::Rename { .. } => {}
                    }
                }
                _ => {}
            }
            return Vec::new();
        }
        let Some(modal) = &mut self.modals.boot else {
            return Vec::new();
        };
        if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
            let reply = modal.cancel("user_cancelled");
            self.modals.boot = None;
            return vec![AppCommand::control(None, Message::BootReply(reply))];
        }
        if matches_key(seq, "up", ctx) || seq == "k" {
            modal.move_up();
            return Vec::new();
        }
        if matches_key(seq, "down", ctx) || seq == "j" {
            modal.move_down();
            return Vec::new();
        }
        if seq.len() == 1 {
            let b = seq.as_bytes()[0];
            if (b'1'..=b'9').contains(&b) {
                modal.select_index((b - b'1') as usize);
                return Vec::new();
            }
        }
        if matches_key(seq, "enter", ctx)
            && let Some(reply) = modal.confirm_selected()
        {
            self.modals.boot = None;
            return vec![AppCommand::control(None, Message::BootReply(reply))];
        }
        Vec::new()
    }

    fn handle_login_modal_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        let Some(login) = &mut self.modals.login else {
            return Vec::new();
        };
        if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
            let login_id = login.login_id.clone();
            login.wipe_secret();
            self.modals.login = None;
            return login_id.map_or_else(Vec::new, |lid| {
                vec![AppCommand::control(
                    None,
                    Message::AuthLoginCancel(AuthLoginCancelPayload { login_id: lid }),
                )]
            });
        }
        if matches_key(seq, "backspace", ctx) {
            login.backspace();
            return Vec::new();
        }
        if matches_key(seq, "enter", ctx) {
            let login_id = login.login_id.clone();
            let provider = login.provider.clone();
            let secret = login.take_secret();
            if secret.is_empty() {
                return Vec::new();
            }
            self.modals.login = None;
            if let Some(lid) = login_id {
                let req_id = self.next_req_id("lreply");
                self.pending_ops
                    .insert(req_id.clone(), commands::PendingControlOp::AuthLoginReply { provider });
                return vec![AppCommand::control(
                    Some(req_id),
                    Message::AuthLoginReply(AuthLoginReplyPayload {
                        login_id: lid,
                        value: Some(secret),
                        cancelled: false,
                    }),
                )];
            }
            self.store.push_notification(
                NotifyLevel::Error,
                "No active backend login session — run /login <provider>",
            );
            return Vec::new();
        }
        if let Some(ch) = extract_plain_char(seq) {
            login.push_char(ch);
        }
        Vec::new()
    }

    fn handle_decision_modal_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        let Some(modal) = self.modals.active_decision_mut() else {
            return Vec::new();
        };
        if matches_key(seq, "escape", ctx) || matches_key(seq, "ctrl+c", ctx) {
            let reply = modal.cancel();
            self.modals.decisions.pop();
            return vec![AppCommand::control(None, Message::DecisionReply(reply))];
        }
        let is_text_modal = !modal.is_form_like()
            && matches!(modal.payload.kind, DecisionKind::Input | DecisionKind::Editor);
        if is_text_modal {
            if matches_key(seq, "left", ctx) || matches_key(seq, "ctrl+b", ctx) {
                modal.move_cursor_left();
                return Vec::new();
            }
            if matches_key(seq, "right", ctx) || matches_key(seq, "ctrl+f", ctx) {
                modal.move_cursor_right();
                return Vec::new();
            }
            if matches_key(seq, "home", ctx) || matches_key(seq, "ctrl+a", ctx) {
                modal.move_cursor_home();
                return Vec::new();
            }
            if matches_key(seq, "end", ctx) || matches_key(seq, "ctrl+e", ctx) {
                modal.move_cursor_end();
                return Vec::new();
            }
            if matches_key(seq, "delete", ctx) || matches_key(seq, "ctrl+d", ctx) {
                modal.delete_forward();
                return Vec::new();
            }
            if matches_key(seq, "ctrl+w", ctx) || matches_key(seq, "alt+backspace", ctx) {
                modal.delete_word_backward();
                return Vec::new();
            }
            if matches_key(seq, "ctrl+u", ctx) {
                modal.delete_to_start();
                return Vec::new();
            }
            if matches_key(seq, "ctrl+k", ctx) {
                modal.delete_to_end();
                return Vec::new();
            }
            if matches_key(seq, "backspace", ctx) {
                modal.backspace();
                return Vec::new();
            }
            if modal.payload.kind == DecisionKind::Editor {
                if matches_key(seq, "shift+enter", ctx)
                    || matches_key(seq, "alt+enter", ctx)
                    || matches_key(seq, "ctrl+j", ctx)
                    || seq == "\x1b\r"
                    || seq == "\n"
                {
                    modal.push_char('\n');
                    return Vec::new();
                }
                if matches_key(seq, "enter", ctx) || matches_key(seq, "ctrl+s", ctx) {
                    if let Ok(reply) = modal.submit() {
                        self.modals.decisions.pop();
                        return vec![AppCommand::control(None, Message::DecisionReply(reply))];
                    }
                    return Vec::new();
                }
            } else if matches_key(seq, "enter", ctx) || matches_key(seq, "ctrl+s", ctx) {
                if let Ok(reply) = modal.submit() {
                    self.modals.decisions.pop();
                    return vec![AppCommand::control(None, Message::DecisionReply(reply))];
                }
                return Vec::new();
            }
            if let Some(ch) = extract_plain_char(seq) {
                modal.push_char(ch);
            }
            return Vec::new();
        }
        if matches_key(seq, "tab", ctx) || matches_key(seq, "left", ctx) || matches_key(seq, "right", ctx) {
            modal.next_field();
            return Vec::new();
        }
        if matches_key(seq, "shift+tab", ctx) {
            modal.prev_field();
            return Vec::new();
        }
        if matches_key(seq, "up", ctx) || matches_key(seq, "ctrl+p", ctx) {
            modal.move_up();
            return Vec::new();
        }
        if matches_key(seq, "down", ctx) || matches_key(seq, "ctrl+n", ctx) {
            modal.move_down();
            return Vec::new();
        }
        if matches_key(seq, "pageup", ctx) {
            modal.page_up(8);
            return Vec::new();
        }
        if matches_key(seq, "pagedown", ctx) {
            modal.page_down(8);
            return Vec::new();
        }
        if matches_key(seq, "home", ctx) {
            modal.jump_first();
            return Vec::new();
        }
        if matches_key(seq, "end", ctx) {
            modal.jump_last();
            return Vec::new();
        }
        if matches_key(seq, "backspace", ctx) {
            modal.backspace();
            return Vec::new();
        }
        if matches_key(seq, "enter", ctx) || matches_key(seq, "ctrl+s", ctx) {
            if let Ok(reply) = modal.submit() {
                self.modals.decisions.pop();
                return vec![AppCommand::control(None, Message::DecisionReply(reply))];
            }
            return Vec::new();
        }
        if matches!(modal.payload.kind, DecisionKind::Select) {
            if seq == "k" {
                modal.move_up();
                return Vec::new();
            }
            if seq == "j" {
                modal.move_down();
                return Vec::new();
            }
        }
        if let Some(ch) = extract_plain_char(seq) {
            modal.push_char(ch);
        }
        Vec::new()
    }

    fn handle_composer_key(&mut self, seq: &str, ctx: KeyContext) -> Vec<AppCommand> {
        let comp_inner_w = usize::from(self.last_geometry.composer_inner.width.max(1));
        let comp_inner_h = usize::from(self.last_geometry.composer_inner.height.max(1));
        if self.matches_action("tui.input.tab", seq, ctx)
            && self.composer.autocomplete.is_none()
        {
            self.tab_auto_apply_draft_rev = Some(self.composer.draft_rev());
            let cmds = self.maybe_completion_query_cmd();
            if !cmds.is_empty() || self.composer.autocomplete.is_some() {
                if self.composer.autocomplete.as_ref().is_some_and(|m| m.items.len() == 1) {
                    self.tab_auto_apply_draft_rev = None;
                    self.composer.accept_completion();
                }
                return cmds;
            }
            if let Some(q) = self.composer.detect_tab_path_completion_query(self.store.session_epoch)
                && self.store.connection.is_ready()
            {
                let req_id = self.next_req_id("comp");
                return vec![AppCommand::control(Some(req_id), Message::CompletionQuery(q))];
            }
            self.tab_auto_apply_draft_rev = None;
            return Vec::new();
        }
        if self.matches_action("app.message.followUp", seq, ctx) {
            let text = self.composer.expand_text();
            return self.submit_composer_text(text, self.store.active_run_id.is_some());
        }
        if self.matches_action("tui.input.newLine", seq, ctx)
            || seq == "\x1b\r"
            || seq == "\x1b[13;2~"
            || seq == "\n"
        {
            self.composer.insert_newline();
            return Vec::new();
        }
        if self.matches_action("tui.input.submit", seq, ctx) {
            self.selection.clear();
            match self.composer.handle_enter() {
                EnterOutcome::InsertedNewline => return Vec::new(),
                EnterOutcome::Submit(text) => return self.submit_composer_text(text, false),
            }
        }
        if self.matches_action("tui.editor.jumpForward", seq, ctx) {
            self.pending_char_jump = Some(true);
            return Vec::new();
        }
        if self.matches_action("tui.editor.jumpBackward", seq, ctx) {
            self.pending_char_jump = Some(false);
            return Vec::new();
        }
        if self.matches_action("tui.editor.pageUp", seq, ctx) {
            self.composer.page_up_in_width(comp_inner_w, comp_inner_h);
            return Vec::new();
        }
        if self.matches_action("tui.editor.pageDown", seq, ctx) {
            self.composer.page_down_in_width(comp_inner_w, comp_inner_h);
            return Vec::new();
        }
        if self.matches_action("tui.editor.historyPrevious", seq, ctx) {
            self.composer.history_prev();
            return Vec::new();
        }
        if self.matches_action("tui.editor.historyNext", seq, ctx) {
            self.composer.history_next();
            return Vec::new();
        }
        if self.matches_action("tui.editor.deleteCharBackward", seq, ctx) {
            self.composer.backspace();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.deleteCharForward", seq, ctx) {
            self.composer.delete_forward();
            return self.maybe_completion_query_cmd();
        }
        if matches_key(seq, "ctrl+shift+left", ctx) || matches_key(seq, "alt+shift+left", ctx) {
            self.composer.select_word_left();
            return Vec::new();
        }
        if matches_key(seq, "ctrl+shift+right", ctx) || matches_key(seq, "alt+shift+right", ctx) {
            self.composer.select_word_right();
            return Vec::new();
        }
        if matches_key(seq, "shift+left", ctx) {
            self.composer.select_left();
            return Vec::new();
        }
        if matches_key(seq, "shift+right", ctx) {
            self.composer.select_right();
            return Vec::new();
        }
        if matches_key(seq, "shift+up", ctx) {
            self.composer.select_up_in_width(comp_inner_w);
            return Vec::new();
        }
        if matches_key(seq, "shift+down", ctx) {
            self.composer.select_down_in_width(comp_inner_w);
            return Vec::new();
        }
        if matches_key(seq, "shift+home", ctx) {
            self.composer.select_line_start();
            return Vec::new();
        }
        if matches_key(seq, "shift+end", ctx) {
            self.composer.select_line_end();
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorWordLeft", seq, ctx) {
            let had_ac = self.composer.autocomplete.is_some();
            self.composer.move_word_left();
            return if had_ac { self.maybe_completion_query_cmd() } else { Vec::new() };
        }
        if self.matches_action("tui.editor.cursorWordRight", seq, ctx) {
            let had_ac = self.composer.autocomplete.is_some();
            self.composer.move_word_right();
            return if had_ac { self.maybe_completion_query_cmd() } else { Vec::new() };
        }
        if self.matches_action("tui.editor.cursorLeft", seq, ctx) {
            let had_ac = self.composer.autocomplete.is_some();
            self.composer.move_left();
            return if had_ac { self.maybe_completion_query_cmd() } else { Vec::new() };
        }
        if self.matches_action("tui.editor.cursorRight", seq, ctx) {
            let had_ac = self.composer.autocomplete.is_some();
            self.composer.move_right();
            return if had_ac { self.maybe_completion_query_cmd() } else { Vec::new() };
        }
        if self.matches_action("tui.editor.cursorUp", seq, ctx) {
            self.composer.move_up_in_width(comp_inner_w);
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorDown", seq, ctx) {
            self.composer.move_down_in_width(comp_inner_w);
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorLineStart", seq, ctx) {
            self.composer.move_line_start();
            return Vec::new();
        }
        if self.matches_action("tui.editor.cursorLineEnd", seq, ctx) {
            self.composer.move_line_end();
            return Vec::new();
        }
        if self.matches_action("tui.editor.deleteToLineEnd", seq, ctx) {
            self.composer.kill_to_line_end();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.deleteToLineStart", seq, ctx) {
            self.composer.kill_to_line_start();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.deleteWordBackward", seq, ctx) {
            self.composer.kill_word_backward();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.deleteWordForward", seq, ctx) {
            self.composer.kill_word_forward();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.yank", seq, ctx) {
            self.composer.yank();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.yankPop", seq, ctx) {
            self.composer.yank_pop();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.undo", seq, ctx) {
            self.composer.undo();
            return self.maybe_completion_query_cmd();
        }
        if self.matches_action("tui.editor.redo", seq, ctx) {
            self.composer.redo();
            return self.maybe_completion_query_cmd();
        }

        if let Some(ch) = extract_plain_char(seq) {
            self.composer.insert_char(ch);
            return self.maybe_completion_query_cmd();
        }
        Vec::new()
    }

    fn submit_composer_text(&mut self, text: String, follow_up: bool) -> Vec<AppCommand> {
        let attached_refs = self.composer.build_attachment_refs();
        if text.trim().is_empty() && attached_refs.is_empty() {
            return Vec::new();
        }
        if attached_refs.is_empty()
            && let Some(cmd_results) = commands::dispatch_composer_command(self, &text)
        {
            return cmd_results;
        }
        if self.store.connection.is_disconnected() {
            self.store.push_notification(
                NotifyLevel::Error,
                "Backend disconnected — cannot submit prompts in read-only mode",
            );
            return Vec::new();
        }
        let is_streaming = self.store.active_run_id.is_some();
        let req_id = self.next_req_id(if follow_up && is_streaming {
            "followup"
        } else if is_streaming {
            "steer"
        } else {
            "turn"
        });
        let payload = TurnPromptPayload {
            text: text.clone(),
            images: attached_refs,
            expand_templates: None,
        };
        let msg = if follow_up && is_streaming {
            Message::TurnFollowUp(payload)
        } else if is_streaming {
            Message::TurnSteer(payload)
        } else {
            Message::TurnPrompt(payload)
        };
        let prompt_env = WireEnvelope::control(Some(req_id.clone()), None, msg);
        if let Err(err) = metis_tui_protocol::encode_json_line(
            &prompt_env,
            self.store.limits.max_json_line_bytes,
        ) {
            self.store.push_notification(
                NotifyLevel::Error,
                format!(
                    "Prompt exceeds {} KiB frame limit ({err}) — draft preserved",
                    self.store.limits.max_json_line_bytes / 1024
                ),
            );
            return Vec::new();
        }
        let attached_files = self.composer.attached_images().to_vec();
        self.composer
            .reset_after_submit_with_images(&text, attached_files.clone());
        self.pending_prompts.push_back((req_id, text, attached_files));
        vec![AppCommand::SendEnvelope(Box::new(prompt_env))]
    }

    fn build_history_open_cmd(&mut self, view_kind: HistoryViewKind) -> AppCommand {
        let req_id = self.next_req_id("hopen");
        let viewport_generation = self.store.doc.register_page_request(req_id.clone(), PageDirection::Initial);
        AppCommand::control(
            Some(req_id),
            Message::HistoryOpen(HistoryOpenPayload {
                view_kind,
                anchor_entry_id: None,
                max_items: self.store.limits.max_page_items.min(DEFAULT_MAX_PAGE_ITEMS),
                max_bytes: self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES),
                viewport_generation,
            }),
        )
    }

    fn sync_viewport_history_cmds(&mut self, viewport_height: usize) -> Vec<AppCommand> {
        let mut cmds = self.maybe_prefetch_older_cmd(viewport_height);
        cmds.extend(self.maybe_rehydrate_visible_cmds(viewport_height));
        cmds
    }

    fn maybe_expand_truncated_tools_cmds(&mut self) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() {
            return Vec::new();
        }
        let viewport_height = usize::from(self.last_geometry.transcript.height.max(12));
        let max_bytes = self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES);
        self.store
            .doc
            .take_needed_tool_expansions_in_viewport(viewport_height, 8)
            .into_iter()
            .map(|(snapshot, entry_id)| {
                let req_id = self.next_req_id("bpart");
                self.store
                    .doc
                    .register_body_request(req_id.clone(), entry_id.clone());
                AppCommand::control(
                    Some(req_id),
                    Message::BodyPart(BodyPartRequestPayload {
                        snapshot,
                        entry_id,
                        block_id: None,
                        byte_offset: 0,
                        max_bytes,
                    }),
                )
            })
            .collect()
    }

    fn maybe_rehydrate_visible_cmds(&mut self, viewport_height: usize) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() {
            return Vec::new();
        }
        let max_bytes = self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES);
        let (needed, cancelled) = self.store.doc.take_needed_rehydrations(viewport_height, 8);
        let mut cmds = Vec::with_capacity(cancelled.len() + needed.len());
        for target_request_id in cancelled {
            cmds.push(AppCommand::control(
                None,
                Message::OpCancel(OpCancelPayload {
                    target_request_id,
                    reason: Some("rehydration_offscreen".into()),
                }),
            ));
        }
        for (snapshot, entry_id) in needed {
            let req_id = self.next_req_id("bpart");
            self.store
                .doc
                .register_body_request(req_id.clone(), entry_id.clone());
            cmds.push(AppCommand::control(
                Some(req_id),
                Message::BodyPart(BodyPartRequestPayload {
                    snapshot,
                    entry_id,
                    block_id: None,
                    byte_offset: 0,
                    max_bytes,
                }),
            ));
        }
        if self.store.tools_expanded {
            cmds.extend(self.maybe_expand_truncated_tools_cmds());
        }
        cmds
    }

    fn maybe_prefetch_older_cmd(&mut self, viewport_height: usize) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() || !self.store.doc.should_prefetch_older(viewport_height) {
            return Vec::new();
        }
        let (Some(snapshot), Some(cursor)) = (
            self.store.doc.snapshot().cloned(),
            self.store.doc.older_cursor().map(ToString::to_string),
        ) else {
            return Vec::new();
        };
        let req_id = self.next_req_id("hbefore");
        let viewport_generation = self.store.doc.register_page_request(req_id.clone(), PageDirection::Before);
        vec![AppCommand::control(
            Some(req_id),
            Message::HistoryBefore(HistoryPageRequestPayload {
                snapshot,
                cursor,
                max_items: self.store.limits.max_page_items.min(DEFAULT_MAX_PAGE_ITEMS),
                max_bytes: self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES),
                viewport_generation,
            }),
        )]
    }

    fn maybe_completion_query_cmd(&mut self) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() {
            self.composer.autocomplete = None;
            self.pending_search = None;
            return Vec::new();
        }
        let Some(query) = self.composer.detect_completion_query(self.store.session_epoch) else {
            self.composer.autocomplete = None;
            self.pending_search = None;
            return Vec::new();
        };
        if query.trigger == CompletionTrigger::Mention
            && self.search_daemon_enabled
            && !query.prefix.contains('/')
            && !query.prefix.starts_with('~')
            && !query.prefix.starts_with('.')
        {
            let req_id = self.next_req_id("comp");
            let prefix = query.prefix.clone();
            let draft_rev = query.draft_rev;
            let cursor = query.cursor;
            let limit = query.limit;
            let before_utf8_end = crate::composer::utf16_col_to_utf8_byte(&query.line_text, cursor);
            let before_cursor = &query.line_text[..before_utf8_end];
            let is_quoted = before_cursor.ends_with(&format!("@\"{prefix}"));
            let marker_len = if is_quoted { 2u32 } else { 1u32 };
            let token_utf16_len = marker_len.saturating_add(prefix.encode_utf16().count() as u32);
            let replace_start = cursor.saturating_sub(token_utf16_len);
            let host_env = WireEnvelope::control(Some(req_id), None, Message::CompletionQuery(query));
            self.pending_search = Some(PendingSearchQuery {
                daemon_gen: None,
                draft_rev,
                replace_start,
                replace_end: cursor,
                fallback_envelope: host_env,
            });
            return vec![AppCommand::QuerySearchDaemon {
                query: prefix,
                limit,
            }];
        }
        if !self.store.connection.is_ready() {
            if query.trigger == CompletionTrigger::Slash && query.line_text.trim_start().starts_with('/') {
                let needle = query.prefix.to_ascii_lowercase();
                let mut scored: Vec<(usize, i32, (&str, &str))> = DORMANT_SLASH_CATALOG
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, &(cmd, desc))| {
                        let bare = cmd.trim_start_matches('/');
                        let score = if needle.is_empty() {
                            0
                        } else if bare == needle {
                            -200
                        } else if bare.starts_with(&needle) {
                            -100
                        } else if bare.contains(&needle) {
                            -50
                        } else if is_subsequence(&needle, bare) {
                            0
                        } else {
                            return None;
                        };
                        Some((idx, score, (cmd, desc)))
                    })
                    .collect();
                if !needle.is_empty() {
                    scored.sort_by_key(|&(idx, score, _)| (score, idx));
                }
                let items: Vec<CompletionItem> = scored
                    .into_iter()
                    .map(|(_, _, (cmd, desc))| CompletionItem {
                        value: format!("{cmd} "),
                        label: cmd.to_string(),
                        description: Some(desc.to_string()),
                        kind: Some("command".to_string()),
                    })
                    .collect();
                let token_utf16_len = 1u32.saturating_add(query.prefix.encode_utf16().count() as u32);
                self.composer.apply_completion_result(CompletionResultPayload {
                    draft_rev: query.draft_rev,
                    replace_start: query.cursor.saturating_sub(token_utf16_len),
                    replace_end: query.cursor,
                    coord_unit: CoordUnit::Utf16CodeUnit,
                    items,
                });
            } else {
                self.composer.autocomplete = None;
            }
            self.pending_search = None;
            return Vec::new();
        }
        let req_id = self.next_req_id("comp");
        let host_env = WireEnvelope::control(Some(req_id), None, Message::CompletionQuery(query));
        self.pending_search = None;
        vec![AppCommand::SendEnvelope(Box::new(host_env))]
    }

    fn matches_action(&self, action: &str, seq: &str, ctx: KeyContext) -> bool {
        self.keybindings.matches(action, seq, ctx)
    }
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay = haystack.chars();
    for nc in needle.chars() {
        if !hay.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_protocol::{
        HistoryPagePayload, HostReadyPayload, RunStartedPayload, SnapshotKey, StreamKind,
        TurnAckPayload, ViewOpenPayload, ViewStatePatchPayload,
    };
    use metis_tui_render::DiffOptions;
    use metis_tui_visual::ImageDimensions;
    use serde_json::json;

    fn sample_snapshot() -> SnapshotKey {
        SnapshotKey {
            connection_id: "c1".into(),
            session_id: "s1".into(),
            store_generation: 1,
            branch_view_epoch: 1,
            snapshot_leaf_id: None,
            view_kind: HistoryViewKind::Chat,
            projection_rev: 1,
        }
    }

    fn ready_state() -> AppState {
        let mut st = AppState::new("/tmp/metis-test".into(), false);
        let _ = st.handle_host_envelope(WireEnvelope::control(
            None,
            Some(1),
            Message::HostReady(HostReadyPayload {
                snapshot: sample_snapshot(),
                has_model: true,
                needs_login: false,
                project_trusted: true,
                cwd: None,
                diagnostics: Vec::new(),
            }),
        ));
        let _ = st.handle_host_envelope(WireEnvelope::data(
            Some("hopen-1".into()),
            Some(2),
            Message::HistoryPage(HistoryPagePayload {
                snapshot: sample_snapshot(),
                items: Vec::new(),
                older_cursor: None,
                newer_cursor: None,
                has_more_older: false,
                has_more_newer: false,
                high_water_seq: 2,
                active_run_ids: Vec::new(),
                skipped_hidden: 0,
                budget_exhausted: false,
                stale: false,
                viewport_generation: 2,
            }),
        ));
        st
    }

    #[test]
    fn shimmer_only_reused_matches_full_frame_and_a6_guards_overlay() {
        let mut st = ready_state();
        let emitter = DiffEmitter::new(DiffOptions::default());
        let t0 = Instant::now();
        let _ = st.handle_host_envelope(WireEnvelope::data(
            None,
            Some(3),
            Message::RunStarted(RunStartedPayload {
                run_id: "r1".into(),
                session_id: "s1".into(),
                stream_kind: StreamKind::Main,
            }),
        ));
        let _ = st.render_ansi_reused(80, 24, &emitter);
        let mut shimmer_bytes = Vec::new();
        for step in 1..=5 {
            let (dirty, _) = st.tick_animations(t0 + Duration::from_millis(32 * step));
            assert!(dirty);
            assert!(st.can_shimmer_only(80, 24).is_some());
            shimmer_bytes = st.render_ansi_reused(80, 24, &emitter).to_vec();
        }
        assert!(!shimmer_bytes.is_empty());
        let expected = st.render_frame(80, 24);
        assert_eq!(st.front_buf, expected.buffer);

        let _ = st.handle_host_envelope(WireEnvelope::control(
            None,
            None,
            Message::ViewOpen(ViewOpenPayload {
                view_id: "btw".into(),
                kind: NativeViewKind::Btw,
                title: "BTW".into(),
                generation: 1,
                state: json!({ "question": "q", "rows": ["a"], "busy": true }),
            }),
        ));
        assert!(st.can_shimmer_only(80, 24).is_none());
        let _ = st.render_ansi_reused(80, 24, &emitter);
        let _ = st.tick_animations(t0 + Duration::from_millis(128));
        assert!(st.can_shimmer_only(80, 24).is_none());
        let _ = st.render_ansi_reused(80, 24, &emitter);
        let expected_overlay = st.render_frame(80, 24);
        assert_eq!(st.front_buf, expected_overlay.buffer);
    }

    #[test]
    fn btw_incremental_stream_matches_full_split_and_resets_on_patch_replace() {
        let mut st = ready_state();
        let _ = st.handle_host_envelope(WireEnvelope::control(
            None,
            None,
            Message::ViewOpen(ViewOpenPayload {
                view_id: "btw".into(),
                kind: NativeViewKind::Btw,
                title: "BTW".into(),
                generation: 1,
                state: json!({ "question": "why?", "rows": ["…"], "busy": true }),
            }),
        ));
        for chunk in ["Hello ", "world\nLine 2", "\n", "Line 3"] {
            st.apply_btw_stream_update(Some(chunk.into()), None, false);
        }
        let rows_after = match &st.modals.overlays[0].panel {
            ActiveMetisPanel::Btw(b) => b.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>(),
            _ => panic!("expected btw overlay"),
        };
        assert_eq!(rows_after, vec!["Hello world", "Line 2", "Line 3"]);

        let _ = st.handle_host_envelope(WireEnvelope::control(
            None,
            None,
            Message::ViewStatePatch(ViewStatePatchPayload {
                view_id: "btw".into(),
                generation: 1,
                patch: json!({ "rows": ["Replaced"] }),
            }),
        ));
        st.apply_btw_stream_update(Some("Fresh\nTail".into()), None, false);
        let rows_replaced = match &st.modals.overlays[0].panel {
            ActiveMetisPanel::Btw(b) => b.rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>(),
            _ => panic!("expected btw overlay"),
        };
        assert_eq!(rows_replaced, vec!["Replaced", "Fresh", "Tail"]);
    }

    #[test]
    fn turn_ack_with_attached_image_emits_async_load_and_applies_bytes() {
        let mut st = ready_state();
        let path = std::env::temp_dir().join(format!("metis-turn-img-{}.png", std::process::id()));
        let png = [
            0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0, b'I', b'E',
            b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&path, png).unwrap();
        st.attach_pasted_image(PastedImageFile {
            path: path.clone(),
            dimensions: ImageDimensions {
                width_px: 1,
                height_px: 1,
            },
            byte_len: png.len(),
        });
        st.composer.set_text("hello img".into());
        let submit_cmds = st.handle_key_sequence("\r", KeyContext::default(), Instant::now());
        let req_id = submit_cmds
            .iter()
            .find_map(|c| match c {
                AppCommand::SendEnvelope(env) => env.id.clone(),
                _ => None,
            })
            .expect("submit envelope id");

        let ack_cmds = st.handle_host_envelope(WireEnvelope::control(
            Some(req_id),
            None,
            Message::TurnAck(TurnAckPayload {
                disposition: TurnDisposition::Started,
                error: None,
                run_id: Some("r1".into()),
            }),
        ));
        let (entry_id, load_list) = ack_cmds
            .iter()
            .find_map(|c| match c {
                AppCommand::LoadTurnImages {
                    local_entry_id,
                    images,
                } => Some((local_entry_id.clone(), images.clone())),
                _ => None,
            })
            .expect("expected LoadTurnImages");
        assert_eq!(load_list.len(), 1);
        let entry_before = st.store.doc.get_entry(&entry_id).expect("placeholder entry");
        assert!(entry_before.hydrated.as_ref().unwrap().images[0].png_bytes.is_none());

        let loaded = vec![EntryImage::from_raw(
            load_list[0].0,
            "image/png".into(),
            Some(path.display().to_string()),
            Some(&png),
        )];
        st.apply_loaded_turn_images(&entry_id, loaded);
        let entry_after = st.store.doc.get_entry(&entry_id).expect("updated entry");
        assert!(entry_after.hydrated.as_ref().unwrap().images[0].png_bytes.is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hidden_hardware_cursor_keeps_ime_position_and_paints_software_fallback() {
        let mut st = AppState::new("~/repo".into(), false);
        let emitter = DiffEmitter::default();

        let (buf_hw, ansi_hw) = st.render_ansi(None, 80, 24, &emitter);
        let (cx, cy) = st.last_geometry.hardware_cursor.expect("composer cursor");
        assert_eq!((cx, cy), (st.last_geometry.composer_inner.x, st.last_geometry.composer_inner.y));
        assert!(ansi_hw.ends_with(&format!("\x1b[{};{}H\x1b[?25h", cy + 1, cx + 1)));
        assert!(!buf_hw.get(cx, cy).unwrap().modifiers.contains(metis_tui_render::Modifiers::REVERSE));

        st.show_hardware_cursor = false;
        let (buf_sw, ansi_sw) = st.render_ansi(Some(&buf_hw), 80, 24, &emitter);
        assert!(ansi_sw.ends_with(&format!("\x1b[{};{}H\x1b[?25l", cy + 1, cx + 1)));
        assert!(buf_sw.get(cx, cy).unwrap().modifiers.contains(metis_tui_render::Modifiers::REVERSE));
    }
}
