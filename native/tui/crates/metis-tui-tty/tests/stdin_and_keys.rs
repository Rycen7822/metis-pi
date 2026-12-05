use std::collections::HashMap;
use std::time::{Duration, Instant};

use metis_tui_tty::keys::{
    KeyContext, KeyEventType, decode_kitty_printable, decode_printable_key, is_key_release,
    is_key_repeat, is_windows_terminal_session, matches_key, normalize_native_shift_enter,
    parse_key, parse_kitty_sequence,
};
use metis_tui_tty::stdin_buffer::{
    StdinBuffer, StdinBufferConfig, StdinEvent, resolve_escape_timeout,
};
use metis_tui_tty::writer::EnvLookup;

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

fn data_strings(events: Vec<StdinEvent>) -> Vec<String> {
    events
        .into_iter()
        .filter_map(|e| match e {
            StdinEvent::Data(s) => Some(s),
            StdinEvent::Paste(_) => None,
        })
        .collect()
}

#[test]
fn escape_timeout_resolution_matches_local_ssh_and_env_override() {
    assert_eq!(resolve_escape_timeout(&MapEnv::from_pairs(&[])), Duration::from_millis(10));
    assert_eq!(
        resolve_escape_timeout(&MapEnv::from_pairs(&[("SSH_CONNECTION", "10.0.0.1 22")])),
        Duration::from_millis(100)
    );
    assert_eq!(
        resolve_escape_timeout(&MapEnv::from_pairs(&[("SSH_TTY", "/dev/pts/1")])),
        Duration::from_millis(100)
    );
    assert_eq!(
        resolve_escape_timeout(&MapEnv::from_pairs(&[
            ("PI_TUI_ESC_TIMEOUT", "80"),
            ("SSH_TTY", "/dev/pts/1"),
        ])),
        Duration::from_millis(80)
    );
    for invalid in ["abc", "0", "-5", ""] {
        assert_eq!(
            resolve_escape_timeout(&MapEnv::from_pairs(&[("PI_TUI_ESC_TIMEOUT", invalid)])),
            Duration::from_millis(10),
            "invalid override {invalid:?} must fall back to local default"
        );
    }
}

#[test]
fn stdin_buffer_chunk_safe_utf8_and_legacy_high_bit_meta() {
    let mut buf = StdinBuffer::default();
    let t0 = Instant::now();

    let bytes = "hello 世界 🎉".as_bytes();
    let mut out = Vec::new();
    for (i, &b) in bytes.iter().enumerate() {
        out.extend(data_strings(buf.push_bytes(&[b], t0 + Duration::from_millis(i as u64))));
    }
    assert_eq!(out, vec!["h", "e", "l", "l", "o", " ", "世", "界", " ", "🎉"]);

    let immediate_meta = data_strings(buf.push_bytes(&[0xFF], t0));
    assert_eq!(immediate_meta, vec!["\x1b\x7f"]);
    assert!(matches_key("\x1b\x7f", "alt+backspace", KeyContext::default()));

    assert!(buf.push_bytes(&[0xE1], t0).is_empty());
    let flushed = data_strings(buf.flush_if_due(t0 + Duration::from_millis(10)));
    assert_eq!(flushed, vec!["\x1ba"]);
    assert!(matches_key("\x1ba", "alt+a", KeyContext::default()));
}

#[test]
fn stdin_buffer_exact_lone_esc_vs_csi_sequence_timeouts() {
    let t0 = Instant::now();

    let mut local = StdinBuffer::default();
    assert!(local.push_str("\x1b", t0).is_empty());
    assert_eq!(local.next_deadline(), Some(t0 + Duration::from_millis(10)));
    assert!(local.flush_if_due(t0 + Duration::from_millis(9)).is_empty());
    let emitted = data_strings(local.flush_if_due(t0 + Duration::from_millis(10)));
    assert_eq!(emitted, vec!["\x1b"]);

    let mut ssh = StdinBuffer::from_env(&MapEnv::from_pairs(&[("SSH_TTY", "/dev/pts/0")]));
    assert!(ssh.push_str("\x1b", t0).is_empty());
    assert!(ssh.flush_if_due(t0 + Duration::from_millis(50)).is_empty());
    let merged = data_strings(ssh.push_str("\r", t0 + Duration::from_millis(60)));
    assert_eq!(merged, vec!["\x1b\r"]);
    assert!(matches_key("\x1b\r", "alt+enter", KeyContext::default()));

    let mut mouse = StdinBuffer::default();
    assert!(mouse.push_str("\x1b[<35", t0).is_empty());
    assert_eq!(mouse.next_deadline(), Some(t0 + Duration::from_millis(50)));
    assert!(mouse.flush_if_due(t0 + Duration::from_millis(49)).is_empty());
    let complete = data_strings(mouse.push_str(";20;5m", t0 + Duration::from_millis(49)));
    assert_eq!(complete, vec!["\x1b[<35;20;5m"]);

    assert!(mouse.push_str("\x1b[<35", t0).is_empty());
    let timed_out = data_strings(mouse.flush_if_due(t0 + Duration::from_millis(50)));
    assert_eq!(timed_out, vec!["\x1b[<35"]);
}

#[test]
fn recognized_terminal_replies_never_time_out_and_prevent_ctrl_g_leak() {
    let cases = [
        ("\x1b]4;1;", "\x1b]4;1;rgb:eaea/6c6c/6d6d\x07"),
        ("\x1b]10;", "\x1b]10;rgb:ffff/ffff/ffff\x1b\\"),
        ("\x1b]11;", "\x1b]11;rgb:0000/0000/0000\x07"),
        ("\x1bP>|", "\x1bP>|Ghostty 1.3.1\x1b\\"),
        ("\x1b_Gi=1;", "\x1b_Gi=1;OK\x1b\\"),
        ("\x1b]7501;?", "\x1b]7501;?\x1b\\"),
    ];

    let t0 = Instant::now();
    for (header, reply) in cases {
        for split in header.len()..reply.len() {
            let mut buf = StdinBuffer::default();
            assert!(buf.push_str(&reply[..split], t0).is_empty());
            assert_eq!(
                buf.next_deadline(),
                None,
                "reply {reply:?} split at {split} must never schedule a timeout"
            );
            assert!(buf.flush_if_due(t0 + Duration::from_secs(60)).is_empty());

            let tail = format!("{}x", &reply[split..]);
            let seqs = data_strings(buf.push_str(&tail, t0 + Duration::from_secs(60)));
            assert!(
                !seqs.iter().any(|s| matches_key(s, "ctrl+g", KeyContext::default())),
                "delayed BEL in {reply:?} must never become ctrl+g"
            );
            assert_eq!(seqs, vec![reply.to_string(), "x".to_string()]);
        }
    }
}

#[test]
fn recognized_reply_aborts_cleanly_on_can_sub_or_new_esc_and_ambiguous_alt_recovers() {
    let t0 = Instant::now();
    let mut buf = StdinBuffer::default();

    assert_eq!(data_strings(buf.push_str("\x1b]11;rgb:0000\x18x", t0)), vec!["x"]);
    assert_eq!(data_strings(buf.push_str("\x1b]11;rgb:0000\x1ay", t0)), vec!["y"]);

    assert!(buf.push_str("\x1b]4;1;rgb:eaea/6c", t0).is_empty());
    assert!(buf.push_str("\x1b", t0 + Duration::from_millis(100)).is_empty());
    let recovered = data_strings(buf.push_str("[Ahi", t0 + Duration::from_millis(200)));
    assert_eq!(recovered, vec!["\x1b[A", "h", "i"]);

    for ambiguous in ["\x1b]a", "\x1b]10", "\x1b]0;title", "\x1bPa", "\x1b_G", "\x1b_Gi=1"] {
        let mut legacy = StdinBuffer::default();
        assert!(legacy.push_str(ambiguous, t0).is_empty());
        assert!(legacy.push_str("x\r\x03", t0 + Duration::from_millis(20)).is_empty());
        assert!(legacy.flush_if_due(t0 + Duration::from_millis(69)).is_empty());
        let seqs = data_strings(legacy.flush_if_due(t0 + Duration::from_millis(70)));
        let mut expected = vec![ambiguous[..2].to_string()];
        expected.extend(ambiguous[2..].chars().map(|c| c.to_string()));
        expected.extend(["x", "\r", "\x03"].into_iter().map(String::from));
        assert_eq!(seqs, expected, "ambiguous recovery failed for {ambiguous:?}");
        assert!(legacy.pending_buffer().is_empty());
    }
}

#[test]
fn stdin_buffer_wezterm_dual_esc_and_kitty_printable_dedup() {
    let t0 = Instant::now();
    let mut buf = StdinBuffer::default();

    assert_eq!(
        data_strings(buf.push_str("\x1b\x1b[27;129:3u", t0)),
        vec!["\x1b", "\x1b[27;129:3u"]
    );
    assert_eq!(
        data_strings(buf.push_str("\x1b\x1b[27;1:3u", t0)),
        vec!["\x1b", "\x1b[27;1:3u"]
    );
    assert_eq!(data_strings(buf.push_str("\x1b\x1b", t0)), vec!["\x1b\x1b"]);

    assert_eq!(data_strings(buf.push_str("\x1b[224uà", t0)), vec!["\x1b[224u"]);
    assert_eq!(data_strings(buf.push_str("\x1b[64u", t0)), vec!["\x1b[64u"]);
    assert!(data_strings(buf.push_str("@", t0)).is_empty());

    assert_eq!(data_strings(buf.push_str("\x1b[97ub", t0)), vec!["\x1b[97u", "b"]);
    assert_eq!(data_strings(buf.push_str("\x1b[64;3u@", t0)), vec!["\x1b[64;3u", "@"]);
}

#[test]
fn stdin_buffer_bracketed_paste_all_chunk_splits_and_utf8_tail() {
    let t0 = Instant::now();
    let input = "a\x1b[200~Hello 世界 🎉\x1b[201~z";
    let raw = input.as_bytes();

    for chunk_size in 1..=raw.len() {
        let mut buf = StdinBuffer::new(StdinBufferConfig::default());
        let mut events = Vec::new();
        for chunk in raw.chunks(chunk_size) {
            events.extend(buf.push_bytes(chunk, t0));
        }
        assert_eq!(
            events,
            vec![
                StdinEvent::Data("a".to_string()),
                StdinEvent::Paste("Hello 世界 🎉".to_string()),
                StdinEvent::Data("z".to_string()),
            ],
            "chunk_size={chunk_size}"
        );
    }

    let mut big = StdinBuffer::default();
    assert!(big.push_str("\x1b[200~", t0).is_empty());
    let piece = "line with CJK 中文 and ascii 0123456789\n";
    for _ in 0..500 {
        assert!(big.push_str(piece, t0).is_empty());
    }
    let finished = big.push_str("\x1b[201~!", t0);
    assert_eq!(finished.len(), 2);
    match &finished[0] {
        StdinEvent::Paste(body) => assert_eq!(body.len(), piece.len() * 500),
        other => panic!("expected Paste, got {other:?}"),
    }
    assert_eq!(finished[1], StdinEvent::Data("!".to_string()));
}

#[test]
fn keys_release_repeat_paste_guard_and_kitty_pua_handling() {
    assert!(is_key_release("\x1b[97;1:3u"));
    assert!(is_key_release("\x1b[1;1:3F"));
    assert!(!is_key_release("\x1b[97;1:1u"));
    assert!(is_key_repeat("\x1b[97;1:2u"));
    assert!(is_key_repeat("\x1b[1;1:2A"));

    assert!(!is_key_release("\x1b[200~90:62:3F:A5\x1b[201~"));
    assert!(!is_key_repeat("\x1b[200~90:62:2F:A5\x1b[201~"));

    let kitty = KeyContext::new(true, false);
    assert!(matches_key("\x1b[57400u", "1", kitty));
    assert!(matches_key("\x1b[57410u", "/", kitty));
    assert!(matches_key("\x1b[57417u", "left", kitty));
    assert!(matches_key("\x1b[57426u", "delete", kitty));
    assert_eq!(parse_key("\x1b[57399u", kitty).as_deref(), Some("0"));
    assert_eq!(parse_key("\x1b[57413u", kitty).as_deref(), Some("+"));
    assert_eq!(parse_key("\x1b[57421u", kitty).as_deref(), Some("pageUp"));
    assert_eq!(parse_key("\x1b[57414u", kitty).as_deref(), Some("enter"));

    assert_eq!(decode_kitty_printable("\x1b[57400u"), Some('1'));
    assert_eq!(decode_kitty_printable("\x1b[57413u"), Some('+'));
    assert_eq!(decode_kitty_printable("\x1b[57344u"), None);
    assert_eq!(decode_kitty_printable("\x1b[57376u"), None);
    assert_eq!(decode_kitty_printable("\x1b[63743u"), None);
    assert_eq!(decode_kitty_printable("\x1b[57417u"), None);
    assert_eq!(decode_kitty_printable("\x1b[97:65;2u"), Some('A'));
    assert_eq!(decode_kitty_printable("\x1b[99;5u"), None);
    assert_eq!(decode_printable_key("\x1b[27;2;65~"), Some('A'));
}

#[test]
fn keys_logical_shifted_symbols_and_non_latin_base_layout_fallback() {
    let kitty = KeyContext::new(true, false);
    let legacy = KeyContext::new(false, false);

    assert!(matches_key("\x1b[61:43;2u", "+", kitty));
    assert!(matches_key("\x1b[61:43;2u", "shift+=", kitty));
    assert_eq!(parse_key("\x1b[61:43;2u", kitty).as_deref(), Some("+"));
    assert!(matches_key("\x1b[61:43;6u", "ctrl++", kitty));
    assert_eq!(parse_key("\x1b[61:43;6u", kitty).as_deref(), Some("ctrl++"));
    assert!(matches_key("\x1b[27;6;43~", "ctrl++", legacy));
    assert_eq!(parse_key("\x1b[27;6;43~", legacy).as_deref(), Some("ctrl++"));

    assert!(matches_key("\x1b[1089::99;5u", "ctrl+c", kitty));
    assert_eq!(parse_key("\x1b[1089::99;5u", kitty).as_deref(), Some("ctrl+c"));
    assert!(!matches_key("\x1b[1089::99;5u", "ctrl+d", kitty));
    let parsed = parse_kitty_sequence("\x1b[1089:1057:99;6:2u").expect("parse full kitty");
    assert_eq!(parsed.event_type, KeyEventType::Repeat);
    assert!(matches_key("\x1b[1089:1057:99;6:2u", "ctrl+shift+c", kitty));

    assert!(matches_key("\x1b[107::118;5u", "ctrl+k", kitty));
    assert!(!matches_key("\x1b[107::118;5u", "ctrl+v", kitty));
    assert!(matches_key("\x1b[47::91;5u", "ctrl+/", kitty));
    assert!(!matches_key("\x1b[47::91;5u", "ctrl+[", kitty));
    assert!(matches_key("\x1b[49::50;5u", "ctrl+1", kitty));
    assert!(!matches_key("\x1b[49::50;5u", "ctrl+2", kitty));
}

#[test]
fn keys_windows_terminal_bs_heuristic_and_mode_aware_legacy_sequences() {
    let local_wt = KeyContext::from_env(false, &MapEnv::from_pairs(&[("WT_SESSION", "abc-123")]));
    let ssh_wt = KeyContext::from_env(
        false,
        &MapEnv::from_pairs(&[("WT_SESSION", "abc-123"), ("SSH_TTY", "/dev/pts/1")]),
    );
    let unix = KeyContext::from_env(false, &MapEnv::from_pairs(&[]));

    assert!(is_windows_terminal_session(&MapEnv::from_pairs(&[("WT_SESSION", "abc")])));
    assert!(!is_windows_terminal_session(&MapEnv::from_pairs(&[
        ("WT_SESSION", "abc"),
        ("SSH_CONNECTION", "1.2.3.4 22"),
    ])));

    assert_eq!(parse_key("\x08", local_wt).as_deref(), Some("ctrl+backspace"));
    assert!(matches_key("\x08", "ctrl+backspace", local_wt));
    assert!(!matches_key("\x08", "backspace", local_wt));
    assert!(matches_key("\x08", "ctrl+h", local_wt));

    assert_eq!(parse_key("\x08", ssh_wt).as_deref(), Some("backspace"));
    assert_eq!(parse_key("\x08", unix).as_deref(), Some("backspace"));
    assert!(matches_key("\x08", "backspace", unix));
    assert!(!matches_key("\x08", "ctrl+backspace", unix));

    let kitty = KeyContext::new(true, false);
    assert_eq!(parse_key("\n", unix).as_deref(), Some("enter"));
    assert_eq!(parse_key("\n", kitty).as_deref(), Some("shift+enter"));
    assert_eq!(parse_key("\x1b\r", unix).as_deref(), Some("alt+enter"));
    assert_eq!(parse_key("\x1b\r", kitty).as_deref(), Some("shift+enter"));

    assert!(matches_key("\x1b[107;13u", "ctrl+super+k", kitty));
    assert_eq!(parse_key("\x1b[107;14u", kitty).as_deref(), Some("shift+ctrl+super+k"));
    assert_eq!(normalize_native_shift_enter("\r", true, true), "\x1b[13;2u");
    assert_eq!(normalize_native_shift_enter("\x1b\r", true, true), "\x1b[13;2u");
    assert_eq!(normalize_native_shift_enter("\r", true, false), "\r");
}

#[test]
fn keys_rejects_out_of_range_codepoints_without_negative_sentinel_wraparound() {
    let kitty = KeyContext::new(true, false);
    let legacy = KeyContext::new(false, false);

    let bad_sequences = [
        "\x1b[4294967295u",
        "\x1b[4294967294u",
        "\x1b[2147483648u",
        "\x1b[1114112u",
        "\x1b[97:4294967295;2u",
        "\x1b[1089::4294967295;5u",
        "\x1b[27;1;4294967295~",
        "\x1b[27;5;4294967295~",
    ];
    for seq in bad_sequences {
        assert_eq!(parse_kitty_sequence(seq), None, "must reject {seq:?}");
        assert_eq!(parse_key(seq, kitty), None, "must not parse {seq:?}");
        assert_eq!(parse_key(seq, legacy), None, "must not parse {seq:?}");
        assert!(!matches_key(seq, "up", kitty), "{seq:?} must never masquerade as up");
        assert!(!matches_key(seq, "up", legacy), "{seq:?} must never masquerade as up");
    }
}

#[test]
fn matches_key_case_insensitive_modifiers_order_and_plus_key() {
    let kitty = KeyContext::new(true, false);
    let legacy = KeyContext::new(false, false);

    assert!(matches_key("\x1b[112;6u", "CTRL+SHIFT+P", kitty));
    assert!(matches_key("\x1b[112;6u", "Shift+Ctrl+p", kitty));
    assert!(matches_key("\x1b[5~", "pageUp", legacy));
    assert!(matches_key("\x1b[5~", "PAGEUP", legacy));
    assert!(matches_key("\x1b[6~", "PageDown", legacy));
    assert!(matches_key("\x1b[15~", "F5", legacy));
    assert!(matches_key("\x1b[61:43;6u", "Ctrl++", kitty));
    assert!(matches_key("A", "Shift+A", legacy));
    assert!(matches_key("\x1ba", "ALT+A", legacy));
    assert!(matches_key("a", "A", legacy));
    assert!(!matches_key("A", "A", legacy));
    assert!(!matches_key("\x1b[97;5u", "ctrl+ctrl+a", kitty));
    assert!(!matches_key("a", "ctrl+", legacy));
    assert!(!matches_key("a", "", legacy));
}

#[cfg(unix)]
#[test]
fn unix_interruptible_read_distinguishes_wake_from_buffered_data_and_pipe_eof() {
    use std::io::ErrorKind;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use metis_tui_tty::platform::unix::{UnixTty, WakePipe};

    let mut fds = [-1i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    let wake = WakePipe::new().expect("wake pipe");

    let mut tty = UnixTty::from_fds(rx.as_raw_fd(), rx.as_raw_fd());
    let mut buf = [0u8; 32];

    wake.wake();
    let woken = tty
        .read_bytes_interruptible(&mut buf, Some(wake.read_fd()), Some(Duration::from_millis(200)))
        .expect("wake pipe should return Ok(0)");
    assert_eq!(woken, 0);

    let msg = b"abc";
    assert_eq!(
        unsafe { libc::write(tx.as_raw_fd(), msg.as_ptr().cast(), msg.len()) },
        msg.len() as isize
    );
    drop(tx);

    let read_n = tty
        .read_bytes_interruptible(&mut buf, Some(wake.read_fd()), Some(Duration::from_millis(200)))
        .expect("buffered bytes before EOF must still be read");
    assert_eq!(&buf[..read_n], msg);

    let eof_err = tty
        .read_bytes_interruptible(&mut buf, Some(wake.read_fd()), Some(Duration::from_millis(200)))
        .expect_err("closed pipe write-end must return UnexpectedEof");
    assert_eq!(eof_err.kind(), ErrorKind::UnexpectedEof);
}
