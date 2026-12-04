//! Unit tests for keyboard negotiation, terminal replies, mouse, PasteBurst, and FramePacer.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use metis_tui_tty::frame_pacer::{FramePacer, FrameUrgency, MIN_FRAME_INTERVAL};
use metis_tui_tty::mouse::{
    MouseAction, MouseButton, WheelScrollAccelerator, WheelScrollLines, is_mouse_sequence,
    parse_mouse_event,
};
use metis_tui_tty::paste_burst::{
    CharDecision, FlushResult, PASTE_ENTER_SUPPRESS_WINDOW, PasteBurst,
};
use metis_tui_tty::protocol::{
    CellPixelSize, KeyboardProtocolNegotiator, OscColorTarget, RgbColor, TerminalColorScheme,
    TerminalReply, parse_cell_size_response, parse_color_scheme_report, parse_device_attributes,
    parse_kitty_flags_response, parse_osc_color_response, parse_terminal_reply,
};
use metis_tui_tty::writer::{EnvLookup, ProgramStatus, ProgramStatusState};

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

#[test]
fn negotiation_activates_kitty_or_falls_back_to_modify_other_keys() {
    let t0 = Instant::now();
    let env = MapEnv::from_pairs(&[]);

    // Path 1: Kitty flags 7 confirmed -> no modifyOtherKeys, DA1 consumed, next DA1 forwarded.
    let mut neg = KeyboardProtocolNegotiator::new();
    assert_eq!(neg.begin_negotiation(&env), "\x1b[>7u\x1b[?u\x1b]7501;?\x1b\\\x1b[c");
    assert!(!neg.kitty_active());

    let step = neg.feed("\x1b[?7u", t0);
    assert!(step.forward.is_empty());
    assert!(step.write_out.is_empty());
    assert!(neg.kitty_active());
    assert!(!neg.modify_other_keys_active());

    // First DA1 answers our query and is consumed; second DA1 belongs to another query (forwarded).
    assert!(neg.feed("\x1b[?62;4;52c", t0).forward.is_empty());
    assert_eq!(neg.feed("\x1b[?62;4;52c", t0).forward, vec!["\x1b[?62;4;52c"]);
    assert_eq!(neg.stop_sequences(), "\x1b[<u");

    // Path 2: DA1 arrives with no Kitty flags -> enables modifyOtherKeys level 2.
    let mut legacy = KeyboardProtocolNegotiator::new();
    legacy.begin_negotiation(&env);
    let fallback = legacy.feed("\x1b[?62;4;52c", t0);
    assert!(fallback.forward.is_empty());
    assert_eq!(fallback.write_out, vec!["\x1b[>4;2m"]);
    assert!(!legacy.kitty_active());
    assert!(legacy.modify_other_keys_active());
    assert_eq!(legacy.stop_sequences(), "\x1b[<u\x1b[>4;0m");

    // Path 3: Zero Kitty flags -> enables modifyOtherKeys level 2.
    let mut zero = KeyboardProtocolNegotiator::new();
    zero.begin_negotiation(&env);
    let step = zero.feed("\x1b[?0u", t0);
    assert_eq!(step.write_out, vec!["\x1b[>4;2m"]);
    assert!(!zero.kitty_active());
    assert!(zero.modify_other_keys_active());
}

#[test]
fn negotiation_handles_split_fragments_and_osc_7501_across_restarts() {
    let t0 = Instant::now();
    let env = MapEnv::from_pairs(&[]);

    // Split Kitty reply across chunks
    let mut neg = KeyboardProtocolNegotiator::new();
    neg.begin_negotiation(&env);
    assert!(neg.feed("\x1b[?7", t0).forward.is_empty());
    assert!(neg.flush_if_due(t0 + Duration::from_millis(100)).forward.is_empty());
    let done = neg.feed("u", t0 + Duration::from_millis(100));
    assert!(done.forward.is_empty());
    assert!(neg.kitty_active());

    // Non-reply CSI prefix replays after 150ms fragment timeout
    let mut frag = KeyboardProtocolNegotiator::new();
    frag.begin_negotiation(&env);
    assert!(frag.feed("\x1b[", t0).forward.is_empty());
    assert!(frag.flush_if_due(t0 + Duration::from_millis(149)).forward.is_empty());
    assert_eq!(frag.flush_if_due(t0 + Duration::from_millis(150)).forward, vec!["\x1b["]);

    // OSC 7501 across restart: stale DA1 from first start must NOT cancel second start's probe.
    let mut ps = KeyboardProtocolNegotiator::new();
    ps.begin_negotiation(&env);
    assert!(ps.set_program_status(ProgramStatus {
        state: ProgramStatusState::Working,
        app: Some("metis".to_string()),
        kind: None,
        message: None,
    }).is_none());
    let _ = ps.stop_sequences();
    ps.begin_negotiation(&env);
    assert!(ps.feed("\x1b[?62;4;52c", t0).forward.is_empty()); // stale DA1 from first start
    let confirmed = ps.feed("\x1b]7501;?\x1b\\", t0);
    assert!(ps.program_status_supported());
    assert_eq!(confirmed.write_out, vec!["\x1b]7501;state=working:app=metis\x1b\\"]);
    assert!(ps.feed("\x1b[?62;4;52c", t0).forward.is_empty()); // second start DA1
}

#[test]
fn terminal_reply_parsers_decode_osc_colors_scheme_cell_size_kitty_and_da1() {
    let fg = parse_osc_color_response("\x1b]10;rgb:ffff/8080/0000\x1b\\").expect("OSC 10");
    assert_eq!(fg.target, OscColorTarget::Foreground);
    assert_eq!(fg.rgb, Some(RgbColor { r: 255, g: 128, b: 0 }));

    let bg = parse_osc_color_response("\x1b]11;#1a2b3c\x07").expect("OSC 11");
    assert_eq!(bg.target, OscColorTarget::Background);
    assert_eq!(bg.rgb, Some(RgbColor { r: 0x1a, g: 0x2b, b: 0x3c }));

    let pal = parse_osc_color_response("\x1b]4;12;rgba:eaea/6c6c/6d6d\x07").expect("OSC 4");
    assert_eq!(pal.target, OscColorTarget::Palette(12));
    assert_eq!(pal.rgb, Some(RgbColor { r: 0xea, g: 0x6c, b: 0x6d }));

    let bad_val = parse_osc_color_response("\x1b]10;not-a-color\x07").expect("OSC 10 unparseable");
    assert_eq!(bad_val.rgb, None);

    assert_eq!(parse_color_scheme_report("\x1b[?997;1n"), Some(TerminalColorScheme::Dark));
    assert_eq!(parse_color_scheme_report("\x1b[?997;2n"), Some(TerminalColorScheme::Light));
    assert_eq!(
        parse_color_scheme_report("\x1b[?997;1n\x1b[?997;2n"),
        Some(TerminalColorScheme::Light)
    );

    assert_eq!(
        parse_cell_size_response("\x1b[6;18;9t"),
        Some(CellPixelSize { width_px: 9, height_px: 18 })
    );
    assert_eq!(parse_cell_size_response("\x1b[6;0;9t"), None);
    assert_eq!(parse_kitty_flags_response("\x1b[?7u"), Some(7));
    assert_eq!(parse_device_attributes("\x1b[?62;4;52c").expect("DA1").params, vec![62, 4, 52]);
    assert_eq!(
        parse_terminal_reply("\x1b]7501;?\x1b\\"),
        Some(TerminalReply::ProgramStatusSupported)
    );
}

#[test]
fn mouse_parsing_and_wheel_scroll_acceleration() {
    // SGR press, release, drag, move, wheel with modifiers
    let press = parse_mouse_event("\x1b[<0;10;5M").expect("SGR press");
    assert_eq!(press.action, MouseAction::Press);
    assert_eq!(press.button, MouseButton::Left);
    assert_eq!((press.x, press.y), (9, 4));

    let release = parse_mouse_event("\x1b[<0;10;5m").expect("SGR release");
    assert_eq!(release.action, MouseAction::Release);

    let drag = parse_mouse_event("\x1b[<32;12;6M").expect("SGR drag");
    assert_eq!(drag.action, MouseAction::Drag);
    assert_eq!(drag.button, MouseButton::Left);

    let mv = parse_mouse_event("\x1b[<35;20;5M").expect("SGR move");
    assert_eq!(mv.action, MouseAction::Move);
    assert_eq!(mv.button, MouseButton::None);

    let alt_wheel_up = parse_mouse_event("\x1b[<72;15;8M").expect("SGR Alt+WheelUp");
    assert_eq!(alt_wheel_up.action, MouseAction::WheelUp);
    assert!(alt_wheel_up.modifiers.alt);
    assert!(is_mouse_sequence("\x1b[<72;15;8M"));

    // Legacy X10 mouse: button=0 (0+32=' '), x=1 (1+32='!'), y=2 (2+32='"')
    let legacy = parse_mouse_event("\x1b[M !\"").expect("legacy press");
    assert_eq!(legacy.action, MouseAction::Press);
    assert_eq!(legacy.button, MouseButton::Left);
    assert_eq!((legacy.x, legacy.y), (0, 1));

    // Wheel scroll acceleration
    let mut accel = WheelScrollAccelerator::new(WheelScrollLines::Auto, true);
    assert_eq!(accel.next(1, 0.0), 1); // first event starts gesture
    assert_eq!(accel.next(1, 20.0), 5); // 20ms gap -> 100/20 = 5 lines
    assert_eq!(accel.next(1, 22.0), 1); // < 5ms burst notch stays 1
    assert_eq!(accel.next(1, 250.0), 1); // > 200ms resets gesture

    // Alt multiplier applies 5x on signed delta
    let mut alt_accel = WheelScrollAccelerator::new(WheelScrollLines::Fixed(2), true);
    assert_eq!(alt_accel.signed_delta(&alt_wheel_up, 0.0), Some(-10));
}

#[test]
fn paste_burst_holds_ascii_but_never_holds_cjk_ime_input() {
    let t0 = Instant::now();

    // ASCII holds first fast char, flushes as Typed when no burst follows.
    let mut ascii = PasteBurst::new();
    assert_eq!(ascii.on_char('a', t0), Some(CharDecision::RetainFirstChar));
    assert!(ascii.is_active());
    let t_flush = t0 + PasteBurst::recommended_flush_delay() + Duration::from_millis(1);
    assert_eq!(ascii.flush_if_due(t_flush), FlushResult::Typed('a'));
    assert!(!ascii.is_active());

    // Fast ASCII burst promotes held first char into Paste and keeps Enter suppression window.
    let mut burst = PasteBurst::new();
    assert_eq!(burst.on_plain_char('a', t0), CharDecision::RetainFirstChar);
    let t1 = t0 + Duration::from_millis(1);
    assert_eq!(burst.on_plain_char('b', t1), CharDecision::BeginBufferFromPending);
    burst.append_char_to_buffer('b', t1);
    let t2 = t1 + PasteBurst::recommended_active_flush_delay() + Duration::from_millis(1);
    assert_eq!(burst.flush_if_due(t2), FlushResult::Paste("ab".to_string()));
    assert!(burst.newline_should_insert_instead_of_submit(t2));
    assert!(!burst.newline_should_insert_instead_of_submit(t1 + PASTE_ENTER_SUPPRESS_WINDOW + Duration::from_millis(1)));

    // CJK / non-ASCII IME: NEVER holds first (or second) char!
    let mut ime = PasteBurst::new();
    assert_eq!(ime.on_char('你', t0), None);
    assert!(!ime.is_active());
    assert_eq!(ime.on_char('好', t0 + Duration::from_millis(1)), None);
    assert!(!ime.is_active());
    // 3rd rapid CJK char suggests BeginBuffer retro-capture, but short non-whitespace IME word
    // does NOT trigger retro-grab!
    let d3 = ime.on_char('世', t0 + Duration::from_millis(2));
    assert_eq!(d3, Some(CharDecision::BeginBuffer { retro_chars: 2 }));
    assert!(ime.decide_begin_buffer(t0 + Duration::from_millis(2), "你好", 2).is_none());
    assert!(!ime.is_active());

    // Paste-like CJK prefix with whitespace DOES retro-grab cleanly on UTF-8 char boundary.
    let grab = ime
        .decide_begin_buffer(t0 + Duration::from_millis(2), "你好 世界", 3)
        .expect("whitespace CJK prefix is paste-like");
    assert_eq!(grab.grabbed, " 世界");
    assert_eq!(&"你好 世界"[grab.start_byte..], " 世界");
    assert!(ime.is_active());
}

#[test]
fn frame_pacer_coalesces_at_120fps_and_immediate_fast_path_bypasses_throttle() {
    let t0 = Instant::now();
    let mut pacer = FramePacer::default();

    // First frame fires immediately as Coalesced.
    pacer.schedule(t0);
    assert_eq!(pacer.next_deadline(), Some(t0));
    assert_eq!(pacer.take_due(t0), Some(FrameUrgency::Coalesced));

    // Multiple rapid normal redraws coalesce and clamp to t0 + MIN_FRAME_INTERVAL (8.33ms).
    let t1 = t0 + Duration::from_millis(1);
    let t2 = t0 + Duration::from_millis(3);
    pacer.schedule(t1);
    pacer.schedule(t2);
    assert_eq!(pacer.next_deadline(), Some(t0 + MIN_FRAME_INTERVAL));
    assert_eq!(pacer.take_due(t2), None);
    assert_eq!(pacer.take_due(t0 + MIN_FRAME_INTERVAL), Some(FrameUrgency::Coalesced));

    // Explicit immediate fast path (keyboard input) bypasses the 120 FPS throttle right after draw!
    let t_key = t0 + MIN_FRAME_INTERVAL + Duration::from_millis(1);
    pacer.request_immediate(t_key);
    // Subsequent normal schedule must NOT downgrade the pending Immediate urgency.
    pacer.schedule(t_key + Duration::from_micros(100));
    assert_eq!(pacer.next_deadline(), Some(t_key));
    assert_eq!(pacer.take_due(t_key), Some(FrameUrgency::Immediate));
    assert!(!pacer.is_pending());
}
