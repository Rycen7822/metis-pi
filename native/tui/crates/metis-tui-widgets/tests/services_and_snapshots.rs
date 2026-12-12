use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use metis_tui_render::{CellBuffer, ColorCapability, DiffEmitter, Theme};
use metis_tui_widgets::*;
#[cfg(unix)]
use serde_json::json;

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

#[cfg(unix)]
#[test]
fn serve_ipc_client_preserves_full_env_snapshot_across_requests() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    let tmp = std::env::temp_dir().join(format!("metis-ipc-env-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join(".git")).unwrap();
    fs::write(tmp.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let sock = tmp.join("serve-env.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = thread::spawn(move || {
        for req_idx in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["op"], json!("git_changes"));
            let env_obj = req["env"].as_object().expect("env object must be preserved");
            assert!(!env_obj.is_empty(), "env must not be pruned");
            assert!(env_obj.contains_key("PATH"), "PATH must be present in env");
            let resp = json!({
                "id": req["id"],
                "ok": true,
                "result": {
                    "kind": "sample",
                    "rev": "abc",
                    "stat": { "additions": req_idx + 1, "deletions": 0, "files": 1 }
                }
            });
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            reader.get_mut().write_all(out.as_bytes()).unwrap();
        }
    });

    let client = ServeIpcClient::new(sock.to_string_lossy().into_owned());
    for expected_add in [1u64, 2] {
        client.request_git_changes(tmp.clone());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut outcome = None;
        while Instant::now() < deadline {
            if let Some(o) = client.poll_git_changes() {
                outcome = Some(o);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            outcome,
            Some(ServiceOutcome::Ready(GitChangeSummary {
                branch: Some("main".into()),
                additions: expected_add,
                deletions: 0,
                modified_files: 1,
            }))
        );
    }
    drop(client);
    let _ = server.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn native_services_invoke_wake_callback_on_completion() {
    use std::sync::{Arc, Condvar, Mutex};

    let tmp = std::env::temp_dir().join(format!("metis-wake-cb-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join(".git")).unwrap();
    fs::write(tmp.join(".git/HEAD"), "ref: refs/heads/wake-test\n").unwrap();

    let missing = tmp.join("missing.sock").to_string_lossy().into_owned();
    let serve_flag = Arc::new((Mutex::new(false), Condvar::new()));
    let serve_flag_cb = Arc::clone(&serve_flag);
    let serve = ServeIpcClient::with_timeout(missing.clone(), Duration::from_millis(50))
        .with_wake_cb(Arc::new(move || {
            let (lock, cv) = &*serve_flag_cb;
            if let Ok(mut g) = lock.lock() {
                *g = true;
                cv.notify_all();
            }
        }));
    serve.request_git_changes(tmp.clone());
    let (lock, cv) = &*serve_flag;
    let guard = lock.lock().unwrap();
    let (guard, _) = cv
        .wait_timeout_while(guard, Duration::from_secs(2), |woken| !*woken)
        .unwrap();
    assert!(*guard, "ServeIpcClient wake callback was not invoked");
    assert!(matches!(serve.poll_git_changes(), Some(ServiceOutcome::Unavailable(_))));

    let search_flag = Arc::new((Mutex::new(false), Condvar::new()));
    let search_flag_cb = Arc::clone(&search_flag);
    let search = SearchDaemonClient::with_timeout(missing, Duration::from_millis(50));
    search.set_wake_cb(Some(Arc::new(move || {
        let (lock, cv) = &*search_flag_cb;
        if let Ok(mut g) = lock.lock() {
            *g = true;
            cv.notify_all();
        }
    })));
    let _ = search.request_file_search(tmp.clone(), "lib".into(), 10);
    let (slock, scv) = &*search_flag;
    let sguard = slock.lock().unwrap();
    let (sguard, _) = scv
        .wait_timeout_while(sguard, Duration::from_secs(2), |woken| !*woken)
        .unwrap();
    assert!(*sguard, "SearchDaemonClient wake callback was not invoked");
    assert!(matches!(search.poll_file_search(), Some(ServiceOutcome::Unavailable(_))));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn all_widgets_render_cleanly_without_panics_across_narrow_and_wide_viewports() {
    let theme = Theme::metis_default();
    let emitter = DiffEmitter::default();

    for (cols, rows) in [(16u16, 6u16), (40, 12), (120, 35)] {
        let mut buf = CellBuffer::new(cols, rows);
        let area = buf.bounds();

        let mut wi = WorkingIndicator::new();
        wi.set_snapshot(WorkingSnapshot {
            active: true,
            phase: ActivityPhase::Working,
            elapsed_ms: 5_000,
            ..Default::default()
        });
        wi.render(&mut buf, area, &theme);

        let hdr = CodexHeader {
            pi_version: "1.10.0".into(),
            metis_version: "0.9.0".into(),
            cwd: "/home/dev/proj".into(),
            ..Default::default()
        };
        hdr.render(&mut buf, area, &theme);

        let mut footer = CodexFooter::default();
        footer.render(&mut buf, area, &FooterSnapshot { cwd: "/home/dev/proj".into(), ..Default::default() }, &theme);

        let mut tc = CompactToolCard::new("1", "edit");
        tc.args_summary = Some("src/lib.rs".into());
        tc.diff = Some(ToolDiffPayload::BeforeAfter {
            old: "let x = 1;\n".into(),
            new: "let x = 2;\n".into(),
            language: Some("rs".into()),
        });
        tc.render(&mut buf, area, &theme, false, ColorCapability::TrueColor);

        ModelSelector::new(vec![ModelChoice {
            provider: "anthropic".into(),
            model_id: "claude-opus-4".into(),
            display_name: "Opus".into(),
            label: None,
            rank: 0,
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
            label: None,
            rank: 0,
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
            parent_session_path: None,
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

        let ansi = emitter.emit(None, &buf);
        let mut vt = vt100::Parser::new(rows, cols, 0);
        vt.process(ansi.as_bytes());
        assert!(!vt.screen().contents().is_empty());
    }
}

#[cfg(windows)]
#[test]
fn windows_stalled_named_pipe_times_out_and_cancels_on_drop() {
    use std::ffi::{OsStr, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::mpsc;
    use std::thread;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_PIPE_CONNECTED: u32 = 535;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut c_void,
        ) -> isize;
        fn ConnectNamedPipe(h_named_pipe: isize, lp_overlapped: *mut c_void) -> i32;
        fn ReadFile(
            h_file: isize,
            lp_buffer: *mut u8,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: isize) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    fn spawn_stalled_pipe(
        pipe_name: String,
    ) -> (mpsc::Receiver<()>, mpsc::Receiver<()>, mpsc::Sender<()>, thread::JoinHandle<()>) {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (read_req_tx, read_req_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let wide: Vec<u16> = OsStr::new(&pipe_name).encode_wide().chain(Some(0)).collect();
            // SAFETY: creates a local test named pipe with a NUL-terminated UTF-16 name.
            let pipe = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    4096,
                    4096,
                    0,
                    ptr::null_mut(),
                )
            };
            assert_ne!(pipe, INVALID_HANDLE_VALUE, "CreateNamedPipeW failed");
            let _ = ready_tx.send(());
            // SAFETY: `pipe` is a valid server-side named pipe handle owned by this thread.
            let connected = unsafe {
                ConnectNamedPipe(pipe, ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED
            };
            if connected {
                let mut buf = [0u8; 512];
                let mut n = 0u32;
                // SAFETY: reads the client's request so the client is guaranteed to block on reply.
                let _ = unsafe {
                    ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut n, ptr::null_mut())
                };
                let _ = read_req_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                // SAFETY: disconnect and close the owned test pipe handle.
                unsafe {
                    let _ = DisconnectNamedPipe(pipe);
                }
            }
            // SAFETY: close the owned test pipe handle exactly once.
            unsafe {
                let _ = CloseHandle(pipe as *mut c_void);
            }
        });
        (ready_rx, read_req_rx, release_tx, handle)
    }

    let pid = std::process::id();
    let tmp = std::env::temp_dir().join(format!("metis-win-pipe-stall-{pid}"));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join(".git")).unwrap();
    fs::write(tmp.join(".git/HEAD"), "ref: refs/heads/win-stall\n").unwrap();

    let serve_pipe = format!(r"\\.\pipe\metis-test-serve-stall-{pid}");
    let (ready1, req1, release1, srv1) = spawn_stalled_pipe(serve_pipe.clone());
    ready1.recv_timeout(Duration::from_secs(2)).expect("serve pipe ready");

    let serve = ServeIpcClient::with_timeout(serve_pipe, Duration::from_millis(150));
    serve.request_git_changes(tmp.clone());
    req1.recv_timeout(Duration::from_secs(2)).expect("serve request received");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got = None;
    while Instant::now() < deadline {
        if let Some(res) = serve.poll_git_changes() {
            got = Some(res);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(got, Some(ServiceOutcome::Unavailable(_))), "expected timeout: {got:?}");
    drop(serve);
    let _ = release1.send(());
    let _ = srv1.join();

    let search_pipe = format!(r"\\.\pipe\metis-test-search-stall-{pid}");
    let (ready2, req2, release2, srv2) = spawn_stalled_pipe(search_pipe.clone());
    ready2.recv_timeout(Duration::from_secs(2)).expect("search pipe ready");

    let search = SearchDaemonClient::with_timeout(search_pipe, Duration::from_secs(10));
    let _ = search.request_file_search(tmp.clone(), "lib".into(), 10);
    req2.recv_timeout(Duration::from_secs(2)).expect("search request received");

    let drop_start = Instant::now();
    drop(search);
    assert!(
        drop_start.elapsed() < Duration::from_secs(1),
        "dropping SearchDaemonClient hung for {:?}",
        drop_start.elapsed()
    );
    let _ = release2.send(());
    let _ = srv2.join();
    let _ = fs::remove_dir_all(&tmp);
}
