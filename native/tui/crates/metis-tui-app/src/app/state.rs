mod effects;
mod keys;
mod mouse;
mod render;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use metis_tui_protocol::{
    BodyPartRequestPayload, CompletionItem, CompletionResultPayload, CompletionTrigger, CoordUnit,
    DEFAULT_MAX_PAGE_BYTES, DEFAULT_MAX_PAGE_ITEMS, HelloPayload, HistoryOpenPayload,
    HistoryPageRequestPayload, HistoryViewKind, Message, NotifyLevel, OpCancelPayload,
    PROTOCOL_MAJOR, PROTOCOL_MINOR, SnapshotKey, WireEnvelope, WireLimits,
};
use metis_tui_render::{CellBuffer, Rect, StyledRow, StyledSpan, Theme};
use metis_tui_tty::keys::KeyContext;
use metis_tui_visual::{CellDimensions, KittyImageCache, PastedImageFile};
use metis_tui_widgets::{
    FileAutocompleteResult, GitChangeSummary, QuestionnaireOutcome, ServiceOutcome,
    find_git_root_and_branch,
};

use crate::appearance_config::AppearanceConfig;
use crate::commands::PendingControlOp;
use crate::composer::Composer;
use crate::history::{ClickableTranscriptCard, DocStore, EntryImage, PageDirection};
use crate::layout::{FrameGeometry, LayoutConfig, MouseSelectionState};
use crate::modals::{BootDecisionModal, FocusTarget, ModalStack};
use crate::panels;
use crate::store::AppStore;

use super::AppCommand;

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
    pub theme_agent_dir: Option<PathBuf>,
    pub theme_package_root: Option<PathBuf>,
    pub color_cap: metis_tui_render::ColorCapability,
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
    btw_stream_is_thinking: bool,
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
        let session_path = PathBuf::from(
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
        let keybindings = crate::keybindings::KeybindingsConfig::load();
        if let Some(err) = keybindings.load_error() {
            store.push_notification(NotifyLevel::Warning, err.to_string());
        }
        Self {
            store,
            composer: Composer::new(),
            modals: ModalStack::default(),
            selection: MouseSelectionState::default(),
            kitty_cache: KittyImageCache::default(),
            theme: Theme::metis_default(),
            theme_agent_dir: None,
            theme_package_root: None,
            color_cap: metis_tui_render::ColorCapability::TrueColor,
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
            keybindings,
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
            btw_stream_is_thinking: false,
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

    pub fn apply_appearance(
        &mut self,
        cfg: AppearanceConfig,
        theme: Theme,
        color_cap: metis_tui_render::ColorCapability,
    ) {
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
        self.store.footer.show.show_cost = cfg.footer_show_cost;
        self.store.tools_expanded = cfg.tools_expanded;
        self.store.working_indicator.show.elapsed = cfg.working_elapsed;
        self.store.working_indicator.show.thought = cfg.working_thought;
        self.store.working_indicator.show.tool = cfg.working_tool;
        self.store.working_indicator.show.tokens = cfg.working_tokens;
        self.store.working_indicator.show.speed = false;
        self.store.working_indicator.reduced_motion = !cfg.working_animation;
        self.store.subagent_widget.reduced_motion = !cfg.working_animation;
        self.store.working_indicator.tick_interval =
            Duration::from_millis(cfg.working_animation_interval_ms.max(32));
        self.store.working_indicator.color_cap = color_cap;
        self.color_cap = color_cap;
        self.store.doc.configure_appearance(&cfg, color_cap);
        self.appearance = cfg;
        self.mark_full_dirty();
    }

    pub fn set_theme_paths(&mut self, agent_dir: Option<PathBuf>, package_root: Option<PathBuf>) {
        self.theme_agent_dir = agent_dir;
        self.theme_package_root = package_root;
    }

    pub fn reload_theme_by_name(&mut self, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let loaded = crate::appearance_config::load_theme(
            Some(trimmed),
            self.theme_agent_dir.as_deref(),
            self.theme_package_root.as_deref(),
        )
        .downgrade(self.color_cap);
        self.theme = loaded;
        self.store.doc.invalidate_all_renders();
        self.mark_full_dirty();
    }

    pub fn set_thinking_mode(&mut self, mode: metis_tui_widgets::ThinkingDisplayMode) {
        use crate::appearance_config::{ThinkingCompletedPolicy, ThinkingStreamingPolicy};
        use metis_tui_widgets::ThinkingDisplayMode;
        self.store.thinking_mode = mode;
        let (stream_cfg, comp_cfg, comp_mode) = match mode {
            ThinkingDisplayMode::Expanded => (
                ThinkingStreamingPolicy::Full,
                ThinkingCompletedPolicy::Full,
                ThinkingDisplayMode::Expanded,
            ),
            ThinkingDisplayMode::Peek => (
                ThinkingStreamingPolicy::Peek,
                ThinkingCompletedPolicy::Collapsed,
                ThinkingDisplayMode::Hidden,
            ),
            ThinkingDisplayMode::Hidden => (
                ThinkingStreamingPolicy::Collapsed,
                ThinkingCompletedPolicy::Collapsed,
                ThinkingDisplayMode::Hidden,
            ),
        };
        self.appearance.thinking_streaming = stream_cfg;
        self.appearance.thinking_completed = comp_cfg;
        self.store.doc.set_thinking_policies(mode, comp_mode);
        self.store
            .doc
            .set_thinking_explicitly_hidden(mode == ThinkingDisplayMode::Hidden);
        self.store.doc.clear_thinking_overrides();
        self.store.doc.invalidate_all_renders();
        self.mark_full_dirty();
    }

    pub fn apply_hide_thinking_block(&mut self, hide: bool) {
        self.store.apply_hide_thinking_block(hide);
        self.store.doc.invalidate_all_renders();
        self.mark_full_dirty();
    }

    pub fn set_tools_expanded(&mut self, expanded: bool) -> Vec<AppCommand> {
        self.store.tools_expanded = expanded;
        self.store.doc.clear_local_expanded_overrides();
        self.store.doc.invalidate_all_renders();
        self.mark_full_dirty();
        let mut cmds = self.request_ext_render_entries_cmds(false);
        if expanded {
            cmds.extend(self.maybe_expand_truncated_tools_cmds());
        }
        cmds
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
        let mut other_dirty = self.store.subagent_widget.tick(delta)
            | self.store.expire_transient_banner(now)
            | self.store.expire_notifications(now)
            | self.store.doc.tick_active_thinking(now)
            | self.selection.expire_scrollbar(now);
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
            self.store
                .doc
                .collect_prepared_rows(&prepared, &mut self.last_transcript_rows);
            self.last_transcript_rows_stale = false;
            let local_row = if dir < 0 { 0 } else { view_h.saturating_sub(1) };
            self.selection.on_transcript_drag(
                self.selection.auto_scroll_col,
                local_row,
                self.last_scroll_top,
                &self.last_transcript_rows,
            );
            cmds.extend(self.history_cmds_after_scroll(dir < 0, view_h));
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
                            let rel_text = if c.relative_path.starts_with('!') {
                                format!("./{}", c.relative_path)
                            } else {
                                c.relative_path.clone()
                            };
                            let single_segment_abs = rel_text
                                .strip_prefix('/')
                                .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'));
                            let quote_value = needs_quotes || single_segment_abs;
                            let token = if quote_value { format!("\"{rel_text}\"") } else { rel_text };
                            let value = if is_dir { token } else { format!("{token} ") };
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

    fn transcript_view_h(&self) -> usize {
        usize::from(self.last_geometry.transcript.height.max(6))
    }

    pub(crate) fn copy_with_toast(&mut self, text: String) -> Vec<AppCommand> {
        let chars = text.chars().count();
        self.store
            .push_notification(NotifyLevel::Info, format!("Copied {chars} chars"));
        vec![AppCommand::CopyToClipboard(text)]
    }

    fn find_thinking_card_at(&self, y: u16) -> Option<ClickableTranscriptCard> {
        let transcript = self.last_geometry.transcript;
        if !transcript.contains(transcript.x, y) {
            return None;
        }
        let local_row = usize::from(y - transcript.y);
        self.last_clickable_cards
            .iter()
            .find(|c| {
                c.custom_type == "thinking"
                    && local_row >= c.start_row_in_viewport
                    && local_row < c.end_row_in_viewport
            })
            .cloned()
    }

    fn quit_boot_resume_cancelled(&mut self, msg: String) {
        self.modals.boot = None;
        self.store.boot_resume_loading = false;
        self.boot_resume_cancelling = true;
        self.boot_exit_message = Some(msg);
        self.should_quit = true;
    }

    fn build_history_open_cmd(&mut self, view_kind: HistoryViewKind) -> AppCommand {
        let req_id = self.next_req_id("hopen");
        let viewport_generation = self
            .store
            .doc
            .register_page_request(req_id.clone(), PageDirection::Initial);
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

    fn build_body_part_cmd(
        &mut self,
        snapshot: SnapshotKey,
        entry_id: String,
        block_id: Option<String>,
        byte_offset: u64,
    ) -> AppCommand {
        let max_bytes = self.store.limits.max_page_bytes.min(DEFAULT_MAX_PAGE_BYTES);
        let req_id = self.next_req_id("bpart");
        self.store
            .doc
            .register_body_request(req_id.clone(), entry_id.clone());
        AppCommand::control(
            Some(req_id),
            Message::BodyPart(BodyPartRequestPayload {
                snapshot,
                entry_id,
                block_id,
                byte_offset,
                max_bytes,
            }),
        )
    }

    fn history_cmds_after_scroll(&mut self, scrolling_up: bool, view_h: usize) -> Vec<AppCommand> {
        if scrolling_up {
            self.sync_viewport_history_cmds(view_h)
        } else {
            self.maybe_rehydrate_visible_cmds(view_h)
        }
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
        self.store
            .doc
            .take_needed_tool_expansions_in_viewport(viewport_height, 8)
            .into_iter()
            .map(|(snapshot, entry_id)| self.build_body_part_cmd(snapshot, entry_id, None, 0))
            .collect()
    }

    fn maybe_rehydrate_visible_cmds(&mut self, viewport_height: usize) -> Vec<AppCommand> {
        if self.store.connection.is_disconnected() {
            return Vec::new();
        }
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
            cmds.push(self.build_body_part_cmd(snapshot, entry_id, None, 0));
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
        let viewport_generation = self
            .store
            .doc
            .register_page_request(req_id.clone(), PageDirection::Before);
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
        let Some(query) = self.composer.detect_completion_query(self.store.host_session_epoch) else {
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
            let marker_len = if before_cursor.ends_with(&format!("@\"{prefix}")) { 2u32 } else { 1u32 };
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
            return vec![AppCommand::QuerySearchDaemon { query: prefix, limit }];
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
    use crate::panels::ActiveMetisPanel;
    use metis_tui_protocol::{
        HistoryPagePayload, HostReadyPayload, NativeViewKind, RunStartedPayload, SnapshotKey,
        StreamKind, TurnAckPayload, TurnDisposition, ViewOpenPayload, ViewStatePatchPayload,
    };
    use metis_tui_render::{DiffEmitter, DiffOptions};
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
            st.apply_btw_stream_update(Some(chunk.into()), false, None, None, false);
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
        st.apply_btw_stream_update(Some("Fresh\nTail".into()), false, None, None, false);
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

    #[test]
    fn cutover_ui_contracts_entry_link_after_settled_thinking_mode_search_and_oversized_replies() {
        use metis_tui_protocol::{
            BlockDeltaPayload, DecisionKind, DecisionOpenPayload, Durability, EditorReadTextPayload,
            EntryLinkPayload, RunSettledPayload,
        };
        use metis_tui_widgets::ThinkingDisplayMode;

        let mut st = AppState::new("~/repo".into(), false);
        st.handle_host_envelope(WireEnvelope::control(
            None,
            Some(1),
            Message::RunSettled(RunSettledPayload {
                run_id: "r1".into(),
                aborted: false,
                will_retry: false,
                error: None,
                turn_count: 1,
                message_count: 1,
                tool_result_count: 0,
                stop_reason: Some("stop".into()),
            }),
        ));
        st.handle_host_envelope(WireEnvelope::data(
            None,
            Some(2),
            Message::BlockDelta(BlockDeltaPayload {
                run_id: "r1".into(),
                live_id: "r1:msg:2".into(),
                part_id: "0".into(),
                block_kind: "text".into(),
                offset: 0,
                delta: "late delta".into(),
            }),
        ));
        st.handle_host_envelope(WireEnvelope::data(
            None,
            Some(3),
            Message::EntryLink(EntryLinkPayload {
                entry_id: "e-persisted-2".into(),
                parent_id: None,
                live_id: Some("r1:msg:2".into()),
                entry_type: "message".into(),
                durability: Durability::Written,
                snapshot_leaf_id: Some("e-persisted-2".into()),
                store_generation: 1,
                user_text: None,
            }),
        ));
        assert!(st.store.doc.get_entry("e-persisted-2").is_some());
        assert!(st.store.doc.get_entry("r1:msg:2").is_none());

        st.set_thinking_mode(ThinkingDisplayMode::Peek);
        assert_eq!(st.store.thinking_mode, ThinkingDisplayMode::Peek);
        st.set_thinking_mode(ThinkingDisplayMode::Hidden);
        assert_eq!(st.store.thinking_mode, ThinkingDisplayMode::Hidden);

        st.handle_host_envelope(WireEnvelope::control(
            None,
            Some(4),
            Message::DecisionOpen(DecisionOpenPayload {
                request_id: "dec-big".into(),
                kind: DecisionKind::Input,
                title: "Big".into(),
                message: None,
                placeholder: None,
                prefill: Some("x".repeat(1_200_000)),
                options: Vec::new(),
                fields: Vec::new(),
                deadline_ms: None,
                blocked_kind: metis_tui_protocol::BlockedKind::Input,
                cancellable: true,
            }),
        ));
        let dec_cmds = st.handle_key_sequence("\r", KeyContext::default(), Instant::now());
        assert!(dec_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(env)
                if matches!(&env.message, Message::DecisionReply(r) if r.request_id == "dec-big" && r.cancelled)
        )));

        st.composer.set_text("\"".repeat(600_000));
        let ed_cmds = st.handle_host_envelope(WireEnvelope::control(
            None,
            Some(5),
            Message::EditorReadText(EditorReadTextPayload {
                request_id: "ed-big".into(),
            }),
        ));
        assert!(ed_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(env)
                if matches!(&env.message, Message::EditorReadTextReply(r) if r.request_id == "ed-big" && !r.text.is_empty())
                    && metis_tui_protocol::encode_json_line(env, metis_tui_protocol::DEFAULT_MAX_JSON_LINE_BYTES).is_ok()
        )));

        st.store.doc.register_body_request("bp-stale".into(), "asst-e1".into());
        st.store.doc.bump_viewport_generation();
        st.store.doc.apply_body_part_for_req(
            Some("bp-stale"),
            metis_tui_protocol::BodyPartResultPayload {
                entry_id: "asst-e1".into(),
                block_id: None,
                byte_offset: 0,
                total_bytes: 90,
                text: Some(r#"{"type":"message","message":{"role":"assistant","content":"stale"}}"#.into()),
                blob_id: None,
                eof: true,
                truncated: false,
            },
        );
        assert!(
            st.store
                .doc
                .entries()
                .iter()
                .find(|e| e.id == "asst-e1")
                .and_then(|e| e.hydrated.as_ref())
                .and_then(|h| h.fetched_body.as_ref())
                .is_none()
        );

        let mut vp_doc = crate::history::DocStore::new(1024 * 1024);
        let big_body = (0..35).map(|i| format!("line-{i}")).collect::<Vec<_>>().join("\n");
        for i in 0..7 {
            vp_doc.apply_tool_started(metis_tui_protocol::ToolStartedPayload {
                run_id: "r-vp".into(),
                live_id: format!("tc-{i}"),
                tool_call_id: format!("tc-{i}"),
                parent_tool_call_id: None,
                group_id: None,
                tool_name: "bash".into(),
                phase: metis_tui_protocol::ToolPhase::Executing,
                args_summary: Some("echo".into()),
                tool_summary: None,
                rendered_lines: None,
                rendered_width: None,
            });
            vp_doc.apply_tool_finished(metis_tui_protocol::ToolFinishedPayload {
                run_id: "r-vp".into(),
                live_id: format!("tc-{i}"),
                tool_call_id: format!("tc-{i}"),
                parent_tool_call_id: None,
                tool_name: "bash".into(),
                is_error: false,
                background: None,
                preview_text: big_body.clone(),
                truncated: false,
                body_ref: None,
                duration_ms: None,
                images: Vec::new(),
                diff: None,
                rendered_lines: None,
                rendered_width: None,
                codemode_groups: None,
                codemode_call_groups: None,
            });
        }
        let vp_theme = Theme::metis_default();
        vp_doc.ensure_all_entries_rendered(80, &vp_theme, true, ThinkingDisplayMode::Hidden);
        vp_doc.invalidate_all_renders();
        let prepared = vp_doc.prepare_viewport(80, 30, &vp_theme, false, ThinkingDisplayMode::Hidden);
        for idx in prepared.visible_entry_range.clone() {
            assert!(vp_doc.entries()[idx].rendered.is_some());
        }

        let mk_ready = |conn: &str| {
            WireEnvelope::control(
                None,
                None,
                Message::HostReady(metis_tui_protocol::HostReadyPayload {
                    snapshot: metis_tui_protocol::SnapshotKey {
                        connection_id: conn.into(),
                        session_id: "s-hib".into(),
                        ..sample_snapshot()
                    },
                    has_model: true,
                    needs_login: false,
                    project_trusted: true,
                    cwd: None,
                    diagnostics: Vec::new(),
                }),
            )
        };
        st.handle_host_envelope(mk_ready("c1"));
        assert_eq!(st.store.host_session_epoch, 1);
        let mk_speed = |seq: u64, tps: f64| {
            WireEnvelope::control(
                None,
                None,
                Message::Status(metis_tui_protocol::StatusPayload {
                    key: "metis:telemetry".into(),
                    text: Some(format!(
                        r#"{{"throughput":{{"seq":{seq},"outputTokens":100,"durationMs":1000,"tokensPerSecond":{tps},"kind":"calibrated"}}}}"#
                    )),
                }),
            )
        };
        st.handle_host_envelope(mk_speed(1, 100.0));
        st.handle_host_envelope(mk_speed(2, 100.0));
        st.handle_host_envelope(mk_ready("c2"));
        assert_eq!(st.store.host_session_epoch, 1);
        assert!(st.store.session_epoch >= 2);
        st.handle_host_envelope(mk_speed(1, 222.0));
        assert_eq!(st.store.footer_snapshot.speed.as_ref().map(|s| s.tokens_per_sec), Some(222.0));

        st.store.pending_steering.push("queued".into());
        st.handle_host_disconnected("peer_closed".into(), String::new());
        assert!(st.store.pending_steering.is_empty());
        let disc_cmds = st.handle_key_sequence(
            "\x1b[83;6u",
            KeyContext {
                kitty_active: true,
                is_windows_terminal: false,
            },
            Instant::now(),
        );
        assert!(!disc_cmds.iter().any(|c| matches!(c, AppCommand::SendEnvelope(_))));
    }
}
