use crate::writer::{EnvLookup, ProcessEnv};

pub const MOD_SHIFT: u32 = 1;
pub const MOD_ALT: u32 = 2;
pub const MOD_CTRL: u32 = 4;
pub const MOD_SUPER: u32 = 8;
pub const LOCK_MASK: u32 = 64 | 128; // Caps Lock + Num Lock
const SUPPORTED_MOD_MASK: u32 = MOD_SHIFT | MOD_ALT | MOD_CTRL | MOD_SUPER;

const CP_ESCAPE: u32 = 27;
const CP_TAB: u32 = 9;
const CP_ENTER: u32 = 13;
const CP_SPACE: u32 = 32;
const CP_BACKSPACE: u32 = 127;
const CP_KP_ENTER: u32 = 57414;

const KITTY_FUNCTIONAL_PUA_START: u32 = 57344;
const KITTY_FUNCTIONAL_PUA_END: u32 = 63743;

pub const NATIVE_SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyKey {
    Codepoint(u32),
    Up,
    Down,
    Right,
    Left,
    Delete,
    Insert,
    PageUp,
    PageDown,
    Home,
    End,
    F(u8),
}

/// Kitty keyboard event type (flag 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEventType {
    Press,
    Repeat,
    Release,
}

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

fn is_symbol_codepoint(cp: u32) -> bool {
    char::from_u32(cp).is_some_and(is_symbol_char)
}

fn is_shifted_symbol_codepoint(cp: u32) -> bool {
    char::from_u32(cp).is_some_and(is_shifted_symbol_char)
}

fn is_control_codepoint(cp: u32) -> bool {
    cp < 32 || cp == 0x7f || (0x80..=0x9f).contains(&cp)
}

/// Normalize Kitty PUA keypad codepoints (`57399..=57426`) to logical ASCII/functional keys.
pub fn normalize_kitty_functional_codepoint(key: KittyKey) -> KittyKey {
    let KittyKey::Codepoint(cp) = key else {
        return key;
    };
    match cp {
        57399 => KittyKey::Codepoint(u32::from(b'0')),
        57400 => KittyKey::Codepoint(u32::from(b'1')),
        57401 => KittyKey::Codepoint(u32::from(b'2')),
        57402 => KittyKey::Codepoint(u32::from(b'3')),
        57403 => KittyKey::Codepoint(u32::from(b'4')),
        57404 => KittyKey::Codepoint(u32::from(b'5')),
        57405 => KittyKey::Codepoint(u32::from(b'6')),
        57406 => KittyKey::Codepoint(u32::from(b'7')),
        57407 => KittyKey::Codepoint(u32::from(b'8')),
        57408 => KittyKey::Codepoint(u32::from(b'9')),
        57409 => KittyKey::Codepoint(u32::from(b'.')),
        57410 => KittyKey::Codepoint(u32::from(b'/')),
        57411 => KittyKey::Codepoint(u32::from(b'*')),
        57412 => KittyKey::Codepoint(u32::from(b'-')),
        57413 => KittyKey::Codepoint(u32::from(b'+')),
        57415 => KittyKey::Codepoint(u32::from(b'=')),
        57416 => KittyKey::Codepoint(u32::from(b',')),
        57417 => KittyKey::Left,
        57418 => KittyKey::Right,
        57419 => KittyKey::Up,
        57420 => KittyKey::Down,
        57421 => KittyKey::PageUp,
        57422 => KittyKey::PageDown,
        57423 => KittyKey::Home,
        57424 => KittyKey::End,
        57425 => KittyKey::Insert,
        57426 => KittyKey::Delete,
        _ => key,
    }
}

fn normalize_shifted_letter_identity(key: KittyKey, modifier: u32) -> KittyKey {
    let eff = modifier & !LOCK_MASK;
    match key {
        KittyKey::Codepoint(cp) if (eff & MOD_SHIFT) != 0 && (65..=90).contains(&cp) => {
            KittyKey::Codepoint(cp + 32)
        }
        other => other,
    }
}

fn get_logical_shifted_symbol(
    cp: Option<u32>,
    modifier: u32,
    predicate: fn(u32) -> bool,
) -> Option<(KittyKey, u32)> {
    let cp = cp?;
    if (modifier & MOD_SHIFT) == 0 {
        return None;
    }
    let KittyKey::Codepoint(norm) = normalize_kitty_functional_codepoint(KittyKey::Codepoint(cp)) else {
        return None;
    };
    predicate(norm).then_some((KittyKey::Codepoint(norm), modifier & !MOD_SHIFT))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedKittySequence {
    pub key: KittyKey,
    pub shifted_key: Option<u32>,
    pub base_layout_key: Option<u32>,
    pub modifier: u32,
    pub event_type: KeyEventType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedModifyOtherKeys {
    codepoint: u32,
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

fn parse_codepoint_digits(s: &str) -> Option<u32> {
    let val = parse_u32_digits(s)?;
    (val <= 0x10_FFFF).then_some(val)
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
    if !matches!(last, b'u' | b'~' | b'A'..=b'D' | b'H' | b'F' | b'P' | b'Q' | b'S') {
        return None;
    }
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
                key: KittyKey::Codepoint(codepoint),
                shifted_key,
                base_layout_key,
                modifier,
                event_type,
            })
        }
        b'A' | b'B' | b'C' | b'D' => {
            let mod_part = body.strip_prefix("1;")?;
            let (modifier, event_type) = parse_mod_and_event(mod_part)?;
            let key = match last {
                b'A' => KittyKey::Up,
                b'B' => KittyKey::Down,
                b'C' => KittyKey::Right,
                _ => KittyKey::Left,
            };
            Some(ParsedKittySequence {
                key,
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
            let key = match key_num {
                2 => KittyKey::Insert,
                3 => KittyKey::Delete,
                5 => KittyKey::PageUp,
                6 => KittyKey::PageDown,
                7 => KittyKey::Home,
                8 => KittyKey::End,
                11 => KittyKey::F(1),
                12 => KittyKey::F(2),
                13 => KittyKey::F(3),
                14 => KittyKey::F(4),
                15 => KittyKey::F(5),
                17 => KittyKey::F(6),
                18 => KittyKey::F(7),
                19 => KittyKey::F(8),
                20 => KittyKey::F(9),
                21 => KittyKey::F(10),
                23 => KittyKey::F(11),
                24 => KittyKey::F(12),
                _ => return None,
            };
            let (modifier, event_type) = match mod_part {
                None => (0, KeyEventType::Press),
                Some(m) => parse_mod_and_event(m)?,
            };
            Some(ParsedKittySequence {
                key,
                shifted_key: None,
                base_layout_key: None,
                modifier,
                event_type,
            })
        }
        b'H' | b'F' => {
            let mod_part = body.strip_prefix("1;")?;
            let (modifier, event_type) = parse_mod_and_event(mod_part)?;
            let key = if last == b'H' { KittyKey::Home } else { KittyKey::End };
            Some(ParsedKittySequence {
                key,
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
            let key = match last {
                b'P' => KittyKey::F(1),
                b'Q' => KittyKey::F(2),
                _ => KittyKey::F(4),
            };
            Some(ParsedKittySequence {
                key,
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

fn matches_kitty(data: &str, expected_key: KittyKey, expected_mod: u32) -> bool {
    let Some(parsed) = parse_kitty_sequence(data) else {
        return false;
    };
    let actual_mod = parsed.modifier & !LOCK_MASK;
    let exp_mod = expected_mod & !LOCK_MASK;

    let norm_key = normalize_shifted_letter_identity(
        normalize_kitty_functional_codepoint(parsed.key),
        parsed.modifier,
    );
    let norm_exp = normalize_shifted_letter_identity(
        normalize_kitty_functional_codepoint(expected_key),
        expected_mod,
    );

    if actual_mod == exp_mod && norm_key == norm_exp {
        return true;
    }

    if let Some((sym_key, sym_mod)) =
        get_logical_shifted_symbol(parsed.shifted_key, actual_mod, is_symbol_codepoint)
        && (sym_mod & !LOCK_MASK) == exp_mod
        && sym_key == normalize_kitty_functional_codepoint(expected_key)
    {
        return true;
    }

    if actual_mod != exp_mod {
        return false;
    }

    // Non-Latin baseLayoutKey fallback ONLY when primary codepoint is NOT Latin/digit/known symbol.
    if let (Some(base), KittyKey::Codepoint(exp_cp)) = (parsed.base_layout_key, expected_key)
        && base == exp_cp
    {
        let is_authoritative = matches!(
            norm_key,
            KittyKey::Codepoint(cp)
                if (97..=122).contains(&cp) || (48..=57).contains(&cp) || is_symbol_codepoint(cp)
        );
        if !is_authoritative {
            return true;
        }
    }

    false
}

fn matches_modify_other_keys(data: &str, expected_cp: u32, expected_mod: u32) -> bool {
    parse_modify_other_keys(data)
        .is_some_and(|p| p.codepoint == expected_cp && p.modifier == expected_mod)
}

fn matches_printable_modify_other_keys(data: &str, expected_cp: u32, expected_mod: u32) -> bool {
    let Some(p) = parse_modify_other_keys(data) else {
        return false;
    };
    let physical = p.modifier == expected_mod
        && normalize_shifted_letter_identity(KittyKey::Codepoint(p.codepoint), p.modifier)
            == normalize_shifted_letter_identity(KittyKey::Codepoint(expected_cp), expected_mod);
    if physical {
        return true;
    }
    get_logical_shifted_symbol(Some(p.codepoint), p.modifier, is_shifted_symbol_codepoint)
        .is_some_and(|(k, m)| m == expected_mod && k == KittyKey::Codepoint(expected_cp))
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
    LEGACY_KEYS.iter().find_map(|&(seq, _, _, id)| (seq == data).then_some(id))
}

fn nav_or_fn_key(key: &str) -> Option<(KittyKey, &'static str)> {
    if key.eq_ignore_ascii_case("insert") {
        Some((KittyKey::Insert, "insert"))
    } else if key.eq_ignore_ascii_case("delete") {
        Some((KittyKey::Delete, "delete"))
    } else if key.eq_ignore_ascii_case("home") {
        Some((KittyKey::Home, "home"))
    } else if key.eq_ignore_ascii_case("end") {
        Some((KittyKey::End, "end"))
    } else if key.eq_ignore_ascii_case("pageup") {
        Some((KittyKey::PageUp, "pageup"))
    } else if key.eq_ignore_ascii_case("pagedown") {
        Some((KittyKey::PageDown, "pagedown"))
    } else if key.eq_ignore_ascii_case("up") {
        Some((KittyKey::Up, "up"))
    } else if key.eq_ignore_ascii_case("down") {
        Some((KittyKey::Down, "down"))
    } else if key.eq_ignore_ascii_case("left") {
        Some((KittyKey::Left, "left"))
    } else if key.eq_ignore_ascii_case("right") {
        Some((KittyKey::Right, "right"))
    } else if let Some(rest) = key
        .as_bytes()
        .strip_prefix(b"f")
        .or_else(|| key.as_bytes().strip_prefix(b"F"))
    {
        match rest {
            b"1" => Some((KittyKey::F(1), "f1")),
            b"2" => Some((KittyKey::F(2), "f2")),
            b"3" => Some((KittyKey::F(3), "f3")),
            b"4" => Some((KittyKey::F(4), "f4")),
            b"5" => Some((KittyKey::F(5), "f5")),
            b"6" => Some((KittyKey::F(6), "f6")),
            b"7" => Some((KittyKey::F(7), "f7")),
            b"8" => Some((KittyKey::F(8), "f8")),
            b"9" => Some((KittyKey::F(9), "f9")),
            b"10" => Some((KittyKey::F(10), "f10")),
            b"11" => Some((KittyKey::F(11), "f11")),
            b"12" => Some((KittyKey::F(12), "f12")),
            _ => None,
        }
    } else {
        None
    }
}

struct ParsedKeyId<'a> {
    key: &'a str,
    modifier: u32,
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &[u8]) -> Option<&'a str> {
    let bytes = s.as_bytes();
    if bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn parse_key_id(key_id: &str) -> Option<ParsedKeyId<'_>> {
    let mut rest = key_id;
    let mut modifier = 0u32;
    loop {
        let next = if let Some(tail) = strip_prefix_ignore_ascii_case(rest, b"shift+") {
            Some((tail, MOD_SHIFT))
        } else if let Some(tail) = strip_prefix_ignore_ascii_case(rest, b"alt+") {
            Some((tail, MOD_ALT))
        } else if let Some(tail) = strip_prefix_ignore_ascii_case(rest, b"ctrl+") {
            Some((tail, MOD_CTRL))
        } else {
            strip_prefix_ignore_ascii_case(rest, b"super+").map(|tail| (tail, MOD_SUPER))
        };

        let Some((tail, bit)) = next else {
            break;
        };
        if (modifier & bit) != 0 {
            return None;
        }
        modifier |= bit;
        rest = tail;
    }
    if rest.is_empty() || (rest.contains('+') && rest != "+") {
        return None;
    }
    Some(ParsedKeyId { key: rest, modifier })
}

/// Match raw terminal input against a key identifier (e.g. `"ctrl+c"`, `"shift+enter"`, `"ctrl++"`).
pub fn matches_key(data: &str, key_id: &str, ctx: KeyContext) -> bool {
    let Some(ParsedKeyId { key, modifier }) = parse_key_id(key_id) else {
        return false;
    };

    if key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc") {
        return modifier == 0
            && (data == "\x1b"
                || matches_kitty(data, KittyKey::Codepoint(CP_ESCAPE), 0)
                || matches_modify_other_keys(data, CP_ESCAPE, 0));
    }
    if key.eq_ignore_ascii_case("space") {
        if (!ctx.kitty_active
            && ((modifier == MOD_CTRL && data == "\x00") || (modifier == MOD_ALT && data == "\x1b ")))
            || (modifier == 0 && data == " ")
        {
            return true;
        }
        return matches_kitty(data, KittyKey::Codepoint(CP_SPACE), modifier)
            || matches_modify_other_keys(data, CP_SPACE, modifier);
    }
    if key.eq_ignore_ascii_case("tab") {
        if (modifier == MOD_SHIFT && matches!(data, "\x1b[Z" | "\x1b[1;2Z")) || (modifier == 0 && data == "\t") {
            return true;
        }
        return matches_kitty(data, KittyKey::Codepoint(CP_TAB), modifier)
            || (modifier != 0 && matches_modify_other_keys(data, CP_TAB, modifier));
    }
    if key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("return") {
        if (modifier == MOD_SHIFT && ctx.kitty_active && matches!(data, "\x1b\r" | "\n"))
            || (modifier == MOD_ALT && !ctx.kitty_active && data == "\x1b\r")
            || (modifier == 0
                && (data == "\r" || (!ctx.kitty_active && data == "\n") || data == "\x1bOM"))
        {
            return true;
        }
        return matches_kitty(data, KittyKey::Codepoint(CP_ENTER), modifier)
            || matches_kitty(data, KittyKey::Codepoint(CP_KP_ENTER), modifier)
            || (modifier != 0 && matches_modify_other_keys(data, CP_ENTER, modifier));
    }
    if key.eq_ignore_ascii_case("backspace") {
        if (modifier == MOD_ALT && matches!(data, "\x1b\x7f" | "\x1b\x08"))
            || (matches!(modifier, 0 | MOD_CTRL) && matches_raw_backspace(data, modifier, ctx))
        {
            return true;
        }
        return matches_kitty(data, KittyKey::Codepoint(CP_BACKSPACE), modifier)
            || matches_modify_other_keys(data, CP_BACKSPACE, modifier);
    }
    if key.eq_ignore_ascii_case("clear") {
        return matches_legacy_key(data, "clear", modifier);
    }
    if let Some((kitty_key, canonical)) = nav_or_fn_key(key) {
        let extra_alt = !ctx.kitty_active
            && modifier == MOD_ALT
            && ((canonical == "left" && data == "\x1bB") || (canonical == "right" && data == "\x1bF"));
        return extra_alt
            || matches_legacy_key(data, canonical, modifier)
            || matches_kitty(data, kitty_key, modifier);
    }

    let mut chars = key.chars();
    let (Some(raw_ch), None) = (chars.next(), chars.next()) else {
        return false;
    };
    let ch = raw_ch.to_ascii_lowercase();
    let is_letter = ch.is_ascii_lowercase();
    let is_digit = ch.is_ascii_digit();
    let is_sym = is_symbol_char(ch);
    if !(is_letter || is_digit || is_sym) {
        return false;
    }
    let cp = ch as u32;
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
    if modifier == 0 && data.len() == 1 && data.as_bytes()[0] == ch as u8 {
        return true;
    }
    matches_kitty(data, KittyKey::Codepoint(cp), modifier)
        || matches_printable_modify_other_keys(data, cp, modifier)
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

fn format_parsed_key(key: KittyKey, modifier: u32, base_layout_key: Option<u32>) -> Option<String> {
    let norm = normalize_kitty_functional_codepoint(key);
    let identity = normalize_shifted_letter_identity(norm, modifier);

    let effective = match identity {
        KittyKey::Codepoint(cp)
            if (97..=122).contains(&cp) || (48..=57).contains(&cp) || is_symbol_codepoint(cp) =>
        {
            identity
        }
        KittyKey::Codepoint(_) => base_layout_key.map_or(identity, KittyKey::Codepoint),
        other => other,
    };

    let owned_name: String;
    let key_name: &str = match effective {
        KittyKey::Codepoint(CP_ESCAPE) => "escape",
        KittyKey::Codepoint(CP_TAB) => "tab",
        KittyKey::Codepoint(CP_ENTER | CP_KP_ENTER) => "enter",
        KittyKey::Codepoint(CP_SPACE) => "space",
        KittyKey::Codepoint(CP_BACKSPACE) => "backspace",
        KittyKey::Delete => "delete",
        KittyKey::Insert => "insert",
        KittyKey::Home => "home",
        KittyKey::End => "end",
        KittyKey::PageUp => "pageUp",
        KittyKey::PageDown => "pageDown",
        KittyKey::Up => "up",
        KittyKey::Down => "down",
        KittyKey::Left => "left",
        KittyKey::Right => "right",
        KittyKey::F(n) if (1..=12).contains(&n) => {
            owned_name = format!("f{n}");
            &owned_name
        }
        KittyKey::Codepoint(c) if (48..=57).contains(&c) || (97..=122).contains(&c) || is_symbol_codepoint(c) => {
            let ch = char::from_u32(c)?;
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
        let (key, modifier) = logical.unwrap_or((kitty.key, kitty.modifier));
        return format_parsed_key(key, modifier, kitty.base_layout_key);
    }
    if let Some(mok) = parse_modify_other_keys(data) {
        let logical =
            get_logical_shifted_symbol(Some(mok.codepoint), mok.modifier, is_shifted_symbol_codepoint);
        let (key, modifier) = logical.unwrap_or((KittyKey::Codepoint(mok.codepoint), mok.modifier));
        return format_parsed_key(key, modifier, None);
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
        "\x1b[Z" | "\x1b[1;2Z" => return Some("shift+tab".to_string()),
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
    let mut effective = parsed.key;
    if (parsed.modifier & MOD_SHIFT) != 0
        && let Some(shifted) = parsed.shifted_key
    {
        effective = KittyKey::Codepoint(shifted);
    }
    let KittyKey::Codepoint(cp) = normalize_kitty_functional_codepoint(effective) else {
        return None;
    };
    if is_control_codepoint(cp) || (KITTY_FUNCTIONAL_PUA_START..=KITTY_FUNCTIONAL_PUA_END).contains(&cp) {
        return None;
    }
    decode_shifted_char(cp, (parsed.modifier & MOD_SHIFT) != 0 && parsed.shifted_key.is_none())
}

fn decode_shifted_char(cp: u32, apply_shift_upper: bool) -> Option<char> {
    let mut ch = char::from_u32(cp)?;
    if apply_shift_upper && ch.is_ascii_lowercase() {
        ch = ch.to_ascii_uppercase();
    }
    Some(ch)
}

/// Decode a plain or Shift-modified `modifyOtherKeys` sequence into a printable Unicode character.
pub fn decode_modify_other_keys_printable(data: &str) -> Option<char> {
    let parsed = parse_modify_other_keys(data)?;
    let modifier = parsed.modifier & !LOCK_MASK;
    if (modifier & !MOD_SHIFT) != 0 || is_control_codepoint(parsed.codepoint) {
        return None;
    }
    decode_shifted_char(parsed.codepoint, (modifier & MOD_SHIFT) != 0)
}

pub fn decode_printable_key(data: &str) -> Option<char> {
    decode_kitty_printable(data).or_else(|| decode_modify_other_keys_printable(data))
}

#[cfg(test)]
mod round13_tests {
    use super::*;

    #[test]
    fn parse_kitty_sequence_rejects_non_ascii_csi_tail_without_panicking() {
        assert!(parse_kitty_sequence("\x1b[中").is_none());
        assert!(parse_kitty_sequence("\x1b[1;5é").is_none());
        assert!(!matches_key("\x1b[中", "ctrl+c", KeyContext::default()));
        assert!(parse_key("\x1b[中", KeyContext::default()).is_none());
    }
}
