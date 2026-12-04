//! Integration tests for `AppState` focus priority, Esc/Ctrl+C routing, semantic copy,
//! `vt100` full-frame terminal rendering, and standalone `metis` CLI passthrough binary.

use std::fs;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metis_tui_app::app::{
    AppCommand, AppState, ENV_METIS_CLIPBOARD_SINK, MAX_OSC52_RAW_BYTES, copy_to_clipboard,
    process_stdin_events,
};
use metis_tui_app::cli::ENV_METIS_PI_CLI;
use metis_tui_app::modals::FocusTarget;
use metis_tui_tty::paste_burst::{FlushResult, PasteBurst};
use metis_tui_tty::stdin_buffer::StdinEvent;
use metis_tui_tty::writer::EnvLookup;
use metis_tui_protocol::{
    BlockedKind, BlockDeltaPayload, BootDecisionKind, BootDecisionOption, BootDecisionPayload,
    CompletionItem, CompletionResultPayload, CoordUnit, DecisionField, DecisionKind,
    DecisionOpenPayload, DecisionOption, HistoryViewKind, HostReadyPayload, Message,
    NativeViewKind, RunStartedPayload, SnapshotKey, StreamKind, ToolFinishedPayload, ToolPhase,
    ToolPreviewPayload, ToolStartedPayload, TurnDisposition, TurnAckPayload, ViewOpenPayload,
    WireEnvelope,
};
use metis_tui_render::{DiffEmitter, DiffOptions};
use metis_tui_tty::keys::KeyContext;
use metis_tui_tty::mouse::{MouseAction, MouseButton, MouseEvent, MouseModifiers, WheelScrollAccelerator};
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
            diagnostics: Vec::new(),
        }),
    ));
    // Complete initial history.open with an empty page so live events aren't buffered.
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

    // Put active run, autocomplete, overlay, decision modal, and boot modal simultaneously.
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

    // 1. Esc closes BootDecision fail-closed first.
    assert_eq!(app.focus_target(), FocusTarget::BootModal);
    let c1 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(matches!(c1.as_slice(), [AppCommand::SendEnvelope(e)] if matches!(&e.message, Message::BootReply(r) if r.cancelled)));

    // 2. Next Esc closes DecisionModal fail-closed (confirmed == Some(false), cancelled == true).
    assert_eq!(app.focus_target(), FocusTarget::DecisionModal);
    let c2 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(matches!(
        c2.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::DecisionReply(r) if r.cancelled && r.confirmed == Some(false))
    ));

    // 3. Next Esc closes OverlayView (sending panel close action) without aborting run!
    assert_eq!(app.focus_target(), FocusTarget::OverlayView);
    let c3 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(!app.store.stopping_run);
    assert!(matches!(
        c3.as_slice(),
        [AppCommand::SendEnvelope(e)]
            if matches!(&e.message, Message::Action(a) if a.target == "btw" && a.kind == "close")
    ));
    assert!(app.modals.overlays.is_empty());

    // 4. Next Esc closes Autocomplete without aborting run!
    assert_eq!(app.focus_target(), FocusTarget::Autocomplete);
    let c4 = app.handle_key_sequence("\x1b", ctx, now);
    assert!(c4.is_empty());
    assert!(app.composer.autocomplete.is_none());

    // 5. Final Esc aborts active run on control lane!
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
    // Locate the row containing "Rust ownership".
    let row_idx = app
        .last_transcript_rows
        .iter()
        .position(|r| r.plain_text().contains("Rust ownership"))
        .expect("assistant row visible");

    // Double-click on "ownership" to select the word semantically, or triple-click for full line.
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

    // Ctrl+C copies the semantic text AND preserves the unsent Composer draft!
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

    app.modals.login = Some(metis_tui_app::modals::LoginModal::restricted_default());
    app.composer.set_text("pending prompt".into());
    app.handle_host_disconnected("peer_eof".into(), "node crashed".into());

    assert!(app.store.connection.is_disconnected());
    assert!(app.modals.login.is_none(), "secret modal must close on disconnect");

    // Pressing Enter in disconnected state MUST NOT send turn.prompt!
    let submit_cmds = app.handle_key_sequence("\r", ctx, now);
    assert!(submit_cmds.is_empty());

    // First Ctrl+C clears draft & arms exit; second Ctrl+C within 1.5s quits cleanly.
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
            tool_name: "bash".into(),
            phase: ToolPhase::Executing,
            args_summary: None,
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
            preview_text: "test result: ok. 42 passed".into(),
            truncated: false,
            body_ref: None,
            duration_ms: Some(120),
        }),
    ));

    let (buf1, ansi1) = app.render_ansi(None, 90, 26, &emitter);
    let mut vt = vt100::Parser::new(26, 90, 0);
    vt.process(ansi1.as_bytes());
    let screen1 = vt.screen().contents();
    assert!(screen1.contains("Check Cargo workspace"));
    assert!(screen1.contains("Thinking") && screen1.contains("Ctrl+T"));
    assert!(!screen1.contains("Secret internal reasoning chain"));
    assert!(screen1.contains("compiled cleanly."));
    assert!(screen1.contains("Ran"));
    assert!(screen1.contains("42 passed"));
    assert!(screen1.contains("/repo/metis"));

    // Toggle Ctrl+T -> thinking becomes visible on incremental diff!
    app.store.toggle_thinking_visible();
    let (buf2, ansi2) = app.render_ansi(Some(&buf1), 90, 26, &emitter);
    vt.process(ansi2.as_bytes());
    let screen2 = vt.screen().contents();
    assert!(screen2.contains("Secret internal reasoning chain"));

    // Open restricted Login modal and type secret -> screen MUST display bullets and NEVER raw secret!
    let mut login = metis_tui_app::modals::LoginModal::restricted_default();
    for ch in "sk-live-TOPSECRET-999".chars() {
        login.push_char(ch);
    }
    app.modals.login = Some(login);
    let (buf3, ansi3) = app.render_ansi(Some(&buf2), 90, 26, &emitter);
    vt.process(ansi3.as_bytes());
    let screen3 = vt.screen().contents();
    assert!(screen3.contains("Restricted Login"));
    assert!(screen3.contains("•••••"));
    assert!(!screen3.contains("sk-live-TOPSECRET-999"));

    // Open Form decision modal with options and verify compositing cleanly replaces modal area.
    app.modals.login = None;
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

    // Verify TurnAck clears composer on Started disposition.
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

    // 1. Single typed ASCII char must appear immediately (zero 8ms RetainFirstChar hold!).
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

    // 2. Rapid unbracketed multi-line paste triggers BeginBuffer + captures \r without submitting!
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

    // Flush active burst after idle timeout and apply as paste.
    let flush_at = ts + PasteBurst::recommended_active_flush_delay() + Duration::from_millis(2);
    match burst.flush_if_due(flush_at) {
        FlushResult::Paste(pasted) => {
            assert_eq!(pasted, "hello world\nsecond line\nthird line");
            app.handle_paste(&pasted);
        }
        other => panic!("expected FlushResult::Paste, got {other:?}"),
    }
    assert_eq!(app.composer.text(), "hello world\nsecond line\nthird line");

    // Trailing Enter inside the 120ms burst suppression window inserts newline instead of submitting.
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
    // No leftover temp sibling files in directory.
    let entries: Vec<_> = fs::read_dir(&tmp_dir).unwrap().collect();
    assert_eq!(entries.len(), 1);
    let _ = fs::remove_dir_all(&tmp_dir);

    // Without sink, OSC 52 succeeds within 100 KiB and rejects > 100 KiB cleanly without writing.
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
