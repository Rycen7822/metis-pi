use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use metis_tui_render::{ColorCapability, GlyphPresenter, Theme};
use metis_tui_tty::writer::EnvLookup;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingStreamingPolicy {
    #[default]
    Peek,
    Full,
    Collapsed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingCompletedPolicy {
    #[default]
    Collapsed,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppearanceConfig {
    pub enabled: bool,
    pub fullscreen_margin_x: u16,
    pub fullscreen_min_width: u16,
    pub composer_surface: bool,
    pub composer_prompt_prefix: bool,
    pub composer_metadata: bool,
    pub working_elapsed: bool,
    pub working_thought: bool,
    pub working_tool: bool,
    pub working_tokens: bool,
    pub working_animation: bool,
    pub working_animation_interval_ms: u64,
    pub footer_enabled: bool,
    pub footer_details: bool,
    pub footer_show_cache: bool,
    pub footer_show_changes: bool,
    pub footer_show_speed: bool,
    pub footer_show_cost: bool,
    pub footer_location_expanded: bool,
    pub footer_prune_expanded: bool,
    pub tools_expanded: bool,
    pub thinking_streaming: ThinkingStreamingPolicy,
    pub thinking_completed: ThinkingCompletedPolicy,
    pub thinking_rail: bool,
    pub thinking_peek_lines: usize,
    pub write_preview_enabled: bool,
    pub write_preview_rows: usize,
    pub summary_enabled: bool,
    pub selection_copy_enabled: bool,
    pub selection_copy_ctrl_c: bool,
    pub glyphs_text_presentation: bool,
    pub glyphs_include: Vec<char>,
    pub bg_shell_toggle_shortcut: String,
    pub bg_shell_prev_shortcut: String,
    pub bg_shell_next_shortcut: String,
    pub bg_shell_close_shortcut: String,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            fullscreen_margin_x: 2,
            fullscreen_min_width: 72,
            composer_surface: true,
            composer_prompt_prefix: true,
            composer_metadata: true,
            working_elapsed: true,
            working_thought: true,
            working_tool: true,
            working_tokens: false,
            working_animation: true,
            working_animation_interval_ms: 32,
            footer_enabled: true,
            footer_details: true,
            footer_show_cache: true,
            footer_show_changes: true,
            footer_show_speed: true,
            footer_show_cost: false,
            footer_location_expanded: false,
            footer_prune_expanded: false,
            tools_expanded: false,
            thinking_streaming: ThinkingStreamingPolicy::Peek,
            thinking_completed: ThinkingCompletedPolicy::Collapsed,
            thinking_rail: true,
            thinking_peek_lines: 6,
            write_preview_enabled: true,
            write_preview_rows: 8,
            summary_enabled: true,
            selection_copy_enabled: true,
            selection_copy_ctrl_c: true,
            glyphs_text_presentation: true,
            glyphs_include: Vec::new(),
            bg_shell_toggle_shortcut: "alt+w".to_string(),
            bg_shell_prev_shortcut: "alt+q".to_string(),
            bg_shell_next_shortcut: "alt+e".to_string(),
            bg_shell_close_shortcut: "alt+r".to_string(),
        }
    }
}

impl AppearanceConfig {
    pub fn load_from_agent_dir(agent_dir: Option<&Path>) -> Self {
        let Some(dir) = agent_dir else {
            return Self::default();
        };
        let path = dir.join("metis-pi.toml");
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse_toml(&raw)
    }

    pub fn parse_toml(raw: &str) -> Self {
        let mut cfg = Self::default();
        let mut section = String::new();
        for line in raw.lines() {
            let clean = strip_toml_comment(line).trim();
            if clean.is_empty() {
                continue;
            }
            if clean.starts_with('[') && clean.ends_with(']') && !clean.starts_with("[[") {
                section = clean[1..clean.len() - 1].trim().to_string();
                continue;
            }
            let Some((raw_k, raw_v)) = clean.split_once('=') else {
                continue;
            };
            let key = raw_k.trim();
            let val = raw_v.trim();
            cfg.apply_kv(&section, key, val);
        }
        cfg
    }

    pub fn glyph_presenter(&self) -> GlyphPresenter {
        if !self.enabled || !self.glyphs_text_presentation {
            return GlyphPresenter::disabled();
        }
        GlyphPresenter::new(true, &self.glyphs_include)
    }

    fn apply_kv(&mut self, section: &str, key: &str, val: &str) {
        match (section, key) {
            ("appearance", "enabled") => {
                if let Some(b) = parse_bool(val) {
                    self.enabled = b;
                }
            }
            ("appearance.fullscreen", "marginX") => {
                if let Some(n) = parse_u64(val) {
                    self.fullscreen_margin_x = n.min(8) as u16;
                }
            }
            ("appearance.fullscreen", "minWidth") => {
                if let Some(n) = parse_u64(val) {
                    self.fullscreen_min_width = n.clamp(40, 400) as u16;
                }
            }
            ("appearance.composer", "surface") => {
                if let Some(b) = parse_bool(val) {
                    self.composer_surface = b;
                }
            }
            ("appearance.composer", "promptPrefix") => {
                if let Some(b) = parse_bool(val) {
                    self.composer_prompt_prefix = b;
                }
            }
            ("appearance.composer", "metadata") => {
                if let Some(b) = parse_bool(val) {
                    self.composer_metadata = b;
                }
            }
            ("appearance.working", "elapsed") => {
                if let Some(b) = parse_bool(val) {
                    self.working_elapsed = b;
                }
            }
            ("appearance.working", "thought") => {
                if let Some(b) = parse_bool(val) {
                    self.working_thought = b;
                }
            }
            ("appearance.working", "tool") => {
                if let Some(b) = parse_bool(val) {
                    self.working_tool = b;
                }
            }
            ("appearance.working", "tokens") => {
                if let Some(b) = parse_bool(val) {
                    self.working_tokens = b;
                }
            }
            ("appearance.working", "animation") => {
                if let Some(b) = parse_bool(val) {
                    self.working_animation = b;
                }
            }
            ("appearance.working", "animationIntervalMs") => {
                if let Some(n) = parse_u64(val) {
                    self.working_animation_interval_ms = n.clamp(32, 1000);
                }
            }
            ("appearance.footer", "enabled") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_enabled = b;
                }
            }
            ("appearance.footer", "details") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_details = b;
                }
            }
            ("appearance.footer", "showCache") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_show_cache = b;
                }
            }
            ("appearance.footer", "showChanges") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_show_changes = b;
                }
            }
            ("appearance.footer", "showSpeed") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_show_speed = b;
                }
            }
            ("appearance.footer", "showCost") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_show_cost = b;
                }
            }
            ("appearance.ui", "toolsExpanded") => {
                if let Some(b) = parse_bool(val) {
                    self.tools_expanded = b;
                }
            }
            ("appearance.footer", "locationExpanded") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_location_expanded = b;
                }
            }
            ("appearance.footer", "pruneExpanded") => {
                if let Some(b) = parse_bool(val) {
                    self.footer_prune_expanded = b;
                }
            }
            ("appearance.thinking", "streaming") => {
                if let Some(s) = parse_string(val) {
                    self.thinking_streaming = match s.as_str() {
                        "full" => ThinkingStreamingPolicy::Full,
                        "collapsed" => ThinkingStreamingPolicy::Collapsed,
                        _ => ThinkingStreamingPolicy::Peek,
                    };
                }
            }
            ("appearance.thinking", "completed") => {
                if let Some(s) = parse_string(val) {
                    self.thinking_completed = match s.as_str() {
                        "full" => ThinkingCompletedPolicy::Full,
                        _ => ThinkingCompletedPolicy::Collapsed,
                    };
                }
            }
            ("appearance.thinking", "rail") => {
                if let Some(b) = parse_bool(val) {
                    self.thinking_rail = b;
                }
            }
            ("appearance.thinking", "peekLines") => {
                if let Some(n) = parse_u64(val) {
                    self.thinking_peek_lines = n.clamp(1, 40) as usize;
                }
            }
            ("appearance.writePreview", "enabled") => {
                if let Some(b) = parse_bool(val) {
                    self.write_preview_enabled = b;
                }
            }
            ("appearance.writePreview", "rows") => {
                if let Some(n) = parse_u64(val) {
                    self.write_preview_rows = n.min(64) as usize;
                }
            }
            ("appearance.summary", "enabled") => {
                if let Some(b) = parse_bool(val) {
                    self.summary_enabled = b;
                }
            }
            ("appearance.selectionCopy", "enabled") => {
                if let Some(b) = parse_bool(val) {
                    self.selection_copy_enabled = b;
                }
            }
            ("appearance.selectionCopy", "ctrlC") => {
                if let Some(b) = parse_bool(val) {
                    self.selection_copy_ctrl_c = b;
                }
            }
            ("appearance.glyphs", "textPresentation") => {
                if let Some(b) = parse_bool(val) {
                    self.glyphs_text_presentation = b;
                }
            }
            ("appearance.glyphs", "include") => {
                if let Some(items) = parse_string_array(val) {
                    let mut chars = Vec::new();
                    for item in items {
                        let mut it = item.chars();
                        if let (Some(ch), None) = (it.next(), it.next())
                            && !ch.is_ascii()
                            && !chars.contains(&ch)
                            && chars.len() < 32
                        {
                            chars.push(ch);
                        }
                    }
                    self.glyphs_include = chars;
                }
            }
            ("execution.ui", "backgroundShellToggleShortcut") => {
                if let Some(s) = parse_string(val) {
                    self.bg_shell_toggle_shortcut = s.to_ascii_lowercase();
                }
            }
            ("execution.ui", "backgroundShellPrevShortcut") => {
                if let Some(s) = parse_string(val) {
                    self.bg_shell_prev_shortcut = s.to_ascii_lowercase();
                }
            }
            ("execution.ui", "backgroundShellNextShortcut") => {
                if let Some(s) = parse_string(val) {
                    self.bg_shell_next_shortcut = s.to_ascii_lowercase();
                }
            }
            ("execution.ui", "backgroundShellCloseShortcut") => {
                if let Some(s) = parse_string(val) {
                    self.bg_shell_close_shortcut = s.to_ascii_lowercase();
                }
            }
            _ => {}
        }
    }
}

pub fn detect_color_capability(env: &impl EnvLookup) -> ColorCapability {
    if env.get("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return ColorCapability::Mono;
    }
    if let Some(fc) = env.get("FORCE_COLOR") {
        let t = fc.trim();
        if t == "0" || t.eq_ignore_ascii_case("false") {
            return ColorCapability::Mono;
        }
        if t == "1" {
            return ColorCapability::Ansi16;
        }
        if t == "2" {
            return ColorCapability::Ansi256;
        }
        if t == "3" {
            return ColorCapability::TrueColor;
        }
    }
    if let Some(ct) = env.get("COLORTERM") {
        let lower = ct.trim().to_ascii_lowercase();
        if lower.contains("truecolor") || lower.contains("24bit") {
            return ColorCapability::TrueColor;
        }
    }
    if env.get("WT_SESSION").is_some_and(|v| !v.is_empty()) {
        return ColorCapability::TrueColor;
    }
    if let Some(term) = env.get("TERM") {
        let lower = term.trim().to_ascii_lowercase();
        if lower == "dumb" {
            return ColorCapability::Mono;
        }
        if lower.contains("256color") {
            return ColorCapability::Ansi256;
        }
        if lower.contains("color") || lower.contains("xterm") || lower.contains("tmux") || lower.contains("screen") {
            return ColorCapability::Ansi16;
        }
    }
    ColorCapability::TrueColor
}

pub fn extract_cli_theme_name(passthrough_args: &[OsString]) -> Option<String> {
    let mut i = 0usize;
    while i < passthrough_args.len() {
        let Some(tok) = passthrough_args[i].to_str() else {
            i += 1;
            continue;
        };
        if tok == "--" {
            break;
        }
        if tok == "--theme" || tok == "--use-theme" {
            if let Some(v) = passthrough_args.get(i + 1).and_then(|s| s.to_str())
                && !v.trim().is_empty()
            {
                return Some(v.trim().to_string());
            }
            i += 2;
            continue;
        }
        if let Some(v) = tok.strip_prefix("--theme=").or_else(|| tok.strip_prefix("--use-theme="))
            && !v.trim().is_empty()
        {
            return Some(v.trim().to_string());
        }
        i += 1;
    }
    None
}

pub fn load_theme(
    theme_name: Option<&str>,
    agent_dir: Option<&Path>,
    package_root: Option<&Path>,
) -> Theme {
    let resolved_name = theme_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| read_settings_theme(agent_dir));
    let Some(name) = resolved_name else {
        return Theme::metis_default();
    };
    if name == "metis-pi" {
        if let Some(t) = try_load_theme_from_dirs(&name, agent_dir, package_root) {
            return t;
        }
        return Theme::metis_default();
    }
    if let Some(t) = try_load_theme_from_dirs(&name, agent_dir, package_root) {
        return t;
    }
    if name.eq_ignore_ascii_case("light") {
        return Theme::light_default();
    }
    Theme::metis_default()
}

pub fn resolve_package_root(exe_path: Option<&Path>, env: &impl EnvLookup) -> Option<PathBuf> {
    if let Some(root) = env.get("METIS_PACKAGE_ROOT").filter(|s| !s.trim().is_empty()) {
        return Some(PathBuf::from(root.trim()));
    }
    let bin_dir = exe_path?.parent()?;
    let raw = fs::read_to_string(bin_dir.join("metis-package-root.txt")).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn read_settings_theme(agent_dir: Option<&Path>) -> Option<String> {
    let path = agent_dir?.join("settings.json");
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("theme")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn try_load_theme_from_dirs(name: &str, agent_dir: Option<&Path>, package_root: Option<&Path>) -> Option<Theme> {
    let file_name = if name.ends_with(".json") {
        name.to_string()
    } else {
        format!("{name}.json")
    };
    let mut candidates = Vec::new();
    let direct = PathBuf::from(name);
    if direct.is_absolute() || name.ends_with(".json") {
        candidates.push(direct);
    }
    if let Some(dir) = agent_dir {
        candidates.push(dir.join("themes").join(&file_name));
    }
    if let Some(root) = package_root {
        candidates.push(root.join("themes").join(&file_name));
        candidates.push(
            root.join("node_modules")
                .join("@earendil-works")
                .join("pi-coding-agent")
                .join("dist")
                .join("modes")
                .join("interactive")
                .join("theme")
                .join(&file_name),
        );
    }
    for cand in candidates {
        if let Ok(theme) = Theme::from_json_file(&cand) {
            return Some(theme);
        }
    }
    None
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            return &line[..idx];
        }
    }
    line
}

fn parse_bool(val: &str) -> Option<bool> {
    match val {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_u64(val: &str) -> Option<u64> {
    val.replace('_', "").parse::<u64>().ok()
}

fn parse_string(val: &str) -> Option<String> {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        serde_json::from_str::<String>(val).ok()
    } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        Some(val[1..val.len() - 1].to_string())
    } else {
        None
    }
}

fn parse_string_array(val: &str) -> Option<Vec<String>> {
    if !val.starts_with('[') || !val.ends_with(']') {
        return None;
    }
    let inner = val[1..val.len() - 1].trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in inner.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some(s) = parse_string(p) {
            out.push(s);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MapEnv(HashMap<String, String>);
    impl EnvLookup for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    #[test]
    fn parses_metis_pi_toml_appearance_and_execution_ui_keys() {
        let toml = r#"
[appearance]
enabled = true
[appearance.fullscreen]
marginX = 4
minWidth = 80
[appearance.composer]
surface = false
promptPrefix = false
[appearance.working]
tokens = true
animationIntervalMs = 64
[appearance.thinking]
streaming = "full"
completed = "full"
peekLines = 10
[appearance.glyphs]
textPresentation = true
include = ["★", "⚙", "a"]
[execution.ui]
backgroundShellPrevShortcut = "alt+u"
"#;
        let cfg = AppearanceConfig::parse_toml(toml);
        assert_eq!(cfg.fullscreen_margin_x, 4);
        assert_eq!(cfg.fullscreen_min_width, 80);
        assert!(!cfg.composer_surface);
        assert!(!cfg.composer_prompt_prefix);
        assert!(cfg.working_tokens);
        assert_eq!(cfg.working_animation_interval_ms, 64);
        assert_eq!(cfg.thinking_streaming, ThinkingStreamingPolicy::Full);
        assert_eq!(cfg.thinking_completed, ThinkingCompletedPolicy::Full);
        assert_eq!(cfg.thinking_peek_lines, 10);
        assert_eq!(cfg.glyphs_include, vec!['★', '⚙']);
        assert_eq!(cfg.bg_shell_prev_shortcut, "alt+u");
    }

    #[test]
    fn color_capability_respects_no_color_and_colorterm() {
        let mut no_color = HashMap::new();
        no_color.insert("NO_COLOR".into(), "1".into());
        assert_eq!(detect_color_capability(&MapEnv(no_color)), ColorCapability::Mono);

        let mut tc = HashMap::new();
        tc.insert("COLORTERM".into(), "truecolor".into());
        assert_eq!(detect_color_capability(&MapEnv(tc)), ColorCapability::TrueColor);

        let mut c256 = HashMap::new();
        c256.insert("TERM".into(), "xterm-256color".into());
        assert_eq!(detect_color_capability(&MapEnv(c256)), ColorCapability::Ansi256);
    }
}
