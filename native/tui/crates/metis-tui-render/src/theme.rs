//! Theme engine, color representation, perceptual ANSI-256 / ANSI-16 downgrade,
//! and Pi/Metis JSON theme loader with `vars` indirection and token fallbacks.

use crate::oklab::{Okhsl, Oklch, mix_rgb_oklch, okhsl_to_rgb, oklab_distance_sq, oklch_to_rgb, rgb_to_oklab};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

/// Terminal color capability level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorCapability {
    #[default]
    TrueColor,
    Ansi256,
    Ansi16,
    Mono,
}

/// Concrete terminal color value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    #[default]
    Default,
    Ansi16(u8),
    Indexed256(u8),
    Rgb(u8, u8, u8),
}

const BASIC_16_RGB: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (128, 0, 0),
    (0, 128, 0),
    (128, 128, 0),
    (0, 0, 128),
    (128, 0, 128),
    (0, 128, 128),
    (192, 192, 192),
    (128, 128, 128),
    (255, 0, 0),
    (0, 255, 0),
    (255, 255, 0),
    (0, 0, 255),
    (255, 0, 255),
    (0, 255, 255),
    (255, 255, 255),
];

const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

fn indexed256_to_rgb(idx: u8) -> (u8, u8, u8) {
    if idx < 16 {
        return BASIC_16_RGB[usize::from(idx)];
    }
    if idx < 232 {
        let c = usize::from(idx - 16);
        return (CUBE_LEVELS[c / 36], CUBE_LEVELS[(c % 36) / 6], CUBE_LEVELS[c % 6]);
    }
    let g = 8 + (idx - 232) * 10;
    (g, g, g)
}

fn ansi256_oklab_lut() -> &'static [[f64; 3]; 240] {
    static LUT: OnceLock<[[f64; 3]; 240]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [[0.0; 3]; 240];
        for (offset, slot) in table.iter_mut().enumerate() {
            let (r, g, b) = indexed256_to_rgb((offset + 16) as u8);
            *slot = rgb_to_oklab(r, g, b);
        }
        table
    })
}

fn ansi16_oklab_lut() -> &'static [[f64; 3]; 16] {
    static LUT: OnceLock<[[f64; 3]; 16]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [[0.0; 3]; 16];
        for (idx, slot) in table.iter_mut().enumerate() {
            let (r, g, b) = BASIC_16_RGB[idx];
            *slot = rgb_to_oklab(r, g, b);
        }
        table
    })
}

/// Perceptual RGB -> ANSI-256 index (16..=255, skipping user-remappable 0..16).
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    let target = rgb_to_oklab(r, g, b);
    let lut = ansi256_oklab_lut();
    let mut best_idx = 16u8;
    let mut best_dist = f64::MAX;
    for (offset, &entry) in lut.iter().enumerate() {
        let d = oklab_distance_sq(target, entry);
        if d < best_dist {
            best_dist = d;
            best_idx = (offset + 16) as u8;
        }
    }
    best_idx
}

/// Perceptual RGB -> ANSI-16 index (0..=15).
///
/// Separates achromatic colors (`chroma <= 0.04`) from chromatic colors so
/// saturated UI accents never collapse to ANSI gray while neutral grays stay
/// on the black/dark-gray/light-gray/white ramp.
pub fn rgb_to_ansi16(r: u8, g: u8, b: u8) -> u8 {
    let target = rgb_to_oklab(r, g, b);
    let chroma = target[1].hypot(target[2]);
    let lut = ansi16_oklab_lut();
    let candidates: &[u8] = if chroma <= 0.04 {
        &[0, 8, 7, 15]
    } else {
        &[1, 2, 3, 4, 5, 6, 9, 10, 11, 12, 13, 14]
    };
    let mut best_idx = candidates[0];
    let mut best_dist = f64::MAX;
    for &idx in candidates {
        let entry = lut[usize::from(idx)];
        let dl = target[0] - entry[0];
        let da = target[1] - entry[1];
        let db = target[2] - entry[2];
        // Weight chroma/hue stronger than lightness for chromatic ANSI-16 matching.
        let d = if chroma <= 0.04 {
            dl * dl
        } else {
            0.35 * dl * dl + da * da + db * db
        };
        if d < best_dist {
            best_dist = d;
            best_idx = idx;
        }
    }
    best_idx
}

impl Color {
    /// Convert concrete color to sRGB if non-default.
    pub fn to_rgb(self) -> Option<(u8, u8, u8)> {
        match self {
            Color::Default => None,
            Color::Ansi16(i) => Some(BASIC_16_RGB[usize::from(i.min(15))]),
            Color::Indexed256(i) => Some(indexed256_to_rgb(i)),
            Color::Rgb(r, g, b) => Some((r, g, b)),
        }
    }

    /// Downgrade color perceptually to fit `cap`.
    pub fn downgrade(self, cap: ColorCapability) -> Color {
        match (self, cap) {
            (Color::Default, _) | (_, ColorCapability::Mono) => Color::Default,
            (c, ColorCapability::TrueColor) => c,
            (Color::Rgb(r, g, b), ColorCapability::Ansi256) => Color::Indexed256(rgb_to_ansi256(r, g, b)),
            (c @ (Color::Ansi16(_) | Color::Indexed256(_)), ColorCapability::Ansi256) => c,
            (Color::Ansi16(i), ColorCapability::Ansi16) => Color::Ansi16(i.min(15)),
            (Color::Indexed256(i), ColorCapability::Ansi16) if i < 16 => Color::Ansi16(i),
            (Color::Indexed256(i), ColorCapability::Ansi16) => {
                let (r, g, b) = indexed256_to_rgb(i);
                Color::Ansi16(rgb_to_ansi16(r, g, b))
            }
            (Color::Rgb(r, g, b), ColorCapability::Ansi16) => Color::Ansi16(rgb_to_ansi16(r, g, b)),
        }
    }

    /// Mix two concrete colors in OKLCH space (`t` in `0.0..=1.0`).
    pub fn mix_oklch(self, other: Color, t: f64) -> Color {
        match (self.to_rgb(), other.to_rgb()) {
            (Some(a), Some(b)) => {
                let (r, g, bl) = mix_rgb_oklch(a, b, t);
                Color::Rgb(r, g, bl)
            }
            (Some(_), None) => self,
            (None, Some(_)) => other,
            (None, None) => Color::Default,
        }
    }

    /// Parse a Pi/Metis color literal (`""`, `#RGB`, `#RRGGBB`, `oklch(...)`, `okhsl(...)`).
    pub fn parse_str(raw: &str) -> Result<Color, ThemeError> {
        let s = raw.trim();
        if s.is_empty() {
            return Ok(Color::Default);
        }
        if let Some(hex) = s.strip_prefix('#') {
            return parse_hex(hex);
        }
        if let Some(inner) = strip_ci_func(s, "oklch") {
            return parse_oklch(inner);
        }
        if let Some(inner) = strip_ci_func(s, "okhsl") {
            return parse_okhsl(inner);
        }
        Err(ThemeError::InvalidColor(raw.to_string()))
    }
}

/// Compact bitflags for SGR text modifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const EMPTY: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const DIM: Self = Self(1 << 1);
    pub const ITALIC: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);
    pub const BLINK: Self = Self(1 << 4);
    pub const REVERSE: Self = Self(1 << 5);
    pub const HIDDEN: Self = Self(1 << 6);
    pub const STRIKETHROUGH: Self = Self(1 << 7);

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }
}

/// Visual style of a span or terminal cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub modifiers: Modifiers,
}

impl Style {
    pub const fn new() -> Self {
        Self {
            fg: Color::Default,
            bg: Color::Default,
            modifiers: Modifiers::EMPTY,
        }
    }

    pub const fn fg(mut self, fg: Color) -> Self {
        self.fg = fg;
        self
    }

    pub const fn bg(mut self, bg: Color) -> Self {
        self.bg = bg;
        self
    }

    pub const fn with_modifiers(mut self, m: Modifiers) -> Self {
        self.modifiers = self.modifiers.union(m);
        self
    }

    pub const fn bold(self) -> Self {
        self.with_modifiers(Modifiers::BOLD)
    }

    pub const fn dim(self) -> Self {
        self.with_modifiers(Modifiers::DIM)
    }

    pub const fn italic(self) -> Self {
        self.with_modifiers(Modifiers::ITALIC)
    }

    pub const fn underline(self) -> Self {
        self.with_modifiers(Modifiers::UNDERLINE)
    }

    pub const fn reverse(self) -> Self {
        self.with_modifiers(Modifiers::REVERSE)
    }

    pub const fn strikethrough(self) -> Self {
        self.with_modifiers(Modifiers::STRIKETHROUGH)
    }

    /// Overlay non-default fields of `other` onto `self`.
    pub const fn patch(self, other: Self) -> Self {
        Self {
            fg: if matches!(other.fg, Color::Default) {
                self.fg
            } else {
                other.fg
            },
            bg: if matches!(other.bg, Color::Default) {
                self.bg
            } else {
                other.bg
            },
            modifiers: self.modifiers.union(other.modifiers),
        }
    }

    /// Downgrade fg and bg colors to `cap`.
    pub fn downgrade(self, cap: ColorCapability) -> Self {
        Self {
            fg: self.fg.downgrade(cap),
            bg: self.bg.downgrade(cap),
            modifiers: self.modifiers,
        }
    }
}

/// Theme dark/light polarity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeAppearance {
    #[default]
    Dark,
    Light,
}

/// Optional HTML-export background hints from theme JSON.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportColors {
    pub page_bg: Option<Color>,
    pub card_bg: Option<Color>,
    pub info_bg: Option<Color>,
}

/// All 56 Pi 1.8.0 / Metis semantic theme tokens (`theme-tokens.ts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ThemeToken {
    Accent = 0,
    Border,
    BorderAccent,
    BorderMuted,
    Success,
    Error,
    Warning,
    Muted,
    Dim,
    Text,
    ThinkingText,
    ScrollbarTrack,
    ScrollbarThumb,
    SelectedBg,
    SearchMatchBg,
    SearchMatchText,
    UserMessageBg,
    UserMessageText,
    CustomMessageBg,
    CustomMessageText,
    CustomMessageLabel,
    ToolPendingBg,
    ToolSuccessBg,
    ToolErrorBg,
    ToolTitle,
    ToolOutput,
    MdHeading,
    MdLink,
    MdLinkUrl,
    MdCode,
    MdCodeBlock,
    MdCodeBlockBorder,
    MdQuote,
    MdQuoteBorder,
    MdHr,
    MdListBullet,
    ToolDiffAdded,
    ToolDiffRemoved,
    ToolDiffContext,
    SyntaxComment,
    SyntaxKeyword,
    SyntaxFunction,
    SyntaxVariable,
    SyntaxString,
    SyntaxNumber,
    SyntaxType,
    SyntaxOperator,
    SyntaxPunctuation,
    ThinkingOff,
    ThinkingMinimal,
    ThinkingLow,
    ThinkingMedium,
    ThinkingHigh,
    ThinkingXhigh,
    ThinkingMax,
    BashMode,
}

impl ThemeToken {
    /// Total number of semantic tokens.
    pub const COUNT: usize = 56;

    /// All tokens paired with their canonical JSON key name.
    pub const ALL: &[(ThemeToken, &'static str)] = &[
        (Self::Accent, "accent"),
        (Self::Border, "border"),
        (Self::BorderAccent, "borderAccent"),
        (Self::BorderMuted, "borderMuted"),
        (Self::Success, "success"),
        (Self::Error, "error"),
        (Self::Warning, "warning"),
        (Self::Muted, "muted"),
        (Self::Dim, "dim"),
        (Self::Text, "text"),
        (Self::ThinkingText, "thinkingText"),
        (Self::ScrollbarTrack, "scrollbarTrack"),
        (Self::ScrollbarThumb, "scrollbarThumb"),
        (Self::SelectedBg, "selectedBg"),
        (Self::SearchMatchBg, "searchMatchBg"),
        (Self::SearchMatchText, "searchMatchText"),
        (Self::UserMessageBg, "userMessageBg"),
        (Self::UserMessageText, "userMessageText"),
        (Self::CustomMessageBg, "customMessageBg"),
        (Self::CustomMessageText, "customMessageText"),
        (Self::CustomMessageLabel, "customMessageLabel"),
        (Self::ToolPendingBg, "toolPendingBg"),
        (Self::ToolSuccessBg, "toolSuccessBg"),
        (Self::ToolErrorBg, "toolErrorBg"),
        (Self::ToolTitle, "toolTitle"),
        (Self::ToolOutput, "toolOutput"),
        (Self::MdHeading, "mdHeading"),
        (Self::MdLink, "mdLink"),
        (Self::MdLinkUrl, "mdLinkUrl"),
        (Self::MdCode, "mdCode"),
        (Self::MdCodeBlock, "mdCodeBlock"),
        (Self::MdCodeBlockBorder, "mdCodeBlockBorder"),
        (Self::MdQuote, "mdQuote"),
        (Self::MdQuoteBorder, "mdQuoteBorder"),
        (Self::MdHr, "mdHr"),
        (Self::MdListBullet, "mdListBullet"),
        (Self::ToolDiffAdded, "toolDiffAdded"),
        (Self::ToolDiffRemoved, "toolDiffRemoved"),
        (Self::ToolDiffContext, "toolDiffContext"),
        (Self::SyntaxComment, "syntaxComment"),
        (Self::SyntaxKeyword, "syntaxKeyword"),
        (Self::SyntaxFunction, "syntaxFunction"),
        (Self::SyntaxVariable, "syntaxVariable"),
        (Self::SyntaxString, "syntaxString"),
        (Self::SyntaxNumber, "syntaxNumber"),
        (Self::SyntaxType, "syntaxType"),
        (Self::SyntaxOperator, "syntaxOperator"),
        (Self::SyntaxPunctuation, "syntaxPunctuation"),
        (Self::ThinkingOff, "thinkingOff"),
        (Self::ThinkingMinimal, "thinkingMinimal"),
        (Self::ThinkingLow, "thinkingLow"),
        (Self::ThinkingMedium, "thinkingMedium"),
        (Self::ThinkingHigh, "thinkingHigh"),
        (Self::ThinkingXhigh, "thinkingXhigh"),
        (Self::ThinkingMax, "thinkingMax"),
        (Self::BashMode, "bashMode"),
    ];

    /// Optional fallback token per `theme-tokens.ts`.
    pub const fn fallback(self) -> Option<ThemeToken> {
        match self {
            Self::ScrollbarTrack => Some(Self::Muted),
            Self::ScrollbarThumb => Some(Self::Text),
            Self::SearchMatchBg => Some(Self::SelectedBg),
            Self::SearchMatchText => Some(Self::Text),
            Self::ThinkingMax => Some(Self::ThinkingXhigh),
            _ => None,
        }
    }
}

/// Errors encountered while loading or resolving a theme JSON.
#[derive(Debug)]
pub enum ThemeError {
    Io(std::io::Error),
    Json(serde_json::Error),
    MissingColorsObject,
    MissingToken(&'static str),
    InvalidColor(String),
    CyclicVar(String),
    InvalidIndexedColor(i64),
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "failed to read theme file: {e}"),
            Self::Json(e) => write!(f, "invalid theme JSON: {e}"),
            Self::MissingColorsObject => write!(f, "theme JSON missing `colors` object"),
            Self::MissingToken(name) => write!(f, "theme JSON missing required token `{name}`"),
            Self::InvalidColor(val) => write!(f, "invalid color value `{val}`"),
            Self::CyclicVar(name) => write!(f, "cyclic theme variable reference `{name}`"),
            Self::InvalidIndexedColor(n) => write!(f, "ANSI color index out of range 0..=255: {n}"),
        }
    }
}

impl std::error::Error for ThemeError {}

/// Resolved Pi/Metis theme ready for zero-allocation O(1) token lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub appearance: ThemeAppearance,
    colors: [Color; ThemeToken::COUNT],
    pub export: ExportColors,
}

impl Theme {
    /// Load and resolve a Pi/Metis theme from a JSON string.
    pub fn from_json_str(json: &str) -> Result<Self, ThemeError> {
        let root: Value = serde_json::from_str(json).map_err(ThemeError::Json)?;
        let name = root
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unnamed")
            .to_string();
        let appearance = match root.get("appearance").and_then(Value::as_str) {
            Some("light") => ThemeAppearance::Light,
            _ => ThemeAppearance::Dark,
        };

        let mut vars: HashMap<&str, &Value> = HashMap::new();
        if let Some(obj) = root.get("vars").and_then(Value::as_object) {
            for (k, v) in obj {
                vars.insert(k.as_str(), v);
            }
        }

        let colors_obj = root
            .get("colors")
            .and_then(Value::as_object)
            .ok_or(ThemeError::MissingColorsObject)?;

        let mut resolved = [None; ThemeToken::COUNT];
        for &(token, key) in ThemeToken::ALL {
            if let Some(val) = colors_obj.get(key) {
                resolved[token as usize] = Some(resolve_value(val, &vars, &mut Vec::new())?);
            }
        }

        // Fill optional fallbacks after primary resolution.
        let mut colors = [Color::Default; ThemeToken::COUNT];
        for &(token, key) in ThemeToken::ALL {
            let color = if let Some(c) = resolved[token as usize] {
                c
            } else if let Some(fb) = token.fallback() {
                resolved[fb as usize].ok_or(ThemeError::MissingToken(key))?
            } else {
                return Err(ThemeError::MissingToken(key));
            };
            colors[token as usize] = color;
        }

        let export = if let Some(exp) = root.get("export").and_then(Value::as_object) {
            ExportColors {
                page_bg: exp
                    .get("pageBg")
                    .map(|v| resolve_value(v, &vars, &mut Vec::new()))
                    .transpose()?,
                card_bg: exp
                    .get("cardBg")
                    .map(|v| resolve_value(v, &vars, &mut Vec::new()))
                    .transpose()?,
                info_bg: exp
                    .get("infoBg")
                    .map(|v| resolve_value(v, &vars, &mut Vec::new()))
                    .transpose()?,
            }
        } else {
            ExportColors::default()
        };

        Ok(Self {
            name,
            appearance,
            colors,
            export,
        })
    }

    /// Load and resolve a Pi/Metis theme JSON file from disk.
    pub fn from_json_file(path: &Path) -> Result<Self, ThemeError> {
        let content = std::fs::read_to_string(path).map_err(ThemeError::Io)?;
        Self::from_json_str(&content)
    }

    /// Built-in Metis-Pi default dark theme matching `themes/metis-pi.json`.
    pub fn metis_default() -> Self {
        Self::from_json_str(DEFAULT_METIS_THEME_JSON).expect("built-in metis-pi theme JSON must be valid")
    }

    /// Look up the concrete color for `token`.
    pub const fn color(&self, token: ThemeToken) -> Color {
        self.colors[token as usize]
    }

    /// Look up the color downgraded for `cap`.
    pub fn color_for(&self, token: ThemeToken, cap: ColorCapability) -> Color {
        self.colors[token as usize].downgrade(cap)
    }

    /// Convenience foreground `Style` for `token`.
    pub const fn fg(&self, token: ThemeToken) -> Style {
        Style::new().fg(self.colors[token as usize])
    }

    /// Convenience background `Style` for `token`.
    pub const fn bg(&self, token: ThemeToken) -> Style {
        Style::new().bg(self.colors[token as usize])
    }

    /// Return a copy of this theme with every token downgraded to `cap`.
    pub fn downgrade(&self, cap: ColorCapability) -> Self {
        let mut colors = self.colors;
        for c in &mut colors {
            *c = c.downgrade(cap);
        }
        Self {
            name: self.name.clone(),
            appearance: self.appearance,
            colors,
            export: ExportColors {
                page_bg: self.export.page_bg.map(|c| c.downgrade(cap)),
                card_bg: self.export.card_bg.map(|c| c.downgrade(cap)),
                info_bg: self.export.info_bg.map(|c| c.downgrade(cap)),
            },
        }
    }
}

fn resolve_value<'a>(
    val: &'a Value,
    vars: &HashMap<&'a str, &'a Value>,
    stack: &mut Vec<&'a str>,
) -> Result<Color, ThemeError> {
    match val {
        Value::Number(n) => {
            let idx = n.as_i64().ok_or_else(|| ThemeError::InvalidColor(n.to_string()))?;
            if !(0..=255).contains(&idx) {
                return Err(ThemeError::InvalidIndexedColor(idx));
            }
            Ok(Color::Indexed256(idx as u8))
        }
        Value::String(s) => {
            if let Some(&target) = vars.get(s.as_str()) {
                if stack.contains(&s.as_str()) {
                    return Err(ThemeError::CyclicVar(s.clone()));
                }
                stack.push(s.as_str());
                let res = resolve_value(target, vars, stack);
                stack.pop();
                return res;
            }
            Color::parse_str(s)
        }
        _ => Err(ThemeError::InvalidColor(val.to_string())),
    }
}

fn parse_hex(hex: &str) -> Result<Color, ThemeError> {
    let bytes = hex.as_bytes();
    let parse_nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    match bytes.len() {
        3 => {
            let r = parse_nibble(bytes[0]).ok_or_else(|| ThemeError::InvalidColor(format!("#{hex}")))?;
            let g = parse_nibble(bytes[1]).ok_or_else(|| ThemeError::InvalidColor(format!("#{hex}")))?;
            let b = parse_nibble(bytes[2]).ok_or_else(|| ThemeError::InvalidColor(format!("#{hex}")))?;
            Ok(Color::Rgb(r * 17, g * 17, b * 17))
        }
        6 => {
            let byte = |hi: u8, lo: u8| -> Option<u8> { Some((parse_nibble(hi)? << 4) | parse_nibble(lo)?) };
            let r = byte(bytes[0], bytes[1]).ok_or_else(|| ThemeError::InvalidColor(format!("#{hex}")))?;
            let g = byte(bytes[2], bytes[3]).ok_or_else(|| ThemeError::InvalidColor(format!("#{hex}")))?;
            let b = byte(bytes[4], bytes[5]).ok_or_else(|| ThemeError::InvalidColor(format!("#{hex}")))?;
            Ok(Color::Rgb(r, g, b))
        }
        _ => Err(ThemeError::InvalidColor(format!("#{hex}"))),
    }
}

fn strip_ci_func<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    if s.len() <= name.len() + 2 {
        return None;
    }
    let (prefix, rest) = s.split_at(name.len());
    if !prefix.eq_ignore_ascii_case(name) {
        return None;
    }
    rest.strip_prefix('(')?.strip_suffix(')').map(str::trim)
}

fn parse_unit_or_percent(token: &str, raw: &str) -> Result<f64, ThemeError> {
    let (num_str, scale) = match token.strip_suffix('%') {
        Some(n) => (n, 0.01),
        None => (token, 1.0),
    };
    let v: f64 = num_str.parse().map_err(|_| ThemeError::InvalidColor(raw.to_string()))?;
    let scaled = v * scale;
    if !scaled.is_finite() || !(0.0..=1.0).contains(&scaled) {
        return Err(ThemeError::InvalidColor(raw.to_string()));
    }
    Ok(scaled)
}

fn parse_angle(token: &str, raw: &str) -> Result<f64, ThemeError> {
    let num_str = token
        .strip_suffix("deg")
        .or_else(|| token.strip_suffix("DEG"))
        .unwrap_or(token);
    let v: f64 = num_str.parse().map_err(|_| ThemeError::InvalidColor(raw.to_string()))?;
    if !v.is_finite() {
        return Err(ThemeError::InvalidColor(raw.to_string()));
    }
    Ok(v.rem_euclid(360.0))
}

fn parse_oklch(inner: &str) -> Result<Color, ThemeError> {
    let parts: Vec<&str> = inner.split_whitespace().collect();
    if parts.len() != 3 {
        return Err(ThemeError::InvalidColor(format!("oklch({inner})")));
    }
    let l = parse_unit_or_percent(parts[0], inner)?;
    let c: f64 = parts[1]
        .parse()
        .map_err(|_| ThemeError::InvalidColor(format!("oklch({inner})")))?;
    if !c.is_finite() || c < 0.0 {
        return Err(ThemeError::InvalidColor(format!("oklch({inner})")));
    }
    let h = parse_angle(parts[2], inner)?;
    let (r, g, b) = oklch_to_rgb(Oklch { l, c, h });
    Ok(Color::Rgb(r, g, b))
}

fn parse_okhsl(inner: &str) -> Result<Color, ThemeError> {
    let parts: Vec<&str> = inner.split_whitespace().collect();
    if parts.len() != 3 {
        return Err(ThemeError::InvalidColor(format!("okhsl({inner})")));
    }
    let h = parse_angle(parts[0], inner)?;
    let s = parse_unit_or_percent(parts[1], inner)?;
    let l = parse_unit_or_percent(parts[2], inner)?;
    let (r, g, b) = okhsl_to_rgb(Okhsl { h, s, l });
    Ok(Color::Rgb(r, g, b))
}

const DEFAULT_METIS_THEME_JSON: &str = r##"{
  "name": "metis-pi",
  "appearance": "dark",
  "vars": {
    "muted": "#a3a3a3",
    "dim": "#737373",
    "border": "#525252",
    "accent": "#3a96dd",
    "link": "#3a96dd",
    "green": "#13a10e",
    "red": "#c50f1f",
    "yellow": "#c19c00",
    "violet": "#c4b5fd",
    "selection": "#303030",
    "userMessageSurface": "#292929",
    "headingGold": "#f0c674",
    "codeGreen": "#b5bd68"
  },
  "colors": {
    "accent": "accent",
    "border": "border",
    "borderAccent": "accent",
    "borderMuted": "border",
    "success": "#13a10e",
    "error": "red",
    "warning": "yellow",
    "muted": "muted",
    "dim": "dim",
    "text": "",
    "thinkingText": "muted",
    "selectedBg": "selection",
    "scrollbarTrack": "border",
    "scrollbarThumb": "muted",
    "searchMatchBg": "selection",
    "searchMatchText": "",
    "userMessageBg": "userMessageSurface",
    "userMessageText": "",
    "customMessageBg": "",
    "customMessageText": "",
    "customMessageLabel": "violet",
    "toolPendingBg": "",
    "toolSuccessBg": "",
    "toolErrorBg": "",
    "toolTitle": "#89b4fa",
    "toolOutput": "muted",
    "mdHeading": "headingGold",
    "mdLink": "link",
    "mdLinkUrl": "link",
    "mdCode": "accent",
    "mdCodeBlock": "codeGreen",
    "mdCodeBlockBorder": "border",
    "mdQuote": "green",
    "mdQuoteBorder": "border",
    "mdHr": "border",
    "mdListBullet": "accent",
    "toolDiffAdded": "green",
    "toolDiffRemoved": "red",
    "toolDiffContext": "muted",
    "syntaxComment": "#6c7086",
    "syntaxKeyword": "#cba6f7",
    "syntaxFunction": "#89b4fa",
    "syntaxVariable": "#cdd6f4",
    "syntaxString": "#a6e3a1",
    "syntaxNumber": "#fab387",
    "syntaxType": "#f9e2af",
    "syntaxOperator": "accent",
    "syntaxPunctuation": "#9399b2",
    "thinkingOff": "border",
    "thinkingMinimal": "dim",
    "thinkingLow": "muted",
    "thinkingMedium": "link",
    "thinkingHigh": "violet",
    "thinkingXhigh": "#d183e8",
    "thinkingMax": "#ff5fff",
    "bashMode": "yellow"
  },
  "export": {
    "pageBg": "#111111",
    "cardBg": "#171717",
    "infoBg": "#222222"
  }
}"##;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_real_metis_pi_theme_json_file() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let theme_path = manifest_dir.join("../../../../themes/metis-pi.json");
        let theme = Theme::from_json_file(&theme_path).expect("real themes/metis-pi.json must parse");

        assert_eq!(theme.name, "metis-pi");
        assert_eq!(theme.color(ThemeToken::Accent), Color::Rgb(0x3a, 0x96, 0xdd));
        assert_eq!(theme.color(ThemeToken::SelectedBg), Color::Rgb(0x30, 0x30, 0x30));
        assert_eq!(theme.color(ThemeToken::UserMessageBg), Color::Rgb(0x29, 0x29, 0x29));
        assert_eq!(theme.color(ThemeToken::Text), Color::Default);
        assert_eq!(theme.color(ThemeToken::MdHeading), Color::Rgb(0xf0, 0xc6, 0x74));
        assert_eq!(theme.color(ThemeToken::ToolDiffAdded), Color::Rgb(0x13, 0xa1, 0x0e));
        assert_eq!(theme.color(ThemeToken::SyntaxKeyword), Color::Rgb(0xcb, 0xa6, 0xf7));
        assert_eq!(theme.color(ThemeToken::ThinkingMax), Color::Rgb(0xff, 0x5f, 0xff));
        assert_eq!(theme.export.page_bg, Some(Color::Rgb(0x11, 0x11, 0x11)));
    }

    #[test]
    fn parses_okhsl_and_oklch_and_optional_fallbacks() {
        let json = r##"{
          "name": "ok-sample",
          "appearance": "light",
          "vars": {
            "primary": "okhsl(295 60% 46%)",
            "alias": "primary",
            "accent": "alias",
            "border": "oklch(65% 0.15 240deg)",
            "muted": "#808080",
            "dim": "#606060"
          },
          "colors": {
            "accent": "alias",
            "border": "border",
            "borderAccent": "primary",
            "borderMuted": 240,
            "success": "#0f0",
            "error": "#ff0000",
            "warning": "#ffff00",
            "muted": "muted",
            "dim": "dim",
            "text": "",
            "thinkingText": "#707070",
            "selectedBg": "#303030",
            "userMessageBg": "#202020",
            "userMessageText": "",
            "customMessageBg": "",
            "customMessageText": "",
            "customMessageLabel": "primary",
            "toolPendingBg": "",
            "toolSuccessBg": "",
            "toolErrorBg": "",
            "toolTitle": "#fff",
            "toolOutput": "muted",
            "mdHeading": "#f0c674",
            "mdLink": "accent",
            "mdLinkUrl": "muted",
            "mdCode": "primary",
            "mdCodeBlock": "#b5bd68",
            "mdCodeBlockBorder": "border",
            "mdQuote": "muted",
            "mdQuoteBorder": "border",
            "mdHr": "border",
            "mdListBullet": "accent",
            "toolDiffAdded": "#00aa00",
            "toolDiffRemoved": "#aa0000",
            "toolDiffContext": "muted",
            "syntaxComment": "muted",
            "syntaxKeyword": "accent",
            "syntaxFunction": "#89b4fa",
            "syntaxVariable": "#cdd6f4",
            "syntaxString": "#a6e3a1",
            "syntaxNumber": "#fab387",
            "syntaxType": "#f9e2af",
            "syntaxOperator": "accent",
            "syntaxPunctuation": "muted",
            "thinkingOff": "border",
            "thinkingMinimal": "dim",
            "thinkingLow": "muted",
            "thinkingMedium": "accent",
            "thinkingHigh": "primary",
            "thinkingXhigh": "#d183e8",
            "bashMode": "#ffff00"
          }
        }"##;
        let theme = Theme::from_json_str(json).expect("okhsl/oklch theme with omitted optional tokens must parse");
        assert_eq!(theme.appearance, ThemeAppearance::Light);
        assert_eq!(theme.color(ThemeToken::BorderMuted), Color::Indexed256(240));
        assert_eq!(theme.color(ThemeToken::Success), Color::Rgb(0, 255, 0));
        // Fallbacks filled automatically.
        assert_eq!(theme.color(ThemeToken::ScrollbarTrack), theme.color(ThemeToken::Muted));
        assert_eq!(theme.color(ThemeToken::ScrollbarThumb), theme.color(ThemeToken::Text));
        assert_eq!(theme.color(ThemeToken::SearchMatchBg), theme.color(ThemeToken::SelectedBg));
        assert_eq!(theme.color(ThemeToken::SearchMatchText), theme.color(ThemeToken::Text));
        assert_eq!(theme.color(ThemeToken::ThinkingMax), theme.color(ThemeToken::ThinkingXhigh));
    }

    #[test]
    fn cyclic_vars_are_rejected() {
        let json = r#"{"vars":{"a":"b","b":"a"},"colors":{"accent":"a"}}"#;
        let err = Theme::from_json_str(json).unwrap_err();
        assert!(matches!(err, ThemeError::CyclicVar(_)));
    }

    #[test]
    fn perceptual_downgrade_to_ansi256_and_ansi16() {
        let theme = Theme::metis_default();
        let accent = theme.color(ThemeToken::Accent); // #3a96dd (blue)
        let d256 = accent.downgrade(ColorCapability::Ansi256);
        assert!(matches!(d256, Color::Indexed256(idx) if idx >= 16));

        let d16 = accent.downgrade(ColorCapability::Ansi16);
        // #3a96dd should map to blue/cyan/bright-blue/bright-cyan (4, 6, 12, or 14)
        assert!(matches!(d16, Color::Ansi16(4 | 6 | 12 | 14)), "unexpected ansi16 for #3a96dd: {d16:?}");

        let red = Color::Rgb(220, 20, 30);
        assert!(matches!(red.downgrade(ColorCapability::Ansi16), Color::Ansi16(1 | 9)));

        let gray = Color::Rgb(0x30, 0x30, 0x30);
        let gray256 = gray.downgrade(ColorCapability::Ansi256);
        assert!(matches!(gray256, Color::Indexed256(232..=240)), "gray mapped to {gray256:?}");

        assert_eq!(accent.downgrade(ColorCapability::Mono), Color::Default);
    }
}
