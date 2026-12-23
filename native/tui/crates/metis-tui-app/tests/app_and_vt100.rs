use std::fs;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metis_tui_app::app::{
    AppCommand, AppState, ENV_METIS_CLIPBOARD_SINK, MAX_OSC52_RAW_BYTES, clamp_animation_deadline,
    copy_to_clipboard, process_stdin_events,
};
use metis_tui_app::cli::ENV_METIS_PI_CLI;
use metis_tui_app::history::{EntryImage, EntryKind};
use metis_tui_app::modals::{ActiveSelector, FocusTarget};
use metis_tui_app::panels::{ActiveMetisPanel, parse_subagent_widget_lines};
use metis_tui_tty::paste_burst::{FlushResult, PasteBurst};
use metis_tui_tty::stdin_buffer::StdinEvent;
use metis_tui_tty::writer::EnvLookup;
use metis_tui_protocol::{
    BlockedKind, BlockDeltaPayload, BootDecisionKind, BootDecisionOption, BootDecisionPayload,
    CompletionItem, CompletionResultPayload, CoordUnit, CycleDirection, DecisionClosePayload,
    DecisionField, DecisionKind, DecisionOpenPayload, DecisionOption, HistoryViewKind,
    HostReadyPayload, Message, NativeViewKind, ResponsePayload, RunSettledPayload,
    RunStartedPayload, SnapshotKey, StatusPayload, StreamKind, ToolFinishedPayload, ToolPhase,
    ToolPreviewPayload, ToolStartedPayload, TreeChildItem, TreeChildrenResultPayload,
    TurnAckPayload, TurnDisposition, ViewClosePayload, ViewOpenPayload, ViewStatePatchPayload,
    WidgetPayload, WidgetPlacement, WireEnvelope,
};
use metis_tui_render::{DiffEmitter, DiffOptions, SelectionExtractor, SelectionRange};
use metis_tui_tty::keys::KeyContext;
use metis_tui_tty::mouse::{MouseAction, MouseButton, MouseEvent, MouseModifiers, WheelScrollAccelerator};
use metis_tui_visual::{CellDimensions, ImageDimensions, PastedImageStore};
use metis_tui_widgets::{
    FileAutocompleteResult, FooterTarget, GitChangeSummary, QuestionData, QuestionMode,
    QuestionOption, QuestionParams, SKIP_TIMEOUT_MS, SearchFileCandidate, ServiceOutcome,
};
use serde_json::json;

fn sample_snapshot() -> SnapshotKey {
    SnapshotKey {
        connection_id: "conn-vt".into(),
        session_id: "sess-vt".into(),
        store_generation: 1,
        branch_view_epoch: 1,
        snapshot_leaf_id: None,
        view_kind: HistoryViewKind::Chat,
        projection_rev: 1,
    }
}

fn ready_app() -> AppState {
    let mut app = AppState::new("/repo/metis-pi".into(), false);
    let _ = app.handle_host_envelope(WireEnvelope::control(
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
    let _ = app.handle_host_envelope(WireEnvelope::data(
        Some("hopen-1".into()),
        Some(2),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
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
    app
}

#[test]
fn esc_focus_priority_routes_modal_overlay_selection_autocomplete_then_abort() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(3),
        Message::RunStarted(RunStartedPayload {
            run_id: "run-99".into(),
            session_id: "sess-vt".into(),
            stream_kind: StreamKind::Main,
        }),
    ));
    app.composer.set_text("/hel".into());
    app.composer.apply_completion_result(CompletionResultPayload {
        draft_rev: app.composer.draft_rev(),
        coord_unit: CoordUnit::Utf16CodeUnit,
        replace_start: 0,
        replace_end: 4,
        items: vec![CompletionItem {
            value: "/help".into(),
            label: "/help".into(),
            description: Some("Show help".into()),
            kind: Some("command".into()),
        }],
    });
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(4),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "btw-1".into(),
            kind: NativeViewKind::Btw,
            title: "Side chat".into(),
            generation: 1,
            state: json!({"lines": ["hello"]}),
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(5),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "dec-1".into(),
            kind: DecisionKind::Confirm,
            title: "Approve?".into(),
            message: Some("Run rm?".into()),
            options: Vec::new(),
            fields: Vec::new(),
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Permission,
            cancellable: true,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(6),
        Message::BootDecision(BootDecisionPayload {
            request_id: "boot-1".into(),
            boot_id: "b-1".into(),
            kind: BootDecisionKind::Trust,
            canonical_cwd: "/repo/metis-pi".into(),
            title: "Trust?".into(),
            message: None,
            options: vec![BootDecisionOption {
                id: "deny".into(),
                label: "Deny".into(),
                description: None,
                destructive: false,
            }],
            deadline_ms: None,
            blocked_kind: BlockedKind::Permission,
        }),
    ));

    assert_eq!(app.focus_target(), FocusTarget::BootModal);
    let c1 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(matches!(c1.as_slice(), [AppCommand::SendEnvelope(e)] if matches!(&e.message, Message::BootReply(r) if r.cancelled)));

    assert_eq!(app.focus_target(), FocusTarget::DecisionModal);
    let c2 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(matches!(
        c2.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::DecisionReply(r) if r.cancelled && r.confirmed == Some(false))
    ));

    assert_eq!(app.focus_target(), FocusTarget::OverlayView);
    let c3 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(!app.store.stopping_run);
    assert!(matches!(
        c3.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::Action(a) if a.target == "btw" && a.kind == "close")
    ));
    assert!(app.modals.overlays.is_empty());

    assert_eq!(app.focus_target(), FocusTarget::Autocomplete);
    let c4 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(c4.is_empty());
    assert!(app.composer.autocomplete.is_none());

    assert_eq!(app.focus_target(), FocusTarget::Composer);
    let c5 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(app.store.stopping_run);
    assert!(matches!(
        c5.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::TurnAbort(a) if a.target_run_id.as_deref() == Some("run-99"))
    ));
}

#[test]
fn active_selection_ctrl_c_copies_semantic_text_and_preserves_composer_draft() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    let mut wheel = WheelScrollAccelerator::default();

    app.store.record_user_prompt("u1".into(), "Please explain ownership".into());
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(10),
        Message::BlockDelta(BlockDeltaPayload {
            run_id: "r1".into(),
            live_id: "a1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "Rust ownership prevents data races.".into(),
        }),
    ));
    app.composer.set_text("keep my unsent draft".into());

    let frame = app.render_frame(80, 20);
    let tx = frame.geometry.transcript;
    let row_idx = app
        .last_transcript_rows
        .iter()
        .position(|r| r.plain_text().contains("Rust ownership"))
        .expect("assistant row visible");

    let y = tx.y + row_idx as u16;
    let x = tx.x + 6;
    let click = MouseEvent {
        action: MouseAction::Press,
        button: MouseButton::Left,
        x,
        y,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    app.handle_mouse(click, &mut wheel, now);
    app.handle_mouse(click, &mut wheel, now + Duration::from_millis(50));
    app.handle_mouse(click, &mut wheel, now + Duration::from_millis(100));
    assert!(app.selection.has_selection());

    let cmds = app.handle_key_sequence("\x03", ctx, now + Duration::from_millis(150));
    assert_eq!(
        cmds,
        vec![AppCommand::CopyToClipboard("Rust ownership prevents data races.".into())]
    );
    assert_eq!(app.composer.text(), "keep my unsent draft");
    assert!(!app.should_quit);
}

#[test]
fn disconnected_state_is_read_only_wipes_secrets_and_double_ctrl_c_exits() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    app.modals.open_selector(metis_tui_app::modals::ActiveSelector::AuthLogin(
        metis_tui_widgets::AuthLoginModal::api_key("openai", "Enter API key"),
    ));
    app.composer.set_text("pending prompt".into());
    app.handle_host_disconnected("peer_eof".into(), "node crashed".into());

    assert!(app.store.connection.is_disconnected());
    assert!(app.modals.selector.is_none(), "secret modal must close on disconnect");

    let submit_cmds = app.handle_key_sequence("\r", ctx, now);
    assert!(submit_cmds.is_empty());

    let c1 = app.handle_key_sequence("\x03", ctx, now);
    assert!(c1.is_empty());
    assert!(app.composer.is_empty());
    let c2 = app.handle_key_sequence("\x03", ctx, now + Duration::from_millis(200));
    assert_eq!(c2, vec![AppCommand::Quit { exit_dump: false }]);
    assert!(app.should_quit);
}

#[test]
fn vt100_full_frame_snapshots_render_transcript_tools_modals_and_mask_secrets() {
    let mut app = ready_app();
    let emitter = DiffEmitter::new(DiffOptions::default());

    app.store.record_user_prompt("u1".into(), "Check Cargo workspace".into());
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(10),
        Message::BlockDelta(BlockDeltaPayload {
            run_id: "r1".into(),
            live_id: "a1".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 0,
            delta: "Secret internal reasoning chain".into(),
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(11),
        Message::BlockDelta(BlockDeltaPayload {
            run_id: "r1".into(),
            live_id: "a1".into(),
            part_id: "1".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "All **four** crates compiled cleanly.".into(),
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(12),
        Message::ToolStarted(ToolStartedPayload {
            run_id: "r1".into(),
            live_id: "tc1".into(),
            tool_call_id: "tc1".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "bash".into(),
            phase: ToolPhase::Executing,
            args_summary: None,
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(13),
        Message::ToolPreview(ToolPreviewPayload {
            run_id: "r1".into(),
            live_id: "tc1".into(),
            tool_call_id: "tc1".into(),
            parent_tool_call_id: None,
            replace: true,
            preview_text: "test result: ok. 42 passed".into(),
            truncated: false,
            body_ref: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(14),
        Message::ToolFinished(ToolFinishedPayload {
            run_id: "r1".into(),
            live_id: "tc1".into(),
            tool_call_id: "tc1".into(),
            parent_tool_call_id: None,
            tool_name: "bash".into(),
            is_error: false,
            background: None,
            preview_text: "test result: ok. 42 passed".into(),
            truncated: false,
            body_ref: None,
            duration_ms: Some(120),
            images: Vec::new(),
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));

    let (buf1, ansi1) = app.render_ansi(None, 90, 26, &emitter);
    let mut vt = vt100::Parser::new(26, 90, 0);
    vt.process(ansi1.as_bytes());
    let screen1 = vt.screen().contents();
    assert!(screen1.contains("Check Cargo workspace"));
    assert!(screen1.contains("Thought"));
    assert!(!screen1.contains("Secret internal reasoning chain"));
    assert!(screen1.contains("compiled cleanly."));
    assert!(screen1.contains("Ran"));
    assert!(screen1.contains("42 passed"));
    assert!(screen1.contains("/repo/metis"));

    app.store.toggle_thinking_visible();
    let (buf2, ansi2) = app.render_ansi(Some(&buf1), 90, 26, &emitter);
    vt.process(ansi2.as_bytes());
    let screen2 = vt.screen().contents();
    assert!(screen2.contains("Secret internal reasoning chain"));

    let mut auth = metis_tui_widgets::AuthLoginModal::api_key("openai", "Enter API key");
    let _ = auth.handle_paste("sk-live-TOPSECRET-999");
    app.modals.open_selector(metis_tui_app::modals::ActiveSelector::AuthLogin(auth));
    let (buf3, ansi3) = app.render_ansi(Some(&buf2), 90, 26, &emitter);
    vt.process(ansi3.as_bytes());
    let screen3 = vt.screen().contents();
    assert!(screen3.contains("API key"));
    assert!(screen3.contains("•••••"));
    assert!(!screen3.contains("sk-live-TOPSECRET-999"));

    app.modals.close_selector();
    app.modals.decisions.push(metis_tui_app::modals::DecisionModal::new(DecisionOpenPayload {
        request_id: "form-1".into(),
        kind: DecisionKind::Form,
        title: "Deploy Config".into(),
        message: Some("Verify target".into()),
        options: Vec::new(),
        fields: vec![DecisionField {
            id: "env".into(),
            label: "Environment".into(),
            kind: "select".into(),
            required: true,
            secret: false,
            placeholder: None,
            default_value: None,
            options: vec![DecisionOption {
                id: "staging".into(),
                label: "Staging".into(),
                description: None,
                preview_markdown: None,
            }],
        }],
        prefill: None,
        placeholder: None,
        deadline_ms: None,
        blocked_kind: BlockedKind::Input,
        cancellable: true,
    }));
    let (_buf4, ansi4) = app.render_ansi(Some(&buf3), 90, 26, &emitter);
    vt.process(ansi4.as_bytes());
    let screen4 = vt.screen().contents();
    assert!(screen4.contains("Deploy Config"));
    assert!(screen4.contains("Staging"));

    app.modals.decisions.clear();
    let ctx = KeyContext::new(false, false);
    app.composer.set_text("hello world".into());
    let cmds = app.handle_key_sequence("\r", ctx, Instant::now());
    let req_id = match cmds.as_slice() {
        [AppCommand::SendEnvelope(e)] => e.id.clone(),
        other => panic!("expected TurnPrompt, got {other:?}"),
    };
    let _ = app.handle_host_envelope(WireEnvelope::control(
        req_id,
        Some(20),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Started,
            run_id: Some("r2".into()),
            error: None,
        }),
    ));
    assert!(app.composer.is_empty());
}

#[test]
fn metis_binary_non_interactive_passthrough_propagates_args_and_exit_code_without_ansi() {
    let bin = env!("CARGO_BIN_EXE_metis");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = std::env::temp_dir().join(format!("metis-bin-test-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let fake_pi = tmp_dir.join("fake-pi.mjs");
    fs::write(
        &fake_pi,
        "process.stdout.write(JSON.stringify(process.argv.slice(2)) + '\\n'); process.exit(42);\n",
    )
    .unwrap();

    let output = Command::new(bin)
        .env(ENV_METIS_PI_CLI, &fake_pi)
        .args(["-p", "hello world", "--offline", "--custom-flag"])
        .output()
        .expect("spawn metis binary");

    let _ = fs::remove_dir_all(&tmp_dir);

    assert_eq!(output.status.code(), Some(42));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains('\x1b'), "non-interactive passthrough must emit zero ANSI escapes");
    assert_eq!(
        stdout.trim(),
        r#"["-p","hello world","--offline","--custom-flag"]"#
    );
}

#[test]
fn paste_burst_has_zero_typing_hold_and_captures_unbracketed_multiline_paste_without_submitting() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let mut wheel = WheelScrollAccelerator::default();
    let mut burst = PasteBurst::new();
    let t0 = Instant::now();

    let cmds = process_stdin_events(
        &mut app,
        vec![StdinEvent::Data("a".into())],
        ctx,
        &mut wheel,
        &mut burst,
        t0,
    );
    assert!(cmds.is_empty());
    assert_eq!(app.composer.text(), "a", "single typed ASCII char must never be held 8ms");
    app.composer.clear();

    let mut ts = t0 + Duration::from_millis(50);
    let payload = "hello world\rsecond line\rthird line";
    for ch in payload.chars() {
        ts += Duration::from_millis(1);
        let emitted = process_stdin_events(
            &mut app,
            vec![StdinEvent::Data(ch.to_string())],
            ctx,
            &mut wheel,
            &mut burst,
            ts,
        );
        assert!(
            emitted.is_empty(),
            "unbracketed paste CR/LF must NEVER submit line 1 as TurnPrompt (got {emitted:?})"
        );
    }

    let flush_at = ts + PasteBurst::recommended_active_flush_delay() + Duration::from_millis(2);
    match burst.flush_if_due(flush_at) {
        FlushResult::Paste(pasted) => {
            assert_eq!(pasted, "hello world\nsecond line\nthird line");
            app.handle_paste(&pasted);
        }
        other => panic!("expected FlushResult::Paste, got {other:?}"),
    }
    assert_eq!(app.composer.text(), "hello world\nsecond line\nthird line");

    let trailing_cmds = process_stdin_events(
        &mut app,
        vec![StdinEvent::Data("\r".into())],
        ctx,
        &mut wheel,
        &mut burst,
        ts + Duration::from_millis(20),
    );
    assert!(trailing_cmds.is_empty());
    assert_eq!(app.composer.text(), "hello world\nsecond line\nthird line\n");
}

#[test]
fn clipboard_sink_writes_atomically_and_osc52_enforces_100kib_cap() {
    struct SingleEnv(Option<(String, String)>);
    impl EnvLookup for SingleEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0
                .as_ref()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = std::env::temp_dir().join(format!("metis-clip-test-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let sink_file = tmp_dir.join("clip.txt");
    let sink_env = SingleEnv(Some((
        ENV_METIS_CLIPBOARD_SINK.to_string(),
        sink_file.display().to_string(),
    )));

    let mut written_raw = Vec::new();
    copy_to_clipboard("atomic clipboard text", &sink_env, &mut |b| {
        written_raw.extend_from_slice(b);
        Ok(())
    })
    .expect("atomic sink write");
    assert_eq!(fs::read_to_string(&sink_file).unwrap(), "atomic clipboard text");
    let entries: Vec<_> = fs::read_dir(&tmp_dir).unwrap().collect();
    assert_eq!(entries.len(), 1);
    let _ = fs::remove_dir_all(&tmp_dir);

    let no_env = SingleEnv(None);
    copy_to_clipboard("hi", &no_env, &mut |b| {
        written_raw.extend_from_slice(b);
        Ok(())
    })
    .expect("small OSC 52");
    assert!(String::from_utf8_lossy(&written_raw).starts_with("\x1b]52;c;"));

    written_raw.clear();
    let oversized = "X".repeat(MAX_OSC52_RAW_BYTES + 1);
    let err = copy_to_clipboard(&oversized, &no_env, &mut |b| {
        written_raw.extend_from_slice(b);
        Ok(())
    })
    .expect_err("must reject > 100 KiB");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(written_raw.is_empty(), "oversized OSC 52 must emit zero bytes");
}

fn minimal_1x1_png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

#[test]
fn visual_pipeline_renders_latex_mermaid_kitty_image_with_occlusion_and_paste_cleanup() {
    let mut app = ready_app();
    app.store.doc.set_kitty_graphics(true);
    let ctx = KeyContext::new(false, false);
    let mut wheel = WheelScrollAccelerator::default();
    let mut burst = PasteBurst::new();
    let now = Instant::now();

    let _ = process_stdin_events(
        &mut app,
        vec![StdinEvent::Data("\x1b[6;18;9t".into())],
        ctx,
        &mut wheel,
        &mut burst,
        now,
    );
    assert_eq!(app.store.doc.cell_dims(), CellDimensions { width_px: 9, height_px: 18 });

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(1),
        Message::RunStarted(RunStartedPayload {
            run_id: "r-vis".into(),
            session_id: "sess-vt".into(),
            stream_kind: StreamKind::Main,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::BlockDelta(BlockDeltaPayload {
            run_id: "r-vis".into(),
            live_id: "a-vis".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 0,
            delta: "Hidden chain that must NEVER copy".into(),
        }),
    ));
    let md = "Equation:\n\n$$\\frac{a+b}{c}$$\n\n```mermaid\ngraph LR\n  Client --> Host\n```\n";
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(3),
        Message::BlockDelta(BlockDeltaPayload {
            run_id: "r-vis".into(),
            live_id: "a-vis".into(),
            part_id: "1".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: md.into(),
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(4),
        Message::RunSettled(RunSettledPayload {
            run_id: "r-vis".into(),
            aborted: false,
            will_retry: false,
            turn_count: 1,
            message_count: 1,
            tool_result_count: 0,
            stop_reason: Some("stop".into()),
            error: None,
        }),
    ));

    let png = minimal_1x1_png();
    let img_id = app.store.doc.allocate_image_id();
    let entry_img = EntryImage::from_raw(img_id, "image/png".into(), Some("shot.png".into()), Some(&png));
    app.store.doc.push_local_entry_with_images(
        "img-entry".into(),
        EntryKind::User,
        "Inspect screenshot".into(),
        vec![entry_img],
        false,
    );

    let emitter = DiffEmitter::new(DiffOptions::default());
    let (buf1, ansi1) = app.render_ansi(None, 100, 48, &emitter);
    let mut vt = vt100::Parser::new(48, 100, 0);
    vt.process(ansi1.as_bytes());
    let screen1 = vt.screen().contents();
    assert!(screen1.contains("Equation:"), "markdown heading visible; screen=\n{screen1}");
    assert!(screen1.contains("a+b") || screen1.contains("a + b"), "LaTeX 2D numerator rendered");
    assert!(screen1.contains("Client") && screen1.contains("Host"), "Mermaid nodes rendered");
    assert!(ansi1.contains("\x1b_G"), "Kitty graphics APC sequence emitted when unoccluded");

    let copied = SelectionExtractor::extract(
        &app.last_transcript_rows,
        SelectionRange::new(0, 0, app.last_transcript_rows.len().saturating_sub(1), 100),
    )
    .expect("extracted text");
    assert!(copied.contains("Equation:"));
    assert!(!copied.contains("Hidden chain that must NEVER copy"));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(5),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "btw-occ".into(),
            kind: NativeViewKind::Btw,
            title: "BTW".into(),
            generation: 1,
            state: json!({ "status": "idle" }),
        }),
    ));
    let frame2 = app.render_frame(100, 32);
    assert!(
        frame2.buffer.kitty_slots().is_empty(),
        "modal overlay covering image must strip occluded Kitty slot"
    );
    let _ = buf1;

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let paste_dir = std::env::temp_dir().join(format!("metis-paste-test-{}-{nanos}", std::process::id()));
    let store = PastedImageStore::new(paste_dir, true);
    let pasted = store
        .save_png(&png, ImageDimensions { width_px: 1, height_px: 1 })
        .expect("persist pasted png");
    let pasted_path = pasted.path.clone();
    assert!(pasted_path.exists());
    app.attach_pasted_image(pasted);
    assert_eq!(app.composer.attached_images().len(), 1);
    assert_eq!(app.composer.build_attachment_refs().len(), 1);
    store.cleanup();
    assert!(!pasted_path.exists(), "temp pasted PNG must be cleaned up on exit");
}

#[test]
fn codex_footer_working_shimmer_zero_idle_and_native_search_fallback() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let mut wheel = WheelScrollAccelerator::default();
    let t0 = Instant::now();

    assert_eq!(app.next_animation_interval(), None, "idle app must have ZERO timers");

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(1),
        Message::RunStarted(RunStartedPayload {
            run_id: "r-shim".into(),
            session_id: "sess-vt".into(),
            stream_kind: StreamKind::Main,
        }),
    ));
    assert_eq!(app.next_animation_interval(), Some(Duration::from_millis(32)));
    let (dirty, cmds) = app.tick_animations(t0 + Duration::from_millis(64));
    assert!(dirty);
    assert!(cmds.is_empty());

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::RunSettled(RunSettledPayload {
            run_id: "r-shim".into(),
            aborted: false,
            will_retry: false,
            turn_count: 1,
            message_count: 1,
            tool_result_count: 0,
            stop_reason: Some("stop".into()),
            error: None,
        }),
    ));
    assert_eq!(app.next_animation_interval(), None, "settled run must stop shimmer timer");

    app.apply_git_changes(ServiceOutcome::Ready(GitChangeSummary {
        branch: Some("feat/rust-tui".into()),
        additions: 42,
        deletions: 7,
        modified_files: 3,
    }));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::Status(StatusPayload {
            key: "metis-goal".into(),
            text: Some("Pursuing: Ship Rust TUI".into()),
        }),
    ));
    let emitter = DiffEmitter::new(DiffOptions::default());
    let (_, ansi) = app.render_ansi(None, 110, 24, &emitter);
    let mut vt = vt100::Parser::new(24, 110, 0);
    vt.process(ansi.as_bytes());
    let screen = vt.screen().contents();
    assert!(screen.contains("+42") && screen.contains("-7"));
    assert!(screen.contains("Ship Rust TUI"));
    app.store.footer.location_expanded = true;
    let (_, ansi_loc) = app.render_ansi(None, 110, 24, &emitter);
    let mut vt_loc = vt100::Parser::new(24, 110, 0);
    vt_loc.process(ansi_loc.as_bytes());
    assert!(vt_loc.screen().contents().contains("feat/rust-tui"));
    app.store.footer.location_expanded = false;
    let _ = app.render_ansi(None, 110, 24, &emitter);

    let goal_target = app
        .store
        .footer
        .hit_targets()
        .iter()
        .find(|t| t.value == FooterTarget::Goal)
        .expect("Goal hit target in CodexFooter")
        .rect;
    let press = MouseEvent {
        x: goal_target.x,
        y: goal_target.y,
        button: MouseButton::Left,
        action: MouseAction::Press,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let release = MouseEvent {
        action: MouseAction::Release,
        ..press
    };
    let _ = app.handle_mouse(press, &mut wheel, t0);
    let goal_cmds = app.handle_mouse(release, &mut wheel, t0);
    assert!(matches!(
        goal_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::Action(a) if a.target == "goal" && a.kind == "open")
    ));

    app.search_daemon_enabled = true;
    let _ = app.handle_key_sequence("@", ctx, t0);
    let q_cmds = app.handle_key_sequence("m", ctx, t0);
    assert!(matches!(
        q_cmds.as_slice(),
        [AppCommand::QuerySearchDaemon { query, .. }] if query == "m"
    ));
    app.set_pending_search_daemon_gen(1);
    let fb_none = app.apply_search_daemon_result(ServiceOutcome::Ready(FileAutocompleteResult {
        generation: 1,
        query: "m".into(),
        items: vec![SearchFileCandidate {
            relative_path: "src/main.rs".into(),
            git_status: "M".into(),
            total_frecency_score: 10,
        }],
        total_matched: 1,
        total_files: 1,
    }));
    assert!(fb_none.is_none());
    assert_eq!(
        app.composer.autocomplete.as_ref().unwrap().items[0].label,
        "main.rs"
    );
    assert_eq!(
        app.composer.autocomplete.as_ref().unwrap().items[0].description.as_deref(),
        Some("src/main.rs")
    );

    let _ = app.handle_key_sequence("a", ctx, t0);
    let fb_cmd = app.apply_search_daemon_result(ServiceOutcome::Unavailable("offline".into()));
    assert!(matches!(
        fb_cmd,
        Some(AppCommand::SendEnvelope(e)) if matches!(&e.message, Message::CompletionQuery(_))
    ));
}

#[test]
fn pi_selectors_slash_commands_bash_search_and_prompt_jumps() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let t0 = Instant::now();

    app.store.doc.push_local_entry("u1".into(), EntryKind::User, "First prompt alpha".into(), false);
    app.store.doc.push_local_entry(
        "a1".into(),
        EntryKind::Assistant,
        "Unique   Needle   Phrase\nSecond line".into(),
        false,
    );
    app.store.doc.push_local_entry("u2".into(), EntryKind::User, "Second prompt beta".into(), false);
    app.store.doc.push_local_entry("a2".into(), EntryKind::Assistant, "Latest assistant answer".into(), false);
    let _ = app.render_frame(90, 24);

    let m_cmds = app.handle_key_sequence("\x0c", ctx, t0);
    let req_id = match m_cmds.as_slice() {
        [AppCommand::SendEnvelope(e)] if matches!(&e.message, Message::ModelsList(_)) => {
            e.id.clone().expect("req id")
        }
        other => panic!("expected ModelsList, got {other:?}"),
    };
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(10),
        Message::Response(ResponsePayload {
            request_id: req_id,
            ok: true,
            result: Some(json!({
                "models": [
                    { "provider": "anthropic", "modelId": "claude-sonnet-4", "displayName": "Claude Sonnet 4" },
                    { "provider": "openai", "modelId": "gpt-5", "displayName": "GPT-5" }
                ]
            })),
            error: None,
        }),
    ));
    assert!(matches!(app.modals.selector, Some(ActiveSelector::Model(_))));
    let _ = app.handle_key_sequence("\x1b[B", ctx, t0);
    let sel_cmds = app.handle_key_sequence("\r", ctx, t0);
    assert!(matches!(
        sel_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::ModelSet(p) if p.provider == "openai" && p.model_id == "gpt-5")
    ));
    assert!(app.modals.selector.is_none());

    let cyc = app.handle_key_sequence("\x10", ctx, t0);
    assert!(matches!(
        cyc.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::ModelCycle(p) if p.direction == CycleDirection::Forward)
    ));
    let thk = app.handle_key_sequence("\x1b[Z", ctx, t0);
    assert!(matches!(
        thk.as_slice(),
        [AppCommand::SendEnvelope(e)] if matches!(&e.message, Message::ThinkingCycle(_))
    ));

    assert!(app.handle_key_sequence("\x1b", ctx, t0).is_empty());
    let tree_cmds = app.handle_key_sequence("\x1b", ctx, t0 + Duration::from_millis(120));
    assert!(matches!(app.modals.selector, Some(ActiveSelector::Tree(_))));
    assert!(matches!(
        tree_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)] if matches!(&e.message, Message::TreeChildren(_))
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(11),
        Message::TreeChildrenResult(TreeChildrenResultPayload {
            snapshot: sample_snapshot(),
            items: vec![TreeChildItem {
                entry_id: "u1".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("user".into()),
                timestamp: "2026-01-01T00:00:00Z".into(),
                label: Some("checkpoint".into()),
                preview: Some("First prompt alpha".into()),
                child_count: 1,
            }],
            next_cursor: None,
            has_more: false,
            window_complete: None,
        }),
    ));
    let _ = app.handle_key_sequence("\x1b", ctx, t0 + Duration::from_millis(200));
    assert!(app.modals.selector.is_none());

    let cp_cmds = app.handle_key_sequence("\x18", ctx, t0);
    assert!(matches!(
        cp_cmds.as_slice(),
        [AppCommand::CopyToClipboard(txt)] if txt.contains("Latest assistant answer")
    ));

    app.composer.set_text("!!echo hidden".into());
    let bash_cmds = app.handle_key_sequence("\r", ctx, t0);
    let bash_req = match bash_cmds.as_slice() {
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::Bash(b) if b.command == "echo hidden" && b.exclude_from_context) =>
        {
            e.id.clone().expect("bash req id")
        }
        other => panic!("expected Bash(exclude=true), got {other:?}"),
    };
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(12),
        Message::Response(ResponsePayload {
            request_id: bash_req,
            ok: true,
            result: Some(json!({ "output": "hidden-ok", "exitCode": 0, "durationMs": 5 })),
            error: None,
        }),
    ));
    assert!(app.active_bash_entry_id.is_none());

    let _ = app.handle_key_sequence("\x1b[70;6u", KeyContext::new(true, false), t0);
    assert!(app.modals.search.is_some());
    for ch in "unique needle".chars() {
        let _ = app.handle_key_sequence(&ch.to_string(), ctx, t0);
    }
    assert_eq!(app.modals.search.as_ref().unwrap().matches.len(), 1);
    let emitter = DiffEmitter::new(DiffOptions::default());
    let (_, ansi_search) = app.render_ansi(None, 90, 24, &emitter);
    let mut vt = vt100::Parser::new(24, 90, 0);
    vt.process(ansi_search.as_bytes());
    assert!(vt.screen().contents().contains("Find: unique needle"));
    let _ = app.handle_key_sequence("\x1b", ctx, t0);
    assert!(app.modals.search.is_none());

    let _ = app.handle_key_sequence("\x1b[1;5A", ctx, t0);
    let _ = app.handle_key_sequence("\x1b[1;5B", ctx, t0);
}

#[test]
fn metis_panels_questionnaire_btw_goal_judge_subagents_bgshell_condense_and_mcp() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let t0 = Instant::now();

    let q_params = QuestionParams {
        questions: vec![QuestionData {
            question: "Pick database?".into(),
            header: "DB".into(),
            options: vec![
                QuestionOption { label: "Postgres".into(), description: "Relational".into(), preview: Some("`pg`".into()) },
                QuestionOption { label: "SQLite".into(), description: "Embedded".into(), preview: None },
            ],
            multi_select: false,
        }],
        mode: QuestionMode::Skip,
    };
    let open_cmds = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "q-skip-1".into(),
            kind: DecisionKind::Questionnaire,
            title: "Question".into(),
            message: None,
            options: Vec::new(),
            fields: Vec::new(),
            prefill: Some(serde_json::to_string(&q_params).unwrap()),
            placeholder: None,
            deadline_ms: Some(SKIP_TIMEOUT_MS),
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    assert!(open_cmds.iter().any(|c| matches!(c, AppCommand::WriteTerminalRaw(s) if s == "\x07")));
    assert!(app.modals.questionnaire.is_some());
    assert_eq!(app.next_animation_interval(), Some(Duration::from_secs(1)));

    let _ = app.handle_key_sequence("n", ctx, t0);
    let _ = app.handle_key_sequence("h", ctx, t0);
    let _ = app.handle_key_sequence("i", ctx, t0);
    let ed_cmds = app.handle_key_sequence("\x07", ctx, t0);
    assert!(matches!(
        ed_cmds.as_slice(),
        [AppCommand::OpenExternalEditorForQuestionnaire { initial_value, .. }] if initial_value == "hi"
    ));

    let _ = app.handle_key_sequence("\x1d", ctx, t0);
    assert!(app.modals.questionnaire.as_ref().unwrap().collapsed);
    let _ = app.render_frame(100, 26);
    let _ = app.handle_key_sequence("\x1d", ctx, t0);
    assert!(!app.modals.questionnaire.as_ref().unwrap().collapsed);

    let (_, timeout_cmds) = app.tick_animations(t0 + Duration::from_millis(SKIP_TIMEOUT_MS + 1000));
    assert!(app.modals.questionnaire.is_none());
    assert!(matches!(
        timeout_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(
                &e.message,
                Message::DecisionReply(r)
                    if r.request_id == "q-skip-1" && r.cancelled && r.timed_out && r.confirmed == Some(false)
            )
    ));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(2),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "btw-1".into(),
            kind: NativeViewKind::Btw,
            title: "BTW".into(),
            generation: 1,
            state: json!({ "access": "read-only", "status": "idle", "lines": ["Hello BTW"] }),
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::ViewStatePatch(ViewStatePatchPayload {
            view_id: "btw-1".into(),
            generation: 2,
            patch: json!({ "access": "read-write" }),
        }),
    ));
    for ch in "check logs".chars() {
        let _ = app.handle_key_sequence(&ch.to_string(), ctx, t0);
    }
    let btw_cmds = app.handle_key_sequence("\r", ctx, t0);
    assert!(matches!(
        btw_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(
                &e.message,
                Message::Action(a) if a.target == "btw" && a.kind == "prompt" && a.payload["text"] == "check logs"
            )
    ));
    let _ = app.handle_key_sequence("\x1b", ctx, t0);

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(4),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "goal-1".into(),
            kind: NativeViewKind::Goal,
            title: "Ship TUI".into(),
            generation: 1,
            state: json!({ "id": "g1", "objective": "Ship TUI", "status": "active", "activeOpId": "op-judge-9" }),
        }),
    ));
    let cancel_cmds = app.handle_key_sequence("\x1b", ctx, t0);
    assert!(matches!(
        cancel_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::OpCancel(c) if c.target_request_id == "op-judge-9")
    ));
    assert!(!app.store.stopping_run);
    app.modals.overlays.clear();

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(5),
        Message::Widget(WidgetPayload {
            key: "metis-subagents".into(),
            lines: Some(vec![
                json!([{ "id": "ag-1", "name": "verifier", "state": "running", "toolUses": 2 }]).to_string(),
            ]),
            placement: WidgetPlacement::AboveEditor,
        }),
    ));
    assert_eq!(app.next_animation_interval(), Some(Duration::from_millis(100)));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(7),
        Message::Widget(WidgetPayload {
            key: "metis-condense-progress".into(),
            lines: Some(vec![json!({ "active": true, "phase": "tools", "completed": 3, "total": 5 }).to_string()]),
            placement: WidgetPlacement::AboveEditor,
        }),
    ));
    assert!(app.store.condense_progress.active);

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(8),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "mcp-1".into(),
            kind: NativeViewKind::Mcp,
            title: "MCP".into(),
            generation: 1,
            state: json!({ "servers": [{ "name": "github", "transport": "stdio", "status": "connected", "tools": ["list_prs"] }] }),
        }),
    ));
    assert!(matches!(
        app.modals.overlays.last().map(|o| &o.panel),
        Some(ActiveMetisPanel::Mcp(_))
    ));
    let mcp_cmds = app.handle_key_sequence("r", ctx, t0);
    assert!(matches!(
        mcp_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::Action(a) if a.target == "mcp" && a.kind == "reconnect")
    ));
    let _ = app.render_frame(100, 30);
}

#[test]
fn regression_idle_delta_epoch_deadline_and_animation_deadline_clamp() {
    let mut app = ready_app();
    let past = Instant::now() - Duration::from_secs(900);
    app.reset_animation_clock(past);
    assert_eq!(app.next_animation_interval(), None);

    let now_epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let epoch_deadline = now_epoch_ms + 45_000;
    let q_params = QuestionParams {
        questions: vec![QuestionData {
            question: "Deploy?".into(),
            header: "Deploy".into(),
            options: vec![
                QuestionOption { label: "Yes".into(), description: "Now".into(), preview: None },
                QuestionOption { label: "No".into(), description: "Later".into(), preview: None },
            ],
            multi_select: false,
        }],
        mode: QuestionMode::Skip,
    };
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "q-epoch-1".into(),
            kind: DecisionKind::Questionnaire,
            title: "Deploy".into(),
            message: None,
            options: Vec::new(),
            fields: Vec::new(),
            prefill: Some(serde_json::to_string(&q_params).unwrap()),
            placeholder: None,
            deadline_ms: Some(epoch_deadline),
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    let rem_init = app.modals.questionnaire.as_ref().unwrap().remaining_skip_ms().unwrap();
    assert!((40_000..=45_000).contains(&rem_init), "epoch deadline respected: {rem_init}ms");

    let t_now = Instant::now();
    let (_, cmds) = app.tick_animations(t_now + Duration::from_secs(1));
    assert!(cmds.is_empty(), "questionnaire must NOT time out on first tick after long idle");
    assert!(app.modals.questionnaire.is_some());
    let rem_after = app.modals.questionnaire.as_ref().unwrap().remaining_skip_ms().unwrap();
    assert!((39_000..rem_init).contains(&rem_after));

    let dl_1s = clamp_animation_deadline(None, t_now, Some(Duration::from_secs(1))).unwrap();
    let dl_32ms = clamp_animation_deadline(Some(dl_1s), t_now, Some(Duration::from_millis(32))).unwrap();
    assert_eq!(dl_32ms, t_now + Duration::from_millis(32));
    assert_eq!(clamp_animation_deadline(Some(dl_32ms), t_now, None), None);
}

#[test]
fn regression_metis_telemetry_populates_chrome_without_leaking_json() {
    let mut app = ready_app();
    let telemetry = json!({
        "revision": 3,
        "cwd": "/repo/metis-pi",
        "model": {
            "id": "claude-sonnet-4",
            "provider": "anthropic",
            "responseModel": "claude-sonnet-4-20250514",
            "thinkingLevel": "high",
            "contextWindow": 200000
        },
        "contextUsage": {
            "tokens": 42000,
            "contextWindow": 200000,
            "percent": 21.0,
            "source": "condense-estimate"
        },
        "sessionUsage": {
            "input": 12000,
            "output": 3400,
            "cacheRead": 8000,
            "cacheWrite": 1000,
            "costTotal": 0.1234
        },
        "cacheLastPct": 82.5,
        "throughput": {
            "outputTokens": 500,
            "durationMs": 5000,
            "tokensPerSecond": 100.0
        },
        "activeTools": [{ "toolCallId": "t1", "toolName": "bash", "isCodemode": false }],
        "activity": { "phase": "writing", "elapsedMs": 2500 }
    });
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::Status(StatusPayload {
            key: "metis:telemetry".into(),
            text: Some(telemetry.to_string()),
        }),
    ));

    assert!(app.store.statuses.iter().all(|(k, _)| k != "metis:telemetry"));
    assert!(app.store.footer_snapshot.extension_statuses.is_empty());
    assert_eq!(app.store.footer_snapshot.model_id.as_deref(), Some("claude-sonnet-4"));
    assert_eq!(app.store.footer_snapshot.routed_model_id.as_deref(), Some("claude-sonnet-4-20250514"));
    assert_eq!(app.store.footer_snapshot.thinking_level.as_deref(), Some("high"));
    assert_eq!(app.store.footer_snapshot.session_input_tokens, 12_000);
    assert_eq!(app.store.footer_snapshot.session_output_tokens, 3_400);
    assert_eq!(app.store.footer_snapshot.cache_hit_pct, Some(82.5));
    assert_eq!(app.store.footer_snapshot.cost_usd, Some(0.1234));
    assert_eq!(app.store.footer_snapshot.speed.unwrap().tokens_per_sec, 100.0);

    let emitter = DiffEmitter::new(DiffOptions::default());
    let (_, ansi) = app.render_ansi(None, 120, 24, &emitter);
    let mut vt = vt100::Parser::new(24, 120, 0);
    vt.process(ansi.as_bytes());
    let screen = vt.screen().contents();
    assert!(screen.contains("claude-sonnet-4"));
    assert!(!screen.contains("sessionUsage"), "raw telemetry JSON must NEVER leak to footer");
}

#[test]
fn regression_canonical_host_bridges_wire_contracts_all_panels() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let t0 = Instant::now();

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "q-canon-1".into(),
            kind: DecisionKind::Questionnaire,
            title: "Runtime".into(),
            message: None,
            options: Vec::new(),
            fields: vec![
                DecisionField {
                    id: "q:0".into(),
                    label: "Choose target?".into(),
                    kind: "single_select".into(),
                    required: false,
                    secret: false,
                    placeholder: Some("Type something.".into()),
                    default_value: Some(json!({ "header": "Target", "multiSelect": false, "allowCustom": true })),
                    options: vec![
                        DecisionOption { id: "Rust".into(), label: "Rust".into(), description: Some("Fast".into()), preview_markdown: None },
                        DecisionOption { id: "Node".into(), label: "Node".into(), description: Some("JS".into()), preview_markdown: None },
                    ],
                },
                DecisionField {
                    id: "global_note".into(),
                    label: "Global note".into(),
                    kind: "text".into(),
                    required: false,
                    secret: false,
                    placeholder: Some("Optional note".into()),
                    default_value: None,
                    options: Vec::new(),
                },
            ],
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    assert!(app.modals.questionnaire.is_some(), "global_note field must not break QuestionnaireModal");
    assert_eq!(app.modals.questionnaire.as_ref().unwrap().params.questions[0].header, "Target");
    let q_reply = app.handle_key_sequence("\r", ctx, t0);
    assert!(matches!(
        q_reply.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(
                &e.message,
                Message::DecisionReply(r)
                    if r.values.as_ref().and_then(|v| v["q:0"]["answer"].as_str()) == Some("Rust")
            )
    ));

    app.composer.set_text("/btw inspect logs".into());
    let btw_open = app.handle_key_sequence("\r", ctx, t0);
    let btw_req_id = match btw_open.as_slice() {
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::TurnPrompt(p) if p.text == "/btw inspect logs") =>
        {
            e.id.clone()
        }
        other => panic!("expected TurnPrompt for /btw, got {other:?}"),
    };
    assert!(app.modals.overlays.is_empty(), "/btw must not open a local generation:0 placeholder");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        btw_req_id,
        Some(2),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Handled,
            run_id: None,
            error: None,
        }),
    ));
    assert!(app.composer.is_empty());
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "btw".into(),
            kind: NativeViewKind::Btw,
            title: "BTW Side Chat".into(),
            generation: 1,
            state: json!({
                "open": true,
                "access": "read",
                "status": "Busy",
                "busy": true,
                "activeTools": ["read"],
                "thread": [{ "question": "Q1", "answer": "A1" }],
                "pendingQuestion": "inspect logs"
            }),
        }),
    ));
    assert_eq!(app.modals.overlays.len(), 1);
    assert_eq!(app.modals.overlays[0].generation, 1);
    if let ActiveMetisPanel::Btw(btw) = &app.modals.overlays[0].panel {
        assert!(btw.rows.iter().any(|r| r.plain_text().contains("A1")));
        assert!(btw.rows.iter().any(|r| r.plain_text().contains("inspect logs")));
    } else {
        panic!("expected BtwPanel");
    }
    let acc_cmds = app.handle_key_sequence("\x1bp", ctx, t0);
    assert!(matches!(
        acc_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(
                &e.message,
                Message::Action(a)
                    if a.target == "btw"
                        && a.generation == 1
                        && a.kind == "set_access"
                        && a.payload["access"] == "write"
            )
    ));
    let _ = app.handle_key_sequence("\x1b", ctx, t0);

    let parsed_lines = parse_subagent_widget_lines(&[
        "Subagents · 2 active".into(),
        "  worker-a · running · bash…".into(),
        "  +1 more active".into(),
    ]);
    assert_eq!(parsed_lines.len(), 1);
    assert_eq!(parsed_lines[0].name, "worker-a");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(5),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "agents".into(),
            kind: NativeViewKind::Agents,
            title: "Subagents".into(),
            generation: 1,
            state: json!({
                "open": true,
                "selectedAgentId": "ag-7",
                "agents": [{ "id": "ag-7", "name": "worker-a", "state": "needs_input" }],
                "notices": [{ "agentId": "ag-7", "uiRequestId": "ui-99" }],
                "inspection": { "agentId": "ag-7", "cursor": 4, "entries": ["line-from-pi-view"], "truncated": false, "loading": false }
            }),
        }),
    ));
    let _ = app.handle_key_sequence("a", ctx, t0);
    for ch in "yes".chars() {
        let _ = app.handle_key_sequence(&ch.to_string(), ctx, t0);
    }
    let ans_cmds = app.handle_key_sequence("\r", ctx, t0);
    assert!(matches!(
        ans_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(
                &e.message,
                Message::Action(a)
                    if a.target == "agents"
                        && a.kind == "answer"
                        && a.payload["agentId"] == "ag-7"
                        && a.payload["answer"] == "yes"
                        && a.payload["uiRequestId"] == "ui-99"
            )
    ));
    let _ = app.handle_key_sequence("\x1b", ctx, t0);

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(6),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "goal".into(),
            kind: NativeViewKind::Goal,
            title: "Goal".into(),
            generation: 1,
            state: json!({
                "open": true,
                "goal": { "id": "g-42", "objective": "Build static PIE", "status": "active" },
                "activeGateOpId": "op-gate-1"
            }),
        }),
    ));
    let gate_esc = app.handle_key_sequence("\x1b", ctx, t0);
    assert!(matches!(
        gate_esc.as_slice(),
        [AppCommand::SendEnvelope(e)] if matches!(&e.message, Message::OpCancel(c) if c.target_request_id == "op-gate-1")
    ));
    app.modals.overlays.clear();

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(7),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "goal_judge".into(),
            kind: NativeViewKind::Unknown("goal_judge".into()),
            title: "Goal Judge".into(),
            generation: 1,
            state: json!({
                "open": true,
                "activeJudgeOpId": null,
                "turns": [{ "turnId": "t-1", "verdict": "continue", "summaryLine": "Keep going", "reasoning": "Tests green" }]
            }),
        }),
    ));
    let judge_close = app.handle_key_sequence("\x1b", ctx, t0);
    assert!(matches!(
        judge_close.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::Action(a) if a.target == "goal_judge" && a.kind == "close")
    ));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(8),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "mcp".into(),
            kind: NativeViewKind::Mcp,
            title: "MCP".into(),
            generation: 1,
            state: json!({ "servers": [{ "name": "figma", "transport": "http", "status": "auth_required", "toolsCount": 6 }] }),
        }),
    ));
    if let Some(ActiveMetisPanel::Mcp(m)) = app.modals.overlays.last().map(|o| &o.panel) {
        assert_eq!(m.servers[0].tool_count, 6);
    } else {
        panic!("expected McpPanel");
    }
    let auth_cmds = app.handle_key_sequence("a", ctx, t0);
    assert!(matches!(
        auth_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::Action(a) if a.target == "mcp" && a.kind == "auth" && a.payload["server"] == "figma")
    ));
    let _ = app.handle_key_sequence("\x1b", ctx, t0);

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(9),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "pruner-form-1".into(),
            kind: DecisionKind::Form,
            title: "Pruner Settings".into(),
            message: None,
            options: Vec::new(),
            fields: vec![DecisionField {
                id: "protectedTools".into(),
                label: "Protected tools".into(),
                kind: "text".into(),
                required: false,
                secret: false,
                placeholder: None,
                default_value: Some(json!("bash, edit")),
                options: Vec::new(),
            }],
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    let save_cmds = app.handle_key_sequence("\x13", ctx, t0);
    assert!(matches!(
        save_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(
                &e.message,
                Message::DecisionReply(r)
                    if r.values.as_ref().and_then(|v| v["protectedTools"].as_str()) == Some("bash, edit")
            )
    ));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(10),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "pruner-form-2".into(),
            kind: DecisionKind::Form,
            title: "Pruner Settings".into(),
            message: None,
            options: Vec::new(),
            fields: Vec::new(),
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    assert!(!app.modals.overlays.is_empty());
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(11),
        Message::DecisionDismiss(DecisionClosePayload {
            request_id: "pruner-form-2".into(),
            reason: Some("cancelled".into()),
        }),
    ));
    assert!(app.modals.overlays.is_empty());

    app.search_daemon_enabled = true;
    let ctx_type = KeyContext::new(false, false);
    let mut type_cmds = Vec::new();
    for ch in "@main".chars() {
        let s = ch.to_string();
        type_cmds = app.handle_key_sequence(&s, ctx_type, Instant::now());
    }
    assert!(matches!(
        type_cmds.as_slice(),
        [AppCommand::QuerySearchDaemon { query, .. }] if query == "main"
    ));
}

#[test]
fn regression_extension_slash_commands_route_through_turn_prompt() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let mut wheel = WheelScrollAccelerator::default();
    let t0 = Instant::now();
    let mut seq = 1u64;

    let commands = [
        "/btw",
        "/btw summarize diff",
        "/goal",
        "/goal judge",
        "/mcp",
        "/mcp reload",
        "/pruner",
        "/pruner status",
        "/metis-subagents",
        "/agents",
    ];
    for cmd in commands {
        app.composer.set_text(cmd.into());
        let emitted = app.handle_key_sequence("\r", ctx, t0);
        let req_id = match emitted.as_slice() {
            [AppCommand::SendEnvelope(e)]
                if matches!(&e.message, Message::TurnPrompt(p) if p.text == cmd) =>
            {
                e.id.clone()
            }
            other => panic!("expected TurnPrompt for {cmd:?}, got {other:?}"),
        };
        assert!(
            app.modals.overlays.is_empty(),
            "{cmd} must not open a local generation:0 placeholder overlay"
        );
        seq += 1;
        let _ = app.handle_host_envelope(WireEnvelope::control(
            req_id,
            Some(seq),
            Message::TurnAck(TurnAckPayload {
                disposition: TurnDisposition::Handled,
                run_id: None,
                error: None,
            }),
        ));
        assert!(app.composer.is_empty(), "composer should clear on TurnAck::Handled for {cmd}");
    }

    let cases = [
        ("btw", NativeViewKind::Btw, "BTW Side Chat", 3u64, json!({ "open": true, "access": "read", "status": "Ready" })),
        (
            "goal",
            NativeViewKind::Goal,
            "Goal",
            4,
            json!({ "open": true, "goal": { "id": "g-1", "objective": "Ship", "status": "active" } }),
        ),
        (
            "mcp",
            NativeViewKind::Mcp,
            "MCP Servers",
            5,
            json!({ "open": true, "servers": [{ "name": "srv", "transport": "stdio", "status": "connected", "toolsCount": 2 }] }),
        ),
        (
            "agents",
            NativeViewKind::Agents,
            "Subagents",
            6,
            json!({ "open": true, "selectedAgentId": "ag-1", "agents": [{ "id": "ag-1", "name": "w1", "state": "running" }] }),
        ),
    ];
    for (view_id, kind, title, generation, state) in cases {
        seq += 1;
        let _ = app.handle_host_envelope(WireEnvelope::control(
            None,
            Some(seq),
            Message::ViewOpen(ViewOpenPayload {
                view_id: view_id.into(),
                kind: kind.clone(),
                title: title.into(),
                generation,
                state,
            }),
        ));
        let top = app.modals.overlays.last().expect("host view.open mounts overlay");
        assert_eq!(top.view_id, view_id);
        assert_eq!(top.generation, generation);
        match (&kind, &top.panel) {
            (NativeViewKind::Btw, ActiveMetisPanel::Btw(_))
            | (NativeViewKind::Goal, ActiveMetisPanel::Goal { .. })
            | (NativeViewKind::Mcp, ActiveMetisPanel::Mcp(_))
            | (NativeViewKind::Agents, ActiveMetisPanel::SubagentViewer { .. }) => {}
            other => panic!("unexpected panel for {view_id}: {other:?}"),
        }
        let close_cmds = app.handle_key_sequence("\x1b", ctx, t0);
        assert!(matches!(
            close_cmds.as_slice(),
            [AppCommand::SendEnvelope(e)]
                if matches!(
                    &e.message,
                    Message::Action(a) if a.target == view_id && a.generation == generation && a.kind == "close"
                )
        ));
        assert!(app.modals.overlays.is_empty());
    }

    seq += 1;
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(seq),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "pruner-reg-1".into(),
            kind: DecisionKind::Form,
            title: "Pruner Settings".into(),
            message: None,
            options: Vec::new(),
            fields: Vec::new(),
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    assert!(matches!(
        app.modals.overlays.last().map(|o| &o.panel),
        Some(ActiveMetisPanel::CondenseForm {
            decision_request_id: Some(id),
            ..
        }) if id == "pruner-reg-1"
    ));
    let cancel_pruner = app.handle_key_sequence("\x1b", ctx, t0);
    assert!(matches!(
        cancel_pruner.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::DecisionReply(r) if r.request_id == "pruner-reg-1" && r.cancelled)
    ));
    assert!(app.modals.overlays.is_empty());

    seq += 1;
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(seq),
        Message::Widget(WidgetPayload {
            key: "metis-subagents".into(),
            lines: Some(vec![
                json!([{ "id": "ag-click", "name": "worker-1", "state": "running", "toolUses": 1 }]).to_string(),
            ]),
            placement: WidgetPlacement::AboveEditor,
        }),
    ));
    let emitter = DiffEmitter::new(DiffOptions::default());
    let (_, ansi) = app.render_ansi(None, 100, 30, &emitter);
    let mut vt = vt100::Parser::new(30, 100, 0);
    vt.process(ansi.as_bytes());
    let ag_y = vt
        .screen()
        .contents()
        .lines()
        .position(|line| line.contains("worker-1"))
        .expect("worker-1 row rendered in SubagentWidget") as u16;
    let press = MouseEvent {
        x: 4,
        y: ag_y,
        button: MouseButton::Left,
        action: MouseAction::Press,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let release = MouseEvent {
        action: MouseAction::Release,
        ..press
    };
    let _ = app.handle_mouse(press, &mut wheel, t0);
    let click_cmds = app.handle_mouse(release, &mut wheel, t0);
    assert!(matches!(
        click_cmds.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(
                &e.message,
                Message::Action(a)
                    if a.target == "agents"
                        && a.kind == "inspect"
                        && a.payload["agentId"] == "ag-click"
            )
    ));
    assert!(matches!(
        app.modals.overlays.last().map(|o| &o.panel),
        Some(ActiveMetisPanel::SubagentViewer { .. })
    ));
}

#[test]
fn needs_login_starts_real_host_auth_transaction_and_never_fakes_success() {
    let mut app = AppState::new("/repo".into(), false);
    let ready_cmds = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::HostReady(HostReadyPayload {
            snapshot: sample_snapshot(),
            has_model: false,
            needs_login: true,
            project_trusted: true,
            cwd: None,
            diagnostics: vec![],
        }),
    ));
    let prov_req_id = ready_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::AuthListProviders(_)) => {
                e.id.clone()
            }
            _ => None,
        })
        .expect("needsLogin must request auth.list_providers");

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::Response(ResponsePayload {
            request_id: prov_req_id,
            ok: true,
            result: Some(json!({ "providers": [{ "id": "openai", "name": "OpenAI" }] })),
            error: None,
        }),
    ));

    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    let pick_cmds = app.handle_key_sequence("\r", ctx, now);
    let begin_req_id = pick_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e)
                if matches!(&e.message, Message::AuthLoginBegin(p) if p.provider == "openai") =>
            {
                e.id.clone()
            }
            _ => None,
        })
        .expect("selecting provider must send auth.login_begin");

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(4),
        Message::Response(ResponsePayload {
            request_id: begin_req_id,
            ok: true,
            result: Some(json!({
                "done": false,
                "loginId": "login-real-1",
                "provider": "openai",
                "mode": "api_key",
                "prompt": "Enter OpenAI API key:"
            })),
            error: None,
        }),
    ));

    for ch in "sk-test-999".chars() {
        let _ = app.handle_key_sequence(&ch.to_string(), ctx, now);
    }
    let submit_cmds = app.handle_key_sequence("\r", ctx, now);
    let reply_req_id = submit_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e)
                if matches!(
                    &e.message,
                    Message::AuthLoginReply(r)
                        if r.login_id == "login-real-1"
                            && r.value.as_deref() == Some("sk-test-999")
                ) =>
            {
                e.id.clone()
            }
            _ => None,
        })
        .expect("submitting API key must send tracked auth.login_reply with host login_id");
    assert!(
        !app.store
            .notifications
            .iter()
            .any(|n| n.message.contains("submitted") || n.message.contains("Logged in"))
    );

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(5),
        Message::Response(ResponsePayload {
            request_id: reply_req_id,
            ok: true,
            result: Some(json!({
                "done": true,
                "provider": "openai",
                "model": { "provider": "openai", "modelId": "gpt-5.4" }
            })),
            error: None,
        }),
    ));
    assert!(app.modals.selector.is_none());
    assert_eq!(app.store.footer_snapshot.model_id.as_deref(), Some("gpt-5.4"));
    assert!(app.store.notifications.iter().any(|n| n.message.contains("Logged in to openai")));
}

#[test]
fn scrolling_back_to_evicted_history_entry_rehydrates_via_body_part_and_renders_readable_text() {
    let mut app = ready_app();
    app.store.doc = metis_tui_app::history::DocStore::new(4 * 1024);
    let ready_cmds = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(10),
        Message::HostReady(HostReadyPayload {
            snapshot: sample_snapshot(),
            has_model: true,
            needs_login: false,
            project_trusted: true,
            cwd: None,
            diagnostics: vec![],
        }),
    ));
    let (hopen_id, hopen_gen) = ready_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::HistoryOpen(p) => Some((e.id.clone(), p.viewport_generation)),
                _ => None,
            },
            _ => None,
        })
        .expect("HostReady must emit HistoryOpen");
    let items: Vec<metis_tui_protocol::HistoryItem> = (0..30)
        .map(|i| metis_tui_protocol::HistoryItem {
            entry_id: format!("ev-{i:02}"),
            parent_id: (i > 0).then(|| format!("ev-{:02}", i - 1)),
            entry_type: "message".into(),
            role: Some("assistant".into()),
            timestamp: "2026-01-01T00:00:00Z".into(),
            custom_type: None,
            tool_call_id: None,
            parent_tool_call_id: None,
            group_key: None,
            preview_text: Some(format!("Evictable entry {i:02}: {}", "X".repeat(600))),
            body: Some(json!({
                "message": { "role": "assistant", "content": format!("Evictable entry {i:02}: {}", "X".repeat(600)) }
            })),
            truncated: false,
            oversized: false,
            raw_bytes: 700,
            body_ref: None,
        })
        .collect();
    let _ = app.handle_host_envelope(WireEnvelope::data(
        hopen_id,
        Some(11),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items,
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 11,
            active_run_ids: vec![],
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: hopen_gen,
        }),
    ));
    let emitter = DiffEmitter::new(DiffOptions::default());
    let _ = app.render_ansi(None, 80, 14, &emitter);
    assert!(app.store.doc.entries()[0].is_dehydrated());

    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    let mut requested_ev00 = false;
    for _ in 0..80 {
        let cmds = app.handle_key_sequence("\x1b[5~", ctx, now);
        for cmd in cmds {
            if let AppCommand::SendEnvelope(e) = cmd
                && let Message::BodyPart(req) = e.message
                && req.entry_id == "ev-00"
            {
                requested_ev00 = true;
            }
        }
        if requested_ev00 {
            break;
        }
    }
    assert!(requested_ev00, "scrolling back must request body.part for evicted ev-00");

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(12),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "ev-00".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: 34,
            text: Some("Rehydrated readable entry 00 text!".into()),
            blob_id: None,
            eof: true,
            truncated: false,
        }),
    ));
    let _ = app.render_ansi(None, 80, 14, &emitter);
    let dump = app.store.doc.plain_transcript_dump(200);
    assert!(dump.contains("Rehydrated readable entry 00 text!"));
    assert!(!dump.contains("[ev-00 dehydrated"));
}

#[test]
fn async_device_code_completion_closes_login_modal_and_updates_model_without_esc() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    app.composer.set_text("/login github-copilot".into());
    let cmds = app.handle_key_sequence("\r", ctx, now);
    let begin_id = cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::AuthLoginBegin(_)) => e.id.clone(),
            _ => None,
        })
        .expect("/login must emit auth.login_begin");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(20),
        Message::Response(ResponsePayload {
            request_id: begin_id,
            ok: true,
            result: Some(json!({
                "done": false,
                "loginId": "login-dc-9",
                "provider": "github-copilot",
                "mode": "device_code",
                "userCode": "WXYZ-9999",
                "verificationUrl": "https://github.com/login/device"
            })),
            error: None,
        }),
    ));
    assert!(matches!(app.modals.selector, Some(ActiveSelector::AuthLogin(_))));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(21),
        Message::Response(ResponsePayload {
            request_id: "auth-done:login-dc-9".into(),
            ok: true,
            result: Some(json!({
                "done": true,
                "provider": "github-copilot",
                "model": { "provider": "github-copilot", "modelId": "gpt-4.1" }
            })),
            error: None,
        }),
    ));
    assert!(app.modals.selector.is_none());
    assert_eq!(app.store.footer_snapshot.model_id.as_deref(), Some("gpt-4.1"));
}

#[test]
fn rehydration_preserves_user_link_tool_status_and_drains_visible_viewport_in_one_jump() {
    let mut app = ready_app();
    app.store.doc = metis_tui_app::history::DocStore::new(4 * 1024);
    let ready_cmds = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(30),
        Message::HostReady(HostReadyPayload {
            snapshot: sample_snapshot(),
            has_model: true,
            needs_login: false,
            project_trusted: true,
            cwd: None,
            diagnostics: vec![],
        }),
    ));
    let (hopen_id, hopen_gen) = ready_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::HistoryOpen(p) => Some((e.id.clone(), p.viewport_generation)),
                _ => None,
            },
            _ => None,
        })
        .expect("HostReady must emit HistoryOpen");

    let mut items = Vec::new();
    for i in 0..24 {
        let is_fail_tool = i == 1;
        items.push(metis_tui_protocol::HistoryItem {
            entry_id: format!("h-{i:02}"),
            parent_id: (i > 0).then(|| format!("h-{:02}", i - 1)),
            entry_type: "message".into(),
            role: Some(if is_fail_tool { "toolResult" } else { "assistant" }.into()),
            timestamp: "2026-01-01T00:00:00Z".into(),
            custom_type: None,
            tool_call_id: is_fail_tool.then(|| "tc-fail".into()),
            parent_tool_call_id: None,
            group_key: None,
            preview_text: Some(format!("Entry {i:02} {}", "Q".repeat(500))),
            body: Some(if is_fail_tool {
                json!({
                    "id": "h-01",
                    "type": "message",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "tc-fail",
                        "toolName": "bash",
                        "isError": true,
                        "details": { "command": "false", "exitCode": 1 },
                        "content": [{ "type": "text", "text": "bash stderr: failed cleanly" }]
                    }
                })
            } else {
                json!({
                    "id": format!("h-{i:02}"),
                    "type": "message",
                    "message": { "role": "assistant", "content": format!("Line {i:02} {}", "Q".repeat(500)) }
                })
            }),
            truncated: false,
            oversized: false,
            raw_bytes: 600,
            body_ref: None,
        });
    }
    let _ = app.handle_host_envelope(WireEnvelope::data(
        hopen_id,
        Some(31),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items,
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 31,
            active_run_ids: vec![],
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: hopen_gen,
        }),
    ));

    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    app.composer.set_text("Persist and rehydrate my user prompt".into());
    let prompt_cmds = app.handle_key_sequence("\r", ctx, now);
    let prompt_req_id = prompt_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .expect("composer enter must emit turn.prompt");
    let prompt_live_id = format!("local-{prompt_req_id}");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(prompt_req_id),
        Some(32),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Started,
            run_id: Some("r-u".into()),
            error: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(33),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some(prompt_live_id),
            entry_id: "persisted-user-99".into(),
            parent_id: Some("h-23".into()),
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("persisted-user-99".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    assert!(app.store.doc.entries().iter().any(|e| e.id == "persisted-user-99"));

    let emitter = DiffEmitter::new(DiffOptions::default());
    let _ = app.render_ansi(None, 80, 26, &emitter);
    assert!(app.store.doc.entries()[0].is_dehydrated());
    assert!(app.store.doc.entries()[1].is_dehydrated());

    let mut wheel = WheelScrollAccelerator::default();
    let click_top = MouseEvent {
        x: app.last_geometry.scrollbar.x,
        y: app.last_geometry.scrollbar.y,
        button: MouseButton::Left,
        action: MouseAction::Press,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let mut pending = app.handle_mouse(click_top, &mut wheel, now);
    let mut seq = 40u64;
    let mut seen_ids = Vec::new();
    while !pending.is_empty() {
        let batch = std::mem::take(&mut pending);
        for cmd in batch {
            if let AppCommand::SendEnvelope(e) = cmd
                && let Message::BodyPart(req) = e.message
            {
                seen_ids.push(req.entry_id.clone());
                seq += 1;
                let payload_text = if req.entry_id == "h-01" {
                    json!({
                        "id": "h-01",
                        "type": "message",
                        "message": {
                            "role": "toolResult",
                            "toolCallId": "tc-fail",
                            "toolName": "bash",
                            "isError": true,
                            "details": { "command": "false", "exitCode": 1 },
                            "content": [{ "type": "text", "text": "bash stderr: failed cleanly" }]
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "id": req.entry_id,
                        "type": "message",
                        "message": { "role": "assistant", "content": format!("Restored {}", req.entry_id) }
                    })
                    .to_string()
                };
                pending.extend(app.handle_host_envelope(WireEnvelope::data(
                    e.id,
                    Some(seq),
                    Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
                        entry_id: req.entry_id,
                        block_id: None,
                        byte_offset: 0,
                        total_bytes: payload_text.len() as u64,
                        text: Some(payload_text),
                        blob_id: None,
                        eof: true,
                        truncated: false,
                    }),
                )));
            }
        }
    }
    assert!(seen_ids.len() >= 10, "single jump must drain all visible entries across batches");
    assert_eq!(seen_ids[0], "h-00", "visible entries must be requested before overscan");
    let tool_entry = app.store.doc.entries().iter().find(|e| e.id == "h-01").unwrap();
    let card = &tool_entry.hydrated.as_ref().unwrap().tool_card.as_ref().unwrap().card;
    assert_eq!(card.tool_name, "bash");
    assert!(matches!(card.status, metis_tui_widgets::ToolCardStatus::Failed { exit_code: Some(1), .. }));
    assert_eq!(card.output_preview, "bash stderr: failed cleanly");
}

#[test]
fn resume_selector_paginates_and_disables_unimplemented_mutations() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    app.composer.set_text("/resume".into());
    let open_cmds = app.handle_key_sequence("\r", ctx, now);
    let req1 = open_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::SessionList(p) => {
                    assert_eq!(p.params["scope"], "local");
                    e.id.clone()
                }
                _ => None,
            },
            _ => None,
        })
        .expect("/resume must send local session.list");
    let page2_cmds = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(50),
        Message::Response(ResponsePayload {
            request_id: req1,
            ok: true,
            result: Some(json!({
                "sessions": [{ "sessionId": "s-1", "path": "/tmp/s-1.jsonl", "cwd": "/repo/metis-pi", "messageCount": 2, "preview": "First" }],
                "hasMore": true,
                "nextCursor": "1",
                "capabilities": { "rename": false, "delete": false }
            })),
            error: None,
        }),
    ));
    let req2 = page2_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::SessionList(p) => {
                    assert_eq!(p.params["scope"], "local");
                    assert_eq!(p.params["cursor"], "1");
                    e.id.clone()
                }
                _ => None,
            },
            _ => None,
        })
        .expect("hasMore must request next local session.list page");
    let tab_cmds = app.handle_key_sequence("\t", ctx, now);
    assert!(
        tab_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e)
                if matches!(&e.message, Message::OpCancel(p) if p.target_request_id == req2)
        )),
        "switching to global mid-pagination must cancel in-flight local page"
    );
    let req_global = tab_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::SessionList(p) => {
                    assert_eq!(p.params["scope"], "global");
                    e.id.clone()
                }
                _ => None,
            },
            _ => None,
        })
        .expect("Tab to global must request global session.list");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(51),
        Message::Response(ResponsePayload {
            request_id: req2,
            ok: true,
            result: Some(json!({
                "sessions": [{
                    "sessionId": "s-stale", "path": "/tmp/s-stale.jsonl",
                    "cwd": "/repo/metis-pi", "messageCount": 1, "preview": "Stale"
                }],
                "hasMore": false,
                "capabilities": { "rename": false, "delete": false }
            })),
            error: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(52),
        Message::Response(ResponsePayload {
            request_id: req_global,
            ok: true,
            result: Some(json!({
                "sessions": [
                    {
                        "sessionId": "s-1", "path": "/tmp/s-1.jsonl",
                        "cwd": "/repo/metis-pi", "messageCount": 2, "preview": "First", "isLocal": true
                    },
                    {
                        "sessionId": "s-other", "path": "/tmp/s-other.jsonl",
                        "cwd": "/repo/other", "messageCount": 3, "preview": "Other", "isLocal": false
                    }
                ],
                "hasMore": false,
                "capabilities": { "rename": false, "delete": false }
            })),
            error: None,
        }),
    ));

    let _ = app.handle_key_sequence("\x12", ctx, now);
    let _ = app.handle_key_sequence("\x04", ctx, now);
    if let Some(ActiveSelector::Resume(r)) = &app.modals.selector {
        assert_eq!(r.sessions.len(), 2);
        assert!(r.sessions.iter().any(|s| s.session_id == "s-other"));
        assert!(!r.sessions.iter().any(|s| s.session_id == "s-stale"));
        assert!(!r.mutations_enabled);
        assert!(!r.is_confirming_delete());
    } else {
        panic!("expected ResumeSelector open");
    }
}

#[test]
fn queued_prompt_tree_descendants_and_ctrl_o_tool_body_fetch_all_work_end_to_end() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    app.composer.set_text("Queued follow-up prompt".into());
    let q_cmds = app.handle_key_sequence("\r", ctx, now);
    let q_id = q_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .expect("composer enter emits turn.prompt");
    let q_live_id = format!("local-{q_id}");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(q_id),
        Some(60),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Queued,
            run_id: None,
            error: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(61),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some(q_live_id),
            entry_id: "queued-user-1".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("queued-user-1".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    let dump = app.store.doc.plain_transcript_dump(50);
    assert!(dump.contains("Queued follow-up prompt"));

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(62),
        Message::ToolStarted(ToolStartedPayload {
            run_id: "r-exp".into(),
            live_id: "tc-big".into(),
            tool_call_id: "tc-big".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "bash".into(),
            phase: ToolPhase::Executing,
            args_summary: Some("cat big.log".into()),
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(63),
        Message::ToolFinished(ToolFinishedPayload {
            run_id: "r-exp".into(),
            live_id: "tc-big".into(),
            tool_call_id: "tc-big".into(),
            parent_tool_call_id: None,
            tool_name: "bash".into(),
            is_error: false,
            background: None,
            preview_text: "prefix only...".into(),
            truncated: true,
            body_ref: Some(metis_tui_protocol::BodyRef {
                entry_id: "tool-entry-1".into(),
                block_id: None,
                total_bytes: 9000,
                mime_type: None,
            }),
            duration_ms: Some(12),
            images: Vec::new(),
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(64),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some("tc-big".into()),
            entry_id: "tool-entry-1".into(),
            parent_id: Some("queued-user-1".into()),
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("tool-entry-1".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    let expand_cmds = app.handle_key_sequence("\x0f", ctx, now);
    let body_req = expand_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::BodyPart(req) => Some(req.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("Ctrl+O must request body.part for truncated tool output");
    assert_eq!(body_req.entry_id, "tool-entry-1");
    let full_json = json!({
        "id": "tool-entry-1",
        "type": "message",
        "message": {
            "role": "toolResult",
            "toolCallId": "tc-big",
            "toolName": "bash",
            "content": [{ "type": "text", "text": "FULL EXPANDED TOOL BODY" }]
        }
    })
    .to_string();
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(65),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "tool-entry-1".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: full_json.len() as u64,
            text: Some(full_json),
            blob_id: None,
            eof: true,
            truncated: false,
        }),
    ));
    let t_entry = app.store.doc.entries().iter().find(|e| e.id == "tool-entry-1").unwrap();
    let t_card = t_entry.hydrated.as_ref().unwrap().tool_card.as_ref().unwrap();
    assert_eq!(t_card.fetched_text.as_deref(), Some("FULL EXPANDED TOOL BODY"));

    app.composer.set_text("/tree".into());
    let _ = app.handle_key_sequence("\r", ctx, now);
    let root_cmds = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(66),
        Message::TreeChildrenResult(TreeChildrenResultPayload {
            snapshot: sample_snapshot(),
            items: vec![TreeChildItem {
                entry_id: "root-1".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("user".into()),
                timestamp: "2026-01-01T00:00:00Z".into(),
                label: None,
                preview: Some("Root prompt".into()),
                child_count: 1,
            }],
            next_cursor: None,
            has_more: false,
            window_complete: None,
        }),
    ));
    assert!(root_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(&e.message, Message::TreeChildren(r) if r.parent_id.as_deref() == Some("root-1"))
    )));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(67),
        Message::TreeChildrenResult(TreeChildrenResultPayload {
            snapshot: sample_snapshot(),
            items: vec![TreeChildItem {
                entry_id: "child-2".into(),
                parent_id: Some("root-1".into()),
                entry_type: "message".into(),
                role: Some("assistant".into()),
                timestamp: "2026-01-01T00:00:01Z".into(),
                label: None,
                preview: Some("Child answer".into()),
                child_count: 0,
            }],
            next_cursor: None,
            has_more: false,
            window_complete: None,
        }),
    ));
    if let Some(ActiveSelector::Tree(tree)) = &app.modals.selector {
        assert!(tree.nodes.len() >= 2);
        assert_eq!(tree.nodes[0].entry_id, "root-1");
        assert_eq!(tree.nodes[0].depth, 0);
        assert_eq!(tree.nodes[1].entry_id, "child-2");
        assert_eq!(tree.nodes[1].depth, 1);
    } else {
        panic!("expected TreeSelector open with descendants");
    }
}

#[test]
fn round3_user_link_ignores_system_and_handles_both_orderings() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    app.composer.set_text("First prompt after system".into());
    let cmds1 = app.handle_key_sequence("\r", ctx, now);
    let req1 = cmds1
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .unwrap();
    let live1 = format!("local-{req1}");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(req1),
        Some(10),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Started,
            run_id: Some("r-sys-1".into()),
            error: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(11),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: None,
            entry_id: "sys-entry-1".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("sys-entry-1".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    assert!(!app.store.doc.entries().iter().any(|e| e.id == "sys-entry-1"));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(12),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some(live1),
            entry_id: "user-entry-1".into(),
            parent_id: Some("sys-entry-1".into()),
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("user-entry-1".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    assert!(app.store.doc.entries().iter().any(|e| e.id == "user-entry-1"));

    app.composer.set_text("Second prompt link before ack".into());
    let cmds2 = app.handle_key_sequence("\r", ctx, now);
    let req2 = cmds2
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .unwrap();
    let live2 = format!("local-{req2}");
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(13),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some(live2),
            entry_id: "user-entry-2".into(),
            parent_id: Some("user-entry-1".into()),
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("user-entry-2".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(req2),
        Some(14),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Started,
            run_id: Some("r-sys-2".into()),
            error: None,
        }),
    ));
    assert!(app.store.doc.entries().iter().any(|e| e.id == "user-entry-2"));
    let dump = app.store.doc.plain_transcript_dump(50);
    assert!(dump.contains("First prompt after system"));
    assert!(dump.contains("Second prompt link before ack"));
}

#[test]
fn round3_multichunk_body_part_reassembles_png_and_failed_tool_and_hydrates_assistant_tool_calls() {
    let mut app = ready_app();
    let png_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, minimal_1x1_png());
    let items = vec![
        metis_tui_protocol::HistoryItem {
            entry_id: "u-img".into(),
            parent_id: None,
            entry_type: "message".into(),
            role: Some("user".into()),
            timestamp: "2026-01-01T00:00:00Z".into(),
            custom_type: None,
            tool_call_id: None,
            parent_tool_call_id: None,
            group_key: None,
            preview_text: None,
            body: None,
            truncated: true,
            oversized: false,
            raw_bytes: 160_000,
            body_ref: Some(metis_tui_protocol::BodyRef {
                entry_id: "u-img".into(),
                block_id: None,
                total_bytes: 160_000,
                mime_type: None,
            }),
        },
        metis_tui_protocol::HistoryItem {
            entry_id: "a-tc".into(),
            parent_id: Some("u-img".into()),
            entry_type: "message".into(),
            role: Some("assistant".into()),
            timestamp: "2026-01-01T00:00:01Z".into(),
            custom_type: None,
            tool_call_id: Some("tc-1".into()),
            parent_tool_call_id: None,
            group_key: None,
            preview_text: None,
            body: Some(json!({
                "id": "a-tc",
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "Inspecting target file now." },
                        { "type": "toolCall", "id": "tc-1", "name": "read", "arguments": { "path": "src/lib.rs" } }
                    ]
                }
            })),
            truncated: false,
            oversized: false,
            raw_bytes: 256,
            body_ref: None,
        },
        metis_tui_protocol::HistoryItem {
            entry_id: "t-fail".into(),
            parent_id: Some("a-tc".into()),
            entry_type: "message".into(),
            role: Some("toolResult".into()),
            timestamp: "2026-01-01T00:00:02Z".into(),
            custom_type: None,
            tool_call_id: Some("tc-1".into()),
            parent_tool_call_id: None,
            group_key: None,
            preview_text: None,
            body: None,
            truncated: true,
            oversized: false,
            raw_bytes: 140_000,
            body_ref: Some(metis_tui_protocol::BodyRef {
                entry_id: "t-fail".into(),
                block_id: None,
                total_bytes: 140_000,
                mime_type: None,
            }),
        },
    ];
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(20),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items,
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 20,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        }),
    ));

    assert!(app.store.doc.entries()[0].is_dehydrated());
    let asst = app.store.doc.entries()[1].hydrated.as_ref().unwrap();
    assert!(asst.blocks.iter().any(|b| b.text.contains("Inspecting target file now.")));
    assert_eq!(asst.child_tools.len(), 1);
    assert!(app.store.doc.entries()[2].is_dehydrated());

    let user_json = json!({
        "id": "u-img",
        "type": "message",
        "message": {
            "role": "user",
            "content": [
                { "type": "text", "text": "See attached screenshot" },
                { "type": "image", "mimeType": "image/png", "data": png_b64 }
            ]
        }
    })
    .to_string();
    let mid_u = user_json.len() / 2;
    let c1 = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(21),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "u-img".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: user_json.len() as u64,
            text: Some(user_json[..mid_u].to_string()),
            blob_id: None,
            eof: false,
            truncated: true,
        }),
    ));
    assert!(app.store.doc.entries()[0].is_dehydrated());
    assert!(c1.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(&e.message, Message::BodyPart(r) if r.entry_id == "u-img" && r.byte_offset == mid_u as u64)
    )));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(22),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "u-img".into(),
            block_id: None,
            byte_offset: mid_u as u64,
            total_bytes: user_json.len() as u64,
            text: Some(user_json[mid_u..].to_string()),
            blob_id: None,
            eof: true,
            truncated: false,
        }),
    ));
    let u_body = app.store.doc.entries()[0].hydrated.as_ref().unwrap();
    assert_eq!(u_body.images.len(), 1);
    assert!(u_body.blocks[0].text.contains("See attached screenshot"));
    assert!(!u_body.blocks[0].text.contains("\"mimeType\""));

    let tool_json = json!({
        "id": "t-fail",
        "type": "message",
        "message": {
            "role": "toolResult",
            "toolCallId": "tc-1",
            "toolName": "bash",
            "isError": true,
            "details": { "command": "false", "exitCode": 2 },
            "content": [{ "type": "text", "text": "command exited 2" }]
        }
    })
    .to_string();
    let mid_t = tool_json.len() / 2;
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(23),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "t-fail".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: tool_json.len() as u64,
            text: Some(tool_json[..mid_t].to_string()),
            blob_id: None,
            eof: false,
            truncated: true,
        }),
    ));
    assert!(app.store.doc.entries()[2].is_dehydrated());
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(24),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "t-fail".into(),
            block_id: None,
            byte_offset: mid_t as u64,
            total_bytes: tool_json.len() as u64,
            text: Some(tool_json[mid_t..].to_string()),
            blob_id: None,
            eof: true,
            truncated: false,
        }),
    ));
    let t_card = &app.store.doc.entries()[2]
        .hydrated
        .as_ref()
        .unwrap()
        .tool_card
        .as_ref()
        .unwrap()
        .card;
    assert_eq!(t_card.tool_name, "bash");
    assert!(matches!(
        t_card.status,
        metis_tui_widgets::ToolCardStatus::Failed { exit_code: Some(2), .. }
    ));
    assert_eq!(t_card.output_preview, "command exited 2");
}

#[test]
fn round3_tree_over_500_keeps_leaf_and_early_nodes_and_subagent_confirm_sends_bool() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    app.store.doc.push_local_entry("e-599".into(), EntryKind::User, "Recent prompt".into(), false);
    app.store.doc.push_local_entry("e-600".into(), EntryKind::Assistant, "Current leaf".into(), false);

    app.composer.set_text("/tree".into());
    let _ = app.handle_key_sequence("\r", ctx, now);
    if let Some(ActiveSelector::Tree(tree)) = &app.modals.selector {
        assert_eq!(tree.nodes[tree.selected].entry_id, "e-600");
    } else {
        panic!("expected TreeSelector open on leaf");
    }

    for i in 1..=520usize {
        let id = format!("e-{i:03}");
        let parent = (i > 1).then(|| format!("e-{:03}", i - 1));
        let _ = app.handle_host_envelope(WireEnvelope::data(
            None,
            Some(100 + i as u64),
            Message::TreeChildrenResult(TreeChildrenResultPayload {
                snapshot: sample_snapshot(),
                items: vec![TreeChildItem {
                    entry_id: id,
                    parent_id: parent,
                    entry_type: "message".into(),
                    role: Some("user".into()),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    label: None,
                    preview: Some(format!("Turn {i}")),
                    child_count: u32::from(i < 520),
                }],
                next_cursor: None,
                has_more: false,
                window_complete: None,
            }),
        ));
    }
    if let Some(ActiveSelector::Tree(tree)) = &app.modals.selector {
        assert!(tree.nodes.iter().any(|n| n.entry_id == "e-001"));
        assert!(tree.nodes.iter().any(|n| n.entry_id == "e-520"));
        assert!(tree.nodes.iter().any(|n| n.entry_id == "e-600"));
        assert_eq!(tree.nodes[tree.selected].entry_id, "e-600");
    } else {
        panic!("expected TreeSelector still open");
    }

    let _ = app.handle_key_sequence("\x1b", ctx, now);
    assert!(app.modals.selector.is_none());
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(900),
        Message::TreeChildrenResult(TreeChildrenResultPayload {
            snapshot: sample_snapshot(),
            items: vec![TreeChildItem {
                entry_id: "late-node".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("user".into()),
                timestamp: "2026-01-01T00:00:00Z".into(),
                label: None,
                preview: Some("Late".into()),
                child_count: 0,
            }],
            next_cursor: None,
            has_more: false,
            window_complete: None,
        }),
    ));
    assert!(app.modals.selector.is_none());

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(901),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "agents".into(),
            kind: NativeViewKind::Agents,
            title: "Subagents".into(),
            generation: 1,
            state: json!({
                "agents": [{ "id": "ag-1", "name": "worker", "state": "needs_input" }],
                "notices": [{
                    "agentId": "ag-1",
                    "uiRequestId": "ui-confirm-1",
                    "questionMethod": "confirm"
                }]
            }),
        }),
    ));
    let _ = app.handle_key_sequence("a", ctx, now);
    let _ = app.handle_key_sequence("y", ctx, now + Duration::from_millis(50));
    let _ = app.handle_key_sequence("e", ctx, now + Duration::from_millis(100));
    let _ = app.handle_key_sequence("s", ctx, now + Duration::from_millis(150));
    let answer_cmds = app.handle_key_sequence("\r", ctx, now + Duration::from_millis(200));
    let action_payload = answer_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::Action(a) if a.kind == "answer" => Some(a.payload.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("subagent confirm answer must emit action");
    assert_eq!(action_payload["uiRequestId"], json!("ui-confirm-1"));
    assert_eq!(action_payload["answer"], json!(true));
}

#[test]
fn round4_external_handoff_custom_message_tool_merge_over_256k_and_buffered_deltas() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    let ext_cmds = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(30),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some("external-user:btw-1".into()),
            entry_id: "btw-handoff-1".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("btw-handoff-1".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    assert!(ext_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(&e.message, Message::BodyPart(r) if r.entry_id == "btw-handoff-1")
    )));
    let cust_cmds = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(31),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some("external-custom:goal-judge-summary".into()),
            entry_id: "judge-1".into(),
            parent_id: Some("btw-handoff-1".into()),
            entry_type: "custom_message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("judge-1".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    assert!(cust_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(&e.message, Message::BodyPart(r) if r.entry_id == "judge-1")
    )));

    app.composer.set_text("Interactive prompt after handoff".into());
    let p_cmds = app.handle_key_sequence("\r", ctx, now);
    let req_id = p_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .unwrap();
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(req_id.clone()),
        Some(32),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Started,
            run_id: Some("r-next".into()),
            error: None,
        }),
    ));
    assert!(app.store.doc.entries().iter().any(|e| e.id == format!("local-{req_id}")));
    assert!(app.store.doc.entries().iter().any(|e| e.id == "btw-handoff-1"));

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(33),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items: vec![
                metis_tui_protocol::HistoryItem {
                    entry_id: "a-call".into(),
                    parent_id: None,
                    entry_type: "message".into(),
                    role: Some("assistant".into()),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    custom_type: None,
                    tool_call_id: Some("tc-merge".into()),
                    parent_tool_call_id: None,
                    group_key: None,
                    preview_text: None,
                    body: Some(json!({
                        "id": "a-call",
                        "type": "message",
                        "message": {
                            "role": "assistant",
                            "content": [
                                { "type": "text", "text": "Running tests now." },
                                { "type": "toolCall", "id": "tc-merge", "name": "bash", "arguments": { "command": "cargo test" } }
                            ]
                        }
                    })),
                    truncated: false,
                    oversized: false,
                    raw_bytes: 200,
                    body_ref: None,
                },
                metis_tui_protocol::HistoryItem {
                    entry_id: "t-res".into(),
                    parent_id: Some("a-call".into()),
                    entry_type: "message".into(),
                    role: Some("toolResult".into()),
                    timestamp: "2026-01-01T00:00:01Z".into(),
                    custom_type: None,
                    tool_call_id: Some("tc-merge".into()),
                    parent_tool_call_id: None,
                    group_key: None,
                    preview_text: Some("exit 1".into()),
                    body: Some(json!({
                        "id": "t-res",
                        "type": "message",
                        "message": {
                            "role": "toolResult",
                            "toolCallId": "tc-merge",
                            "toolName": "bash",
                            "isError": true,
                            "details": { "exitCode": 1 },
                            "content": [{ "type": "text", "text": "test failed" }]
                        }
                    })),
                    truncated: false,
                    oversized: false,
                    raw_bytes: 180,
                    body_ref: None,
                },
                metis_tui_protocol::HistoryItem {
                    entry_id: "u-huge-img".into(),
                    parent_id: Some("t-res".into()),
                    entry_type: "message".into(),
                    role: Some("user".into()),
                    timestamp: "2026-01-01T00:00:02Z".into(),
                    custom_type: None,
                    tool_call_id: None,
                    parent_tool_call_id: None,
                    group_key: None,
                    preview_text: None,
                    body: None,
                    truncated: true,
                    oversized: true,
                    raw_bytes: 340_000,
                    body_ref: Some(metis_tui_protocol::BodyRef {
                        entry_id: "u-huge-img".into(),
                        block_id: None,
                        total_bytes: 340_000,
                        mime_type: None,
                    }),
                },
            ],
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 33,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        }),
    ));
    let asst_body = app.store.doc.entries()[0].hydrated.as_ref().unwrap();
    assert!(asst_body.child_tools.is_empty());
    let res_card = &app.store.doc.entries()[1].hydrated.as_ref().unwrap().tool_card.as_ref().unwrap().card;
    assert_eq!(res_card.args_summary.as_deref(), Some("cargo test"));
    assert!(matches!(
        res_card.status,
        metis_tui_widgets::ToolCardStatus::Failed { exit_code: Some(1), .. }
    ));

    let prefix = format!(
        concat!(
            "{{\"id\":\"u-huge-img\",\"type\":\"message\",\"message\":{{\"role\":\"user\",",
            "\"content\":[{{\"type\":\"text\",\"text\":\"Look at this screenshot\"}},",
            "{{\"type\":\"image\",\"mimeType\":\"image/png\",\"data\":\"{}"
        ),
        "A".repeat(262_144)
    );
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(34),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "u-huge-img".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: 340_000,
            text: Some(prefix),
            blob_id: None,
            eof: false,
            truncated: true,
        }),
    ));
    let huge_text = &app.store.doc.entries()[2].hydrated.as_ref().unwrap().blocks[0].text;
    assert!(huge_text.contains("Look at this screenshot"));
    assert!(huge_text.contains("image attachment omitted"));
    assert!(!huge_text.contains("\"mimeType\""));
    assert!(!huge_text.contains("AAAAAAAAAA"));

    app.store.doc.apply_history_page(
        None,
        metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items: vec![metis_tui_protocol::HistoryItem {
                entry_id: "u-cjk-huge".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("user".into()),
                timestamp: "2026-01-01T00:00:03Z".into(),
                custom_type: None,
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: None,
                body: None,
                truncated: true,
                oversized: true,
                raw_bytes: 300_000,
                body_ref: Some(metis_tui_protocol::BodyRef {
                    entry_id: "u-cjk-huge".into(),
                    block_id: None,
                    total_bytes: 300_000,
                    mime_type: None,
                }),
            }],
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 35,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        },
    );
    let cjk_prefix = format!(
        "{{\"id\":\"u-cjk-huge\",\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"x{}",
        "中文测试🚀".repeat(25_000)
    );
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(36),
        Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "u-cjk-huge".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: 300_000,
            text: Some(cjk_prefix),
            blob_id: None,
            eof: false,
            truncated: true,
        }),
    ));
    let cjk_text = &app.store.doc.entries()[0].hydrated.as_ref().unwrap().blocks[0].text;
    assert!(cjk_text.contains("中文测试🚀"));
    assert!(cjk_text.len() <= 4096);

    app.composer.set_text("First message".into());
    let pending_cmds = app.handle_key_sequence("\r", ctx, now);
    let pending_id = pending_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .unwrap();
    app.composer.set_text("Draft typed before ack".into());
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(pending_id),
        Some(37),
        Message::TurnAck(TurnAckPayload {
            disposition: TurnDisposition::Started,
            run_id: Some("r-draft".into()),
            error: None,
        }),
    ));
    assert_eq!(app.composer.text(), "Draft typed before ack");

    let frozen_leaf = app.store.doc.snapshot().unwrap().snapshot_leaf_id.clone();
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(38),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some("external-user:tail-1".into()),
            entry_id: "tail-1".into(),
            parent_id: frozen_leaf.clone(),
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("tail-1".into()),
            store_generation: 99,
            user_text: None,
        }),
    ));
    assert_eq!(app.store.doc.snapshot().unwrap().snapshot_leaf_id, frozen_leaf);

    let mut replaced_store = metis_tui_app::history::DocStore::default();
    let _ = replaced_store.reset_for_session(None);
    replaced_store.buffer_live_event(WireEnvelope::data(
        None,
        Some(10),
        Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
            run_id: "old-session-run".into(),
            live_id: "old-session-run:msg:1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "Stale delta from old session".into(),
        }),
    ));
    match replaced_store.apply_history_page(
        None,
        metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items: Vec::new(),
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 15,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        },
    ) {
        metis_tui_app::history::PageApplyOutcome::Applied { drained_live_events, .. } => {
            assert!(drained_live_events.is_empty());
        }
        other => panic!("expected empty drained events for replaced session, got {other:?}"),
    }

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(39),
        Message::DecisionOpen(metis_tui_protocol::DecisionOpenPayload {
            request_id: "pruner-r5".into(),
            kind: metis_tui_protocol::DecisionKind::Form,
            title: "Pruner Settings".into(),
            message: None,
            options: Vec::new(),
            fields: vec![metis_tui_protocol::DecisionField {
                id: "compactionSummaryMaxTokens".into(),
                label: "Compaction summary max tokens".into(),
                kind: "select".into(),
                required: false,
                secret: false,
                placeholder: None,
                default_value: Some(json!(8000)),
                options: vec![
                    metis_tui_protocol::DecisionOption {
                        id: "0".into(),
                        label: "0".into(),
                        description: None,
                        preview_markdown: None,
                    },
                    metis_tui_protocol::DecisionOption {
                        id: "4096".into(),
                        label: "4096".into(),
                        description: None,
                        preview_markdown: None,
                    },
                ],
            }],
            prefill: None,
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    let save_cmds = app.handle_key_sequence("\x13", ctx, now + Duration::from_millis(50));
    let saved = save_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::DecisionReply(r) if r.request_id == "pruner-r5" => r.values.clone(),
                _ => None,
            },
            _ => None,
        })
        .expect("Ctrl+S on pruner decision form must emit DecisionReply");
    assert_eq!(saved["compactionSummaryMaxTokens"], json!(8000));

    let mut store = metis_tui_app::history::DocStore::default();
    let _ = store.reset_for_session(None);
    store.buffer_live_event(WireEnvelope::data(
        None,
        Some(10),
        Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
            run_id: "run-live".into(),
            live_id: "run-live:msg:1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "Opening prefix ".into(),
        }),
    ));
    let outcome = store.apply_history_page(
        None,
        metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items: Vec::new(),
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 15,
            active_run_ids: vec!["run-live".into()],
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        },
    );
    match outcome {
        metis_tui_app::history::PageApplyOutcome::Applied { drained_live_events, .. } => {
            assert_eq!(drained_live_events.len(), 1);
        }
        other => panic!("expected Applied with preserved live delta, got {other:?}"),
    }
}

#[test]
fn round6_rejected_attachments_restore_or_recall_and_bash_history_hydrates_into_card() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    let img = metis_tui_visual::PastedImageFile {
        path: std::path::PathBuf::from("/tmp/metis-r6-shot.png"),
        dimensions: metis_tui_visual::ImageDimensions {
            width_px: 100,
            height_px: 80,
        },
        byte_len: 1234,
    };

    app.composer.set_text("check screenshot".into());
    app.composer.attach_image(img.clone());
    let send_cmds = app.handle_key_sequence("\r", ctx, now);
    let req1 = send_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .expect("TurnPrompt emitted");
    assert!(app.composer.is_empty());
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(req1),
        Some(10),
        Message::TurnAck(metis_tui_protocol::TurnAckPayload {
            disposition: metis_tui_protocol::TurnDisposition::Error,
            run_id: None,
            error: Some("auth expired".into()),
        }),
    ));
    assert_eq!(app.composer.text(), "check screenshot");
    assert_eq!(app.composer.attached_images(), std::slice::from_ref(&img));

    app.composer.clear();
    app.composer.attach_image(img.clone());
    let img_only_cmds = app.handle_key_sequence("\r", ctx, now + Duration::from_millis(20));
    let req2 = img_only_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .expect("image-only TurnPrompt emitted");
    assert!(app.composer.is_empty());
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(req2),
        Some(11),
        Message::TurnAck(metis_tui_protocol::TurnAckPayload {
            disposition: metis_tui_protocol::TurnDisposition::Error,
            run_id: None,
            error: Some("no model".into()),
        }),
    ));
    assert_eq!(app.composer.text(), "");
    assert_eq!(app.composer.attached_images(), std::slice::from_ref(&img));

    let send3 = app.handle_key_sequence("\r", ctx, now + Duration::from_millis(40));
    let req3 = send3
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .expect("third TurnPrompt emitted");
    app.composer.set_text("fresh draft".into());
    let _ = app.handle_host_envelope(WireEnvelope::control(
        Some(req3),
        Some(12),
        Message::TurnAck(metis_tui_protocol::TurnAckPayload {
            disposition: metis_tui_protocol::TurnDisposition::Error,
            run_id: None,
            error: Some("still unauthorized".into()),
        }),
    ));
    assert_eq!(app.composer.text(), "fresh draft");
    assert!(app.composer.attached_images().is_empty());
    assert!(app.composer.history_prev());
    assert_eq!(app.composer.text(), "");
    assert_eq!(app.composer.attached_images(), std::slice::from_ref(&img));
    assert!(app.composer.history_next());
    assert_eq!(app.composer.text(), "fresh draft");
    assert!(app.composer.attached_images().is_empty());

    let mut store = metis_tui_app::history::DocStore::default();
    let _ = store.apply_history_page(
        None,
        metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items: vec![metis_tui_protocol::HistoryItem {
                entry_id: "bash-1".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("bashExecution".into()),
                timestamp: "2026-12-05T10:00:00Z".into(),
                custom_type: None,
                tool_call_id: None,
                parent_tool_call_id: None,
                group_key: None,
                preview_text: None,
                body: Some(json!({
                    "id": "bash-1",
                    "type": "message",
                    "message": {
                        "role": "bashExecution",
                        "command": "echo hi",
                        "output": "hi\n",
                        "exitCode": 0,
                        "cancelled": false,
                        "truncated": false,
                        "excludeFromContext": true
                    }
                })),
                truncated: false,
                oversized: false,
                raw_bytes: 160,
                body_ref: None,
            }],
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 1,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        },
    );
    let entry = store.entries().iter().find(|e| e.id == "bash-1").expect("bash entry");
    assert_eq!(entry.kind, metis_tui_app::history::EntryKind::Bash);
    let card = entry
        .hydrated
        .as_ref()
        .and_then(|h| h.bash_card.as_ref())
        .expect("hydrated bash card");
    assert_eq!(card.command, "echo hi");
    assert_eq!(card.output, "hi\n");
    assert_eq!(card.exit_code, Some(0));
    assert!(card.exclude_from_context);
    assert!(!card.running);

    app.composer.set_text("/qu".into());
    let draft_rev = app.composer.draft_rev();
    assert!(app.composer.apply_completion_result(metis_tui_protocol::CompletionResultPayload {
        draft_rev,
        coord_unit: metis_tui_protocol::CoordUnit::Utf16CodeUnit,
        replace_start: 0,
        replace_end: 3,
        items: vec![metis_tui_protocol::CompletionItem {
            value: "/quit ".into(),
            label: "/quit".into(),
            description: Some("Quit session".into()),
            kind: Some("command".into()),
        }],
    }));
    let quit_cmds = app.handle_key_sequence("\r", ctx, now + Duration::from_millis(60));
    assert!(
        quit_cmds.iter().any(|c| matches!(c, AppCommand::Quit { .. })),
        "Enter on slash command completion must accept and immediately submit"
    );

    let mut app2 = ready_app();
    let _ = app2.handle_host_envelope(WireEnvelope::control(
        None,
        Some(20),
        Message::SessionReplaced(metis_tui_protocol::SessionReplacedPayload {
            snapshot: sample_snapshot(),
            reason: "session.import_jsonl".into(),
            previous_session_id: Some("old".into()),
            cwd: Some("/tmp/imported-workspace".into()),
            project_trusted: Some(false),
        }),
    ));
    assert_eq!(app2.cwd_display, "/tmp/imported-workspace");
    assert!(matches!(
        app2.store.connection,
        metis_tui_app::store::ConnectionState::Ready { project_trusted: false, .. }
    ));
    app2.composer.set_text("/trust off".into());
    let trust_cmds = app2.handle_key_sequence("\r", ctx, now + Duration::from_millis(70));
    let trust_cwd = trust_cmds.iter().find_map(|c| match c {
        AppCommand::SendEnvelope(e) => match &e.message {
            Message::TrustSet(t) => Some(t.cwd.clone()),
            _ => None,
        },
        _ => None,
    });
    assert_eq!(trust_cwd.as_deref(), Some("/tmp/imported-workspace"));

    app2.composer.set_text("/model op".into());
    let rev = app2.composer.draft_rev();
    assert!(app2.composer.apply_completion_result(metis_tui_protocol::CompletionResultPayload {
        draft_rev: rev,
        coord_unit: metis_tui_protocol::CoordUnit::Utf16CodeUnit,
        replace_start: 7,
        replace_end: 9,
        items: vec![metis_tui_protocol::CompletionItem {
            value: "openai/gpt-5.4".into(),
            label: "openai/gpt-5.4".into(),
            description: None,
            kind: Some("argument".into()),
        }],
    }));
    let accepted = app2.handle_key_sequence("\r", ctx, now + Duration::from_millis(80));
    assert!(accepted.is_empty(), "Enter on argument completion inserts without submitting");
    assert_eq!(app2.composer.text(), "/model openai/gpt-5.4");
    let model_cmds = app2.handle_key_sequence("\r", ctx, now + Duration::from_millis(90));
    let set_model = model_cmds.iter().find_map(|c| match c {
        AppCommand::SendEnvelope(e) => match &e.message {
            Message::ModelSet(m) => Some((m.provider.clone(), m.model_id.clone(), m.persist)),
            _ => None,
        },
        _ => None,
    });
    assert_eq!(set_model, Some(("openai".into(), "gpt-5.4".into(), false)));

    let mut store2 = metis_tui_app::history::DocStore::default();
    let _ = store2.apply_history_page(
        None,
        metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items: vec![metis_tui_protocol::HistoryItem {
                entry_id: "tool-big".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("toolResult".into()),
                timestamp: "2026-12-05T10:00:00Z".into(),
                custom_type: None,
                tool_call_id: Some("tc-big".into()),
                parent_tool_call_id: None,
                group_key: None,
                preview_text: Some("short preview".into()),
                body: Some(json!({
                    "id": "tool-big",
                    "type": "message",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "tc-big",
                        "toolName": "bash",
                        "isError": false,
                        "content": [{ "type": "text", "text": "short preview" }]
                    }
                })),
                truncated: true,
                oversized: true,
                raw_bytes: 300_000,
                body_ref: Some(metis_tui_protocol::BodyRef {
                    entry_id: "tool-big".into(),
                    block_id: None,
                    total_bytes: 300_000,
                    mime_type: None,
                }),
            }],
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 1,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        },
    );
    let big_prefix = format!(
        r#"{{"id":"tool-big","type":"message","message":{{"role":"toolResult","content":[{{"type":"text","text":"Readable output {}"#,
        "A".repeat(264_000)
    );
    store2.apply_body_part(metis_tui_protocol::BodyPartResultPayload {
            entry_id: "tool-big".into(),
            block_id: None,
            byte_offset: 0,
            total_bytes: 300_000,
            text: Some(big_prefix),
            blob_id: None,
        eof: false,
        truncated: true,
    });
    let big_entry = store2.entries().iter().find(|e| e.id == "tool-big").unwrap();
    let fetched = big_entry
        .hydrated
        .as_ref()
        .and_then(|h| h.tool_card.as_ref())
        .and_then(|t| t.fetched_text.as_deref())
        .expect("fetched_text populated");
    assert!(fetched.contains("Readable output"), "projected readable text");
    assert!(fetched.contains("output truncated"), "includes truncation notice");
    assert!(!fetched.contains("\"type\":\"message\""), "must not leak raw JSONL metadata");

    let mut app3 = ready_app();
    app3.store.footer_snapshot.cache_hit_pct = Some(0.0);
    app3.composer.set_text("/session".into());
    let sess_cmds = app3.handle_key_sequence("\r", ctx, now + Duration::from_millis(100));
    assert_eq!(sess_cmds.len(), 1, "/session must issue a single session.stats scan");
    let stats_req = sess_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::SessionStats(_)) => e.id.clone(),
            _ => None,
        })
        .expect("SessionStats emitted");
    let _ = app3.handle_host_envelope(WireEnvelope::control(
        None,
        Some(30),
        Message::Response(ResponsePayload {
            request_id: stats_req,
            ok: true,
            result: Some(json!({
                "userMessages": 3,
                "assistantMessages": 3,
                "toolCalls": 5,
                "totalMessages": 11,
                "tokens": { "input": 9000, "output": 2400, "cacheRead": 10000, "cacheWrite": 1000, "total": 22400 },
                "cost": 0.145,
                "contextUsage": { "tokens": 15000, "contextWindow": 200000, "percent": 7.5 }
            })),
            error: None,
        }),
    ));
    assert!(app3.modals.selector.is_none(), "/session must print into transcript instead of opening a popup");
    let sess_emitter = DiffEmitter::new(DiffOptions::default());
    let (sess_buf, _) = app3.render_ansi(None, 100, 24, &sess_emitter);
    let sess_screen: String = (0..24)
        .map(|y| (0..100).map(|x| sess_buf.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(sess_screen.contains("Session Info"), "transcript must contain Session Info entry:\n{sess_screen}");
    assert!(sess_screen.contains("3 turns · 11 messages · 5 tool calls"), "stats missing:\n{sess_screen}");
    assert!(sess_screen.contains("$0.1450"), "cost missing:\n{sess_screen}");
    assert!(sess_screen.contains("hit 50%"), "cache hit pct missing:\n{sess_screen}");
    assert_eq!(
        app3.store.footer_snapshot.cache_hit_pct,
        Some(0.0),
        "cumulative session cache hit rate must not overwrite footer last-request rate"
    );
    assert_eq!(
        app3.store.footer_snapshot.context_usage.as_ref().and_then(|c| c.tokens),
        Some(15_000)
    );

    let mut app4 = AppState::new("/launch/dir".into(), false);
    let _ = app4.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::HostReady(HostReadyPayload {
            snapshot: sample_snapshot(),
            has_model: true,
            needs_login: false,
            project_trusted: true,
            cwd: Some("/resumed/session/dir".into()),
            diagnostics: Vec::new(),
        }),
    ));
    assert_eq!(app4.cwd_display, "/resumed/session/dir");

    app4.composer.set_text("first prompt".into());
    let c1 = app4.handle_key_sequence("\r", ctx, now + Duration::from_millis(120));
    let id1 = c1
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .expect("first TurnPrompt");
    app4.composer.set_text("second prompt".into());
    let c2 = app4.handle_key_sequence("\r", ctx, now + Duration::from_millis(125));
    let id2 = c2
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnPrompt(_)) => e.id.clone(),
            _ => None,
        })
        .expect("second TurnPrompt");
    let _ = app4.handle_host_envelope(WireEnvelope::control(
        Some(id1),
        Some(2),
        Message::TurnAck(metis_tui_protocol::TurnAckPayload {
            disposition: metis_tui_protocol::TurnDisposition::Started,
            run_id: Some("r-1".into()),
            error: None,
        }),
    ));
    let _ = app4.handle_host_envelope(WireEnvelope::control(
        Some(id2),
        Some(3),
        Message::TurnAck(metis_tui_protocol::TurnAckPayload {
            disposition: metis_tui_protocol::TurnDisposition::Queued,
            run_id: Some("r-1".into()),
            error: None,
        }),
    ));
    assert!(app4.store.doc.entries().iter().any(|e| e
        .hydrated
        .as_ref()
        .is_some_and(|h| h.blocks.iter().any(|b| b.text == "first prompt"))));

    let mut btw_store = metis_tui_app::store::AppStore::default();
    let _ = btw_store.reduce_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::RunStarted(metis_tui_protocol::RunStartedPayload {
            run_id: "btw-stream-42".into(),
            session_id: "s1".into(),
            stream_kind: metis_tui_protocol::StreamKind::Btw,
        }),
    ));
    let _ = btw_store.reduce_envelope(WireEnvelope::control(
        None,
        Some(2),
        Message::RunSettled(metis_tui_protocol::RunSettledPayload {
            run_id: "btw-stream-42".into(),
            aborted: false,
            will_retry: false,
            turn_count: 1,
            message_count: 1,
            tool_result_count: 0,
            stop_reason: Some("stop".into()),
            error: None,
        }),
    ));
    let late_fx = btw_store.reduce_envelope(WireEnvelope::data(
        None,
        Some(3),
        Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
            run_id: "btw-stream-42".into(),
            live_id: "btw-stream-42:msg".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "late duplicate".into(),
        }),
    ));
    assert!(late_fx.is_empty(), "late BTW deltas after run.settled must be ignored");

    let mut app5 = AppState::new("/repo".into(), false);
    let _ = app5.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::RunStarted(metis_tui_protocol::RunStartedPayload {
            run_id: "r-mermaid".into(),
            session_id: "s1".into(),
            stream_kind: metis_tui_protocol::StreamKind::Main,
        }),
    ));
    let _ = app5.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
            run_id: "r-mermaid".into(),
            live_id: "r-mermaid:msg:1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "```mermaid\ngraph LR\n  Alpha --> Beta\n```\n".into(),
        }),
    ));
    let emitter = DiffEmitter::new(DiffOptions::default());
    let (_, ansi_live) = app5.render_ansi(None, 100, 30, &emitter);
    let mut vt_live = vt100::Parser::new(30, 100, 0);
    vt_live.process(ansi_live.as_bytes());
    let live_screen = vt_live.screen().contents();
    assert!(
        live_screen.contains("graph LR"),
        "streaming frame should render raw mermaid source before settle; screen=\n{live_screen}"
    );
    let bytes_before_settle = app5.store.doc.cached_bytes();
    let _ = app5.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::RunSettled(metis_tui_protocol::RunSettledPayload {
            run_id: "r-mermaid".into(),
            aborted: false,
            will_retry: false,
            turn_count: 1,
            message_count: 1,
            tool_result_count: 0,
            stop_reason: Some("stop".into()),
            error: None,
        }),
    ));
    assert!(
        app5.store.doc.cached_bytes() < bytes_before_settle,
        "settling live entry must invalidate its rendered cache and decrement cached_bytes"
    );
    let (_, ansi_settled) = app5.render_ansi(None, 100, 30, &emitter);
    let mut vt_settled = vt100::Parser::new(30, 100, 0);
    vt_settled.process(ansi_settled.as_bytes());
    let settled_screen = vt_settled.screen().contents();
    assert!(
        !settled_screen.contains("graph LR")
            && settled_screen.contains("Alpha")
            && settled_screen.contains("Beta"),
        "settled frame at same dimensions must render completed mermaid diagram; screen=\n{settled_screen}"
    );

    let _ = app5.handle_host_envelope(WireEnvelope::control(
        None,
        Some(4),
        Message::ViewOpen(metis_tui_protocol::ViewOpenPayload {
            view_id: "agents".into(),
            kind: metis_tui_protocol::NativeViewKind::Agents,
            title: "Subagents".into(),
            generation: 1,
            state: json!({
                "agents": [{ "id": "ag-1", "name": "worker", "state": "idle" }],
                "inspection": {
                    "agentId": "ag-1",
                    "cursor": 128,
                    "truncated": true,
                    "entries": [
                        {
                            "id": "m-1",
                            "message": {
                                "role": "assistant",
                                "content": [{ "type": "text", "text": "Subagent finished check" }]
                            }
                        }
                    ]
                }
            }),
        }),
    ));
    let (_, ansi_agents) = app5.render_ansi(None, 100, 30, &emitter);
    let mut vt_agents = vt100::Parser::new(30, 100, 0);
    vt_agents.process(ansi_agents.as_bytes());
    let agents_screen = vt_agents.screen().contents();
    assert!(
        agents_screen.contains("assistant: Subagent finished check"),
        "native subagent viewer must format pi_view messages cleanly; screen=\n{agents_screen}"
    );

    let mut composer = metis_tui_app::composer::Composer::new();
    let big_paste = (1..=14).map(|i| format!("paste line {i}")).collect::<Vec<_>>().join("\n");
    composer.insert_paste(&big_paste);
    assert!(composer.text().contains("[paste #1"), "large paste must fold into marker");
    composer.kill_to_line_start();
    assert!(composer.text().is_empty());
    composer.yank();
    assert_eq!(composer.expand_text(), big_paste, "kill + yank must preserve full folded paste content");

    let mut img_app = AppState::new("/repo".into(), false);
    img_app.store.doc.set_kitty_graphics(true);
    let png_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, minimal_1x1_png());
    let _ = img_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(1),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items: vec![metis_tui_protocol::HistoryItem {
                entry_id: "tr-img-1".into(),
                parent_id: None,
                entry_type: "message".into(),
                role: Some("toolResult".into()),
                custom_type: None,
                timestamp: "2026-12-05T12:00:00Z".into(),
                body: Some(json!({
                    "type": "message",
                    "message": {
                        "role": "toolResult",
                        "toolName": "web_video",
                        "content": [
                            { "type": "text", "text": "Captured thumbnail" },
                            { "type": "image", "mimeType": "image/png", "data": png_b64, "path": "thumb.png" }
                        ]
                    }
                })),
                preview_text: Some("Captured thumbnail".into()),
                raw_bytes: 512,
                oversized: false,
                truncated: false,
                body_ref: None,
                tool_call_id: Some("tc-img-1".into()),
                parent_tool_call_id: None,
                group_key: None,
            }],
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 1,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: 0,
        }),
    ));
    let tool_entry = img_app.store.doc.entries().first().expect("hydrated toolResult entry");
    assert_eq!(
        tool_entry.hydrated.as_ref().map(|h| h.images.len()),
        Some(1),
        "persisted toolResult must hydrate image blocks into body.images"
    );
    let (_, ansi_tool_img) = img_app.render_ansi(None, 100, 30, &emitter);
    assert!(ansi_tool_img.contains("\x1b_G"), "hydrated toolResult image must render via Kitty pipeline");

    let mut late_app = AppState::new("/repo".into(), false);
    let _ = late_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::RunStarted(metis_tui_protocol::RunStartedPayload {
            run_id: "r-late-delta".into(),
            session_id: "s1".into(),
            stream_kind: metis_tui_protocol::StreamKind::Main,
        }),
    ));
    let _ = late_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
            run_id: "r-late-delta".into(),
            live_id: "r-late-delta:msg:1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "```mermaid\ngraph LR\n  ".into(),
        }),
    ));
    let _ = late_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::RunSettled(metis_tui_protocol::RunSettledPayload {
            run_id: "r-late-delta".into(),
            aborted: false,
            will_retry: false,
            turn_count: 1,
            message_count: 1,
            tool_result_count: 0,
            stop_reason: Some("stop".into()),
            error: None,
        }),
    ));
    let _ = late_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(4),
        Message::BlockDelta(metis_tui_protocol::BlockDeltaPayload {
            run_id: "r-late-delta".into(),
            live_id: "r-late-delta:msg:1".into(),
            part_id: "0".into(),
            block_kind: "text".into(),
            offset: 22,
            delta: "Src --> Dst\n```\n".into(),
        }),
    ));
    let settled_entry = late_app.store.doc.entries().first().expect("delayed delta entry");
    assert!(!settled_entry.is_live, "delayed delta after run.settled must not reopen is_live");
    let (_, ansi_late) = late_app.render_ansi(None, 100, 30, &emitter);
    let mut vt_late = vt100::Parser::new(30, 100, 0);
    vt_late.process(ansi_late.as_bytes());
    let late_screen = vt_late.screen().contents();
    assert!(
        !late_screen.contains("graph LR")
            && late_screen.contains("Src")
            && late_screen.contains("Dst"),
        "delayed mermaid delta after run.settled must render as completed diagram; screen=\n{late_screen}"
    );

    let mut search_app = ready_app();
    search_app.search_daemon_enabled = true;
    let ctx_s = KeyContext::new(false, false);
    for ch in "@foo".chars() {
        let s = ch.to_string();
        let _ = search_app.handle_key_sequence(&s, ctx_s, Instant::now());
    }
    search_app.set_pending_search_daemon_gen(2);
    assert!(search_app.has_pending_search());
    let stale_cmd = search_app.apply_search_daemon_result(metis_tui_widgets::ServiceOutcome::Ready(
        metis_tui_widgets::FileAutocompleteResult {
            generation: 1,
            query: "foo".into(),
            total_matched: 1,
            total_files: 1,
            items: vec![metis_tui_widgets::SearchFileCandidate {
                relative_path: "old.rs".into(),
                git_status: String::new(),
                total_frecency_score: 0,
            }],
        },
    ));
    assert!(stale_cmd.is_none());
    assert!(search_app.has_pending_search(), "stale generation must keep pending search active");
    let fresh_cmd = search_app.apply_search_daemon_result(metis_tui_widgets::ServiceOutcome::Ready(
        metis_tui_widgets::FileAutocompleteResult {
            generation: 2,
            query: "foo".into(),
            total_matched: 1,
            total_files: 1,
            items: vec![metis_tui_widgets::SearchFileCandidate {
                relative_path: "foo.rs".into(),
                git_status: String::new(),
                total_frecency_score: 0,
            }],
        },
    ));
    assert!(fresh_cmd.is_none());
    assert!(!search_app.has_pending_search(), "matching generation must clear pending search");
    assert!(search_app.composer.autocomplete.is_some());

    let mut live_img_app = AppState::new("/repo".into(), false);
    live_img_app.store.doc.set_kitty_graphics(true);
    let _ = live_img_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(1),
        Message::ToolFinished(ToolFinishedPayload {
            run_id: "r-img".into(),
            live_id: "tc-live-img".into(),
            tool_call_id: "tc-live-img".into(),
            parent_tool_call_id: None,
            tool_name: "read".into(),
            is_error: false,
            background: None,
            preview_text: String::new(),
            truncated: false,
            body_ref: None,
            duration_ms: Some(8),
            images: vec![metis_tui_protocol::ToolImagePayload {
                mime_type: "image/png".into(),
                data: Some(png_b64),
                path: Some("screenshot.png".into()),
            }],
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let live_tool_entry = live_img_app.store.doc.entries().first().expect("live tool entry");
    assert_eq!(
        live_tool_entry.hydrated.as_ref().map(|h| h.images.len()),
        Some(1),
        "live tool.finished image payload must hydrate into body.images"
    );
    let (_, ansi_live_tool_img) = live_img_app.render_ansi(None, 100, 30, &emitter);
    assert!(ansi_live_tool_img.contains("\x1b_G"), "live tool image must render via Kitty pipeline");

    let mut padded_png = minimal_1x1_png();
    padded_png.resize(150 * 1024, 0);
    let large_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &padded_png);
    assert!(large_b64.len() > 192 * 1024);
    let record = json!({
        "type": "message",
        "message": {
            "role": "toolResult",
            "toolName": "read",
            "toolCallId": "tc-large-img",
            "content": [{ "type": "image", "mimeType": "image/png", "data": large_b64 }]
        }
    })
    .to_string();
    assert!(record.len() < 256 * 1024, "full persisted record fits within 256 KiB rehydration budget");

    let mut big_img_app = ready_app();
    big_img_app.store.doc.set_kitty_graphics(true);
    let _ = big_img_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(10),
        Message::ToolFinished(ToolFinishedPayload {
            run_id: "r-big-img".into(),
            live_id: "tc-large-img".into(),
            tool_call_id: "tc-large-img".into(),
            parent_tool_call_id: None,
            tool_name: "read".into(),
            is_error: false,
            background: None,
            preview_text: String::new(),
            truncated: true,
            body_ref: Some(metis_tui_protocol::BodyRef {
                entry_id: "tc-large-img".into(),
                block_id: None,
                total_bytes: large_b64.len() as u64,
                mime_type: None,
            }),
            duration_ms: Some(12),
            images: vec![metis_tui_protocol::ToolImagePayload {
                mime_type: "image/png".into(),
                data: None,
                path: None,
            }],
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let link_cmds = big_img_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(11),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some("tc-large-img".into()),
            entry_id: "entry-large-img".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            store_generation: 1,
            snapshot_leaf_id: Some("entry-large-img".into()),
            user_text: None,
        }),
    ));
    let mut next_offset = link_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::BodyPart(bp) if bp.entry_id == "entry-large-img" => Some(bp.byte_offset),
                _ => None,
            },
            _ => None,
        })
        .expect("EntryLink on truncated live tool image must trigger body.part rehydration");
    let mut seq = 12u64;
    loop {
        let start = next_offset as usize;
        let end = (start + 64 * 1024).min(record.len());
        let eof = end >= record.len();
        let chunk_cmds = big_img_app.handle_host_envelope(WireEnvelope::data(
            None,
            Some(seq),
            Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
                entry_id: "entry-large-img".into(),
                block_id: None,
                byte_offset: next_offset,
                total_bytes: record.len() as u64,
                text: Some(record[start..end].to_string()),
                blob_id: None,
                eof,
                truncated: false,
            }),
        ));
        seq += 1;
        if eof {
            break;
        }
        next_offset = chunk_cmds
            .iter()
            .find_map(|c| match c {
                AppCommand::SendEnvelope(e) => match &e.message {
                    Message::BodyPart(bp) if bp.entry_id == "entry-large-img" => Some(bp.byte_offset),
                    _ => None,
                },
                _ => None,
            })
            .expect("non-eof chunk must request next body.part offset");
    }
    let upgraded = big_img_app
        .store
        .doc
        .entries()
        .iter()
        .find(|e| e.id == "entry-large-img")
        .expect("linked large image entry");
    assert!(
        upgraded
            .hydrated
            .as_ref()
            .is_some_and(|h| h.images.len() == 1 && h.images[0].png_bytes.is_some()),
        "chunked body.part must upgrade placeholder image to real PNG bytes"
    );
    let (_, ansi_big_img) = big_img_app.render_ansi(None, 100, 30, &emitter);
    assert!(ansi_big_img.contains("\x1b_G"), "rehydrated live tool image must render via Kitty pipeline");

    let mut huge_prompt_app = ready_app();
    let huge_text = "A".repeat(1_100_000);
    huge_prompt_app.composer.set_text(huge_text.clone());
    let huge_cmds = huge_prompt_app.handle_key_sequence("\r", ctx, now);
    assert!(huge_cmds.is_empty(), "oversized >1 MiB prompt must not emit a frame");
    assert_eq!(huge_prompt_app.composer.expand_text(), huge_text, "oversized prompt must keep draft intact");
    assert!(
        huge_prompt_app
            .store
            .notifications
            .iter()
            .any(|n| n.level == metis_tui_protocol::NotifyLevel::Error && n.message.contains("limit")),
        "oversized prompt must surface an error notification"
    );

    let mut dismiss_app = ready_app();
    dismiss_app.composer.set_text("/model".into());
    let model_cmds = dismiss_app.handle_key_sequence("\r", ctx, now);
    let model_req = model_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::ModelsList(_)) => e.id.clone(),
            _ => None,
        })
        .expect("/model must request models.list");
    assert!(matches!(dismiss_app.modals.selector, Some(ActiveSelector::Model(_))));
    let _ = dismiss_app.handle_key_sequence("\x1b", ctx, now);
    assert!(dismiss_app.modals.selector.is_none());
    let _ = dismiss_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(90),
        Message::Response(ResponsePayload {
            request_id: model_req,
            ok: true,
            result: Some(json!({
                "models": [{ "provider": "openai", "id": "gpt-5.4", "name": "GPT-5.4" }]
            })),
            error: None,
        }),
    ));
    assert!(dismiss_app.modals.selector.is_none(), "dismissed /model must not reopen on late models.list");

    let mut btw_panel = metis_tui_widgets::BtwPanel::new();
    let theme = metis_tui_render::Theme::metis_default();
    let long_answer = format!("START {} TAIL_MARKER_END", "word ".repeat(80));
    btw_panel.rows.push(metis_tui_render::StyledRow::from_parts(
        vec![(
            metis_tui_render::StyledSpan::new(long_answer.clone(), theme.fg(metis_tui_render::ThemeToken::Text)),
            metis_tui_render::CopySpanKind::Literal(long_answer),
        )],
        metis_tui_render::RowBreakKind::HardNewline,
    ));
    let mut btw_buf = metis_tui_render::CellBuffer::new(60, 12);
    btw_panel.render(&mut btw_buf, metis_tui_render::Rect::new(0, 0, 60, 12), &theme);
    let _ = btw_panel.handle_key(metis_tui_widgets::KeyEvent::named(metis_tui_widgets::KeyCode::PageDown));
    let _ = btw_panel.handle_key(metis_tui_widgets::KeyEvent::named(metis_tui_widgets::KeyCode::PageDown));
    btw_buf.clear();
    btw_panel.render(&mut btw_buf, metis_tui_render::Rect::new(0, 0, 60, 12), &theme);
    let btw_text: String = (0..12)
        .map(|y| (0..60).map(|x| btw_buf.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        btw_text.contains("TAIL_MARKER_END"),
        "wrapped BTW answer must scroll to reveal its ending; rendered=\n{btw_text}"
    );

    let mut giant_img_app = ready_app();
    let _ = giant_img_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(10),
        Message::ToolFinished(ToolFinishedPayload {
            run_id: "r-giant-img".into(),
            live_id: "tc-giant-img".into(),
            tool_call_id: "tc-giant-img".into(),
            parent_tool_call_id: None,
            tool_name: "read".into(),
            is_error: false,
            background: None,
            preview_text: "clean preview".into(),
            truncated: true,
            body_ref: Some(metis_tui_protocol::BodyRef {
                entry_id: "tc-giant-img".into(),
                block_id: None,
                total_bytes: 5_000_000,
                mime_type: None,
            }),
            duration_ms: Some(10),
            images: vec![metis_tui_protocol::ToolImagePayload {
                mime_type: "image/png".into(),
                data: None,
                path: None,
            }],
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let link_cmds = giant_img_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(11),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some("tc-giant-img".into()),
            entry_id: "entry-giant-img".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            store_generation: 1,
            snapshot_leaf_id: Some("entry-giant-img".into()),
            user_text: None,
        }),
    ));
    assert!(
        link_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e) if matches!(&e.message, Message::BodyPart(bp) if bp.entry_id == "entry-giant-img")
        )),
        "linked giant image entry must start chunked body.part rehydration"
    );
    let mut chunk_off: u64 = 0;
    let chunk_payload = "x".repeat(65_536);
    let mut terminated = false;
    for chunk_seq in 12_u64..92_u64 {
        let cmds = giant_img_app.handle_host_envelope(WireEnvelope::data(
            None,
            Some(chunk_seq),
            Message::BodyPartResult(metis_tui_protocol::BodyPartResultPayload {
                entry_id: "entry-giant-img".into(),
                block_id: None,
                byte_offset: chunk_off,
                total_bytes: 5_000_000,
                text: Some(if chunk_off == 0 {
                    format!("{{\"type\":\"message\",{}", chunk_payload)
                } else {
                    chunk_payload.clone()
                }),
                blob_id: None,
                eof: false,
                truncated: true,
            }),
        ));
        let next = cmds.iter().find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::BodyPart(bp) if bp.entry_id == "entry-giant-img" => Some(bp.byte_offset),
                _ => None,
            },
            _ => None,
        });
        match next {
            Some(off) => {
                assert!(off > chunk_off, "chunked rehydration must never loop back to offset 0");
                chunk_off = off;
            }
            None => {
                terminated = true;
                break;
            }
        }
    }
    assert!(terminated, "oversized image rehydration must stop once budget is exhausted");
    let giant_entry = giant_img_app
        .store
        .doc
        .entries()
        .iter()
        .find(|e| e.id == "entry-giant-img")
        .expect("giant image entry");
    assert!(!giant_entry.has_pending_image_rehydration(), "budget-exhausted image must not stay pending");
    assert!(
        giant_entry
            .hydrated
            .as_ref()
            .and_then(|h| h.tool_card.as_ref())
            .is_some_and(|c| c.fetched_text.is_none() && c.card.output_preview == "clean preview"),
        "budget-exhausted image rehydration must not corrupt tool card output with raw JSON"
    );

    let mut sub_viewer = metis_tui_widgets::SubagentViewer::new(
        vec![metis_tui_widgets::SubagentViewerTab {
            agent_id: "ag-wrap".into(),
            name: "worker".into(),
            state: "running".into(),
            model: None,
            rows: vec![metis_tui_render::StyledRow::from_parts(
                vec![(
                    metis_tui_render::StyledSpan::new(
                        format!("HEAD {} SUBAGENT_TAIL_END", "token ".repeat(80)),
                        theme.fg(metis_tui_render::ThemeToken::Text),
                    ),
                    metis_tui_render::CopySpanKind::Literal("subagent".into()),
                )],
                metis_tui_render::RowBreakKind::HardNewline,
            )],
            next_cursor: None,
            scroll: 0,
        }],
        Some("ag-wrap"),
    );
    let mut sub_buf = metis_tui_render::CellBuffer::new(60, 14);
    sub_viewer.render(&mut sub_buf, metis_tui_render::Rect::new(0, 0, 60, 14), &theme);
    for _ in 0..3 {
        let _ = sub_viewer.handle_key(metis_tui_widgets::KeyEvent::named(metis_tui_widgets::KeyCode::PageDown));
    }
    sub_buf.clear();
    sub_viewer.render(&mut sub_buf, metis_tui_render::Rect::new(0, 0, 60, 14), &theme);
    let sub_text: String = (0..14)
        .map(|y| (0..60).map(|x| sub_buf.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    let sub_joined: String = sub_text
        .lines()
        .map(|l| l.trim().trim_start_matches('▏').trim_end_matches(['│', '█']).trim())
        .collect();
    assert!(
        sub_joined.contains("SUBAGENT_TAIL_END"),
        "wrapped SubagentViewer rows must scroll to reveal tail; rendered=\n{sub_text}"
    );

    let mut img_pref_app = AppState::new("/repo/metis-pi".into(), false);
    img_pref_app.store.doc.set_kitty_graphics(true);
    let ready_cmds = img_pref_app.handle_host_envelope(WireEnvelope::control(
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
    let settings_req = ready_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::SettingsGet(_)) => e.id.clone(),
            _ => None,
        })
        .expect("HostReady must sync persisted host settings");
    let _ = img_pref_app.handle_host_envelope(WireEnvelope::data(
        Some("hopen-1".into()),
        Some(2),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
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
    let _ = img_pref_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::Response(ResponsePayload {
            request_id: settings_req,
            ok: true,
            result: Some(json!({ "settings": { "showImages": false } })),
            error: None,
        }),
    ));
    assert!(!img_pref_app.store.doc.show_images());
    let _ = img_pref_app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(4),
        Message::ToolFinished(ToolFinishedPayload {
            run_id: "r-img-pref".into(),
            live_id: "tc-img-pref".into(),
            tool_call_id: "tc-img-pref".into(),
            parent_tool_call_id: None,
            tool_name: "read".into(),
            is_error: false,
            background: None,
            preview_text: "ok".into(),
            truncated: false,
            body_ref: None,
            duration_ms: Some(5),
            images: vec![metis_tui_protocol::ToolImagePayload {
                mime_type: "image/png".into(),
                data: Some(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, minimal_1x1_png())),
                path: None,
            }],
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let (_, ansi_hidden) = img_pref_app.render_ansi(None, 100, 30, &emitter);
    assert!(!ansi_hidden.contains("\x1b_G"), "showImages=false must suppress Kitty graphics");
    img_pref_app.store.doc.set_show_images(true);
    let (_, ansi_shown) = img_pref_app.render_ansi(None, 100, 30, &emitter);
    assert!(ansi_shown.contains("\x1b_G"), "re-enabling showImages must invalidate cache and emit Kitty graphics");

    let mut oauth_app = ready_app();
    let long_oauth_url = format!(
        "https://auth.example.com/oauth/authorize?client_id=abc&state={}&code_challenge=TAIL_CHALLENGE_END",
        "x".repeat(120)
    );
    oauth_app.modals.open_selector(ActiveSelector::AuthLogin(
        metis_tui_widgets::AuthLoginModal::oauth("openai-codex", "lid-1", long_oauth_url.clone(), "Open URL:"),
    ));
    let (oauth_buf, oauth_ansi) = oauth_app.render_ansi(None, 100, 24, &emitter);
    let auth_rect = oauth_app.last_geometry.auth_login;
    let comp_rect = oauth_app.last_geometry.composer_box;
    assert!(!auth_rect.is_empty(), "OAuth login panel must occupy inline dock rect");
    assert!(
        auth_rect.y >= comp_rect.bottom(),
        "OAuth login panel must render inline below composer_box: auth={auth_rect:?} composer={comp_rect:?}"
    );
    let oauth_text: String = (auth_rect.y..auth_rect.bottom())
        .map(|y| {
            (auth_rect.x..auth_rect.right())
                .map(|x| oauth_buf.get(x, y).map_or(" ", |c| c.grapheme.as_str()))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        oauth_text.contains("TAIL_CHALLENGE_END"),
        "OAuth login panel must wrap and display the complete authorization URL; rendered=\n{oauth_text}"
    );
    assert!(
        !oauth_text.contains('│') && !oauth_text.contains('╭') && !oauth_text.contains('╰'),
        "Inline OAuth login panel must not render a boxed popup; rendered=\n{oauth_text}"
    );
    let osc8_open = format!("\x1b]8;;{long_oauth_url}\x1b\\");
    assert!(
        oauth_ansi.matches(&osc8_open).count() >= 3,
        "Every wrapped OAuth URL line and click hint must emit full-URL OSC 8 hyperlink"
    );

    let url_rows: Vec<u16> = (auth_rect.y..auth_rect.bottom())
        .filter(|&y| {
            let line: String = (auth_rect.x..auth_rect.right())
                .map(|x| oauth_buf.get(x, y).map_or(" ", |c| c.grapheme.as_str()))
                .collect();
            line.contains("https://auth.example.com") || line.contains("TAIL_CHALLENGE_END")
        })
        .collect();
    assert!(url_rows.len() >= 2, "Long OAuth URL must wrap across multiple rows: {url_rows:?}");
    let url_first_y = url_rows[0];
    let url_last_y = *url_rows.last().unwrap();
    for &uy in &url_rows {
        let cell = oauth_buf.get(auth_rect.x + 2, uy).expect("url cell");
        assert_eq!(
            oauth_buf.hyperlinks().get(cell.hyperlink_id),
            Some(long_oauth_url.as_str()),
            "Wrapped URL row {uy} must link to the complete OAuth URL"
        );
    }

    let mut wheel = WheelScrollAccelerator::default();
    let click_row2_press = MouseEvent {
        action: MouseAction::Press,
        button: MouseButton::Left,
        x: auth_rect.x + 4,
        y: url_last_y,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let click_row2_release = MouseEvent { action: MouseAction::Release, ..click_row2_press };
    let _ = oauth_app.handle_mouse(click_row2_press, &mut wheel, now);
    let open_cmds = oauth_app.handle_mouse(click_row2_release, &mut wheel, now);
    assert_eq!(
        open_cmds,
        vec![AppCommand::OpenUrl(long_oauth_url.clone())],
        "Clicking second wrapped URL row must open the complete OAuth URL"
    );

    let drag_start = MouseEvent {
        action: MouseAction::Press,
        button: MouseButton::Left,
        x: auth_rect.x + 1,
        y: url_first_y,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let drag_end = MouseEvent {
        action: MouseAction::Drag,
        button: MouseButton::Left,
        x: auth_rect.right().saturating_sub(1),
        y: url_last_y,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let drag_release = MouseEvent { action: MouseAction::Release, ..drag_end };
    let _ = oauth_app.handle_mouse(drag_start, &mut wheel, now + Duration::from_secs(1));
    let _ = oauth_app.handle_mouse(drag_end, &mut wheel, now + Duration::from_secs(1));
    let drag_cmds = oauth_app.handle_mouse(drag_release, &mut wheel, now + Duration::from_secs(1));
    assert!(
        drag_cmds.iter().any(|c| matches!(c, AppCommand::CopyToClipboard(u) if u == &long_oauth_url)),
        "Dragging across wrapped OAuth URL lines must copy the exact unbroken URL: {drag_cmds:?}"
    );

    let dbl_t = now + Duration::from_secs(2);
    let _ = oauth_app.handle_mouse(click_row2_press, &mut wheel, dbl_t);
    let _ = oauth_app.handle_mouse(click_row2_release, &mut wheel, dbl_t + Duration::from_millis(20));
    let dbl_cmds = oauth_app.handle_mouse(click_row2_press, &mut wheel, dbl_t + Duration::from_millis(80));
    let _ = oauth_app.handle_mouse(click_row2_release, &mut wheel, dbl_t + Duration::from_millis(100));
    assert!(
        dbl_cmds.iter().any(|c| matches!(c, AppCommand::CopyToClipboard(u) if u == &long_oauth_url)),
        "Double-clicking any wrapped OAuth URL row must select and copy the complete URL: {dbl_cmds:?}"
    );

    oauth_app.copy_on_select = false;
    let ctrlc_t = now + Duration::from_secs(3);
    let _ = oauth_app.handle_mouse(drag_start, &mut wheel, ctrlc_t);
    let _ = oauth_app.handle_mouse(drag_end, &mut wheel, ctrlc_t);
    let _ = oauth_app.handle_mouse(drag_release, &mut wheel, ctrlc_t);
    let ctrlc_copy = oauth_app.handle_key_sequence("\x03", ctx, ctrlc_t + Duration::from_millis(50));
    assert!(
        ctrlc_copy.iter().any(|c| matches!(c, AppCommand::CopyToClipboard(u) if u == &long_oauth_url)),
        "Ctrl+C with active OAuth URL selection must copy selection without cancelling login: {ctrlc_copy:?}"
    );
    assert!(
        matches!(oauth_app.modals.selector, Some(ActiveSelector::AuthLogin(_))),
        "Ctrl+C copy must keep OAuth login open"
    );

    let copy_cmds = oauth_app.handle_key_sequence("\x19", ctx, now);
    assert!(
        copy_cmds.iter().any(|c| matches!(c, AppCommand::CopyToClipboard(u) if u == &long_oauth_url)),
        "Ctrl+Y in OAuth panel must copy the complete authorization URL"
    );
    let copy_x_cmds = oauth_app.handle_key_sequence("\x18", ctx, now);
    assert!(
        copy_x_cmds.iter().any(|c| matches!(c, AppCommand::CopyToClipboard(u) if u == &long_oauth_url)),
        "Ctrl+X in OAuth panel must copy the complete authorization URL"
    );

    let assert_inline_no_box = |app: &mut AppState, label: &str| {
        let (buf, _) = app.render_ansi(None, 100, 28, &emitter);
        let inline = app.last_geometry.inline_panel;
        let comp = app.last_geometry.composer_box;
        assert!(!inline.is_empty(), "{label} must render in inline bottom dock");
        assert!(
            inline.y >= comp.bottom(),
            "{label} must sit below composer_box: inline={inline:?} comp={comp:?}"
        );
        let text: String = (inline.y..inline.bottom())
            .map(|y| {
                (inline.x..inline.right())
                    .map(|x| buf.get(x, y).map_or(" ", |c| c.grapheme.as_str()))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains('│') && !text.contains('╭') && !text.contains('╰') && !text.contains('┌') && !text.contains('└'),
            "{label} must not render boxed popup walls:\n{text}"
        );
    };

    let mut ui_app = ready_app();
    ui_app.modals.open_selector(ActiveSelector::Model(metis_tui_widgets::ModelSelector::new(vec![
        metis_tui_widgets::ModelChoice {
            provider: "openai".into(),
            model_id: "gpt-5".into(),
            display_name: "GPT-5".into(),
            label: None,
            rank: 0,
            context_window: Some(128_000),
            input_cost_per_m: None,
            output_cost_per_m: None,
            is_subscription: false,
            is_current: true,
        },
    ])));
    assert_inline_no_box(&mut ui_app, "ModelSelector");

    ui_app.modals.open_selector(ActiveSelector::Thinking(
        metis_tui_widgets::ThinkingSelector::for_levels(&["off".into(), "high".into()], "high"),
    ));
    assert_inline_no_box(&mut ui_app, "ThinkingSelector");

    ui_app.modals.open_selector(ActiveSelector::Settings(metis_tui_widgets::SettingsSelector::new(vec![
        metis_tui_widgets::SettingItem {
            id: "autoCompact".into(),
            label: "Auto compact".into(),
            description: "Compact automatically".into(),
            kind: metis_tui_widgets::SettingKind::Bool(true),
        },
    ])));
    assert_inline_no_box(&mut ui_app, "SettingsSelector");

    ui_app.modals.open_selector(ActiveSelector::Trust {
        cwd: "/repo".into(),
        current_trusted: false,
        selected: 0,
    });
    assert_inline_no_box(&mut ui_app, "TrustSelector");
    ui_app.modals.close_selector();

    ui_app.modals.decisions.push(metis_tui_app::modals::DecisionModal::new(DecisionOpenPayload {
        request_id: "dec-inline".into(),
        kind: DecisionKind::Confirm,
        title: "Confirm Action".into(),
        message: Some("Proceed?".into()),
        options: Vec::new(),
        fields: Vec::new(),
        placeholder: None,
        prefill: None,
        cancellable: true,
        deadline_ms: None,
        blocked_kind: BlockedKind::Permission,
    }));
    assert_inline_no_box(&mut ui_app, "DecisionModal");
    ui_app.modals.decisions.clear();

    let _ = ui_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(88),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "ext-inline".into(),
            kind: NativeViewKind::Unknown("ext_custom".into()),
            title: "Inline Ext".into(),
            generation: 1,
            state: json!({ "overlay": false, "lines": ["line 1", "line 2", "line 3"] }),
        }),
    ));
    assert_inline_no_box(&mut ui_app, "ExtCustomOverlay(overlay=false)");
    ui_app.modals.overlays.clear();

    ui_app.composer.set_text("/hotkeys".into());
    let _ = ui_app.handle_key_sequence("\r", ctx, now);
    assert!(ui_app.modals.selector.is_none(), "/hotkeys must print into transcript");
    assert!(
        ui_app
            .store
            .doc
            .entries()
            .iter()
            .any(|e| e.kind == metis_tui_app::history::EntryKind::Custom("Keyboard Shortcuts".into())),
        "/hotkeys must append Keyboard Shortcuts entry to transcript"
    );
    ui_app.composer.set_text("/changelog".into());
    let _ = ui_app.handle_key_sequence("\r", ctx, now);
    assert!(ui_app.modals.selector.is_none(), "/changelog must print into transcript");
    assert!(
        ui_app
            .store
            .doc
            .entries()
            .iter()
            .any(|e| e.kind == metis_tui_app::history::EntryKind::Custom("Changelog".into())),
        "/changelog must append Changelog entry to transcript"
    );
    let (info_buf, _) = ui_app.render_ansi(None, 100, 28, &emitter);
    assert!(
        ui_app.last_geometry.inline_panel.is_empty(),
        "info commands must not open an inline or floating modal"
    );
    let _ = info_buf;

    let mut btw_busy_app = ready_app();
    let _ = btw_busy_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(10),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "btw".into(),
            kind: NativeViewKind::Btw,
            title: "BTW".into(),
            generation: 1,
            state: json!({ "busy": true, "status": "streaming", "thread": [] }),
        }),
    ));
    for ch in "keep my draft".chars() {
        let _ = btw_busy_app.handle_key_sequence(&ch.to_string(), ctx, now);
    }
    let busy_submit = btw_busy_app.handle_key_sequence("\r", ctx, now);
    assert!(busy_submit.is_empty(), "submitting while BTW is busy must not send prompt");
    let active_btw = btw_busy_app.modals.overlays.iter().find(|o| o.view_id == "btw").expect("btw overlay");
    let ActiveMetisPanel::Btw(btw) = &active_btw.panel else {
        panic!("expected btw panel");
    };
    assert_eq!(btw.draft.text(), "keep my draft", "submitting while BTW is busy must retain the draft");
    let _ = btw_busy_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(11),
        Message::ViewStatePatch(ViewStatePatchPayload {
            view_id: "btw".into(),
            generation: 1,
            patch: json!({ "busy": false, "status": "idle", "draft": "restored from host" }),
        }),
    ));
    let active_btw2 = btw_busy_app.modals.overlays.iter().find(|o| o.view_id == "btw").expect("btw overlay");
    let ActiveMetisPanel::Btw(btw2) = &active_btw2.panel else {
        panic!("expected btw panel");
    };
    assert_eq!(btw2.draft.text(), "keep my draft", "host draft must not clobber existing local draft edits");
    let _ = btw_busy_app.handle_key_sequence("\r", ctx, now);
    let _ = btw_busy_app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(12),
        Message::ViewStatePatch(ViewStatePatchPayload {
            view_id: "btw".into(),
            generation: 1,
            patch: json!({ "busy": true, "status": "streaming", "draft": "restored from host" }),
        }),
    ));
    let active_btw3 = btw_busy_app.modals.overlays.iter().find(|o| o.view_id == "btw").expect("btw overlay");
    let ActiveMetisPanel::Btw(btw3) = &active_btw3.panel else {
        panic!("expected btw panel");
    };
    assert_eq!(
        btw3.draft.text(),
        "restored from host",
        "rejected draft returned by BtwBridge must restore when local draft was cleared"
    );
}

#[test]
fn tree_window_mode_loads_active_tail_and_branches_with_zero_followup_rpcs() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    app.composer.set_text("/tree".into());
    let open_cmds = app.handle_key_sequence("\r", ctx, now);
    let req = open_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) => match &e.message {
                Message::TreeChildren(r) => Some(r.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("/tree must send TreeChildren request");
    assert_eq!(req.window, Some(true));

    let mut snap = sample_snapshot();
    snap.snapshot_leaf_id = Some("e-900".into());
    let followup = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(70),
        Message::TreeChildrenResult(TreeChildrenResultPayload {
            snapshot: snap,
            items: vec![
                TreeChildItem {
                    entry_id: "e-400".into(),
                    parent_id: Some("e-399".into()),
                    entry_type: "message".into(),
                    role: Some("user".into()),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    label: Some("cp-400".into()),
                    preview: Some("Branch point".into()),
                    child_count: 2,
                },
                TreeChildItem {
                    entry_id: "side-400".into(),
                    parent_id: Some("e-400".into()),
                    entry_type: "message".into(),
                    role: Some("assistant".into()),
                    timestamp: "2026-01-01T00:00:01Z".into(),
                    label: None,
                    preview: Some("Side reply".into()),
                    child_count: 1,
                },
                TreeChildItem {
                    entry_id: "e-899".into(),
                    parent_id: Some("e-898".into()),
                    entry_type: "message".into(),
                    role: Some("user".into()),
                    timestamp: "2026-01-01T00:01:00Z".into(),
                    label: None,
                    preview: Some("Tail prompt".into()),
                    child_count: 1,
                },
                TreeChildItem {
                    entry_id: "e-900".into(),
                    parent_id: Some("e-899".into()),
                    entry_type: "message".into(),
                    role: Some("assistant".into()),
                    timestamp: "2026-01-01T00:01:01Z".into(),
                    label: None,
                    preview: Some("Active leaf".into()),
                    child_count: 0,
                },
            ],
            next_cursor: None,
            has_more: false,
            window_complete: Some(true),
        }),
    ));
    assert!(followup.is_empty(), "windowComplete response must not trigger recursive RPC cascade");
    let Some(ActiveSelector::Tree(tree)) = &app.modals.selector else {
        panic!("expected TreeSelector open");
    };
    assert_eq!(tree.nodes.len(), 4);
    assert_eq!(tree.nodes[tree.selected].entry_id, "e-900");
    assert!(tree.nodes.iter().any(|n| n.entry_id == "e-900" && n.is_active_branch));
    assert!(tree.nodes.iter().any(|n| n.entry_id == "side-400" && n.depth == 1 && !n.is_active_branch));
}

#[test]
fn phase5_shortcuts_streaming_steer_followup_clear_queue_and_commands() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    app.composer.set_text("ab".into());
    app.composer.move_left();
    let del_cmds = app.handle_key_sequence("\x04", ctx, now);
    assert!(del_cmds.is_empty());
    assert_eq!(app.composer.text(), "a");

    app.composer.clear();
    let quit_cmds = app.handle_key_sequence("\x04", ctx, now);
    assert!(quit_cmds.iter().any(|c| matches!(c, AppCommand::Quit { .. })));
    app.should_quit = false;

    app.store.active_run_id = Some("run-live".into());
    app.composer.set_text("steer now".into());
    let steer_cmds = app.handle_key_sequence("\r", ctx, now);
    assert!(steer_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(&e.message, Message::TurnSteer(p) if p.text == "steer now")
    )));

    app.composer.set_text("later".into());
    let fu_cmds = app.handle_key_sequence("\x1b\r", ctx, now);
    assert!(fu_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(&e.message, Message::TurnFollowUp(p) if p.text == "later")
    )));

    app.store.pending_steering = vec!["queued-one".into()];
    let clear_cmds = app.handle_key_sequence("\x1b[1;3A", ctx, now);
    let clear_id = clear_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnClearQueue(_)) => e.id.clone(),
            _ => None,
        })
        .expect("Alt+Up emits TurnClearQueue");
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(90),
        Message::Response(metis_tui_protocol::ResponsePayload {
            request_id: clear_id,
            ok: true,
            result: Some(serde_json::json!({ "steering": ["queued-one"], "followUp": ["queued-two"] })),
            error: None,
        }),
    ));
    assert!(app.composer.text().contains("queued-one"));
    assert!(app.composer.text().contains("queued-two"));

    app.store.active_run_id = None;
    app.composer.clear();
    app.double_escape_action = "none".into();
    let _ = app.handle_key_sequence("\x1b", ctx, now);
    let _ = app.handle_key_sequence("\x1b", ctx, now + Duration::from_millis(100));
    assert!(app.modals.selector.is_none());

    app.composer.set_text("/model claude".into());
    let _ = app.handle_key_sequence("\r", ctx, now + Duration::from_millis(200));
    let Some(ActiveSelector::Model(ms)) = &app.modals.selector else {
        panic!("expected ModelSelector");
    };
    assert_eq!(ms.query.text(), "claude");
    app.modals.selector = None;

    app.composer.set_text("/debug".into());
    let _ = app.handle_key_sequence("\r", ctx, now + Duration::from_millis(250));
    assert!(app
        .store
        .notifications
        .iter()
        .any(|n| n.message.contains("conn:") && n.message.contains("viewport:")));

    app.composer.set_text("/share".into());
    let share_cmds = app.handle_key_sequence("\r", ctx, now + Duration::from_millis(300));
    assert!(share_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(e.message, Message::SessionExportHtml(_))
    )));

    let mut dormant = AppState::new("/tmp/metis-dormant".into(), false);
    dormant.store.connection = metis_tui_app::store::ConnectionState::Dormant { hibernated: false };
    let _ = dormant.handle_key_sequence("/", ctx, now);
    let full_frame = dormant.render_frame(120, 30);
    let ac = full_frame.geometry.autocomplete;
    assert!(!ac.is_empty(), "slash menu must render inline");
    assert_eq!(ac.y, full_frame.geometry.composer_box.bottom(), "slash menu must sit directly below composer");
    assert_eq!(ac.width, full_frame.geometry.composer_box.width, "slash menu must span full composer width");
    assert!(ac.bottom() <= full_frame.geometry.footer.y, "slash menu must stay above footer");
    let screen_text: String = (0..30)
        .map(|y| (0..120).map(|x| full_frame.buffer.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!screen_text.contains("Completions (Tab/Enter)"), "must not render floating blue popup box");
    assert!(screen_text.contains("→ settings"), "first canonical slash command must show bare name with arrow");
    assert!(screen_text.contains("(1/"), "must render (selected/total) scroll indicator");

    let _ = dormant.handle_key_sequence("\x1b[6~", ctx, now);
    assert_eq!(dormant.composer.autocomplete.as_ref().unwrap().selected, 5, "PageDown pages autocomplete");
    let _ = dormant.handle_key_sequence("\x1b[5~", ctx, now);
    assert_eq!(dormant.composer.autocomplete.as_ref().unwrap().selected, 0, "PageUp pages autocomplete");

    let mut wheel = WheelScrollAccelerator::default();
    let _ = dormant.handle_mouse(
        MouseEvent {
            x: ac.x + 2,
            y: ac.y + 1,
            button: MouseButton::None,
            action: MouseAction::WheelDown,
            modifiers: MouseModifiers::default(),
            raw_button: 65,
        },
        &mut wheel,
        now,
    );
    assert_eq!(dormant.composer.autocomplete.as_ref().unwrap().selected, 1, "wheel scrolls autocomplete");

    let _ = dormant.handle_key_sequence("d", ctx, now);
    let menu = dormant.composer.autocomplete.as_ref().expect("dormant slash completion");
    assert!(menu.items.iter().any(|i| i.label == "/debug"));

    let mut arg_app = ready_app();
    let _ = arg_app.handle_key_sequence("/", ctx, now);
    let _ = arg_app.handle_key_sequence("m", ctx, now);
    let _ = arg_app.handle_key_sequence("o", ctx, now);
    let slash_rev = arg_app.composer.draft_rev();
    assert!(arg_app.composer.apply_completion_result(metis_tui_protocol::CompletionResultPayload {
        draft_rev: slash_rev,
        coord_unit: metis_tui_protocol::CoordUnit::Utf16CodeUnit,
        replace_start: 0,
        replace_end: 3,
        items: vec![metis_tui_protocol::CompletionItem {
            value: "/model ".into(),
            label: "/model".into(),
            description: Some("<provider/model> — Select model".into()),
            kind: Some("command".into()),
        }],
    }));
    let tab_arg_cmds = arg_app.handle_key_sequence("\t", ctx, now);
    assert_eq!(arg_app.composer.text(), "/model ");
    assert!(tab_arg_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(
            &e.message,
            Message::CompletionQuery(q) if q.trigger == metis_tui_protocol::CompletionTrigger::Argument
                && q.line_text == "/model "
                && q.prefix.is_empty()
        )
    )), "Tab accepting /model must immediately query argument completions");
    let _ = arg_app.handle_key_sequence("g", ctx, now);
    let _ = arg_app.handle_key_sequence("p", ctx, now);
    let _ = arg_app.handle_key_sequence("t", ctx, now);
    let arg_rev = arg_app.composer.draft_rev();
    assert!(arg_app.composer.apply_completion_result(metis_tui_protocol::CompletionResultPayload {
        draft_rev: arg_rev,
        coord_unit: metis_tui_protocol::CoordUnit::Utf16CodeUnit,
        replace_start: 7,
        replace_end: 10,
        items: vec![metis_tui_protocol::CompletionItem {
            value: "openai/gpt-5.4".into(),
            label: "gpt-5.4".into(),
            description: Some("openai".into()),
            kind: Some("argument".into()),
        }],
    }));
    let ctrl_w_cmds = arg_app.handle_key_sequence("\x17", ctx, now);
    assert_eq!(arg_app.composer.text(), "/model ");
    assert!(arg_app.composer.autocomplete.is_none(), "Ctrl+W must clear stale autocomplete");
    assert!(ctrl_w_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(
            &e.message,
            Message::CompletionQuery(q) if q.trigger == metis_tui_protocol::CompletionTrigger::Argument
                && q.line_text == "/model "
                && q.prefix.is_empty()
        )
    )), "Ctrl+W back to /model  must immediately requery argument completions");
    let ctrl_u_cmds = arg_app.handle_key_sequence("\x15", ctx, now);
    assert_eq!(arg_app.composer.text(), "");
    assert!(arg_app.composer.autocomplete.is_none());
    assert!(ctrl_u_cmds.is_empty());

    let mut resume_app = AppState::new("/work/proj".into(), false);
    let boot_payload = BootDecisionPayload {
        request_id: "boot-r1".into(),
        boot_id: "b1".into(),
        kind: BootDecisionKind::Resume,
        canonical_cwd: "/work/proj".into(),
        title: "Resume session".into(),
        message: Some("scope:local".into()),
        options: vec![
            BootDecisionOption {
                id: "/home/u/.pi/s1.jsonl".into(),
                label: "Alpha Fix".into(),
                description: Some(r#"{"n":"Alpha Fix","p":"fix bug","m":7,"t":1765000000000,"c":"/work/proj","l":true}"#.into()),
                destructive: false,
            },
            BootDecisionOption {
                id: "/home/u/.pi/s2.jsonl".into(),
                label: "Beta Task".into(),
                description: Some(r#"{"p":"beta task","m":3,"t":1764990000000,"c":"/work/proj","l":true}"#.into()),
                destructive: false,
            },
        ],
        deadline_ms: None,
        blocked_kind: BlockedKind::Question,
    };
    let _ = resume_app.handle_host_envelope(WireEnvelope::control(None, None, Message::BootDecision(boot_payload.clone())));
    let rframe = resume_app.render_frame(120, 28);
    let rscreen: String = (0..28)
        .map(|y| (0..120).map(|x| rframe.buffer.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rscreen.contains("Resume Session (Current Folder)"), "must render Classic TS resume header");
    assert!(rscreen.contains("◉ Current Folder"), "must show scope indicator");
    assert!(rscreen.contains("Sort: Threaded"), "must show Classic TS Threaded sort");
    assert!(rscreen.contains("› Alpha Fix"), "must render selected session with › cursor");
    assert!(!rscreen.contains("Ask anything..."), "boot resume must render full-screen without chat composer");

    let _ = resume_app.handle_key_sequence("b", ctx, now);
    let _ = resume_app.handle_key_sequence("e", ctx, now);
    let _ = resume_app.handle_key_sequence("t", ctx, now);
    let enter_cmds = resume_app.handle_key_sequence("\r", ctx, now);
    assert!(enter_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(&e.message, Message::BootReply(r) if r.choice_id.as_deref() == Some("/home/u/.pi/s2.jsonl"))
    )));

    let _ = resume_app.handle_host_envelope(WireEnvelope::control(None, None, Message::BootDecision(boot_payload.clone())));
    let tab_cmds = resume_app.handle_key_sequence("\t", ctx, now);
    assert!(tab_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(&e.message, Message::BootReply(r) if r.choice_id.as_deref() == Some("__scope__:all"))
    )));

    let _ = resume_app.handle_host_envelope(WireEnvelope::control(None, None, Message::BootDecision(boot_payload)));
    let esc_cmds = resume_app.handle_key_sequence("\x1b", ctx, now);
    assert!(esc_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(&e.message, Message::BootReply(r) if r.cancelled)
    )));
    resume_app.handle_host_disconnected("eof".into(), String::new());
    assert!(resume_app.should_quit, "cancelling -r must exit cleanly instead of stuck disconnected");
    assert_eq!(resume_app.boot_exit_message.as_deref(), Some("No session selected"));
}

#[test]
fn parity_startup_diagnostics_scroll_in_transcript_and_jump_to_latest_pill() {
    let mut app = AppState::new("/repo/metis-pi".into(), false);
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();
    let mut wheel = WheelScrollAccelerator::default();
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::HostReady(HostReadyPayload {
            snapshot: sample_snapshot(),
            has_model: true,
            needs_login: false,
            project_trusted: true,
            cwd: None,
            diagnostics: vec![metis_tui_protocol::DiagnosticItem {
                level: metis_tui_protocol::NotifyLevel::Warning,
                message: "Extension /ext/foo.ts could not be loaded".into(),
            }],
        }),
    ));
    assert!(app.store.notifications.is_empty(), "startup diagnostics must not pin toast dock");
    let mut items = Vec::new();
    for i in 0..25 {
        items.push(metis_tui_protocol::HistoryItem {
            entry_id: format!("m-{i}"),
            parent_id: None,
            entry_type: "message".into(),
            role: Some(if i % 2 == 0 { "user" } else { "assistant" }.into()),
            timestamp: "2026-12-06T07:00:00Z".into(),
            custom_type: None,
            tool_call_id: None,
            parent_tool_call_id: None,
            group_key: None,
            preview_text: Some(format!("Line {i}")),
            body: Some(json!({
                "type": "message",
                "id": format!("m-{i}"),
                "message": { "role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("Line {i}") }
            })),
            body_ref: None,
            truncated: false,
            oversized: false,
            raw_bytes: 64,
        });
    }
    let _ = app.handle_host_envelope(WireEnvelope::data(
        Some("hopen-1".into()),
        Some(2),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
            snapshot: sample_snapshot(),
            items,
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
    let bottom_frame = app.render_frame(100, 20);
    let bottom_text: String = (0..20)
        .map(|y| (0..100).map(|x| bottom_frame.buffer.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(bottom_text.contains("Warning: Extension /ext/foo.ts could not be loaded"), "{bottom_text}");
    assert!(bottom_frame.geometry.jump_to_latest.is_empty(), "pill must be hidden when following tail");

    let _ = app.handle_key_sequence("\x1b[5~", ctx, now);
    assert!(!app.store.doc.follow_tail());
    let scrolled_frame = app.render_frame(100, 20);
    let pill = scrolled_frame.geometry.jump_to_latest;
    assert!(!pill.is_empty(), "pill must appear when scrolled up");
    let pill_row: String = (0..100)
        .map(|x| scrolled_frame.buffer.get(x, pill.y).map_or(" ", |c| c.grapheme.as_str()))
        .collect();
    assert!(pill_row.contains("↓ Jump to latest message · Ctrl+End"), "{pill_row}");

    let _ = app.handle_mouse(
        MouseEvent {
            button: MouseButton::Left,
            action: MouseAction::Press,
            x: pill.x + 2,
            y: pill.y,
            modifiers: metis_tui_tty::mouse::MouseModifiers::default(),
            raw_button: 0,
        },
        &mut wheel,
        now,
    );
    let _ = app.handle_mouse(
        MouseEvent {
            button: MouseButton::Left,
            action: MouseAction::Release,
            x: pill.x + 2,
            y: pill.y,
            modifiers: metis_tui_tty::mouse::MouseModifiers::default(),
            raw_button: 0,
        },
        &mut wheel,
        now,
    );
    assert!(app.store.doc.follow_tail(), "clicking jump-to-latest pill must resume follow_tail");

    let _ = app.handle_key_sequence("\x1b[5~", ctx, now);
    assert!(!app.store.doc.follow_tail());
    let _ = app.handle_key_sequence("\x1b[8^", ctx, now);
    assert!(app.store.doc.follow_tail(), "Ctrl+End must jump to latest message");
}

#[test]
fn parity_batch1_leaks_ctrl_f_ctrl_t_alt_enter_and_wrapped_mentions() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(10),
        Message::Status(metis_tui_protocol::StatusPayload {
            key: "codex-summary".into(),
            text: Some("Interrupted after 1s".into()),
        }),
    ));
    assert!(
        !app.store.statuses.iter().any(|(k, _)| k == "codex-summary"),
        "codex-summary must not leak into footer statuses"
    );

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(11),
        Message::Response(ResponsePayload {
            request_id: "slist-cancel".into(),
            ok: false,
            result: None,
            error: Some(metis_tui_protocol::ProtocolError {
                code: "CANCELLED".into(),
                message: "resume_closed".into(),
                retryable: false,
                details: None,
            }),
        }),
    ));
    assert!(
        !app.store.notifications.iter().any(|n| n.message.contains("resume_closed")),
        "CANCELLED op responses must not leak raw cancel reasons into toast dock"
    );

    let _ = app.handle_key_sequence("\x06", ctx, now);
    assert!(app.modals.search.is_some(), "Ctrl+F on empty composer must open search");
    let _ = app.handle_key_sequence("\x06", ctx, now);
    assert!(app.modals.search.is_none(), "second Ctrl+F must toggle search closed");

    let ctrl_t_cmds = app.handle_key_sequence("\x14", ctx, now);
    assert_eq!(app.store.thinking_mode, metis_tui_widgets::ThinkingDisplayMode::Expanded);
    assert!(
        ctrl_t_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e) if matches!(&e.message, Message::SettingsUpdate(_))
        )),
        "Ctrl+T must persist hideThinkingBlock via SettingsUpdate"
    );
    let _ = app.handle_key_sequence("\x14", ctx, now);
    assert_eq!(app.store.thinking_mode, metis_tui_widgets::ThinkingDisplayMode::Hidden);

    app.composer.set_text(" !ls".into());
    let _ = app.handle_key_sequence("\x1b", ctx, now);
    assert!(app.composer.is_empty(), "Esc must clear leading-space ! bash command");

    app.composer.set_text("hello idle".into());
    let alt_enter_cmds = app.handle_key_sequence("\x1b\r", ctx, now);
    assert!(
        alt_enter_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e) if matches!(&e.message, Message::TurnPrompt(p) if p.text == "hello idle")
        )),
        "Alt+Enter when idle must submit prompt instead of inserting newline"
    );

    app.composer.set_text("check (@src/ma".into());
    let q = app.composer.detect_completion_query(1).expect("wrapped @ mention");
    assert_eq!(q.trigger, metis_tui_protocol::CompletionTrigger::Mention);
    assert_eq!(q.prefix, "src/ma");

    app.composer.set_text("see @\"my docs/re".into());
    let q2 = app.composer.detect_completion_query(1).expect("quoted @ mention");
    assert_eq!(q2.trigger, metis_tui_protocol::CompletionTrigger::Mention);
    assert_eq!(q2.prefix, "my docs/re");
}

#[test]
fn ext_render_resize_viewport_tools_expanded_sync_and_custom_overlay_roundtrip() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    let resize_100 = app.handle_resize_to(100, 32);
    assert_eq!(app.last_geometry.transcript.width, 96);
    assert!(resize_100.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(
                &e.message,
                Message::Action(a)
                    if a.target == "ext_render"
                        && a.kind == "set_viewport"
                        && a.payload.get("width").and_then(|v| v.as_u64()) == Some(96)
                        && a.payload.get("widgetWidth").and_then(|v| v.as_u64()) == Some(96)
            )
    )));
    let resize_80 = app.handle_resize_to(80, 24);
    assert_eq!(app.last_geometry.transcript.width, 76);
    assert!(resize_80.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(
                &e.message,
                Message::Action(a)
                    if a.target == "ext_render"
                        && a.kind == "set_viewport"
                        && a.payload.get("width").and_then(|v| v.as_u64()) == Some(76)
                        && a.payload.get("widgetWidth").and_then(|v| v.as_u64()) == Some(76)
            )
    )));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(2),
        Message::Status(metis_tui_protocol::StatusPayload {
            key: "metis:tools-expanded".into(),
            text: Some("1".into()),
        }),
    ));
    assert!(app.store.tools_expanded);
    assert!(!app.store.statuses.iter().any(|(k, _)| k == "metis:tools-expanded"));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "ext-custom-1".into(),
            kind: NativeViewKind::Unknown("ext_custom".into()),
            generation: 1,
            title: "Canary".into(),
            state: serde_json::json!({
                "overlay": true,
                "hidden": false,
                "lines": ["\x1b[32mOption A\x1b[39m", "Option B"],
                "width": 40,
            }),
        }),
    ));
    assert!(app.modals.has_visible_overlay());
    let key_cmds = app.handle_key_sequence("j", ctx, now);
    assert!(key_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(
                &e.message,
                Message::Action(a)
                    if a.target == "ext-custom-1"
                        && a.kind == "input"
                        && a.payload.get("data").and_then(|v| v.as_str()) == Some("j")
            )
    )));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(4),
        Message::ViewClose(ViewClosePayload {
            view_id: "ext-custom-1".into(),
            reason: Some("done".into()),
        }),
    ));
    assert!(!app.modals.has_visible_overlay());
}

#[test]
fn pi_keybindings_compat_unbind_undo_shift_tab_reload_and_extension_shortcut_passthrough() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let now = Instant::now();

    app.keybindings = metis_tui_app::keybindings::KeybindingsConfig::from_json_str(
        r#"{
            "tui.editor.undo": "ctrl+z",
            "app.suspend": [],
            "app.session.new": "ctrl+shift+n",
            "app.thinking.save": "alt+s"
        }"#,
        false,
        false,
        false,
    );

    let _ = app.handle_key_sequence("a", ctx, now);
    let _ = app.handle_key_sequence("b", ctx, now);
    assert_eq!(app.composer.text(), "ab");
    let undo_cmds = app.handle_key_sequence("\x1a", ctx, now);
    assert!(
        !undo_cmds.iter().any(|c| matches!(c, AppCommand::Suspend)),
        "unbound app.suspend must not suspend on Ctrl+Z"
    );
    assert_ne!(app.composer.text(), "ab", "Ctrl+Z mapped to tui.editor.undo must undo composer");

    for seq in ["\x1b[Z", "\x1b[1;2Z", "\x1b[9;2u"] {
        let cmds = app.handle_key_sequence(seq, ctx, now);
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                AppCommand::SendEnvelope(e) if matches!(&e.message, Message::ThinkingCycle(_))
            )),
            "Shift+Tab variant {seq:?} must emit ThinkingCycle"
        );
    }

    app.pending_ops.insert("tc-unsup".into(), metis_tui_app::commands::PendingControlOp::ThinkingCycle);
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(10),
        Message::Response(ResponsePayload {
            request_id: "tc-unsup".into(),
            ok: true,
            result: Some(serde_json::json!({ "level": null, "supported": false })),
            error: None,
        }),
    ));
    assert!(
        app.store
            .notifications
            .iter()
            .any(|n| n.message.contains("does not support thinking"))
    );

    app.pending_ops.insert("sg-kb".into(), metis_tui_app::commands::PendingControlOp::StartupSettingsSync);
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(11),
        Message::Response(ResponsePayload {
            request_id: "sg-kb".into(),
            ok: true,
            result: Some(serde_json::json!({
                "effectiveKeybindings": { "app.thinking.cycle": ["alt+t"] },
                "extensionShortcuts": [{ "key": "alt+k", "description": "User custom shortcut" }]
            })),
            error: None,
        }),
    ));
    let remapped = app.handle_key_sequence("\x1bt", ctx, now);
    assert!(remapped.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(&e.message, Message::ThinkingCycle(_))
    )));
    let ext_cmds = app.handle_key_sequence("\x1bk", ctx, now);
    assert!(ext_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(&e.message, Message::ShortcutInvoke(p) if p.key == "alt+k")
    )));

    app.available_thinking_levels = vec!["off".into(), "medium".into(), "high".into()];
    metis_tui_app::commands::open_thinking_selector(&mut app);
    let save_cmds = app.handle_key_sequence("\x1bs", ctx, now);
    assert!(save_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e)
            if matches!(&e.message, Message::ThinkingSet(p) if p.persist)
    )));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(11),
        Message::Status(metis_tui_protocol::StatusPayload {
            key: "context-prune".into(),
            text: Some("│ prune: ON · usage: 0 tokens\nNo pending turns".into()),
        }),
    ));
    app.pending_ops.insert("rel-1".into(), metis_tui_app::commands::PendingControlOp::SessionReload);
    let reload_cmds = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(12),
        Message::Response(ResponsePayload {
            request_id: "rel-1".into(),
            ok: true,
            result: Some(serde_json::json!({})),
            error: None,
        }),
    ));
    assert!(reload_cmds.iter().any(|c| matches!(
        c,
        AppCommand::SendEnvelope(e) if matches!(&e.message, Message::SettingsGet(_))
    )));
    assert!(
        app.store
            .footer_snapshot
            .extension_statuses
            .iter()
            .any(|s| s.key == "context-prune" && s.text.contains("prune: ON")),
        "reload ack must not wipe statuses emitted during session_start"
    );
}

#[test]
fn thinking_block_live_timer_auto_fold_exact_hit_area_and_left_right_clicks() {
    let mut app = ready_app();
    let mut wheel = WheelScrollAccelerator::default();
    let t0 = Instant::now();
    let thinking_lines = (1..=10)
        .map(|i| format!("- reasoning step {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::RunStarted(RunStartedPayload {
            run_id: "run-think-1".into(),
            session_id: "sess-1".into(),
            stream_kind: metis_tui_protocol::StreamKind::Main,
        }),
    ));
    app.store.doc.apply_block_delta_at(
        BlockDeltaPayload {
            run_id: "run-think-1".into(),
            live_id: "run-think-1:msg:1".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 0,
            delta: thinking_lines.clone(),
        },
        true,
        t0,
    );
    app.mark_full_dirty();

    assert!(app.store.doc.has_active_thinking());
    assert!(app.next_animation_interval().is_some());

    let f_live = app.render_frame(100, 32);
    let live_texts: Vec<String> = f_live.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        live_texts.iter().any(|l| l.starts_with("thinking 0s")),
        "expected live thinking header: {live_texts:?}"
    );
    assert!(
        live_texts.iter().any(|l| l.contains("│ … 4 above of 10 lines")),
        "expected railed peek hint while streaming: {live_texts:?}"
    );
    assert!(live_texts.iter().any(|l| l.contains("reasoning step 10")));
    assert!(!live_texts.iter().any(|l| l.contains("reasoning step 1\n") || l.trim() == "│ reasoning step 1"));

    let (tick_dirty, _) = app.tick_animations(t0 + Duration::from_secs(4));
    assert!(tick_dirty, "advancing thinking second must invalidate transcript");

    app.store.doc.apply_block_delta_at(
        BlockDeltaPayload {
            run_id: "run-think-1".into(),
            live_id: "run-think-1:msg:1".into(),
            part_id: "1".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "Final assistant answer line.".into(),
        },
        true,
        t0 + Duration::from_secs(4),
    );
    app.mark_full_dirty();
    assert!(!app.store.doc.has_active_thinking());

    let f_folded = app.render_frame(100, 32);
    let folded_texts: Vec<String> = f_folded.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        folded_texts.iter().any(|l| l.trim() == "Thought for 4s"),
        "thinking block must auto-fold with duration on text start: {folded_texts:?}"
    );
    assert!(folded_texts.iter().any(|l| l.contains("Final assistant answer line.")));
    assert!(
        !folded_texts.iter().any(|l| l.contains("reasoning step 10")),
        "folded thinking body must stay hidden: {folded_texts:?}"
    );

    let think_card = app
        .last_clickable_cards
        .iter()
        .find(|c| c.custom_type == "thinking")
        .expect("thinking clickable card")
        .clone();
    assert_eq!(
        think_card.end_row_in_viewport - think_card.start_row_in_viewport,
        1,
        "folded thinking hit area must cover only the summary row, not assistant reply text"
    );

    let transcript = app.last_geometry.transcript;
    let answer_local_row = folded_texts
        .iter()
        .position(|l| l.contains("Final assistant answer line."))
        .expect("answer row");
    let answer_y = transcript.y + answer_local_row as u16;
    let click_x = transcript.x + 2;
    let left_press = |x: u16, y: u16| MouseEvent {
        action: MouseAction::Press,
        button: MouseButton::Left,
        x,
        y,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let left_release = |x: u16, y: u16| MouseEvent {
        action: MouseAction::Release,
        button: MouseButton::Left,
        x,
        y,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };
    let right_press = |x: u16, y: u16| MouseEvent {
        action: MouseAction::Press,
        button: MouseButton::Right,
        x,
        y,
        modifiers: MouseModifiers::default(),
        raw_button: 2,
    };

    let _ = app.handle_mouse(left_press(click_x, answer_y), &mut wheel, t0 + Duration::from_secs(5));
    let _ = app.handle_mouse(left_release(click_x, answer_y), &mut wheel, t0 + Duration::from_secs(5));
    let f_after_answer_click = app.render_frame(100, 32);
    assert!(
        !f_after_answer_click
            .transcript_rows
            .iter()
            .any(|r| r.plain_text().contains("reasoning step 10")),
        "clicking assistant reply text must not toggle thinking"
    );

    let think_y = transcript.y + think_card.start_row_in_viewport as u16;
    let _ = app.handle_mouse(left_press(click_x, think_y), &mut wheel, t0 + Duration::from_secs(6));
    let _ = app.handle_mouse(left_release(click_x, think_y), &mut wheel, t0 + Duration::from_secs(6));
    let f_peek = app.render_frame(100, 32);
    let peek_texts: Vec<String> = f_peek.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        peek_texts.iter().any(|l| l.contains("│ … 4 above of 10 lines")),
        "left-click on Thought label must expand to peek block: {peek_texts:?}"
    );
    assert!(peek_texts.iter().any(|l| l.contains("reasoning step 10")));
    assert!(!peek_texts.iter().any(|l| l.contains("reasoning step 1\n") || l.trim() == "│ reasoning step 1"));

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::EntryLink(metis_tui_protocol::EntryLinkPayload {
            live_id: Some("run-think-1:msg:1".into()),
            entry_id: "persisted-msg-1".into(),
            parent_id: None,
            entry_type: "message".into(),
            durability: metis_tui_protocol::Durability::Written,
            snapshot_leaf_id: Some("persisted-msg-1".into()),
            store_generation: 1,
            user_text: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::RunSettled(RunSettledPayload {
            run_id: "run-think-1".into(),
            aborted: false,
            will_retry: false,
            error: None,
            turn_count: 1,
            message_count: 1,
            tool_result_count: 0,
            stop_reason: Some("stop".into()),
        }),
    ));
    let f_settled = app.render_frame(100, 32);
    assert!(
        f_settled
            .transcript_rows
            .iter()
            .any(|r| r.plain_text().contains("│ … 4 above of 10 lines")),
        "post-thinking click override must survive EntryLink rebind and RunSettled"
    );

    let peek_card = app
        .last_clickable_cards
        .iter()
        .find(|c| c.custom_type == "thinking")
        .expect("peek thinking card")
        .clone();
    let peek_y = transcript.y + peek_card.start_row_in_viewport as u16;
    let _ = app.handle_mouse(left_press(click_x, peek_y), &mut wheel, t0 + Duration::from_secs(7));
    let _ = app.handle_mouse(left_release(click_x, peek_y), &mut wheel, t0 + Duration::from_secs(7));
    let f_reclosed = app.render_frame(100, 32);
    assert!(
        f_reclosed
            .transcript_rows
            .iter()
            .any(|r| r.plain_text().trim() == "Thought for 4s"),
        "second left-click on peek block must close back to Thought for 4s"
    );

    let closed_card = app
        .last_clickable_cards
        .iter()
        .find(|c| c.custom_type == "thinking")
        .expect("closed thinking card")
        .clone();
    let closed_y = transcript.y + closed_card.start_row_in_viewport as u16;
    let _ = app.handle_mouse(right_press(click_x, closed_y), &mut wheel, t0 + Duration::from_secs(8));
    let f_full = app.render_frame(100, 32);
    let full_texts: Vec<String> = f_full.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        full_texts.iter().any(|l| l.contains("reasoning step 1"))
            && full_texts.iter().any(|l| l.contains("reasoning step 10")),
        "right-click press without release must fully expand thinking block: {full_texts:?}"
    );
    assert!(!full_texts.iter().any(|l| l.contains("above of")));

    let full_card = app
        .last_clickable_cards
        .iter()
        .find(|c| c.custom_type == "thinking")
        .expect("full thinking card")
        .clone();
    let full_y = transcript.y + full_card.start_row_in_viewport as u16;
    let _ = app.handle_mouse(right_press(click_x, full_y), &mut wheel, t0 + Duration::from_secs(9));
    let f_collapsed_again = app.render_frame(100, 32);
    assert!(
        f_collapsed_again
            .transcript_rows
            .iter()
            .any(|r| r.plain_text().trim() == "Thought for 4s"),
        "second right-click on expanded thinking block must collapse back to Thought for 4s"
    );
}

#[test]
fn thinking_block_folds_immediately_on_tool_start_and_keeps_per_message_durations() {
    let mut app = ready_app();
    let t0 = Instant::now();

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::RunStarted(RunStartedPayload {
            run_id: "run-tool-think".into(),
            session_id: "sess-1".into(),
            stream_kind: metis_tui_protocol::StreamKind::Main,
        }),
    ));
    app.store.doc.apply_block_delta_at(
        BlockDeltaPayload {
            run_id: "run-tool-think".into(),
            live_id: "run-tool-think:msg:1".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 0,
            delta: "First turn reasoning".into(),
        },
        true,
        t0 - Duration::from_secs(6),
    );
    assert!(app.store.doc.has_active_thinking());

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::ToolStarted(ToolStartedPayload {
            run_id: "run-tool-think".into(),
            live_id: "tc-1".into(),
            tool_call_id: "tc-1".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "bash".into(),
            phase: ToolPhase::Executing,
            args_summary: Some("echo ok".into()),
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        }),
    ));
    assert!(
        !app.store.doc.has_active_thinking(),
        "ToolStarted must close active thinking immediately"
    );

    let f_mid = app.render_frame(100, 32);
    let mid_texts: Vec<String> = f_mid.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        mid_texts.iter().any(|l| l.trim().starts_with("Thought for 6s")),
        "first assistant thinking must fold with its 6s duration when tool starts: {mid_texts:?}"
    );
}

#[test]
fn composer_mouse_and_keyboard_selection_copy_delete_replace_and_highlight() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let mut wheel = WheelScrollAccelerator::default();
    let t0 = Instant::now();

    app.composer.set_text("hello world\n你好世界 test".into());
    let f0 = app.render_frame(100, 30);
    let inner = f0.geometry.composer_inner;

    let mouse_ev = |action: MouseAction, x: u16, y: u16| MouseEvent {
        action,
        button: MouseButton::Left,
        x,
        y,
        modifiers: MouseModifiers::default(),
        raw_button: 0,
    };

    let _ = app.handle_mouse(mouse_ev(MouseAction::Press, inner.x + 6, inner.y), &mut wheel, t0);
    let _ = app.handle_mouse(mouse_ev(MouseAction::Drag, inner.x + 11, inner.y), &mut wheel, t0);
    let _ = app.handle_mouse(mouse_ev(MouseAction::Release, inner.x + 11, inner.y), &mut wheel, t0);
    assert_eq!(app.composer.selected_text().as_deref(), Some("world"));

    let f_sel = app.render_frame(100, 30);
    let sel_bg = app.theme.color(metis_tui_render::ThemeToken::SelectedBg);
    assert_eq!(f_sel.buffer.get(inner.x + 6, inner.y).unwrap().style().bg, sel_bg);
    assert_ne!(f_sel.buffer.get(inner.x, inner.y).unwrap().style().bg, sel_bg);

    let copy_cmds = app.handle_key_sequence("\x03", ctx, t0 + Duration::from_millis(50));
    assert!(
        copy_cmds
            .iter()
            .any(|c| matches!(c, AppCommand::CopyToClipboard(s) if s == "world")),
        "Ctrl+C must copy composer selection: {copy_cmds:?}"
    );
    assert_eq!(app.composer.text(), "hello world\n你好世界 test");
    assert!(!app.composer.has_selection());

    let t_dbl = t0 + Duration::from_secs(1);
    let _ = app.handle_mouse(mouse_ev(MouseAction::Press, inner.x + 1, inner.y), &mut wheel, t_dbl);
    let _ = app.handle_mouse(mouse_ev(MouseAction::Release, inner.x + 1, inner.y), &mut wheel, t_dbl);
    let _ = app.handle_mouse(
        mouse_ev(MouseAction::Press, inner.x + 1, inner.y),
        &mut wheel,
        t_dbl + Duration::from_millis(80),
    );
    let _ = app.handle_mouse(
        mouse_ev(MouseAction::Release, inner.x + 1, inner.y),
        &mut wheel,
        t_dbl + Duration::from_millis(80),
    );
    assert_eq!(app.composer.selected_text().as_deref(), Some("hello"));

    let _ = app.handle_key_sequence("\x7f", ctx, t_dbl + Duration::from_millis(120));
    assert_eq!(app.composer.text(), " world\n你好世界 test");
    assert_eq!(app.composer.cursor(), 0);
    assert!(app.composer.undo());
    assert_eq!(app.composer.text(), "hello world\n你好世界 test");

    let _ = app.render_frame(100, 30);
    let t_cjk = t0 + Duration::from_secs(2);
    let _ = app.handle_mouse(mouse_ev(MouseAction::Press, inner.x, inner.y + 1), &mut wheel, t_cjk);
    let _ = app.handle_mouse(mouse_ev(MouseAction::Drag, inner.x + 4, inner.y + 1), &mut wheel, t_cjk);
    let _ = app.handle_mouse(mouse_ev(MouseAction::Release, inner.x + 4, inner.y + 1), &mut wheel, t_cjk);
    assert_eq!(app.composer.selected_text().as_deref(), Some("你好"));
    let _ = app.handle_key_sequence("X", ctx, t_cjk + Duration::from_millis(50));
    assert_eq!(app.composer.text(), "hello world\nX世界 test");

    let _ = app.handle_key_sequence("\x1b[1;2D", ctx, t_cjk + Duration::from_millis(100));
    assert_eq!(app.composer.selected_text().as_deref(), Some("X"));
    let _ = app.handle_key_sequence("\x1b", ctx, t_cjk + Duration::from_millis(150));
    assert!(!app.composer.has_selection());
    assert_eq!(app.composer.text(), "hello world\nX世界 test");
}

#[test]
fn ts_parity_waves_1_through_5_core_interactions() {
    let mut app = ready_app();
    let ctx = KeyContext::default();
    let t0 = Instant::now();

    let _ = app.handle_paste("@README.md");
    assert!(
        app.composer.autocomplete.is_none(),
        "pasting @mention must not trigger autocomplete"
    );
    app.store.notifications.clear();
    let _ = app.handle_key_sequence("\x03", ctx, t0 + Duration::from_millis(10));
    assert!(app.composer.text().is_empty());
    assert!(
        app.store.notifications.is_empty(),
        "single Ctrl+C on non-empty draft clears silently without exit toast"
    );

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(1),
        Message::Status(StatusPayload {
            key: "custom-ext".into(),
            text: Some("usage: 0 tokens\n7 pending".into()),
        }),
    ));
    let frame = app.render_frame(100, 30);
    let rendered: String = (0..30)
        .map(|y| (0..100).map(|x| frame.buffer.get(x, y).map_or(" ", |c| c.grapheme.as_str())).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("usage: 0 tokens 7 pending"),
        "multiline extension status must join newlines with a space:\n{rendered}"
    );

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::Status(StatusPayload {
            key: "metis:retry-active".into(),
            text: Some("Retrying (1/3 in 4s)…".into()),
        }),
    ));
    let retry_esc = app.handle_key_sequence("\x1b", ctx, t0 + Duration::from_millis(50));
    assert!(
        retry_esc.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnAbortRetry(_))
        )),
        "Esc while retrying must send TurnAbortRetry: {retry_esc:?}"
    );
    assert!(
        !retry_esc.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnAbort(_))
        )),
        "Esc while retrying must not abort the main run"
    );
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(3),
        Message::Status(StatusPayload {
            key: "metis:retry-active".into(),
            text: None,
        }),
    ));

    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(4),
        Message::Status(StatusPayload {
            key: "metis:compaction-active".into(),
            text: Some("Compacting context…".into()),
        }),
    ));
    let compact_esc = app.handle_key_sequence("\x1b", ctx, t0 + Duration::from_millis(100));
    assert!(
        compact_esc.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::TurnAbortCompaction(_))
        )),
        "Esc while compacting must send TurnAbortCompaction: {compact_esc:?}"
    );
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(5),
        Message::Status(StatusPayload {
            key: "metis:compaction-active".into(),
            text: None,
        }),
    ));

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(6),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "ed-1".into(),
            kind: DecisionKind::Editor,
            title: "Edit note".into(),
            message: None,
            options: Vec::new(),
            fields: Vec::new(),
            prefill: Some("hello".into()),
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    let _ = app.handle_key_sequence("\x1b[13;2u", ctx, t0 + Duration::from_millis(120));
    for ch in "world".chars() {
        let mut s = [0u8; 4];
        let _ = app.handle_key_sequence(ch.encode_utf8(&mut s), ctx, t0 + Duration::from_millis(130));
    }
    let ed_cmds = app.handle_key_sequence("\r", ctx, t0 + Duration::from_millis(140));
    assert!(
        ed_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e)
                if matches!(&e.message, Message::DecisionReply(r) if r.request_id == "ed-1" && r.value.as_deref() == Some("hello\nworld"))
        )),
        "Editor modal must insert newline on Shift+Enter and submit on Enter: {ed_cmds:?}"
    );

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(7),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "goal".into(),
            kind: NativeViewKind::Goal,
            title: "Goal".into(),
            generation: 1,
            state: json!({ "goal": { "id": "g1", "objective": "Ship parity", "status": "active" } }),
        }),
    ));
    assert!(app.modals.has_visible_overlay());
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(8),
        Message::ViewStatePatch(ViewStatePatchPayload {
            view_id: "goal".into(),
            generation: 2,
            patch: json!({ "goal": null }),
        }),
    ));
    assert!(
        !app.modals.has_visible_overlay(),
        "GoalPopup must close when receiving a goal: null patch"
    );

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(9),
        Message::ViewOpen(ViewOpenPayload {
            view_id: "btw".into(),
            kind: NativeViewKind::Btw,
            title: "BTW".into(),
            generation: 1,
            state: json!({ "busy": true, "status": "Streaming…", "model": "openai/gpt-5" }),
        }),
    ));
    let btw_esc = app.handle_key_sequence("\x1b", ctx, t0 + Duration::from_millis(160));
    assert!(
        btw_esc.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e)
                if matches!(&e.message, Message::Action(a) if a.target == "btw" && a.kind == "abort")
        )),
        "Esc on busy BTW panel must emit abort instead of closing: {btw_esc:?}"
    );
    assert!(app.modals.has_visible_overlay(), "busy BTW panel must remain open on Esc abort");
    app.modals.close_overlay("btw");

    let q_params = QuestionParams {
        mode: QuestionMode::Blocking,
        questions: vec![QuestionData {
            header: "Pick".into(),
            question: "Pick one".into(),
            multi_select: false,
            options: vec![
                QuestionOption {
                    label: "A".into(),
                    description: "desc a".into(),
                    preview: None,
                },
                QuestionOption {
                    label: "B".into(),
                    description: "desc b".into(),
                    preview: None,
                },
            ],
        }],
    };
    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(10),
        Message::DecisionOpen(DecisionOpenPayload {
            request_id: "q-collapsed-esc".into(),
            kind: DecisionKind::Questionnaire,
            title: "Questions".into(),
            message: None,
            options: Vec::new(),
            fields: Vec::new(),
            prefill: Some(serde_json::to_string(&q_params).unwrap()),
            placeholder: None,
            deadline_ms: None,
            blocked_kind: BlockedKind::Input,
            cancellable: true,
        }),
    ));
    assert!(app.modals.questionnaire.is_some());
    let _ = app.handle_key_sequence("\x1d", ctx, t0 + Duration::from_millis(200));
    assert!(app.modals.questionnaire.as_ref().is_some_and(|q| q.collapsed));
    let q_esc = app.handle_key_sequence("\x1b", ctx, t0 + Duration::from_millis(220));
    assert!(app.modals.questionnaire.is_none(), "Esc must cancel collapsed questionnaire");
    assert!(
        q_esc.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e)
                if matches!(&e.message, Message::DecisionReply(r) if r.request_id == "q-collapsed-esc" && r.cancelled)
        )),
        "Esc on collapsed questionnaire must emit cancelled DecisionReply: {q_esc:?}"
    );
}

#[test]
fn compaction_invalidation_renders_context_compacted_divider_at_transcript_bottom() {
    let mut app = ready_app();
    let mut snap = sample_snapshot();
    snap.branch_view_epoch = 2;
    snap.snapshot_leaf_id = Some("cmp-1".into());
    let inv_cmds = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(3),
        Message::ViewInvalidated(metis_tui_protocol::ViewInvalidatedPayload {
            snapshot: snap.clone(),
            reason: metis_tui_protocol::InvalidationReason::Compaction,
        }),
    ));
    let open_req_id = inv_cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::SendEnvelope(e) if matches!(e.message, Message::HistoryOpen(_)) => e.id.clone(),
            _ => None,
        })
        .expect("compaction ViewInvalidated must request HistoryOpen");
    let _ = app.handle_host_envelope(WireEnvelope::data(
        Some(open_req_id),
        Some(4),
        Message::HistoryPage(metis_tui_protocol::HistoryPagePayload {
            snapshot: snap,
            items: vec![
                metis_tui_protocol::HistoryItem {
                    entry_id: "u-kept".into(),
                    parent_id: None,
                    entry_type: "message".into(),
                    role: Some("user".into()),
                    timestamp: "2026-12-10T00:00:01Z".into(),
                    custom_type: None,
                    tool_call_id: None,
                    parent_tool_call_id: None,
                    group_key: None,
                    preview_text: Some("kept prompt".into()),
                    body: Some(json!({
                        "type": "message",
                        "id": "u-kept",
                        "message": { "role": "user", "content": "kept prompt" }
                    })),
                    body_ref: None,
                    truncated: false,
                    oversized: false,
                    raw_bytes: 80,
                },
                metis_tui_protocol::HistoryItem {
                    entry_id: "cmp-1".into(),
                    parent_id: Some("u-kept".into()),
                    entry_type: "compaction".into(),
                    role: None,
                    timestamp: "2026-12-10T00:00:02Z".into(),
                    custom_type: None,
                    tool_call_id: None,
                    parent_tool_call_id: None,
                    group_key: None,
                    preview_text: Some("compacted summary".into()),
                    body: Some(json!({
                        "type": "compaction",
                        "id": "cmp-1",
                        "firstKeptEntryId": "u-kept",
                        "summary": "compacted summary",
                        "tokensBefore": 120000
                    })),
                    body_ref: None,
                    truncated: false,
                    oversized: false,
                    raw_bytes: 120,
                },
            ],
            older_cursor: None,
            newer_cursor: None,
            has_more_older: false,
            has_more_newer: false,
            high_water_seq: 4,
            active_run_ids: Vec::new(),
            skipped_hidden: 0,
            budget_exhausted: false,
            stale: false,
            viewport_generation: app.store.doc.viewport_generation(),
        }),
    ));

    let frame = app.render_frame(80, 24);
    let tx_w = usize::from(frame.geometry.transcript.width);
    let lines: Vec<String> = app.last_transcript_rows.iter().map(|r| r.plain_text()).collect();
    let expected = format!("<Context compacted>{}", "─".repeat(tx_w - "<Context compacted>".len()));
    let user_row = lines.iter().position(|l| l.contains("kept prompt")).expect("kept prompt visible");
    let cmp_row = lines
        .iter()
        .position(|l| l == &expected)
        .unwrap_or_else(|| panic!("full-width compaction divider ({expected:?}) missing in:\n{}", lines.join("\n")));
    assert!(
        cmp_row > user_row,
        "compaction divider must appear below kept messages:\n{}",
        lines.join("\n")
    );
}

#[test]
fn codemode_mouse_clicks_toggle_script_child_and_output_independently_and_ignore_modifiers() {
    let mut app = AppState::new("/repo".into(), false);
    app.store.connection = metis_tui_app::store::ConnectionState::Ready {
        connection_id: "c1".into(),
        has_model: true,
        needs_login: false,
        project_trusted: true,
    };
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(1),
        Message::ToolStarted(metis_tui_protocol::ToolStartedPayload {
            run_id: "r1".into(),
            live_id: "cm-1".into(),
            tool_call_id: "cm-1".into(),
            parent_tool_call_id: None,
            group_id: None,
            tool_name: "codemode".into(),
            phase: metis_tui_protocol::ToolPhase::Executing,
            args_summary: None,
            tool_summary: Some("Granular click test".into()),
            rendered_lines: None,
            rendered_width: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(2),
        Message::ToolPreview(metis_tui_protocol::ToolPreviewPayload {
            run_id: "r1".into(),
            live_id: "cm-1".into(),
            tool_call_id: "cm-1".into(),
            parent_tool_call_id: None,
            preview_text: "const x = await tools.bash({ command: 'echo 1' });\nreturn x;".into(),
            replace: true,
            truncated: false,
            body_ref: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(3),
        Message::ToolStarted(metis_tui_protocol::ToolStartedPayload {
            run_id: "r1".into(),
            live_id: "cm-1/1".into(),
            tool_call_id: "cm-1/1".into(),
            parent_tool_call_id: Some("cm-1".into()),
            group_id: Some("g1".into()),
            tool_name: "bash".into(),
            phase: metis_tui_protocol::ToolPhase::Executing,
            args_summary: Some("echo child1".into()),
            tool_summary: None,
            rendered_lines: None,
            rendered_width: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(4),
        Message::ToolFinished(metis_tui_protocol::ToolFinishedPayload {
            run_id: "r1".into(),
            live_id: "cm-1/1".into(),
            tool_call_id: "cm-1/1".into(),
            parent_tool_call_id: Some("cm-1".into()),
            tool_name: "bash".into(),
            is_error: false,
            background: None,
            preview_text: (1..=8).map(|i| format!("c1-row-{i}")).collect::<Vec<_>>().join("\n"),
            truncated: false,
            body_ref: None,
            duration_ms: Some(20),
            images: Vec::new(),
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: None,
            codemode_call_groups: None,
        }),
    ));
    let _ = app.handle_host_envelope(WireEnvelope::data(
        None,
        Some(5),
        Message::ToolFinished(metis_tui_protocol::ToolFinishedPayload {
            run_id: "r1".into(),
            live_id: "cm-1".into(),
            tool_call_id: "cm-1".into(),
            parent_tool_call_id: None,
            tool_name: "codemode".into(),
            is_error: false,
            background: None,
            preview_text: "Script completed\nWall time 0.4 seconds\nOutput:\n{\"done\":true}".into(),
            truncated: false,
            body_ref: None,
            duration_ms: Some(400),
            images: Vec::new(),
            diff: None,
            rendered_lines: None,
            rendered_width: None,
            codemode_groups: Some(vec![metis_tui_protocol::CodemodeGroupWire {
                id: "g1".into(),
                summary: "Stage A".into(),
                parent_group_id: None,
                status: "ok".into(),
                sequence: 0,
                error: None,
            }]),
            codemode_call_groups: Some(std::collections::BTreeMap::from([("cm-1/1".into(), "g1".into())])),
        }),
    ));

    let mut wheel = WheelScrollAccelerator::default();
    let mut now = Instant::now();
    let mut click_row = |app: &mut AppState, tx_y: u16, rel_row: usize, mods: MouseModifiers| {
        now += Duration::from_secs(1);
        let y = tx_y + rel_row as u16;
        let press = MouseEvent {
            action: MouseAction::Press,
            button: MouseButton::Left,
            x: 4,
            y,
            modifiers: mods,
            raw_button: 0,
        };
        let release = MouseEvent { action: MouseAction::Release, ..press };
        let _ = app.handle_mouse(press, &mut wheel, now);
        let _ = app.handle_mouse(release, &mut wheel, now);
    };

    let frame = app.render_frame(96, 30);
    let tx_y = frame.geometry.transcript.y;
    let lines = |app: &AppState| -> Vec<String> {
        app.last_transcript_rows.iter().map(|r| r.plain_text()).collect()
    };
    let initial = lines(&app);
    let header_row = initial.iter().position(|l| l.contains("Granular click test")).unwrap();
    let group_row = initial.iter().position(|l| l.contains("Stage A")).unwrap();
    let child_row = initial.iter().position(|l| l.contains("echo child1")).unwrap();
    let footer_row = initial.iter().position(|l| l.contains("Took 0.4s")).unwrap();

    click_row(&mut app, tx_y, header_row, MouseModifiers { shift: true, ..MouseModifiers::default() });
    let _ = app.render_frame(96, 30);
    assert!(!lines(&app).join("\n").contains("const x = await"), "Shift+Click must not expand script");

    click_row(&mut app, tx_y, group_row, MouseModifiers::default());
    let _ = app.render_frame(96, 30);
    assert!(!lines(&app).join("\n").contains("const x = await"), "clicking group header must not expand script");

    click_row(&mut app, tx_y, child_row, MouseModifiers::default());
    let _ = app.render_frame(96, 30);
    let after_child = lines(&app).join("\n");
    assert!(after_child.contains("c1-row-4"), "clicking child must expand only that child");
    assert!(!after_child.contains("const x = await"), "clicking child must not expand script");
    assert!(!after_child.contains("Script output"), "clicking child must not expand script output");

    click_row(&mut app, tx_y, child_row, MouseModifiers::default());
    let _ = app.render_frame(96, 30);
    assert!(!lines(&app).join("\n").contains("c1-row-4"), "second click on child collapses it");

    click_row(&mut app, tx_y, footer_row, MouseModifiers::default());
    let _ = app.render_frame(96, 30);
    let after_footer = lines(&app).join("\n");
    assert!(after_footer.contains("Script output") && after_footer.contains("{\"done\":true}"));
    assert!(!after_footer.contains("const x = await"), "clicking Took footer must not expand script");

    click_row(&mut app, tx_y, header_row, MouseModifiers::default());
    let _ = app.render_frame(96, 30);
    assert!(lines(&app).join("\n").contains("const x = await"), "clicking codemode header expands script");

    app.set_tools_expanded(true);
    app.set_tools_expanded(false);
    let _ = app.render_frame(96, 30);
    let reset_text = lines(&app).join("\n");
    assert!(!reset_text.contains("const x = await") && !reset_text.contains("Script output"), "Ctrl+O resets sub-overrides");
}

#[test]
fn streaming_thinking_peeks_and_auto_folds_even_with_hide_thinking_block_and_ctrl_t() {
    let mut app = ready_app();
    let ctx = KeyContext::new(false, false);
    let t0 = Instant::now();
    let thinking_lines = (1..=10)
        .map(|i| format!("- step {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(1),
        Message::Response(metis_tui_protocol::ResponsePayload {
            request_id: "sync-settings".into(),
            ok: true,
            result: Some(serde_json::json!({ "hideThinkingBlock": true })),
            error: None,
        }),
    ));
    app.apply_hide_thinking_block(true);

    let _ = app.handle_host_envelope(WireEnvelope::control(
        None,
        Some(2),
        Message::RunStarted(RunStartedPayload {
            run_id: "run-peek-1".into(),
            session_id: "sess-1".into(),
            stream_kind: metis_tui_protocol::StreamKind::Main,
        }),
    ));
    app.store.doc.apply_block_delta_at(
        BlockDeltaPayload {
            run_id: "run-peek-1".into(),
            live_id: "run-peek-1:msg:1".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 0,
            delta: thinking_lines.clone(),
        },
        true,
        t0,
    );
    app.mark_full_dirty();

    let f_live = app.render_frame(100, 32);
    let live_text: Vec<String> = f_live.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        live_text.iter().any(|l| l.contains("│ … 4 above of 10 lines")),
        "streaming thinking must still show rolling peek window when hideThinkingBlock=true: {live_text:?}"
    );
    assert!(live_text.iter().any(|l| l.contains("step 10")));

    app.store.doc.apply_block_delta_at(
        BlockDeltaPayload {
            run_id: "run-peek-1".into(),
            live_id: "run-peek-1:msg:1".into(),
            part_id: "1".into(),
            block_kind: "text".into(),
            offset: 0,
            delta: "Done.".into(),
        },
        true,
        t0 + Duration::from_secs(3),
    );
    app.mark_full_dirty();
    let f_done = app.render_frame(100, 32);
    let done_text: Vec<String> = f_done.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        done_text.iter().any(|l| l.trim() == "Thought for 3s"),
        "completed thinking must auto-fold after streaming: {done_text:?}"
    );
    assert!(!done_text.iter().any(|l| l.contains("step 10")));

    let _ = app.handle_key_sequence("\x14", ctx, t0 + Duration::from_secs(4));
    assert_eq!(app.store.thinking_mode, metis_tui_widgets::ThinkingDisplayMode::Expanded);
    let hide_cmds = app.handle_key_sequence("\x14", ctx, t0 + Duration::from_secs(5));
    assert_eq!(app.store.thinking_mode, metis_tui_widgets::ThinkingDisplayMode::Hidden);
    assert!(
        hide_cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendEnvelope(e)
                if matches!(
                    &e.message,
                    Message::SettingsUpdate(p)
                        if p.patch.get("hideThinkingBlock") == Some(&serde_json::json!(true))
                            && p.patch.get("ui.thinkingMode").is_none()
                )
        )),
        "Ctrl+T hide must persist hideThinkingBlock without clobbering ui.thinkingMode"
    );

    app.store.doc.apply_block_delta_at(
        BlockDeltaPayload {
            run_id: "run-peek-1".into(),
            live_id: "run-peek-1:msg:2".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 0,
            delta: thinking_lines.clone(),
        },
        true,
        t0 + Duration::from_secs(6),
    );
    app.mark_full_dirty();
    let f_next = app.render_frame(100, 32);
    let next_text: Vec<String> = f_next.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        next_text.iter().any(|l| l.contains("│ … 4 above of 10 lines")),
        "next streaming thought after Ctrl+T hide must still peek: {next_text:?}"
    );

    let _ = app.handle_key_sequence("\x14", ctx, t0 + Duration::from_secs(7));
    let _ = app.handle_key_sequence("\x14", ctx, t0 + Duration::from_secs(8));
    let f_mid_hide = app.render_frame(100, 32);
    let mid_hide_text: Vec<String> = f_mid_hide.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        !mid_hide_text.iter().any(|l| l.contains("│ … 4 above of 10 lines")),
        "Ctrl+T hide mid-thought must collapse active streaming thought immediately: {mid_hide_text:?}"
    );

    app.set_thinking_mode(metis_tui_widgets::ThinkingDisplayMode::Hidden);
    app.store.doc.apply_block_delta_at(
        BlockDeltaPayload {
            run_id: "run-peek-1".into(),
            live_id: "run-peek-1:msg:3".into(),
            part_id: "0".into(),
            block_kind: "thinking".into(),
            offset: 0,
            delta: thinking_lines,
        },
        true,
        t0 + Duration::from_secs(9),
    );
    app.mark_full_dirty();
    let f_explicit = app.render_frame(100, 32);
    let explicit_text: Vec<String> = f_explicit.transcript_rows.iter().map(|r| r.plain_text()).collect();
    assert!(
        !explicit_text.iter().any(|l| l.contains("│ … 4 above of 10 lines")),
        "explicit ui.thinkingMode=hidden must keep streaming thinking collapsed: {explicit_text:?}"
    );
}

#[test]
fn search_daemon_completion_inserts_pure_paths_without_at_trigger() {
    let mut app = AppState::new("/repo".into(), false);
    app.search_daemon_enabled = true;
    let ctx = KeyContext::new(false, false);
    for ch in "@fo".chars() {
        let _ = app.handle_key_sequence(&ch.to_string(), ctx, Instant::now());
    }
    let candidate = |p: &str| metis_tui_widgets::SearchFileCandidate {
        relative_path: p.into(),
        git_status: String::new(),
        total_frecency_score: 0,
    };
    let cmd = app.apply_search_daemon_result(metis_tui_widgets::ServiceOutcome::Ready(
        metis_tui_widgets::FileAutocompleteResult {
            generation: 1,
            query: "fo".into(),
            total_matched: 6,
            total_files: 6,
            items: vec![
                candidate("src/lib.rs"),
                candidate("src/my file.rs"),
                candidate("@types/global.d.ts"),
                candidate("!date"),
                candidate("/export"),
                candidate("src/"),
            ],
        },
    ));
    assert!(cmd.is_none());
    let menu = app.composer.autocomplete.as_ref().expect("completion menu");
    let values: Vec<&str> = menu.items.iter().map(|i| i.value.as_str()).collect();
    assert_eq!(values, vec![
        "src/lib.rs ",
        "\"src/my file.rs\" ",
        "@types/global.d.ts ",
        "./!date ",
        "\"/export\" ",
        "src/",
    ]);

    let mut check = metis_tui_app::composer::Composer::new();
    check.set_text("@fo".into());
    let q = check.detect_completion_query(1).expect("mention query");
    let replace_start = q.cursor - (q.prefix.encode_utf16().count() as u32 + 1);
    let result = app.composer.autocomplete.clone().unwrap();
    let draft_rev = check.draft_rev();
    assert!(check.apply_completion_result(CompletionResultPayload {
        draft_rev,
        coord_unit: result.coord_unit,
        replace_start,
        replace_end: q.cursor,
        items: result.items,
    }));
    assert!(check.accept_completion());
    assert_eq!(check.text(), "src/lib.rs ");
}
