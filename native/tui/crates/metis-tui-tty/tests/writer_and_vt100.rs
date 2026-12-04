//! ConPTY 16 KiB chunking, DEC 2026, OSCs, TTY state machine, and `vt100` terminal verification.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use metis_tui_tty::platform::{
    ModeFlags, TerminalGuard, TerminalSize, TtyBackend, TtyError, TtyState,
    format_teardown_sequence, parse_editor_argv,
};
use metis_tui_tty::writer::{
    BEGIN_SYNCHRONIZED_OUTPUT, BlockedKind, CursorShape, ENABLE_ALL_MOTION_MOUSE,
    ENABLE_BUTTON_MOTION_MOUSE, END_SYNCHRONIZED_OUTPUT, EnvLookup, MAX_CONPTY_WRITE_CHUNK_BYTES,
    ProgramResumeCommand, ProgramResumeSender, ProgramResumeToken, ProgramStatus,
    ProgramStatusState, ProgressState, SyncOutputPolicy, TerminalWriter, format_osc_title,
    format_program_resume, format_program_resume_clear, format_program_status, format_progress,
    mouse_enable_sequence, split_conpty_chunks,
};
use metis_tui_tty::{SessionOptions, TtySession};

struct MapEnv(HashMap<&'static str, &'static str>);

impl MapEnv {
    fn from_pairs(pairs: &[(&'static str, &'static str)]) -> Self {
        Self(pairs.iter().copied().collect())
    }
}

impl EnvLookup for MapEnv {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).map(|v| (*v).to_string())
    }
}

#[derive(Default)]
struct MockTty {
    raw_mode: bool,
    enter_raw_calls: usize,
    leave_raw_calls: usize,
    drain_calls: usize,
    suspend_calls: usize,
    writes: Vec<Vec<u8>>,
    size: TerminalSize,
    last_editor_argv: Option<(OsString, Vec<OsString>)>,
    fail_suspend: bool,
}

impl MockTty {
    fn new(cols: u16, rows: u16) -> Self {
        Self { size: TerminalSize { cols, rows }, ..Default::default() }
    }

    fn all_output(&self) -> Vec<u8> {
        self.writes.concat()
    }
}

impl TtyBackend for MockTty {
    fn enter_raw_mode(&mut self) -> io::Result<()> {
        self.raw_mode = true;
        self.enter_raw_calls += 1;
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        self.raw_mode = false;
        self.leave_raw_calls += 1;
        Ok(())
    }

    fn write_sync(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writes.push(bytes.to_vec());
        Ok(())
    }

    fn read_bytes(&mut self, _buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        Ok(0)
    }

    fn drain_input(&mut self, _max_wait: Duration, _idle: Duration) -> io::Result<()> {
        self.drain_calls += 1;
        Ok(())
    }

    fn size(&self) -> io::Result<TerminalSize> {
        Ok(self.size)
    }

    fn suspend_process(&mut self) -> io::Result<()> {
        self.suspend_calls += 1;
        assert!(!self.raw_mode, "TTY must leave raw mode before suspend");
        if self.fail_suspend {
            Err(io::Error::other("simulated suspend failure"))
        } else {
            Ok(())
        }
    }

    fn run_external_command(&mut self, program: &OsStr, args: &[OsString]) -> io::Result<ExitStatus> {
        assert!(!self.raw_mode, "TTY must leave raw mode before external editor");
        self.last_editor_argv = Some((program.to_os_string(), args.to_vec()));
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            Ok(ExitStatus::from_raw(0))
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            Ok(ExitStatus::from_raw(0))
        }
    }
}

#[test]
fn conpty_chunker_enforces_16kib_cap_on_row_crlf_utf8_and_escape_boundaries() {
    // 1. Multi-line payload > 40 KiB splits strictly on row boundaries (`\n`).
    let mut rows = String::new();
    for i in 0..800 {
        rows.push_str(&format!("row-{i:04}: the quick brown fox jumps over the lazy dog\r\n"));
    }
    let chunks: Vec<&[u8]> = split_conpty_chunks(rows.as_bytes()).collect();
    assert!(chunks.len() >= 3);
    for (idx, chunk) in chunks.iter().enumerate() {
        assert!(chunk.len() <= MAX_CONPTY_WRITE_CHUNK_BYTES, "chunk {idx} exceeded 16 KiB");
        assert!(
            chunk.ends_with(b"\r\n"),
            "multi-line chunk {idx} must end cleanly at a row boundary"
        );
    }
    assert_eq!(chunks.concat(), rows.as_bytes());

    // 2. `\r\n` landing directly across byte 16_384 is never split.
    let mut crlf_edge = vec![b'x'; MAX_CONPTY_WRITE_CHUNK_BYTES - 1];
    crlf_edge.extend_from_slice(b"\r\ntail");
    let crlf_chunks: Vec<&[u8]> = split_conpty_chunks(&crlf_edge).collect();
    assert_eq!(crlf_chunks.len(), 2);
    assert_eq!(crlf_chunks[0].len(), MAX_CONPTY_WRITE_CHUNK_BYTES - 1);
    assert_eq!(crlf_chunks[1], b"\r\ntail");

    // 3. Single > 32 KiB line filled with 3-byte CJK and 4-byte emoji never splits a UTF-8 char.
    let big_utf8 = "中🎉".repeat(6000);
    assert!(big_utf8.len() > MAX_CONPTY_WRITE_CHUNK_BYTES * 2);
    let utf8_chunks: Vec<&[u8]> = split_conpty_chunks(big_utf8.as_bytes()).collect();
    assert!(utf8_chunks.len() >= 3);
    for (idx, chunk) in utf8_chunks.iter().enumerate() {
        assert!(chunk.len() <= MAX_CONPTY_WRITE_CHUNK_BYTES);
        assert!(std::str::from_utf8(chunk).is_ok(), "chunk {idx} split a UTF-8 codepoint");
    }
    assert_eq!(utf8_chunks.concat(), big_utf8.as_bytes());

    // 4. Single line with ANSI CSI crossing the 16 KiB boundary steps back before ESC.
    let mut ansi_line = vec![b'a'; MAX_CONPTY_WRITE_CHUNK_BYTES - 3];
    ansi_line.extend_from_slice(b"\x1b[38;2;255;128;0mhello\x1b[0m");
    let ansi_chunks: Vec<&[u8]> = split_conpty_chunks(&ansi_line).collect();
    assert_eq!(ansi_chunks[0].len(), MAX_CONPTY_WRITE_CHUNK_BYTES - 3);
    assert!(ansi_chunks[1].starts_with(b"\x1b[38;2;255;128;0m"));
    assert_eq!(ansi_chunks.concat(), ansi_line);
}

#[test]
fn dec_2026_policies_tmux_renewal_and_mouse_1003_gating() {
    let big_frame = "line\n".repeat(5000);

    // Enabled: begins with ?2026h, ends with ?2026l, every sink chunk <= 16 KiB.
    let enabled = TerminalWriter::new(SyncOutputPolicy::Enabled);
    let mut chunks = Vec::new();
    enabled
        .write_frame(big_frame.as_bytes(), |c| {
            assert!(c.len() <= MAX_CONPTY_WRITE_CHUNK_BYTES);
            chunks.push(c.to_vec());
            Ok(())
        })
        .expect("write enabled");
    let combined = chunks.concat();
    assert!(combined.starts_with(BEGIN_SYNCHRONIZED_OUTPUT.as_bytes()));
    assert!(combined.ends_with(END_SYNCHRONIZED_OUTPUT.as_bytes()));

    // TmuxRenew with zero interval renews ?2026h across chunked writes.
    let tmux = TerminalWriter::new(SyncOutputPolicy::TmuxRenew)
        .with_tmux_renew_interval(Duration::ZERO);
    let mut tmux_chunks = Vec::new();
    tmux.write_frame(big_frame.as_bytes(), |c| {
        assert!(c.len() <= MAX_CONPTY_WRITE_CHUNK_BYTES);
        tmux_chunks.push(c.to_vec());
        Ok(())
    })
    .expect("write tmux");
    let begin_count = tmux_chunks
        .iter()
        .filter(|c| c.as_slice() == BEGIN_SYNCHRONIZED_OUTPUT.as_bytes())
        .count();
    assert!(begin_count >= 2, "expected tmux sync renewal across chunks, got {begin_count}");
    assert_eq!(tmux_chunks.last().map(Vec::as_slice), Some(END_SYNCHRONIZED_OUTPUT.as_bytes()));

    // Disabled policy (e.g. screen or opt-out) emits zero ?2026 markers.
    assert_eq!(
        SyncOutputPolicy::detect(&MapEnv::from_pairs(&[("TERM", "screen-256color")])),
        SyncOutputPolicy::Disabled
    );
    assert_eq!(
        SyncOutputPolicy::detect(&MapEnv::from_pairs(&[("TMUX", "/tmp/tmux-1000/default")])),
        SyncOutputPolicy::TmuxRenew
    );
    assert_eq!(
        SyncOutputPolicy::detect(&MapEnv::from_pairs(&[("PI_TUI_SYNC_OUTPUT", "0")])),
        SyncOutputPolicy::Disabled
    );
    let disabled = TerminalWriter::new(SyncOutputPolicy::Disabled);
    let mut raw = Vec::new();
    disabled
        .write_frame(b"hello", |c| {
            raw.extend_from_slice(c);
            Ok(())
        })
        .expect("write disabled");
    assert_eq!(raw, b"hello");

    // Mouse ?1003h gated outside tmux/zellij/screen.
    assert_eq!(mouse_enable_sequence(&MapEnv::from_pairs(&[("TERM", "xterm-256color")])), ENABLE_ALL_MOTION_MOUSE);
    for env in [
        MapEnv::from_pairs(&[("TMUX", "1")]),
        MapEnv::from_pairs(&[("ZELLIJ", "0")]),
        MapEnv::from_pairs(&[("STY", "1234.pts")]),
        MapEnv::from_pairs(&[("TERM", "tmux-256color")]),
        MapEnv::from_pairs(&[("TERM", "screen-256color")]),
    ] {
        assert_eq!(mouse_enable_sequence(&env), ENABLE_BUTTON_MOTION_MOUSE);
    }
}

#[test]
fn osc_title_progress_program_status_and_private_osc_7577_resume() {
    // OSC 0 sanitizes C0/BEL/ESC/C1 so untrusted titles cannot break out of OSC 0.
    let title = format_osc_title("repo\x07\x1b[2J\u{9b}name\r\n");
    assert_eq!(title, "\x1b]0;repo [2J name \x07");

    // OSC 9;4 progress
    assert_eq!(format_progress(ProgressState::Indeterminate), "\x1b]9;4;3\x07");
    assert_eq!(format_progress(ProgressState::Clear), "\x1b]9;4;0\x07");
    assert_eq!(format_progress(ProgressState::Normal(150)), "\x1b]9;4;1;100\x07");

    // OSC 7501 program status
    let status = format_program_status(&ProgramStatus {
        state: ProgramStatusState::Blocked,
        app: Some("metis".to_string()),
        kind: Some(BlockedKind::Permission),
        message: Some("Approve\x07cmd".to_string()),
    });
    assert_eq!(status, "\x1b]7501;state=blocked:app=metis:kind=permission:msg=QXBwcm92ZSBjbWQ=\x1b\\");

    // Invalid app is omitted, kind is omitted when not blocked.
    let filtered = format_program_status(&ProgramStatus {
        state: ProgramStatusState::Working,
        app: Some("bad app!".to_string()),
        kind: Some(BlockedKind::Auth),
        message: None,
    });
    assert_eq!(filtered, "\x1b]7501;state=working\x1b\\");

    // OSC 7577 program resume keeps token private (Debug redacted) and computes exact SHA-256 MAC.
    let token = ProgramResumeToken::new("super-secret-token".to_string()).expect("non-empty token");
    assert_eq!(format!("{token:?}"), "ProgramResumeToken([REDACTED])");
    assert!(!format!("{token:?}").contains("super-secret-token"));

    let sender = ProgramResumeSender { token, pid: 42, time_secs: 1_700_000_000 };
    let cmd = ProgramResumeCommand {
        argv: vec!["metis".to_string(), "--resume".to_string()],
        cwd: Some("/workspace/project".to_string()),
    };
    let seq = format_program_resume(&cmd, &sender).expect("reportable command");
    assert!(seq.starts_with("\x1b]7577;pid=42:time=1700000000:argv="));
    assert!(seq.ends_with("\x1b\\"));
    assert!(!seq.contains("super-secret-token"));
    // Rejects relative program paths and control characters.
    assert!(format_program_resume(
        &ProgramResumeCommand { argv: vec!["./metis".to_string()], cwd: None },
        &sender
    ).is_none());
    assert!(format_program_resume(
        &ProgramResumeCommand { argv: vec!["metis".to_string(), "bad\narg".to_string()], cwd: None },
        &sender
    ).is_none());
    assert!(format_program_resume_clear(&sender).contains(":clear=1:mac="));
}

#[test]
fn tty_state_machine_transitions_idempotent_restore_and_editor_argv() {
    let mut guard = TerminalGuard::new(MockTty::new(100, 40));
    assert_eq!(guard.state(), TtyState::Normal);

    // Invalid transitions before acquire
    assert!(matches!(
        guard.suspend_and_resume(),
        Err(TtyError::InvalidTransition { from: TtyState::Normal, .. })
    ));
    assert!(matches!(
        guard.with_restored(Duration::ZERO, Duration::ZERO, |_| Ok(())),
        Err(TtyError::InvalidTransition { from: TtyState::Normal, .. })
    ));

    // Normal -> Acquired
    guard.acquire().expect("acquire");
    assert_eq!(guard.state(), TtyState::Acquired);
    assert!(guard.backend().raw_mode);
    guard.add_modes(
        ModeFlags::ALT_SCREEN
            .union(ModeFlags::MOUSE)
            .union(ModeFlags::BRACKETED_PASTE)
            .union(ModeFlags::KITTY_KEYBOARD)
            .union(ModeFlags::CURSOR_HIDDEN),
    );
    assert!(matches!(
        guard.acquire(),
        Err(TtyError::InvalidTransition { from: TtyState::Acquired, .. })
    ));

    // Acquired -> Lent -> Acquired via run_editor_command (strict argv, drains first)
    let active_modes = ModeFlags::ALT_SCREEN
        .union(ModeFlags::MOUSE)
        .union(ModeFlags::BRACKETED_PASTE)
        .union(ModeFlags::KITTY_KEYBOARD)
        .union(ModeFlags::CURSOR_HIDDEN);
    let (status, resume) = guard
        .run_editor_command(OsStr::new("nvim"), &[OsString::from("+10"), OsString::from("a b.rs")])
        .expect("editor lease");
    assert!(status.success());
    assert!(resume.needs_full_redraw);
    assert_eq!(resume.size, TerminalSize { cols: 100, rows: 40 });
    assert_eq!(guard.state(), TtyState::Acquired);
    assert_eq!(guard.modes(), ModeFlags::NONE, "modes cleared when torn down for editor");
    assert!(guard.backend().raw_mode);
    assert_eq!(guard.backend().drain_calls, 1);
    assert_eq!(
        guard.backend().last_editor_argv,
        Some((OsString::from("nvim"), vec![OsString::from("+10"), OsString::from("a b.rs")]))
    );

    // Caller re-enters modes after editor, then Acquired -> Suspended -> Acquired.
    guard.add_modes(active_modes);
    let resume = guard.suspend_and_resume().expect("suspend/resume");
    assert!(resume.needs_full_redraw);
    assert_eq!(guard.state(), TtyState::Acquired);
    assert_eq!(guard.modes(), ModeFlags::NONE, "modes cleared when torn down for suspend");
    assert_eq!(guard.backend().suspend_calls, 1);

    // Caller re-enters modes after resume; teardown pops Kitty BEFORE leaving alt-screen.
    guard.add_modes(active_modes);
    let mut stack = [0u8; 256];
    let teardown = std::str::from_utf8(format_teardown_sequence(guard.modes(), &mut stack)).unwrap();
    let kitty_pop = teardown.find("\x1b[<u").expect("kitty pop");
    let exit_alt = teardown.find("\x1b[?1049l").expect("exit alt");
    assert!(kitty_pop < exit_alt, "Kitty keyboard stack must pop before exiting alt-screen");

    // Acquired -> Restored, and second restore() is strictly idempotent.
    let leaves_before = guard.backend().leave_raw_calls;
    let writes_before = guard.backend().writes.len();
    guard.restore().expect("first restore");
    assert_eq!(guard.state(), TtyState::Restored);
    assert!(!guard.backend().raw_mode);
    assert_eq!(guard.backend().leave_raw_calls, leaves_before + 1);
    assert_eq!(guard.backend().writes.len(), writes_before + 1);

    guard.restore().expect("second restore is no-op");
    assert_eq!(guard.backend().leave_raw_calls, leaves_before + 1);
    assert_eq!(guard.backend().writes.len(), writes_before + 1);

    // Editor argv parser avoids shell execution.
    assert_eq!(
        parse_editor_argv(r#""/usr/local/bin/my editor" --wait -n"#),
        Some((
            OsString::from("/usr/local/bin/my editor"),
            vec![OsString::from("--wait"), OsString::from("-n")]
        ))
    );
    assert_eq!(parse_editor_argv("   "), None);
    assert_eq!(parse_editor_argv("\"unclosed"), None);
}

#[test]
fn vt100_verifies_alt_screen_dec_2026_cursor_mouse_title_and_clean_teardown() {
    let env = MapEnv::from_pairs(&[("TERM", "xterm-256color")]);
    let mut parser = vt100::Parser::new(24, 80, 0);

    // Pre-populate main screen to ensure alt-screen preserves it intact.
    parser.process(b"main shell prompt $ ");
    assert!(!parser.screen().alternate_screen());
    assert_eq!(parser.screen().contents().trim(), "main shell prompt $");

    let mut session = TtySession::new(
        MockTty::new(80, 24),
        &env,
        SessionOptions {
            cursor_shape: Some(CursorShape::SteadyBar),
            drain_on_exit: Some((Duration::from_millis(10), Duration::from_millis(5))),
            ..Default::default()
        },
    );

    session.start(&env).expect("session start");
    session.set_title("metis\x07-session").expect("set title");
    session
        .write_frame(b"\x1b[1;1HHello Metis TUI\x1b[2;1HStatus: OK")
        .expect("write frame");

    // Feed all bytes emitted so far into vt100.
    let active_bytes = session.guard().backend().all_output();
    parser.process(&active_bytes);

    assert!(parser.screen().alternate_screen(), "must enter alt-screen");
    assert!(parser.screen().hide_cursor(), "cursor must be hidden during frame");
    assert!(parser.screen().bracketed_paste(), "bracketed paste must be enabled");
    assert_eq!(
        parser.screen().mouse_protocol_encoding(),
        vt100::MouseProtocolEncoding::Sgr
    );
    assert_eq!(
        parser.screen().mouse_protocol_mode(),
        vt100::MouseProtocolMode::AnyMotion
    );
    assert_eq!(parser.screen().title(), "metis -session");
    assert!(parser.screen().contents().contains("Hello Metis TUI"));
    assert!(parser.screen().contents().contains("Status: OK"));
    assert!(!parser.screen().contents().contains("main shell prompt"));

    // Clean stop tears down all modes and restores main screen + visible cursor.
    let active_len = active_bytes.len();
    session.stop().expect("session stop");
    let all_bytes = session.guard().backend().all_output();
    parser.process(&all_bytes[active_len..]);

    assert!(!parser.screen().alternate_screen(), "must exit alt-screen on teardown");
    assert!(!parser.screen().hide_cursor(), "cursor must be restored visible");
    assert!(!parser.screen().bracketed_paste(), "bracketed paste must be disabled");
    assert_eq!(
        parser.screen().mouse_protocol_mode(),
        vt100::MouseProtocolMode::None,
        "mouse tracking must be disabled on teardown"
    );
    assert_eq!(
        parser.screen().contents().trim(),
        "main shell prompt $",
        "original main screen content must be preserved after alt-screen exit"
    );
}

#[test]
fn terminal_guard_drop_teardown_and_session_suspend_editor_vt100_roundtrip() {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    #[derive(Clone, Default)]
    struct SharedMock(Arc<Mutex<MockTty>>);

    impl TtyBackend for SharedMock {
        fn enter_raw_mode(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().enter_raw_mode()
        }
        fn leave_raw_mode(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().leave_raw_mode()
        }
        fn write_sync(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().write_sync(bytes)
        }
        fn read_bytes(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            self.0.lock().unwrap().read_bytes(buf, timeout)
        }
        fn drain_input(&mut self, max_wait: Duration, idle: Duration) -> io::Result<()> {
            self.0.lock().unwrap().drain_input(max_wait, idle)
        }
        fn size(&self) -> io::Result<TerminalSize> {
            self.0.lock().unwrap().size()
        }
        fn suspend_process(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().suspend_process()
        }
        fn run_external_command(
            &mut self,
            program: &OsStr,
            args: &[OsString],
        ) -> io::Result<ExitStatus> {
            self.0.lock().unwrap().run_external_command(program, args)
        }
    }

    // 1. Dropping TerminalGuard without calling restore() performs full RAII teardown.
    let shared = SharedMock(Arc::new(Mutex::new(MockTty::new(80, 24))));
    {
        let mut guard = TerminalGuard::new(shared.clone());
        guard.acquire().expect("acquire");
        guard.add_modes(
            ModeFlags::ALT_SCREEN
                .union(ModeFlags::MOUSE)
                .union(ModeFlags::CURSOR_HIDDEN),
        );
        guard.backend_mut().write_sync(b"\x1b[?1049h\x1b[?25l\x1b[?1006h").expect("enter");
    }
    {
        let inner = shared.0.lock().unwrap();
        assert!(!inner.raw_mode, "Drop must leave raw mode");
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(&inner.all_output());
        assert!(!parser.screen().alternate_screen());
        assert!(!parser.screen().hide_cursor());
    }

    // 2. Full TtySession input routing, negotiation, suspend, and external editor round-trip.
    let env = MapEnv::from_pairs(&[("TERM", "xterm-256color")]);
    let mut session = TtySession::new(MockTty::new(80, 24), &env, SessionOptions::default());
    let t0 = Instant::now();
    session.start(&env).expect("start");
    let evs = session.feed_bytes(b"\x1b[?7u\x1b\x1b[27;1:3u", t0).expect("feed");
    assert!(session.key_context().kitty_active);
    assert_eq!(evs.len(), 2);

    let resume = session.suspend_and_resume(&env).expect("suspend/resume");
    assert!(resume.needs_full_redraw);
    let (_status, ed_resume) = session
        .run_editor_command(&env, OsStr::new("vim"), &[OsString::from("notes.md")])
        .expect("editor");
    assert!(ed_resume.needs_full_redraw);
    session.stop().expect("stop");

    let mut parser = vt100::Parser::new(24, 80, 0);
    parser.process(&session.guard().backend().all_output());
    assert!(!parser.screen().alternate_screen());
    assert!(!parser.screen().hide_cursor());
}

#[test]
fn failed_suspend_and_editor_drop_never_double_emits_kitty_pop_or_alt_exit() {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct SharedMock(Arc<Mutex<MockTty>>);

    impl TtyBackend for SharedMock {
        fn enter_raw_mode(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().enter_raw_mode()
        }
        fn leave_raw_mode(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().leave_raw_mode()
        }
        fn write_sync(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().write_sync(bytes)
        }
        fn read_bytes(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            self.0.lock().unwrap().read_bytes(buf, timeout)
        }
        fn drain_input(&mut self, max_wait: Duration, idle: Duration) -> io::Result<()> {
            self.0.lock().unwrap().drain_input(max_wait, idle)
        }
        fn size(&self) -> io::Result<TerminalSize> {
            self.0.lock().unwrap().size()
        }
        fn suspend_process(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().suspend_process()
        }
    }

    let count_substr = |haystack: &[u8], needle: &str| -> usize {
        std::str::from_utf8(haystack).unwrap().matches(needle).count()
    };

    // Case A: suspend_and_resume fails, then guard drops -> must emit each teardown marker ONCE.
    let shared_suspend = SharedMock(Arc::new(Mutex::new(MockTty {
        fail_suspend: true,
        ..MockTty::new(80, 24)
    })));
    {
        let mut guard = TerminalGuard::new(shared_suspend.clone());
        guard.acquire().expect("acquire");
        guard.add_modes(
            ModeFlags::ALT_SCREEN
                .union(ModeFlags::KITTY_KEYBOARD)
                .union(ModeFlags::MODIFY_OTHER_KEYS),
        );
        assert!(guard.suspend_and_resume().is_err());
        assert_eq!(guard.modes(), ModeFlags::NONE);
    }
    let out = shared_suspend.0.lock().unwrap().all_output();
    assert_eq!(count_substr(&out, "\x1b[<u"), 1, "must not double-pop Kitty stack");
    assert_eq!(count_substr(&out, "\x1b[?1049l"), 1, "must not double-exit alt screen");
    assert_eq!(count_substr(&out, "\x1b[>4;0m"), 1, "must not double-disable modifyOtherKeys");

    // Case B: with_restored closure returns Err, then guard drops -> no duplicate teardown.
    let shared_err = SharedMock(Arc::new(Mutex::new(MockTty::new(80, 24))));
    {
        let mut guard = TerminalGuard::new(shared_err.clone());
        guard.acquire().expect("acquire");
        guard.add_modes(ModeFlags::ALT_SCREEN.union(ModeFlags::KITTY_KEYBOARD));
        let res: Result<((), _), _> =
            guard.with_restored(Duration::ZERO, Duration::ZERO, |_| Err(io::Error::other("boom")));
        assert!(res.is_err());
        assert_eq!(guard.modes(), ModeFlags::NONE);
    }
    let out_err = shared_err.0.lock().unwrap().all_output();
    assert_eq!(count_substr(&out_err, "\x1b[<u"), 1);
    assert_eq!(count_substr(&out_err, "\x1b[?1049l"), 1);

    // Case C: with_restored closure panics and unwinds -> Drop emits zero duplicate teardown.
    let shared_panic = SharedMock(Arc::new(Mutex::new(MockTty::new(80, 24))));
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut guard = TerminalGuard::new(shared_panic.clone());
        guard.acquire().expect("acquire");
        guard.add_modes(ModeFlags::ALT_SCREEN.union(ModeFlags::KITTY_KEYBOARD));
        let _: Result<((), _), _> =
            guard.with_restored(Duration::ZERO, Duration::ZERO, |_| panic!("editor panic"));
    }));
    assert!(unwind.is_err());
    let out_panic = shared_panic.0.lock().unwrap().all_output();
    assert_eq!(count_substr(&out_panic, "\x1b[<u"), 1);
    assert_eq!(count_substr(&out_panic, "\x1b[?1049l"), 1);
}

#[test]
fn session_re_enables_modify_other_keys_after_suspend_and_editor_lease() {
    use std::time::Instant;

    let env = MapEnv::from_pairs(&[("TERM", "xterm-256color")]);
    let mut session = TtySession::new(MockTty::new(80, 24), &env, SessionOptions::default());
    let t0 = Instant::now();

    let count_in_output = |s: &TtySession<MockTty>, needle: &str| -> usize {
        let bytes = s.guard().backend().all_output();
        std::str::from_utf8(&bytes).unwrap().matches(needle).count()
    };

    // Initial startup: DA1 without Kitty activates modifyOtherKeys (\x1b[>4;2m).
    session.start(&env).expect("start");
    assert!(session.feed_bytes(b"\x1b[?62;4;52c", t0).expect("initial DA1").is_empty());
    assert!(session.negotiator().modify_other_keys_active());
    assert_eq!(count_in_output(&session, "\x1b[>4;2m"), 1);

    // Suspend/resume tears down (\x1b[>4;0m), resets negotiator, re-probes, and re-enables on DA1.
    session.suspend_and_resume(&env).expect("suspend/resume");
    assert!(!session.negotiator().modify_other_keys_active());
    assert_eq!(count_in_output(&session, "\x1b[>4;0m"), 1);
    assert!(session.feed_bytes(b"\x1b[?62;4;52c", t0).expect("post-suspend DA1").is_empty());
    assert!(session.negotiator().modify_other_keys_active());
    assert_eq!(count_in_output(&session, "\x1b[>4;2m"), 2);

    // External $EDITOR lease similarly re-enables modifyOtherKeys on DA1 after return.
    session
        .run_editor_command(&env, OsStr::new("vim"), &[OsString::from("draft.txt")])
        .expect("editor lease");
    assert!(!session.negotiator().modify_other_keys_active());
    assert_eq!(count_in_output(&session, "\x1b[>4;0m"), 2);
    assert!(session.feed_bytes(b"\x1b[?62;4;52c", t0).expect("post-editor DA1").is_empty());
    assert!(session.negotiator().modify_other_keys_active());
    assert_eq!(count_in_output(&session, "\x1b[>4;2m"), 3);

    session.stop().expect("stop");
    assert_eq!(count_in_output(&session, "\x1b[>4;0m"), 3);
}

#[cfg(unix)]
#[test]
fn unix_real_pty_termios_winsize_write_read_and_drain() {
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use metis_tui_tty::platform::unix::UnixTty;

    // Open a real kernel PTY master/slave pair (no external crates).
    let master_raw = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    assert!(master_raw >= 0, "posix_openpt failed");
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
    assert_eq!(unsafe { libc::unlockpt(master.as_raw_fd()) }, 0);
    let slave_name_ptr = unsafe { libc::ptsname(master.as_raw_fd()) };
    assert!(!slave_name_ptr.is_null());
    let slave_name = unsafe { CStr::from_ptr(slave_name_ptr) };
    let slave_raw = unsafe { libc::open(slave_name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    assert!(slave_raw >= 0, "open PTY slave failed");
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    // Capture exact initial termios flags on slave.
    let mut initial = MaybeUninit::<libc::termios>::uninit();
    assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), initial.as_mut_ptr()) }, 0);
    let initial = unsafe { initial.assume_init() };

    // Set explicit window size on PTY and verify TIOCGWINSZ query.
    let ws = libc::winsize { ws_row: 37, ws_col: 123, ws_xpixel: 0, ws_ypixel: 0 };
    assert_eq!(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws) }, 0);

    let tty = UnixTty::from_fds(slave.as_raw_fd(), slave.as_raw_fd());
    assert!(tty.is_tty());
    assert_eq!(tty.size().expect("pty size"), TerminalSize { cols: 123, rows: 37 });

    let mut guard = TerminalGuard::new(tty);
    guard.acquire().expect("enter raw mode on real PTY");

    // Verify raw mode cleared ICANON and ECHO.
    let mut raw_t = MaybeUninit::<libc::termios>::uninit();
    assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), raw_t.as_mut_ptr()) }, 0);
    let raw_t = unsafe { raw_t.assume_init() };
    assert_eq!(raw_t.c_lflag & (libc::ICANON | libc::ECHO), 0);

    // Write synchronously from slave and verify master receives the exact bytes.
    guard.backend_mut().write_sync(b"\x1b[?1049hhi").expect("sync write");
    let mut master_buf = [0u8; 64];
    let n = unsafe {
        libc::read(master.as_raw_fd(), master_buf.as_mut_ptr().cast(), master_buf.len())
    };
    assert!(n > 0);
    assert_eq!(&master_buf[..n as usize], b"\x1b[?1049hhi");

    // Send input from master and verify read_bytes + drain_input work without O_NONBLOCK leaks.
    let input = b"\x1b[A";
    assert_eq!(
        unsafe { libc::write(master.as_raw_fd(), input.as_ptr().cast(), input.len()) },
        input.len() as isize
    );
    let mut read_buf = [0u8; 16];
    let got = guard
        .backend_mut()
        .read_bytes(&mut read_buf, Duration::from_millis(100))
        .expect("read_bytes");
    assert_eq!(&read_buf[..got], input);

    // Queue late Kitty key-release bytes and verify drain_input clears them cleanly.
    let late = b"\x1b[97;1:3u";
    assert_eq!(
        unsafe { libc::write(master.as_raw_fd(), late.as_ptr().cast(), late.len()) },
        late.len() as isize
    );
    guard
        .backend_mut()
        .drain_input(Duration::from_millis(100), Duration::from_millis(15))
        .expect("drain_input");
    assert_eq!(
        guard.backend_mut().read_bytes(&mut read_buf, Duration::from_millis(5)).expect("post-drain"),
        0
    );

    // Restore and confirm exact original termios flags are restored bit-for-bit.
    guard.restore().expect("restore real PTY");
    let mut restored = MaybeUninit::<libc::termios>::uninit();
    assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), restored.as_mut_ptr()) }, 0);
    let restored = unsafe { restored.assume_init() };
    assert_eq!(restored.c_iflag, initial.c_iflag);
    assert_eq!(restored.c_oflag, initial.c_oflag);
    assert_eq!(restored.c_cflag, initial.c_cflag);
    assert_eq!(restored.c_lflag, initial.c_lflag);
}
