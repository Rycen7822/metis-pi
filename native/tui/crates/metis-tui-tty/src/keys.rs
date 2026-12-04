//! Keyboard input parsing & matching ported from `pi-tui`'s `keys.ts`.
//!
//! Supports Kitty keyboard protocol (flags 1/2/4/7), xterm `modifyOtherKeys` level 2,
//! legacy terminal sequences, non-Latin `baseLayoutKey` fallback, Kitty PUA keypad normalization,
//! logical shifted symbols, and Windows Terminal `0x08` heuristics.

use crate::writer::{EnvLookup, ProcessEnv};

pub const MOD_SHIFT: u32 = 1;
pub const MOD_ALT: u32 = 2;
pub const MOD_CTRL: u32 = 4;
pub const MOD_SUPER: u32 = 8;
pub const LOCK_MASK: u32 = 64 | 128; // Caps Lock + Num Lock
const SUPPORTED_MOD_MASK: u32 = MOD_SHIFT | MOD_ALT | MOD_CTRL | MOD_SUPER;

const CP_ESCAPE: i32 = 27;
const CP_TAB: i32 = 9;
const CP_ENTER: i32 = 13;
const CP_SPACE: i32 = 32;
const CP_BACKSPACE: i32 = 127;
const CP_KP_ENTER: i32 = 57414;

const CP_UP: i32 = -1;
const CP_DOWN: i32 = -2;
const CP_RIGHT: i32 = -3;
const CP_LEFT: i32 = -4;

const CP_DELETE: i32 = -10;
const CP_INSERT: i32 = -11;
const CP_PAGE_UP: i32 = -12;
const CP_PAGE_DOWN: i32 = -13;
const CP_HOME: i32 = -14;
const CP_END: i32 = -15;
const CP_F1: i32 = -21;
const CP_F2: i32 = -22;
const CP_F3: i32 = -23;
const CP_F4: i32 = -24;
const CP_F5: i32 = -25;
const CP_F6: i32 = -26;
const CP_F7: i32 = -27;
const CP_F8: i32 = -28;
const CP_F9: i32 = -29;
const CP_F10: i32 = -30;
const CP_F11: i32 = -31;
const CP_F12: i32 = -32;

const KITTY_FUNCTIONAL_PUA_START: i32 = 57344;
const KITTY_FUNCTIONAL_PUA_END: i32 = 63743;

pub const NATIVE_SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";

/// Kitty keyboard event type (flag 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEventType {
    Press,
    Repeat,
    Release,
}

/// Terminal mode context for key parsing/matching (thread-safe alternative to global state).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyContext {
    pub kitty_active: bool,
    pub is_windows_terminal: bool,
}

impl KeyContext {
    pub fn new(kitty_active: bool, is_windows_terminal: bool) -> Self {
        Self { kitty_active, is_windows_terminal }
    }

    pub fn from_env(kitty_active: bool, env: &impl EnvLookup) -> Self {
        Self {
            kitty_active,
            is_windows_terminal: is_windows_terminal_session(env),
        }
    }

    pub fn from_process_env(kitty_active: bool) -> Self {
        Self::from_env(kitty_active, &ProcessEnv)
    }
}

/// Returns `true` when running inside a local (non-SSH) Windows Terminal session.
pub fn is_windows_terminal_session(env: &impl EnvLookup) -> bool {
    env.get("WT_SESSION").is_some_and(|v| !v.is_empty()) && !crate::writer::is_ssh_env(env)
}

/// Rewrite Return (`\r`) or ESC+CR (`\x1b\r`) to CSI-u Shift+Enter when native OS Shift detection
/// is enabled (Apple Terminal / Windows) and Shift is physically held.
pub fn normalize_native_shift_enter(
    data: &str,
    should_detect: bool,
    is_shift_pressed: bool,
) -> &str {
    if should_detect && is_shift_pressed && matches!(data, "\r" | "\x1b\r") {
        NATIVE_SHIFT_ENTER_SEQUENCE
    } else {
        data
    }
}

fn is_symbol_char(ch: char) -> bool {
    matches!(
        ch,
        '`' | '-'
            | '='
            | '['
            | ']'
            | '\\'
            | ';'
            | '\''
            | ','
            | '.'
            | '/'
            | '!'
            | '@'
            | '#'
            | '$'
            | '%'
            | '^'
            | '&'
            | '*'
            | '('
            | ')'
            | '_'
            | '+'
            | '|'
            | '~'
            | '{'
            | '}'
            | ':'
            | '<'
            | '>'
            | '?'
    )
}

fn is_shifted_symbol_char(ch: char) -> bool {
    matches!(
        ch,
        '~' | '!'
            | '@'
            | '#'
            | '$'
            | '%'
            | '^'
            | '&'
            | '*'
            | '('
            | ')'
            | '_'
            | '+'
            | '|'
            | '{'
            | '}'
            | ':'
            | '<'
            | '>'
            | '?'
    )
}

fn is_symbol_codepoint(cp: i32) -> bool {
    u32::try_from(cp).ok().and_then(char::from_u32).is_some_and(is_symbol_char)
}

fn is_shifted_symbol_codepoint(cp: i32) -> bool {
    u32::try_from(cp).ok().and_then(char::from_u32).is_some_and(is_shifted_symbol_char)
}

fn is_control_codepoint(cp: i32) -> bool {
    cp < 32 || cp == 0x7f || (0x80..=0x9f).contains(&cp)
}

/// Normalize Kitty PUA keypad codepoints (`57399..=57426`) to logical ASCII/functional codepoints.
pub fn normalize_kitty_functional_codepoint(cp: i32) -> i32 {
    match cp {
        57399 => b'0' as i32,
        57400 => b'1' as i32,
        57401 => b'2' as i32,
        57402 => b'3' as i32,
        57403 => b'4' as i32,
        57404 => b'5' as i32,
        57405 => b'6' as i32,
        57406 => b'7' as i32,
        57407 => b'8' as i32,
        57408 => b'9' as i32,
        57409 => b'.' as i32,
        57410 => b'/' as i32,
        57411 => b'*' as i32,
        57412 => b'-' as i32,
        57413 => b'+' as i32,
        57415 => b'=' as i32,
        57416 => b',' as i32,
        57417 => CP_LEFT,
        57418 => CP_RIGHT,
        57419 => CP_UP,
        57420 => CP_DOWN,
        57421 => CP_PAGE_UP,
        57422 => CP_PAGE_DOWN,
        57423 => CP_HOME,
        57424 => CP_END,
        57425 => CP_INSERT,
        57426 => CP_DELETE,
        _ => cp,
    }
}

fn normalize_shifted_letter_identity(cp: i32, modifier: u32) -> i32 {
    let eff = modifier & !LOCK_MASK;
    if (eff & MOD_SHIFT) != 0 && (65..=90).contains(&cp) {
        cp + 32
    } else {
        cp
    }
}

fn get_logical_shifted_symbol(
    cp: Option<i32>,
    modifier: u32,
    predicate: fn(i32) -> bool,
) -> Option<(i32, u32)> {
    let cp = cp?;
    if (modifier & MOD_SHIFT) == 0 {
        return None;
    }
    let norm = normalize_kitty_functional_codepoint(cp);
    predicate(norm).then_some((norm, modifier & !MOD_SHIFT))
}

fn has_kitty_event_suffix(data: &str, event_digit: u8) -> bool {
    if data.contains("\x1b[200~") {
        return false;
    }
    const TERMINATORS: &[u8] = b"u~ABCDHFPQS";
    let bytes = data.as_bytes();
    bytes.windows(3).any(|w| w[0] == b':' && w[1] == event_digit && TERMINATORS.contains(&w[2]))
}

/// Returns `true` if `data` is a Kitty key-release event (flag 2, `:3` suffix).
/// Guarded against bracketed paste payloads containing substrings like `:3F` (e.g. MAC addresses).
pub fn is_key_release(data: &str) -> bool {
    has_kitty_event_suffix(data, b'3')
}

/// Returns `true` if `data` is a Kitty key-repeat event (flag 2, `:2` suffix).
/// Guarded against bracketed paste payloads containing substrings like `:2F`.
pub fn is_key_repeat(data: &str) -> bool {
    has_kitty_event_suffix(data, b'2')
}

/// Parsed Kitty keyboard protocol sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedKittySequence {
    pub codepoint: i32,
    pub shifted_key: Option<i32>,
    pub base_layout_key: Option<i32>,
    pub modifier: u32,
    pub event_type: KeyEventType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedModifyOtherKeys {
    codepoint: i32,
    modifier: u32,
}

fn parse_event_type(s: Option<&str>) -> Option<KeyEventType> {
    let Some(s) = s else {
        return Some(KeyEventType::Press);
    };
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match s.parse::<u32>().ok()? {
        2 => Some(KeyEventType::Repeat),
        3 => Some(KeyEventType::Release),
        _ => Some(KeyEventType::Press),
    }
}

fn parse_u32_digits(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u32>().ok())?
}

/// Parse a Unicode scalar / Kitty codepoint (`<= 0x10_FFFF`) so values can never wrap negative
/// when converted to `i32` and collide with internal negative functional-key sentinels.
fn parse_codepoint_digits(s: &str) -> Option<i32> {
    let val = parse_u32_digits(s)?;
    (val <= 0x10_FFFF).then_some(val as i32)
}

fn parse_mod_and_event(part: &str) -> Option<(u32, KeyEventType)> {
    let (mod_str, ev_str) = match part.split_once(':') {
        Some((m, e)) => (m, Some(e)),
        None => (part, None),
    };
    let mod_val = parse_u32_digits(mod_str)?;
    let ev = parse_event_type(ev_str)?;
    Some((mod_val.saturating_sub(1), ev))
}

/// Parse a Kitty keyboard protocol sequence (CSI-u, arrows, functional `~`, Home/End, F1/F2/F4).
pub fn parse_kitty_sequence(data: &str) -> Option<ParsedKittySequence> {
    let rest = data.strip_prefix("\x1b[")?;
    if rest.is_empty() {
        return None;
    }
    let last = *rest.as_bytes().last()?;
    let body = &rest[..rest.len() - 1];

    match last {
        b'u' => {
            // `<codepoint>[:<shifted>[:<base>]][;<mod>[:<event>]]u`
            let (cp_part, mod_part) = match body.split_once(';') {
                Some((c, m)) => (c, Some(m)),
                None => (body, None),
            };
            let mut cp_fields = cp_part.split(':');
            let codepoint = parse_codepoint_digits(cp_fields.next()?)?;
            let shifted_key = match cp_fields.next() {
                None | Some("") => None,
                Some(s) => Some(parse_codepoint_digits(s)?),
            };
            let base_layout_key = match cp_fields.next() {
                None => None,
                Some(s) => Some(parse_codepoint_digits(s)?),
            };
            if cp_fields.next().is_some() {
                return None;
            }
            let (modifier, event_type) = match mod_part {
                None => (0, KeyEventType::Press),
                Some(m) => parse_mod_and_event(m)?,
            };
            Some(ParsedKittySequence {
                codepoint,
                shifted_key,
                base_layout_key,
                modifier,
                event_type,
            })
        }
        b'A' | b'B' | b'C' | b'D' => {
            let mod_part = body.strip_prefix("1;")?;
            let (modifier, event_type) = parse_mod_and_event(mod_part)?;
            let codepoint = match last {
                b'A' => CP_UP,
                b'B' => CP_DOWN,
                b'C' => CP_RIGHT,
                _ => CP_LEFT,
            };
            Some(ParsedKittySequence {
                codepoint,
                shifted_key: None,
                base_layout_key: None,
                modifier,
                event_type,
            })
        }
        b'~' => {
            let (num_str, mod_part) = match body.split_once(';') {
                Some((n, m)) => (n, Some(m)),
                None => (body, None),
            };
            let key_num = parse_u32_digits(num_str)?;
            let codepoint = match key_num {
                2 => CP_INSERT,
                3 => CP_DELETE,
                5 => CP_PAGE_UP,
                6 => CP_PAGE_DOWN,
                7 => CP_HOME,
                8 => CP_END,
                11 => CP_F1,
                12 => CP_F2,
                13 => CP_F3,
                14 => CP_F4,
                15 => CP_F5,
                17 => CP_F6,
                18 => CP_F7,
                19 => CP_F8,
                20 => CP_F9,
                21 => CP_F10,
                23 => CP_F11,
                24 => CP_F12,
                _ => return None,
            };
            let (modifier, event_type) = match mod_part {
                None => (0, KeyEventType::Press),
                Some(m) => parse_mod_and_event(m)?,
            };
            Some(ParsedKittySequence {
                codepoint,
                shifted_key: None,
                base_layout_key: None,
                modifier,
                event_type,
            })
        }
        b'H' | b'F' => {
            let mod_part = body.strip_prefix("1;")?;
            let (modifier, event_type) = parse_mod_and_event(mod_part)?;
            let codepoint = if last == b'H' { CP_HOME } else { CP_END };
            Some(ParsedKittySequence {
                codepoint,
                shifted_key: None,
                base_layout_key: None,
                modifier,
                event_type,
            })
        }
        b'P' | b'Q' | b'S' => {
            let (modifier, event_type) = if body.is_empty() {
                (0, KeyEventType::Press)
            } else {
                parse_mod_and_event(body.strip_prefix("1;")?)?
            };
            let codepoint = match last {
                b'P' => CP_F1,
                b'Q' => CP_F2,
                _ => CP_F4,
            };
            Some(ParsedKittySequence {
                codepoint,
                shifted_key: None,
                base_layout_key: None,
                modifier,
                event_type,
            })
        }
        _ => None,
    }
}

fn parse_modify_other_keys(data: &str) -> Option<ParsedModifyOtherKeys> {
    let body = data.strip_prefix("\x1b[27;")?.strip_suffix('~')?;
    let (mod_str, cp_str) = body.split_once(';')?;
    let mod_val = parse_u32_digits(mod_str)?;
    let codepoint = parse_codepoint_digits(cp_str)?;
    Some(ParsedModifyOtherKeys {
        codepoint,
        modifier: mod_val.saturating_sub(1),
    })
}

fn matches_kitty(data: &str, expected_cp: i32, expected_mod: u32) -> bool {
    let Some(parsed) = parse_kitty_sequence(data) else {
        return false;
    };
    let actual_mod = parsed.modifier & !LOCK_MASK;
    let exp_mod = expected_mod & !LOCK_MASK;

    let norm_cp = normalize_shifted_letter_identity(
        normalize_kitty_functional_codepoint(parsed.codepoint),
        parsed.modifier,
    );
    let norm_exp = normalize_shifted_letter_identity(
        normalize_kitty_functional_codepoint(expected_cp),
        expected_mod,
    );

    // Physical match
    if actual_mod == exp_mod && norm_cp == norm_exp {
        return true;
    }

    // Logical shifted symbol match (e.g. "+" vs "shift+=")
    if let Some((sym_cp, sym_mod)) =
        get_logical_shifted_symbol(parsed.shifted_key, actual_mod, is_symbol_codepoint)
        && (sym_mod & !LOCK_MASK) == exp_mod
        && sym_cp == normalize_kitty_functional_codepoint(expected_cp)
    {
        return true;
    }

    if actual_mod != exp_mod {
        return false;
    }

    // Non-Latin baseLayoutKey fallback ONLY when primary codepoint is NOT Latin/digit/known symbol.
    if parsed.base_layout_key == Some(expected_cp) {
        let is_latin = (97..=122).contains(&norm_cp);
        let is_digit = (48..=57).contains(&norm_cp);
        let is_symbol = is_symbol_codepoint(norm_cp);
        if !is_latin && !is_digit && !is_symbol {
            return true;
        }
    }

    false
}

fn matches_modify_other_keys(data: &str, expected_cp: i32, expected_mod: u32) -> bool {
    parse_modify_other_keys(data)
        .is_some_and(|p| p.codepoint == expected_cp && p.modifier == expected_mod)
}

fn matches_printable_modify_other_keys(data: &str, expected_cp: i32, expected_mod: u32) -> bool {
    let Some(p) = parse_modify_other_keys(data) else {
        return false;
    };
    let physical = p.modifier == expected_mod
        && normalize_shifted_letter_identity(p.codepoint, p.modifier)
            == normalize_shifted_letter_identity(expected_cp, expected_mod);
    if physical {
        return true;
    }
    get_logical_shifted_symbol(Some(p.codepoint), p.modifier, is_shifted_symbol_codepoint)
        .is_some_and(|(cp, m)| m == expected_mod && cp == expected_cp)
}

fn matches_raw_backspace(data: &str, expected_mod: u32, ctx: KeyContext) -> bool {
    if data == "\x7f" {
        return expected_mod == 0;
    }
    if data != "\x08" {
        return false;
    }
    if ctx.is_windows_terminal {
        expected_mod == MOD_CTRL
    } else {
        expected_mod == 0
    }
}

fn raw_ctrl_char(ch: char) -> Option<char> {
    let lower = ch.to_ascii_lowercase();
    let code = lower as u8;
    if lower.is_ascii_lowercase() || matches!(lower, '[' | '\\' | ']' | '_') {
        return Some((code & 0x1f) as char);
    }
    if lower == '-' {
        return Some(31u8 as char);
    }
    None
}

/// Authoritative legacy escape sequence table: `(sequence, lowercase_key, modifier, canonical_id)`.
const LEGACY_KEYS: &[(&str, &str, u32, &str)] = &[
    ("\x1b[A", "up", 0, "up"),
    ("\x1bOA", "up", 0, "up"),
    ("\x1b[B", "down", 0, "down"),
    ("\x1bOB", "down", 0, "down"),
    ("\x1b[C", "right", 0, "right"),
    ("\x1bOC", "right", 0, "right"),
    ("\x1b[D", "left", 0, "left"),
    ("\x1bOD", "left", 0, "left"),
    ("\x1b[H", "home", 0, "home"),
    ("\x1bOH", "home", 0, "home"),
    ("\x1b[1~", "home", 0, "home"),
    ("\x1b[7~", "home", 0, "home"),
    ("\x1b[F", "end", 0, "end"),
    ("\x1bOF", "end", 0, "end"),
    ("\x1b[4~", "end", 0, "end"),
    ("\x1b[8~", "end", 0, "end"),
    ("\x1b[E", "clear", 0, "clear"),
    ("\x1bOE", "clear", 0, "clear"),
    ("\x1b[2~", "insert", 0, "insert"),
    ("\x1b[3~", "delete", 0, "delete"),
    ("\x1b[5~", "pageup", 0, "pageUp"),
    ("\x1b[[5~", "pageup", 0, "pageUp"),
    ("\x1b[6~", "pagedown", 0, "pageDown"),
    ("\x1b[[6~", "pagedown", 0, "pageDown"),
    ("\x1b[a", "up", MOD_SHIFT, "shift+up"),
    ("\x1b[b", "down", MOD_SHIFT, "shift+down"),
    ("\x1b[c", "right", MOD_SHIFT, "shift+right"),
    ("\x1b[d", "left", MOD_SHIFT, "shift+left"),
    ("\x1b[e", "clear", MOD_SHIFT, "shift+clear"),
    ("\x1b[2$", "insert", MOD_SHIFT, "shift+insert"),
    ("\x1b[3$", "delete", MOD_SHIFT, "shift+delete"),
    ("\x1b[5$", "pageup", MOD_SHIFT, "shift+pageUp"),
    ("\x1b[6$", "pagedown", MOD_SHIFT, "shift+pageDown"),
    ("\x1b[7$", "home", MOD_SHIFT, "shift+home"),
    ("\x1b[8$", "end", MOD_SHIFT, "shift+end"),
    ("\x1bOa", "up", MOD_CTRL, "ctrl+up"),
    ("\x1bOb", "down", MOD_CTRL, "ctrl+down"),
    ("\x1bOc", "right", MOD_CTRL, "ctrl+right"),
    ("\x1bOd", "left", MOD_CTRL, "ctrl+left"),
    ("\x1bOe", "clear", MOD_CTRL, "ctrl+clear"),
    ("\x1b[2^", "insert", MOD_CTRL, "ctrl+insert"),
    ("\x1b[3^", "delete", MOD_CTRL, "ctrl+delete"),
    ("\x1b[5^", "pageup", MOD_CTRL, "ctrl+pageUp"),
    ("\x1b[6^", "pagedown", MOD_CTRL, "ctrl+pageDown"),
    ("\x1b[7^", "home", MOD_CTRL, "ctrl+home"),
    ("\x1b[8^", "end", MOD_CTRL, "ctrl+end"),
    ("\x1b[1;5D", "left", MOD_CTRL, "ctrl+left"),
    ("\x1b[1;5C", "right", MOD_CTRL, "ctrl+right"),
    ("\x1b[1;3D", "left", MOD_ALT, "alt+left"),
    ("\x1b[1;3C", "right", MOD_ALT, "alt+right"),
    ("\x1bb", "left", MOD_ALT, "alt+left"),
    ("\x1bf", "right", MOD_ALT, "alt+right"),
    ("\x1bp", "up", MOD_ALT, "alt+up"),
    ("\x1bn", "down", MOD_ALT, "alt+down"),
    ("\x1bOP", "f1", 0, "f1"),
    ("\x1b[11~", "f1", 0, "f1"),
    ("\x1b[[A", "f1", 0, "f1"),
    ("\x1bOQ", "f2", 0, "f2"),
    ("\x1b[12~", "f2", 0, "f2"),
    ("\x1b[[B", "f2", 0, "f2"),
    ("\x1bOR", "f3", 0, "f3"),
    ("\x1b[13~", "f3", 0, "f3"),
    ("\x1b[[C", "f3", 0, "f3"),
    ("\x1bOS", "f4", 0, "f4"),
    ("\x1b[14~", "f4", 0, "f4"),
    ("\x1b[[D", "f4", 0, "f4"),
    ("\x1b[[E", "f5", 0, "f5"),
    ("\x1b[15~", "f5", 0, "f5"),
    ("\x1b[17~", "f6", 0, "f6"),
    ("\x1b[18~", "f7", 0, "f7"),
    ("\x1b[19~", "f8", 0, "f8"),
    ("\x1b[20~", "f9", 0, "f9"),
    ("\x1b[21~", "f10", 0, "f10"),
    ("\x1b[23~", "f11", 0, "f11"),
    ("\x1b[24~", "f12", 0, "f12"),
];

fn matches_legacy_key(data: &str, key: &str, modifier: u32) -> bool {
    LEGACY_KEYS.iter().any(|&(seq, k, m, _)| seq == data && k == key && m == modifier)
}

fn legacy_sequence_key_id(data: &str) -> Option<&'static str> {
    // Keep xterm CSI 1;5D / 1;3D parsed via `parse_kitty_sequence` when possible, matching prior order.
    LEGACY_KEYS.iter().find_map(|&(seq, _, _, id)| (seq == data).then_some(id))
}

fn nav_or_fn_codepoint(key: &str) -> Option<i32> {
    Some(match key {
        "insert" => CP_INSERT,
        "delete" => CP_DELETE,
        "home" => CP_HOME,
        "end" => CP_END,
        "pageup" => CP_PAGE_UP,
        "pagedown" => CP_PAGE_DOWN,
        "up" => CP_UP,
        "down" => CP_DOWN,
        "left" => CP_LEFT,
        "right" => CP_RIGHT,
        "f1" => CP_F1,
        "f2" => CP_F2,
        "f3" => CP_F3,
        "f4" => CP_F4,
        "f5" => CP_F5,
        "f6" => CP_F6,
        "f7" => CP_F7,
        "f8" => CP_F8,
        "f9" => CP_F9,
        "f10" => CP_F10,
        "f11" => CP_F11,
        "f12" => CP_F12,
        _ => return None,
    })
}

struct ParsedKeyId {
    key: String,
    modifier: u32,
}

fn parse_key_id(key_id: &str) -> Option<ParsedKeyId> {
    let lower = key_id.to_ascii_lowercase();
    let mut rest = lower.as_str();
    let mut modifier = 0u32;
    loop {
        let matched = [
            ("shift+", MOD_SHIFT),
            ("alt+", MOD_ALT),
            ("ctrl+", MOD_CTRL),
            ("super+", MOD_SUPER),
        ]
        .into_iter()
        .find(|(prefix, _)| rest.starts_with(prefix));

        let Some((prefix, bit)) = matched else {
            break;
        };
        if (modifier & bit) != 0 {
            return None;
        }
        modifier |= bit;
        rest = &rest[prefix.len()..];
    }
    if rest.is_empty() || (rest.contains('+') && rest != "+") {
        return None;
    }
    Some(ParsedKeyId { key: rest.to_string(), modifier })
}

/// Match raw terminal input against a key identifier (e.g. `"ctrl+c"`, `"shift+enter"`, `"ctrl++"`).
pub fn matches_key(data: &str, key_id: &str, ctx: KeyContext) -> bool {
    let Some(ParsedKeyId { key, modifier }) = parse_key_id(key_id) else {
        return false;
    };

    match key.as_str() {
        "escape" | "esc" => {
            modifier == 0
                && (data == "\x1b"
                    || matches_kitty(data, CP_ESCAPE, 0)
                    || matches_modify_other_keys(data, CP_ESCAPE, 0))
        }
        "space" => {
            if (!ctx.kitty_active
                && ((modifier == MOD_CTRL && data == "\x00") || (modifier == MOD_ALT && data == "\x1b ")))
                || (modifier == 0 && data == " ")
            {
                return true;
            }
            matches_kitty(data, CP_SPACE, modifier) || matches_modify_other_keys(data, CP_SPACE, modifier)
        }
        "tab" => {
            if (modifier == MOD_SHIFT && data == "\x1b[Z") || (modifier == 0 && data == "\t") {
                return true;
            }
            matches_kitty(data, CP_TAB, modifier)
                || (modifier != 0 && matches_modify_other_keys(data, CP_TAB, modifier))
        }
        "enter" | "return" => {
            if (modifier == MOD_SHIFT && ctx.kitty_active && matches!(data, "\x1b\r" | "\n"))
                || (modifier == MOD_ALT && !ctx.kitty_active && data == "\x1b\r")
                || (modifier == 0
                    && (data == "\r" || (!ctx.kitty_active && data == "\n") || data == "\x1bOM"))
            {
                return true;
            }
            matches_kitty(data, CP_ENTER, modifier)
                || matches_kitty(data, CP_KP_ENTER, modifier)
                || (modifier != 0 && matches_modify_other_keys(data, CP_ENTER, modifier))
        }
        "backspace" => {
            if (modifier == MOD_ALT && matches!(data, "\x1b\x7f" | "\x1b\x08"))
                || (matches!(modifier, 0 | MOD_CTRL) && matches_raw_backspace(data, modifier, ctx))
            {
                return true;
            }
            matches_kitty(data, CP_BACKSPACE, modifier)
                || matches_modify_other_keys(data, CP_BACKSPACE, modifier)
        }
        "clear" => matches_legacy_key(data, "clear", modifier),
        k if nav_or_fn_codepoint(k).is_some() => {
            let cp = nav_or_fn_codepoint(k).unwrap();
            let extra_alt = !ctx.kitty_active
                && modifier == MOD_ALT
                && ((k == "left" && data == "\x1bB") || (k == "right" && data == "\x1bF"));
            extra_alt || matches_legacy_key(data, k, modifier) || matches_kitty(data, cp, modifier)
        }
        single => {
            let mut chars = single.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return false;
            };
            let is_letter = ch.is_ascii_lowercase();
            let is_digit = ch.is_ascii_digit();
            let is_sym = is_symbol_char(ch);
            if !(is_letter || is_digit || is_sym) {
                return false;
            }
            let cp = ch as i32;
            let raw_ctrl = raw_ctrl_char(ch);

            if modifier == (MOD_CTRL | MOD_ALT)
                && !ctx.kitty_active
                && let Some(rc) = raw_ctrl
                && data.len() == 2
                && data.as_bytes()[0] == 0x1b
                && data.as_bytes()[1] == rc as u8
            {
                return true;
            }
            if modifier == MOD_ALT
                && !ctx.kitty_active
                && data.len() == 2
                && data.as_bytes()[0] == 0x1b
                && data.as_bytes()[1] == ch as u8
            {
                return true;
            }
            if modifier == MOD_CTRL
                && let Some(rc) = raw_ctrl
                && data.len() == 1
                && data.as_bytes()[0] == rc as u8
            {
                return true;
            }
            if modifier == MOD_SHIFT
                && is_letter
                && data.len() == 1
                && data.as_bytes()[0] == ch.to_ascii_uppercase() as u8
            {
                return true;
            }
            if modifier == 0 && data == single {
                return true;
            }
            matches_kitty(data, cp, modifier) || matches_printable_modify_other_keys(data, cp, modifier)
        }
    }
}

fn format_key_name_with_modifiers(key_name: &str, modifier: u32) -> Option<String> {
    let eff = modifier & !LOCK_MASK;
    if (eff & !SUPPORTED_MOD_MASK) != 0 {
        return None;
    }
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if (eff & MOD_SHIFT) != 0 {
        parts.push("shift");
    }
    if (eff & MOD_CTRL) != 0 {
        parts.push("ctrl");
    }
    if (eff & MOD_ALT) != 0 {
        parts.push("alt");
    }
    if (eff & MOD_SUPER) != 0 {
        parts.push("super");
    }
    parts.push(key_name);
    Some(parts.join("+"))
}

fn format_parsed_key(cp: i32, modifier: u32, base_layout_key: Option<i32>) -> Option<String> {
    let norm = normalize_kitty_functional_codepoint(cp);
    let identity = normalize_shifted_letter_identity(norm, modifier);

    let is_latin = (97..=122).contains(&identity);
    let is_digit = (48..=57).contains(&identity);
    let is_symbol = is_symbol_codepoint(identity);
    let effective = if is_latin || is_digit || is_symbol {
        identity
    } else {
        base_layout_key.unwrap_or(identity)
    };

    let owned_name: String;
    let key_name: &str = match effective {
        CP_ESCAPE => "escape",
        CP_TAB => "tab",
        CP_ENTER | CP_KP_ENTER => "enter",
        CP_SPACE => "space",
        CP_BACKSPACE => "backspace",
        CP_DELETE => "delete",
        CP_INSERT => "insert",
        CP_HOME => "home",
        CP_END => "end",
        CP_PAGE_UP => "pageUp",
        CP_PAGE_DOWN => "pageDown",
        CP_UP => "up",
        CP_DOWN => "down",
        CP_LEFT => "left",
        CP_RIGHT => "right",
        c if (CP_F12..=CP_F1).contains(&c) => {
            owned_name = format!("f{}", CP_F1 - c + 1);
            &owned_name
        }
        c if (48..=57).contains(&c) || (97..=122).contains(&c) || is_symbol_codepoint(c) => {
            let ch = char::from_u32(c as u32)?;
            owned_name = ch.to_string();
            &owned_name
        }
        _ => return None,
    };
    format_key_name_with_modifiers(key_name, modifier)
}

/// Parse raw terminal input into its canonical key identifier (e.g. `"ctrl+c"`, `"pageUp"`, `"+"`).
pub fn parse_key(data: &str, ctx: KeyContext) -> Option<String> {
    if let Some(kitty) = parse_kitty_sequence(data) {
        let logical = get_logical_shifted_symbol(kitty.shifted_key, kitty.modifier, is_symbol_codepoint);
        let (cp, modifier) = logical.unwrap_or((kitty.codepoint, kitty.modifier));
        return format_parsed_key(cp, modifier, kitty.base_layout_key);
    }
    if let Some(mok) = parse_modify_other_keys(data) {
        let logical =
            get_logical_shifted_symbol(Some(mok.codepoint), mok.modifier, is_shifted_symbol_codepoint);
        let (cp, modifier) = logical.unwrap_or((mok.codepoint, mok.modifier));
        return format_parsed_key(cp, modifier, None);
    }

    if ctx.kitty_active && matches!(data, "\x1b\r" | "\n") {
        return Some("shift+enter".to_string());
    }
    if let Some(id) = legacy_sequence_key_id(data) {
        return Some(id.to_string());
    }

    match data {
        "\x1b" => return Some("escape".to_string()),
        "\x1c" => return Some("ctrl+\\".to_string()),
        "\x1d" => return Some("ctrl+]".to_string()),
        "\x1f" => return Some("ctrl+-".to_string()),
        "\x1b\x1b" => return Some("ctrl+alt+[".to_string()),
        "\x1b\x1c" => return Some("ctrl+alt+\\".to_string()),
        "\x1b\x1d" => return Some("ctrl+alt+]".to_string()),
        "\x1b\x1f" => return Some("ctrl+alt+-".to_string()),
        "\t" => return Some("tab".to_string()),
        "\r" | "\x1bOM" => return Some("enter".to_string()),
        "\n" if !ctx.kitty_active => return Some("enter".to_string()),
        "\x00" => return Some("ctrl+space".to_string()),
        " " => return Some("space".to_string()),
        "\x7f" => return Some("backspace".to_string()),
        "\x08" => {
            return Some(
                if ctx.is_windows_terminal { "ctrl+backspace" } else { "backspace" }.to_string(),
            );
        }
        "\x1b[Z" => return Some("shift+tab".to_string()),
        "\x1b\r" if !ctx.kitty_active => return Some("alt+enter".to_string()),
        "\x1b " if !ctx.kitty_active => return Some("alt+space".to_string()),
        "\x1b\x7f" | "\x1b\x08" => return Some("alt+backspace".to_string()),
        "\x1bB" if !ctx.kitty_active => return Some("alt+left".to_string()),
        "\x1bF" if !ctx.kitty_active => return Some("alt+right".to_string()),
        _ => {}
    }

    let bytes = data.as_bytes();
    if !ctx.kitty_active && bytes.len() == 2 && bytes[0] == 0x1b {
        let code = bytes[1];
        if (1..=26).contains(&code) {
            return Some(format!("ctrl+alt+{}", (code + 96) as char));
        }
        let ch = code as char;
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || is_symbol_char(ch) {
            return Some(format!("alt+{ch}"));
        }
    }

    if bytes.len() == 1 {
        let code = bytes[0];
        if (1..=26).contains(&code) {
            return Some(format!("ctrl+{}", (code + 96) as char));
        }
        if (32..=126).contains(&code) {
            return Some((code as char).to_string());
        }
    }

    None
}

/// Decode a plain or Shift-modified Kitty CSI-u sequence into a printable Unicode character.
/// Drops control characters, Ctrl/Alt/Super chords, and unmapped Kitty PUA functional keys.
pub fn decode_kitty_printable(data: &str) -> Option<char> {
    if !data.starts_with("\x1b[") || !data.ends_with('u') {
        return None;
    }
    let parsed = parse_kitty_sequence(data)?;
    const ALLOWED: u32 = MOD_SHIFT | LOCK_MASK;
    if (parsed.modifier & !ALLOWED) != 0 {
        return None;
    }
    let mut effective = parsed.codepoint;
    if (parsed.modifier & MOD_SHIFT) != 0
        && let Some(shifted) = parsed.shifted_key
    {
        effective = shifted;
    }
    effective = normalize_kitty_functional_codepoint(effective);
    if effective < 0 || is_control_codepoint(effective) {
        return None;
    }
    if (KITTY_FUNCTIONAL_PUA_START..=KITTY_FUNCTIONAL_PUA_END).contains(&effective) {
        return None;
    }
    char::from_u32(effective as u32)
}

/// Decode a plain or Shift-modified `modifyOtherKeys` sequence into a printable Unicode character.
pub fn decode_modify_other_keys_printable(data: &str) -> Option<char> {
    let parsed = parse_modify_other_keys(data)?;
    let modifier = parsed.modifier & !LOCK_MASK;
    if (modifier & !MOD_SHIFT) != 0 {
        return None;
    }
    if parsed.codepoint < 0 || is_control_codepoint(parsed.codepoint) {
        return None;
    }
    char::from_u32(parsed.codepoint as u32)
}

/// Decode either a Kitty CSI-u or `modifyOtherKeys` printable character sequence.
pub fn decode_printable_key(data: &str) -> Option<char> {
    decode_kitty_printable(data).or_else(|| decode_modify_other_keys_printable(data))
}
