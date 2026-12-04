//! Unicode grapheme width calculation, text wrapping/slicing/truncation,
//! configurable U+FE0E text-presentation normalization, and strict escape
//! sanitization for untrusted text.

use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

/// Fixed terminal display width of a tab character (matches `pi-tui/src/utils.ts`).
pub const TAB_WIDTH: usize = 3;

/// Space expansion for a single tab character.
pub const TAB_SPACES: &str = "   ";

/// Variation Selector-15 (text presentation).
pub const VS15: char = '\u{FE0E}';

/// Variation Selector-16 (emoji presentation).
pub const VS16: char = '\u{FE0F}';

/// Default glyphs normalized with VS15 so monospace fonts draw them at 1 cell
/// instead of color-emoji fonts overlapping adjacent cells.
pub const DEFAULT_TEXT_PRESENTATION_GLYPHS: &[char] = &[
    '\u{2714}', // ✔
    '\u{2716}', // ✖
    '\u{2713}', // ✓
    '\u{2717}', // ✗
    '\u{26A0}', // ⚠
];

/// Sanitization mode for untrusted strings coming from models, tools, logs, or filenames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SanitizeMode {
    /// Preserves `\n` (normalizing `\r\n` to `\n`, stripping lone `\r`) and `\t`.
    /// Strips all escape sequences and other C0/C1/DEL control characters.
    Multiline,
    /// Strips all escape sequences and replaces runs of C0/C1/DEL controls
    /// (including newlines and tabs) with a single ASCII space.
    SingleLine,
}

/// Configurable display-only VS15 (`U+FE0E`) text-presentation presenter.
///
/// Mirrors `src/appearance/chrome/glyph-presentation.ts`: appends `U+FE0E` after
/// listed single-codepoint marks only when no explicit `U+FE0E`/`U+FE0F` selector
/// is already present. Intended for terminal output emission so logical text and
/// copy provenance remain byte-exact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlyphPresenter {
    enabled: bool,
    glyphs: Vec<char>,
}

impl Default for GlyphPresenter {
    fn default() -> Self {
        Self::new(true, &[])
    }
}

impl GlyphPresenter {
    /// Create a presenter with default glyphs plus any extra non-ASCII single codepoints.
    pub fn new(enabled: bool, extra_glyphs: &[char]) -> Self {
        let mut glyphs = Vec::with_capacity(DEFAULT_TEXT_PRESENTATION_GLYPHS.len() + extra_glyphs.len());
        for &ch in DEFAULT_TEXT_PRESENTATION_GLYPHS.iter().chain(extra_glyphs.iter()) {
            if !ch.is_ascii() && !glyphs.contains(&ch) {
                glyphs.push(ch);
            }
        }
        Self { enabled, glyphs }
    }

    /// Create a disabled presenter that passes all text through untouched.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            glyphs: Vec::new(),
        }
    }

    /// Whether VS15 normalization is enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Active target glyphs in order.
    pub fn glyphs(&self) -> &[char] {
        &self.glyphs
    }

    /// Normalize a single grapheme cluster for terminal display.
    pub fn present_grapheme<'a>(&self, cluster: &'a str) -> Cow<'a, str> {
        if !self.enabled || cluster.is_ascii() || self.glyphs.is_empty() {
            return Cow::Borrowed(cluster);
        }
        let mut chars = cluster.chars();
        let Some(first) = chars.next() else {
            return Cow::Borrowed(cluster);
        };
        if !self.glyphs.contains(&first) {
            return Cow::Borrowed(cluster);
        }
        // Respect any explicit VS15 or VS16 selector already attached.
        if let Some(second) = chars.next()
            && (second == VS15 || second == VS16)
        {
            return Cow::Borrowed(cluster);
        }
        let mut out = String::with_capacity(cluster.len() + VS15.len_utf8());
        out.push(first);
        out.push(VS15);
        out.push_str(&cluster[first.len_utf8()..]);
        Cow::Owned(out)
    }

    /// Normalize all listed glyphs in a plain text string (no ANSI escapes).
    pub fn present_text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !self.enabled || text.is_ascii() || self.glyphs.is_empty() {
            return Cow::Borrowed(text);
        }
        if !text.chars().any(|c| self.glyphs.contains(&c)) {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len() + 8);
        let mut iter = text.chars().peekable();
        while let Some(ch) = iter.next() {
            out.push(ch);
            if self.glyphs.contains(&ch) {
                let next_is_selector = iter.peek().is_some_and(|&n| n == VS15 || n == VS16);
                if !next_is_selector {
                    out.push(VS15);
                }
            }
        }
        Cow::Owned(out)
    }
}

/// Normalize text for terminal cell output without mutating logical content:
/// decomposes Thai `U+0E33` and Lao `U+0EB3` AM vowels to avoid differential
/// repaint glitches and expands `\t` to 3 spaces.
pub fn normalize_terminal_output(text: &str) -> Cow<'_, str> {
    if !text.contains(['\t', '\u{0E33}', '\u{0EB3}']) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '\t' => out.push_str(TAB_SPACES),
            '\u{0E33}' => out.push_str("\u{0E4D}\u{0E32}"),
            '\u{0EB3}' => out.push_str("\u{0ECD}\u{0EB2}"),
            _ => out.push(ch),
        }
    }
    Cow::Owned(out)
}

/// Strip untrusted terminal escape sequences (CSI, OSC, DCS, APC, PM, SOS,
/// 2-byte ESC, 8-bit C1 introducers) and sanitize C0/C1/DEL control characters.
///
/// Untrusted strings from model output, shell output, filenames, logs, or
/// plugins MUST pass through this boundary before layout/rendering so they
/// can never inject terminal commands.
pub fn sanitize_untrusted(input: &str, mode: SanitizeMode) -> Cow<'_, str> {
    if is_clean_for_mode(input, mode) {
        return Cow::Borrowed(input);
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut pending_space = false;

    while i < bytes.len() {
        let b = bytes[i];

        // 7-bit ESC sequence: strip entirely.
        if b == 0x1B {
            i = skip_esc_sequence(bytes, i);
            continue;
        }

        // Fast ASCII path.
        if b < 0x80 {
            if (0x20..=0x7E).contains(&b) {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(b as char);
                i += 1;
                continue;
            }
            match mode {
                SanitizeMode::Multiline => {
                    if b == b'\n' || b == b'\t' {
                        out.push(b as char);
                    } else if b == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        // Drop \r from \r\n; the following \n will be emitted.
                    }
                    // Strip lone \r (prevents overwrite spoofing), NUL, BEL, BS, DEL, other C0.
                }
                SanitizeMode::SingleLine => {
                    pending_space = true;
                }
            }
            i += 1;
            continue;
        }

        // Decode UTF-8 char.
        let ch = input[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        let cp = ch as u32;

        // 8-bit C1 control characters (U+0080..=U+009F).
        if (0x80..=0x9F).contains(&cp) {
            i = skip_c1_sequence(input, i, cp);
            if mode == SanitizeMode::SingleLine && !is_c1_introducer(cp) {
                pending_space = true;
            }
            continue;
        }

        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
        i += ch_len;
    }

    if pending_space && mode == SanitizeMode::SingleLine {
        out.push(' ');
    }

    Cow::Owned(out)
}

/// Sanitize a URL before emitting it in an OSC 8 hyperlink sequence.
/// Strips all escape sequences and every C0/C1/DEL control character.
pub fn sanitize_osc8_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    let bytes = url.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B {
            i = skip_esc_sequence(bytes, i);
            continue;
        }
        if b < 0x80 {
            if (0x20..=0x7E).contains(&b) {
                out.push(b as char);
            }
            i += 1;
            continue;
        }
        let ch = url[i..].chars().next().unwrap();
        let cp = ch as u32;
        if (0x80..=0x9F).contains(&cp) {
            i = skip_c1_sequence(url, i, cp);
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_clean_for_mode(s: &str, mode: SanitizeMode) -> bool {
    for ch in s.chars() {
        let cp = ch as u32;
        if cp < 0x20 {
            match mode {
                SanitizeMode::Multiline if cp == 0x09 || cp == 0x0A => {}
                _ => return false,
            }
        } else if cp == 0x7F || (0x80..=0x9F).contains(&cp) {
            return false;
        }
    }
    true
}

fn is_c1_introducer(cp: u32) -> bool {
    matches!(cp, 0x90 | 0x98 | 0x9B | 0x9D | 0x9E | 0x9F)
}

/// Advance past an ESC-initiated control sequence starting at `start` (`bytes[start] == 0x1B`).
fn skip_esc_sequence(bytes: &[u8], start: usize) -> usize {
    let next_idx = start + 1;
    if next_idx >= bytes.len() {
        return bytes.len();
    }
    match bytes[next_idx] {
        // CSI: ESC [ params(0x30..=0x3F) intermediates(0x20..=0x2F) final(0x40..=0x7E)
        b'[' => skip_csi_body(bytes, next_idx + 1),
        // String sequences: OSC (]), DCS (P), SOS (X), PM (^), APC (_)
        b']' | b'P' | b'X' | b'^' | b'_' => skip_string_sequence(bytes, next_idx + 1),
        // nF escape sequences: ESC + intermediate(0x20..=0x2F)+ + final(0x30..=0x7E)
        0x20..=0x2F => {
            let mut j = next_idx + 1;
            while j < bytes.len() && (0x20..=0x2F).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x30..=0x7E).contains(&bytes[j]) {
                j + 1
            } else {
                j
            }
        }
        // Standard 2-byte escape sequence (e.g. ESC c, ESC 7, ESC =, ESC O, ESC N)
        0x30..=0x7E => next_idx + 1,
        // Invalid byte after ESC: consume only ESC so the next byte is handled normally.
        _ => next_idx,
    }
}

/// Advance past a C1 control char or 8-bit CSI/OSC/DCS/SOS/PM/APC sequence.
fn skip_c1_sequence(input: &str, start: usize, cp: u32) -> usize {
    let ch_len = char::from_u32(cp).map_or(1, char::len_utf8);
    let body_start = start + ch_len;
    let bytes = input.as_bytes();
    match cp {
        0x9B => skip_csi_body(bytes, body_start),
        0x90 | 0x98 | 0x9D | 0x9E | 0x9F => skip_string_sequence(bytes, body_start),
        _ => body_start,
    }
}

fn skip_csi_body(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() {
        let b = bytes[j];
        if (0x40..=0x7E).contains(&b) {
            return j + 1;
        }
        // Abort early on unexpected C0 control (e.g. CAN 0x18 / SUB 0x1A) or new ESC.
        if b == 0x18 || b == 0x1A {
            return j + 1;
        }
        if b == 0x1B {
            return j;
        }
        j += 1;
    }
    bytes.len()
}

fn skip_string_sequence(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() {
        let b = bytes[j];
        if b == 0x07 || b == 0x18 || b == 0x1A {
            return j + 1;
        }
        if b == 0x1B {
            if j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                return j + 2;
            }
            return j;
        }
        // 8-bit ST (U+009C) is UTF-8 bytes [0xC2, 0x9C].
        if b == 0xC2 && j + 1 < bytes.len() && bytes[j + 1] == 0x9C {
            return j + 2;
        }
        j += 1;
    }
    bytes.len()
}

/// Calculate the terminal cell width of a single Unicode grapheme cluster,
/// aligned with `pi-tui/src/utils.ts`.
pub fn grapheme_width(cluster: &str) -> usize {
    if cluster.is_empty() {
        return 0;
    }
    if cluster.len() == 1 {
        let b = cluster.as_bytes()[0];
        return match b {
            0x20..=0x7E => 1,
            0x09 => TAB_WIDTH,
            _ => 0,
        };
    }

    // Fast path for single-char non-ASCII grapheme.
    let mut chars = cluster.chars();
    let first = chars.next().unwrap();
    if chars.next().is_none() {
        return single_char_width(first);
    }

    cluster_width_multi(cluster)
}

fn single_char_width(ch: char) -> usize {
    let cp = ch as u32;
    if is_regional_indicator(cp) {
        // Conservative width 2 for isolated Regional Indicators during streaming.
        return 2;
    }
    if is_terminal_spacing_mark(ch) {
        return 1;
    }
    if ch == '\u{0E33}' || ch == '\u{0EB3}' {
        // Standalone Thai/Lao AM vowel decomposes to nikhahit (0) + AA (1).
        return 1;
    }
    if is_default_ignorable_or_control(ch) {
        return 0;
    }
    ch.width().unwrap_or(0)
}

fn cluster_width_multi(cluster: &str) -> usize {
    // Check if the entire cluster consists of terminal spacing marks.
    if cluster.chars().all(is_terminal_spacing_mark) {
        return cluster.chars().count();
    }

    // Explicit VS15 text presentation overrides emoji width to narrow (1)
    // unless the base character itself is East Asian Wide/Fullwidth.
    let has_vs15 = cluster.contains(VS15);
    let has_vs16 = cluster.contains(VS16);

    // Strip leading non-printing characters to inspect base codepoint.
    let mut visible_chars = cluster.chars().skip_while(|&c| is_non_printing(c));
    let Some(base) = visible_chars.next() else {
        return 0;
    };
    let base_cp = base as u32;

    // Regional indicators (paired flag or isolated): conservative width 2.
    if is_regional_indicator(base_cp) {
        return 2;
    }

    // Keycap sequences: [0-9#*] + optional VS16 + U+20E3 (combining enclosing keycap).
    if cluster.contains('\u{20E3}') && matches!(base, '0'..='9' | '#' | '*') {
        return 2;
    }

    // ZWJ sequences or skin-tone modified emoji are width 2 unless forced narrow with VS15.
    if !has_vs15 && (cluster.contains('\u{200D}') || cluster.chars().any(is_emoji_modifier)) {
        return 2;
    }

    // VS16 widens emoji-capable symbols (e.g. ✔\u{FE0F}, ⚠\u{FE0F}, ❤\u{FE0F}) to 2.
    if has_vs16 && is_vs16_emoji_base(base_cp) {
        return 2;
    }

    // VS15 forces narrow text presentation for emoji-capable symbols.
    if has_vs15 && is_vs16_emoji_base(base_cp) {
        return 1;
    }

    // Base codepoint width (using unicode-width East Asian Width).
    let mut width = if base == '\u{0E33}' || base == '\u{0EB3}' {
        1
    } else {
        base.width().unwrap_or(0)
    };

    // Account for trailing codepoints in the same grapheme cluster that terminals
    // allocate cells for: spacing marks, halfwidth/fullwidth forms (U+FF9E/U+FF9F
    // dakuten/handakuten), Thai U+0E33 / Lao U+0EB3, and Indic consonants after marks.
    let mut follows_mark = false;
    for ch in visible_chars {
        let c = ch as u32;
        if is_terminal_spacing_mark(ch) {
            width += 1;
            follows_mark = false;
        } else if ch == '\u{0E33}' || ch == '\u{0EB3}' {
            // Thai/Lao AM vowel attaches to base consonant in UAX #29,
            // but decomposes to combining nikhahit + spacing AA (+1 cell).
            width += 1;
            follows_mark = false;
        } else if (0xFF00..=0xFFEF).contains(&c) {
            // Halfwidth & fullwidth forms (including U+FF9E/U+FF9F dakuten/handakuten).
            width += ch.width().unwrap_or(1).max(1);
            follows_mark = false;
        } else if is_combining_mark(ch) {
            follows_mark = true;
        } else if !is_non_printing(ch) {
            if follows_mark {
                width += ch.width().unwrap_or(0);
            }
            follows_mark = false;
        }
    }

    width
}

/// Compute the visible terminal column width of a plain (non-ANSI) string.
/// Tabs expand to `TAB_WIDTH` (3) columns.
pub fn display_width(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    if text.is_ascii() {
        let mut width = 0;
        for &b in text.as_bytes() {
            match b {
                0x20..=0x7E => width += 1,
                0x09 => width += TAB_WIDTH,
                _ => {}
            }
        }
        return width;
    }
    let mut width = 0;
    for g in text.graphemes(true) {
        width += grapheme_width(g);
    }
    width
}

/// Whether a grapheme cluster starts with a CJK breakable character
/// (Han, Hiragana, Katakana, Hangul, Bopomofo) matching `pi-tui/src/utils.ts`.
pub fn is_cjk_breakable(cluster: &str) -> bool {
    let Some(ch) = cluster.chars().next() else {
        return false;
    };
    let cp = ch as u32;
    matches!(
        cp,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3100..=0x312F // Bopomofo
            | 0x31A0..=0x31BF // Bopomofo Extended
            | 0x31F0..=0x31FF // Katakana Phonetic Extensions
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0x1100..=0x11FF // Hangul Jamo
            | 0x3130..=0x318F // Hangul Compatibility Jamo
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0x20000..=0x2FFFF // CJK Ideographs Extensions B-F
            | 0x30000..=0x323AF // CJK Ideographs Extensions G-I
    )
}

/// Truncate plain text to fit within `max_width` columns, appending `ellipsis`
/// when truncation occurs.
pub fn truncate_to_width(text: &str, max_width: usize, ellipsis: &str) -> String {
    if max_width == 0 || text.is_empty() {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_string();
    }

    let ellipsis_width = display_width(ellipsis);
    if ellipsis_width >= max_width {
        return take_prefix_by_width(ellipsis, max_width).0;
    }

    let target = max_width - ellipsis_width;
    let (mut prefix, _) = take_prefix_by_width(text, target);
    prefix.push_str(ellipsis);
    prefix
}

/// Take the longest grapheme prefix whose display width is `<= max_width`.
pub fn take_prefix_by_width(text: &str, max_width: usize) -> (String, usize) {
    if max_width == 0 || text.is_empty() {
        return (String::new(), 0);
    }
    let mut out = String::new();
    let mut width = 0;
    for g in text.graphemes(true) {
        let w = grapheme_width(g);
        if width + w > max_width {
            break;
        }
        out.push_str(g);
        width += w;
    }
    (out, width)
}

/// Slice plain text by terminal column range `[start_col, start_col + length)`.
///
/// When `strict` is `true`, wide characters that partially straddle `start_col`
/// or `start_col + length` are excluded so the slice never exceeds `length`
/// columns or splits a double-width character.
pub fn slice_by_column(text: &str, start_col: usize, length: usize, strict: bool) -> (String, usize) {
    if length == 0 || text.is_empty() {
        return (String::new(), 0);
    }
    let end_col = start_col.saturating_add(length);
    let mut out = String::new();
    let mut out_width = 0;
    let mut cur_col = 0;

    for g in text.graphemes(true) {
        let w = grapheme_width(g);
        let g_end = cur_col + w;
        if w == 0 {
            if cur_col >= start_col && cur_col < end_col {
                out.push_str(g);
            }
            continue;
        }
        let overlaps = cur_col < end_col && g_end > start_col;
        let fits = if strict {
            cur_col >= start_col && g_end <= end_col
        } else {
            overlaps
        };
        if overlaps && fits {
            out.push_str(g);
            out_width += w;
        }
        cur_col = g_end;
        if cur_col >= end_col {
            break;
        }
    }

    (out, out_width)
}

fn is_regional_indicator(cp: u32) -> bool {
    (0x1F1E6..=0x1F1FF).contains(&cp)
}

fn is_emoji_modifier(ch: char) -> bool {
    (0x1F3FB..=0x1F3FF).contains(&(ch as u32))
}

fn is_vs16_emoji_base(cp: u32) -> bool {
    matches!(
        cp,
        0x00A9
            | 0x00AE
            | 0x203C
            | 0x2049
            | 0x2122
            | 0x2139
            | 0x2194..=0x21AA
            | 0x2300..=0x23FF
            | 0x24C2
            | 0x25AA..=0x25FE
            | 0x2600..=0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0x1F000..=0x1FBFF
    )
}

fn is_default_ignorable_or_control(ch: char) -> bool {
    let cp = ch as u32;
    ch.is_control()
        || matches!(
            cp,
            0x00AD
                | 0x034F
                | 0x061C
                | 0x115F..=0x1160
                | 0x17B4..=0x17B5
                | 0x180B..=0x180F
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x206F
                | 0x3164
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFA0
                | 0xE0100..=0xE01EF
        )
}

fn is_combining_mark(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x0EB1
            | 0x0EB4..=0x0EBC
            | 0x0EC8..=0x0ECE
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

fn is_non_printing(ch: char) -> bool {
    is_default_ignorable_or_control(ch) || is_combining_mark(ch)
}

/// Legacy wcwidth spacing-mark exceptions matching `pi-tui/src/utils.ts:46-47`.
fn is_terminal_spacing_mark(ch: char) -> bool {
    let cp = ch as u32;
    if matches!(cp, 0x1734 | 0x302E | 0x302F) {
        return false;
    }
    matches!(
        cp,
        0x065F
            | 0x0903
            | 0x093B
            | 0x093E..=0x0940
            | 0x0949..=0x094C
            | 0x094E..=0x094F
            | 0x0F7F
            | 0x102B..=0x102C
            | 0x1031
            | 0x1033..=0x1035
            | 0x1038
            | 0x103A..=0x103E
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_ascii_cjk_emoji_and_special_clusters() {
        assert_eq!(display_width("hello"), 5);
        assert_eq!(display_width("a\tb"), 5); // 1 + 3 + 1
        assert_eq!(display_width("漢字"), 4);
        assert_eq!(display_width("hello漢字"), 9);

        // Combining mark attached to ASCII base stays 1 cell.
        assert_eq!(display_width("e\u{0301}"), 1);

        // Halfwidth Katakana + dakuten / handakuten occupies 2 cells.
        assert_eq!(display_width("\u{FF76}\u{FF9E}"), 2); // ｶﾞ
        assert_eq!(display_width("\u{FF8A}\u{FF9F}"), 2); // ﾊﾟ

        // Isolated and paired Regional Indicators conservatively occupy 2 cells.
        assert_eq!(display_width("\u{1F1FA}"), 2);
        assert_eq!(display_width("\u{1F1FA}\u{1F1F8}"), 2); // 🇺🇸

        // Thai U+0E33 and Lao U+0EB3 decomposition & width parity.
        assert_eq!(display_width("ก\u{0E33}"), 2);
        assert_eq!(display_width("ກ\u{0EB3}"), 2);
        assert_eq!(normalize_terminal_output("ก\u{0E33}"), "ก\u{0E4D}\u{0E32}");
        assert_eq!(normalize_terminal_output("ກ\u{0EB3}"), "ກ\u{0ECD}\u{0EB2}");
        assert_eq!(display_width(&normalize_terminal_output("ก\u{0E33}")), 2);
        assert_eq!(normalize_terminal_output("a\tb"), "a   b");

        // ZWJ emoji & VS15/VS16 presentation.
        assert_eq!(display_width("👨\u{200D}👩\u{200D}👧\u{200D}👦"), 2);
        assert_eq!(display_width("✔"), 1);
        assert_eq!(display_width("✔\u{FE0E}"), 1);
        assert_eq!(display_width("✔\u{FE0F}"), 2);
        assert_eq!(display_width("⚠\u{FE0E}"), 1);
        assert_eq!(display_width("⚠\u{FE0F}"), 2);
    }

    #[test]
    fn glyph_presenter_vs15_and_respects_explicit_vs16() {
        let presenter = GlyphPresenter::default();
        assert_eq!(presenter.present_text("✔ ok ✖ fail ⚠ warn"), "✔\u{FE0E} ok ✖\u{FE0E} fail ⚠\u{FE0E} warn");
        // Explicit VS16 or VS15 is preserved untouched.
        assert_eq!(presenter.present_text("✔\u{FE0F} ⚠\u{FE0E}"), "✔\u{FE0F} ⚠\u{FE0E}");
        assert_eq!(presenter.present_grapheme("✔"), "✔\u{FE0E}");
        assert_eq!(presenter.present_grapheme("✔\u{FE0F}"), "✔\u{FE0F}");

        let custom = GlyphPresenter::new(true, &['★']);
        assert_eq!(custom.present_text("★"), "★\u{FE0E}");

        let disabled = GlyphPresenter::disabled();
        assert_eq!(disabled.present_text("✔ ✖ ⚠"), "✔ ✖ ⚠");
    }

    #[test]
    fn sanitize_strips_csi_osc_dcs_apc_and_c0_c1_injections() {
        // CSI color + cursor hijack.
        assert_eq!(
            sanitize_untrusted("hi\x1b[31mred\x1b[2J\x1b[H!", SanitizeMode::Multiline),
            "hired!"
        );
        // OSC 52 clipboard injection (BEL and ST terminated).
        assert_eq!(
            sanitize_untrusted("a\x1b]52;c;cHduZWQ=\x07b\x1b]0;evil\x1b\\c", SanitizeMode::Multiline),
            "abc"
        );
        // Unclosed OSC / APC / DCS cannot leak payload.
        assert_eq!(
            sanitize_untrusted("safe\x1b_Ga=T,f=100;AAAA", SanitizeMode::Multiline),
            "safe"
        );
        assert_eq!(
            sanitize_untrusted("safe\x1bP+q544e", SanitizeMode::Multiline),
            "safe"
        );
        // 8-bit C1 CSI (U+009B) and OSC (U+009D) + 8-bit ST (U+009C).
        assert_eq!(
            sanitize_untrusted("x\u{009B}31my\u{009D}0;title\u{009C}z", SanitizeMode::Multiline),
            "xyz"
        );
        // Lone \r spoofing stripped; \r\n normalized to \n; \t preserved in multiline.
        assert_eq!(
            sanitize_untrusted("line1\r\nfoo\rbar\t\x07\x08\x7fok", SanitizeMode::Multiline),
            "line1\nfoobar\tok"
        );
        // SingleLine collapses controls/newlines into single spaces.
        assert_eq!(
            sanitize_untrusted("file\n\tname\x1b[31m.rs", SanitizeMode::SingleLine),
            "file name.rs"
        );
        // OSC 8 URL sanitization blocks breakout attempts.
        assert_eq!(
            sanitize_osc8_url("https://example.com/\x07\x1b]52;c;bad\x07path"),
            "https://example.com/path"
        );
    }

    #[test]
    fn truncate_and_strict_column_slice_preserve_wide_char_boundaries() {
        assert_eq!(truncate_to_width("hello world", 8, "..."), "hello...");
        assert_eq!(truncate_to_width("漢字テスト", 7, "..."), "漢字...");
        assert_eq!(truncate_to_width("漢字テスト", 6, "..."), "漢...");

        // Strict slicing excludes wide chars straddling either edge.
        let s = "a漢b字c"; // cols: a=0, 漢=1..3, b=3, 字=4..6, c=6
        assert_eq!(slice_by_column(s, 1, 3, true), ("漢b".to_string(), 3));
        assert_eq!(slice_by_column(s, 2, 3, true), ("b".to_string(), 1)); // excludes straddling 漢 and 字
        assert_eq!(slice_by_column(s, 0, 2, true), ("a".to_string(), 1)); // excludes straddling 漢 at end
        // Non-strict slicing includes wide chars overlapping start/end (e.g. continuation half col 2..3).
        assert_eq!(slice_by_column(s, 2, 1, false), ("漢".to_string(), 2));
        assert_eq!(slice_by_column(s, 1, 1, false), ("漢".to_string(), 2));
    }
}
