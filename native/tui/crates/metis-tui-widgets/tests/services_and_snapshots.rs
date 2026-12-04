use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use metis_tui_render::{CellBuffer, ColorCapability, DiffEmitter, Theme};
use metis_tui_widgets::*;
#[cfg(unix)]
use serde_json::json;

// ===========================================================================
// 1. Native Service Endpoint Hashing & Non-Blocking Loopback IPC Tests
// ===========================================================================

#[test]
fn endpoint_hashing_matches_ts_clients_on_unix_and_windows() {
    let tag = "/opt/metis/metis_serve_ipc:12345:1700000000000";
    let unix_xdg = shared_serve_ipc_endpoint_for(
        tag,
        false,
        Some("/run/user/1000"),
        None,
        Some(1000),
        Path::new("/tmp"),
    );
    assert!(unix_xdg.starts_with("/run/user/1000/metis-pi/serve-ipc-"));
    assert!(unix_xdg.ends_with(".sock"));

    let unix_tmp = shared_serve_ipc_endpoint_for(tag, false, None, None, Some(1000), Path::new("/tmp"));
    assert!(unix_tmp.starts_with("/tmp/metis-pi-1000/serve-ipc-"));
    assert!(unix_tmp.ends_with(".sock"));

    let win = shared_serve_ipc_endpoint_for(tag, true, None, Some("alice"), None, Path::new("/tmp"));
    assert!(win.starts_with(r"\\.\pipe\metis-pi-serve-ipc-"));
    assert!(is_local_named_pipe(&win));

    let search_win = shared_search_daemon_endpoint_for(tag, true, None, Some("alice"), None, Path::new("/tmp"));
    assert!(search_win.starts_with(r"\\.\pipe\metis-pi-search-"));
    assert!(is_local_named_pipe(&search_win));

    // Security boundary: reject remote UNC or non-pipe paths.
    assert!(!is_local_named_pipe(r"\\evil-host\pipe\foo"));
    assert!(!is_local_named_pipe("/tmp/not-a-pipe.sock"));
}

#[test]
fn absent_daemon_returns_unavailable_without_blocking_ui_thread() {
    let tmp = std::env::temp_dir().join(format!("metis-absent-{}", std::process::id()));
    let _ = fs::create_dir_all(tmp.join(".git"));
    let _ = fs::write(tmp.join(".git/HEAD"), "ref: refs/heads/test-branch\n");

    let (root, branch) = find_git_root_and_branch(&tmp).expect("git root");
    assert_eq!(root, tmp);
    assert_eq!(branch.as_deref(), Some("test-branch"));

    let missing_sock = tmp.join("nonexistent.sock").to_string_lossy().into_owned();
    let serve = ServeIpcClient::with_timeout(missing_sock.clone(), Duration::from_millis(100));
    let t0 = Instant::now();
    serve.request_git_changes(tmp.clone());
    assert!(t0.elapsed() < Duration::from_millis(50), "request must never block UI thread");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got = None;
    while Instant::now() < deadline {
        if let Some(res) = serve.poll_git_changes() {
            got = Some(res);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(got, Some(ServiceOutcome::Unavailable(_))), "got: {got:?}");

    let search = SearchDaemonClient::with_timeout(missing_sock, Duration::from_millis(100));
    let gen_id = search.request_file_search(tmp.clone(), "lib".into(), 20);
    assert_eq!(gen_id, 1);
    let mut sgot = None;
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline2 {
        if let Some(res) = search.poll_file_search() {
            sgot = Some(res);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(sgot, Some(ServiceOutcome::Unavailable(_))), "sgot: {sgot:?}");
    let _ = fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn unix_loopback_serve_ipc_and_search_daemon_roundtrip() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    let tmp = std::env::temp_dir().join(format!("metis-ipc-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join(".git")).unwrap();
    fs::write(tmp.join(".git/HEAD"), "ref: refs/heads/feat/ipc\n").unwrap();

    // 1. Mock `metis_serve_ipc` daemon over UDS.
    let serve_sock = tmp.join("serve.sock");
    let serve_listener = UnixListener::bind(&serve_sock).unwrap();
    let serve_thread = thread::spawn(move || {
        if let Ok((stream, _)) = serve_listener.accept() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["op"], json!("git_changes"));
                let resp = json!({
                    "id": req["id"],
                    "ok": true,
                    "result": {
                        "kind": "sample",
                        "rev": "abc1234",
                        "stat": { "additions": 27, "deletions": 9, "files": 4 }
                    }
                });
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = reader.get_mut().write_all(out.as_bytes());
            }
        }
    });

    let serve_client = ServeIpcClient::new(serve_sock.to_string_lossy().into_owned());
    serve_client.request_git_changes(tmp.clone());
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut git_outcome = None;
    while Instant::now() < deadline {
        if let Some(o) = serve_client.poll_git_changes() {
            git_outcome = Some(o);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        git_outcome,
        Some(ServiceOutcome::Ready(GitChangeSummary {
            branch: Some("feat/ipc".into()),
            additions: 27,
            deletions: 9,
            modified_files: 4,
        }))
    );
    drop(serve_client);
    let _ = serve_thread.join();

    // 2. Mock `metis_search_daemon` over UDS (`create` -> `files` -> `destroy`).
    let search_sock = tmp.join("search.sock");
    let search_listener = UnixListener::bind(&search_sock).unwrap();
    let search_thread = thread::spawn(move || {
        if let Ok((stream, _)) = search_listener.accept() {
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let rid = req["request_id"].as_u64().unwrap();
                        let op = req["op"].as_str().unwrap();
                        let resp = match op {
                            "create" => json!({ "request_id": rid, "ok": true, "data": { "handle": 7 } }),
                            "files" => json!({
                                "request_id": rid,
                                "ok": true,
                                "data": {
                                    "items": [
                                        { "relativePath": "src/chrome.rs", "gitStatus": "M", "totalFrecencyScore": 99 }
                                    ],
                                    "totalMatched": 1,
                                    "totalFiles": 12,
                                    "topScore": 400
                                }
                            }),
                            "destroy" => json!({ "request_id": rid, "ok": true }),
                            _ => json!({ "request_id": rid, "ok": false, "error": "unknown" }),
                        };
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        let _ = reader.get_mut().write_all(out.as_bytes());
                    }
                }
            }
        }
    });

    let search_client = SearchDaemonClient::new(search_sock.to_string_lossy().into_owned());
    let g = search_client.request_file_search(tmp.clone(), "chrome".into(), 10);
    let deadline2 = Instant::now() + Duration::from_secs(3);
    let mut search_outcome = None;
    while Instant::now() < deadline2 {
        if let Some(o) = search_client.poll_file_search() {
            search_outcome = Some(o);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    match search_outcome {
        Some(ServiceOutcome::Ready(res)) => {
            assert_eq!(res.generation, g);
            assert_eq!(res.query, "chrome");
            assert_eq!(res.items.len(), 1);
            assert_eq!(res.items[0].relative_path, "src/chrome.rs");
            assert_eq!(res.total_files, 12);
        }
        other => panic!("unexpected search outcome: {other:?}"),
    }
    drop(search_client);
    let _ = search_thread.join();
    let _ = fs::remove_dir_all(&tmp);
}

// ===========================================================================
// 2. CellBuffer & vt100 Zero-Panic Snapshot Matrix (16x6, 40x12, 120x35)
// ===========================================================================

#[test]
fn all_widgets_render_cleanly_without_panics_across_narrow_and_wide_viewports() {
    let theme = Theme::metis_default();
    let emitter = DiffEmitter::default();

    for (cols, rows) in [(16u16, 6u16), (40, 12), (120, 35)] {
        let mut buf = CellBuffer::new(cols, rows);
        let area = buf.bounds();

        // Chrome
        let mut wi = WorkingIndicator::new();
        wi.set_snapshot(WorkingSnapshot {
            active: true,
            phase: ActivityPhase::Working,
            elapsed_ms: 5_000,
            ..Default::default()
        });
        wi.render(&mut buf, area, &theme);

        let hdr = CodexHeader {
            pi_version: "1.8.0".into(),
            metis_version: "0.9.0".into(),
            cwd: "/home/dev/proj".into(),
            ..Default::default()
        };
        hdr.render(&mut buf, area, &theme);

        let mut footer = CodexFooter::default();
        footer.render(&mut buf, area, &FooterSnapshot { cwd: "/home/dev/proj".into(), ..Default::default() }, &theme);

        // Tool cards
        let mut tc = CompactToolCard::new("1", "edit");
        tc.args_summary = Some("src/lib.rs".into());
        tc.diff = Some(ToolDiffPayload::BeforeAfter {
            old: "let x = 1;\n".into(),
            new: "let x = 2;\n".into(),
            language: Some("rs".into()),
        });
        tc.render(&mut buf, area, &theme, false, ColorCapability::TrueColor);

        // All Pi selectors
        ModelSelector::new(vec![ModelChoice {
            provider: "anthropic".into(),
            model_id: "claude-opus-4".into(),
            display_name: "Opus".into(),
            context_window: Some(200_000),
            input_cost_per_m: Some(15.0),
            output_cost_per_m: Some(75.0),
            is_subscription: false,
            is_current: true,
        }])
        .render(&mut buf, area, &theme);

        ThinkingSelector::default_levels("high").render(&mut buf, area, &theme);
        ScopedModelsSelector::new(vec![ScopedModelEntry {
            provider: "openai".into(),
            model_id: "o4-mini".into(),
            enabled: true,
        }])
        .render(&mut buf, area, &theme);

        TreeSelector::new(vec![TreeNode {
            entry_id: "e1".into(),
            parent_id: None,
            depth: 0,
            entry_type: "message".into(),
            role: Some("user".into()),
            timestamp: "12:00".into(),
            label: Some("root".into()),
            preview: "hello world".into(),
            is_active_branch: true,
            has_children: false,
        }])
        .render(&mut buf, area, &theme);

        ResumeSelector::new(vec![ResumeSessionItem {
            session_id: "s1".into(),
            name: Some("Demo".into()),
            cwd: "/home/dev/proj".into(),
            path: "/home/dev/.pi/s1.jsonl".into(),
            updated_at_ms: 1,
            message_count: 3,
            preview: "hi".into(),
            is_local: true,
        }])
        .render(&mut buf, area, &theme);

        SettingsSelector::new(vec![SettingItem {
            id: "a".into(),
            label: "Auto".into(),
            description: "Desc".into(),
            kind: SettingKind::Bool(true),
        }])
        .render(&mut buf, area, &theme);

        AuthLoginModal::device_code("github", "l1", "ABCD-1234", "https://example.test", "Waiting")
            .render(&mut buf, area, &theme);
        LogoutSelector::new(vec![CredentialChoice {
            provider: "openai".into(),
            kind: "api_key".into(),
            label: "default".into(),
        }])
        .render(&mut buf, area, &theme);

        HotkeysModal::new(vec![HotkeyEntry {
            category: "Global".into(),
            shortcut: "Ctrl+O".into(),
            description: "Toggle tools".into(),
        }])
        .render(&mut buf, area, &theme);

        SessionStatsModal::new(SessionStatsData {
            session_name: Some("test".into()),
            cache_waste: vec![CacheWasteBreakdown {
                reason: "prefix changed".into(),
                wasted_tokens: 1200,
                occurrences: 2,
            }],
            ..Default::default()
        })
        .render(&mut buf, area, &theme);

        SearchOverlay::new().render(&mut buf, area, &theme);
        BashExecutionCard::new("echo ok", false).render(&mut buf, area, &theme);

        // Questionnaire (expanded + collapsed + split preview!)
        let mut qm = QuestionnaireModal::new(
            "q1",
            QuestionParams {
                mode: QuestionMode::Skip,
                questions: vec![QuestionData {
                    header: "Choice".into(),
                    question: "Pick a layout?".into(),
                    multi_select: false,
                    options: vec![
                        QuestionOption {
                            label: "Split".into(),
                            description: "Two panes".into(),
                            preview: Some("# Preview\n\n- item 1\n- item 2".into()),
                        },
                        QuestionOption {
                            label: "Single".into(),
                            description: "One pane".into(),
                            preview: None,
                        },
                    ],
                }],
            },
        );
        qm.render(&mut buf, area, &theme);
        qm.toggle_collapsed();
        qm.render(&mut buf, area, &theme);

        // Metis panels
        BtwPanel::new().render(&mut buf, area, &theme);
        GoalPopup::new(GoalSnapshot {
            id: "g".into(),
            objective: "Obj".into(),
            status: GoalStatus::Paused,
            contract: None,
            gates: Vec::new(),
            last_judge_verdict: None,
            last_judge_reason: None,
            last_judge_next_step: None,
            wait_barrier: None,
            notes: Vec::new(),
            active_op_id: None,
        })
        .render(&mut buf, area, &theme);
        GoalJudgeViewer::new("Judge", Vec::new(), None).render(&mut buf, area, &theme);
        SubagentWidget::new().render(&mut buf, area, &theme);
        SubagentViewer::new(Vec::new(), None).render(&mut buf, area, &theme);
        BackgroundShellWidget::new().render(&mut buf, area, &theme);
        CondenseFormModal::default_pruner_form().render(&mut buf, area, &theme);
        CondenseProgressWidget {
            active: true,
            phase: "summarizing".into(),
            completed: 2,
            total: 4,
            saved_tokens: 8500,
        }
        .render(&mut buf, area, &theme);
        McpPanel::new(vec![McpServerItem {
            name: "docs".into(),
            transport: "http".into(),
            status: McpServerStatus::AuthRequired,
            enabled: true,
            tool_count: 3,
            resource_count: 1,
            tools: vec!["search".into()],
        }])
        .render(&mut buf, area, &theme);

        // Emit ANSI and parse through vt100 virtual terminal to guarantee valid sequences.
        let ansi = emitter.emit(None, &buf);
        let mut vt = vt100::Parser::new(rows, cols, 0);
        vt.process(ansi.as_bytes());
        assert!(!vt.screen().contents().is_empty());
    }
}
