use std::collections::HashMap;
use std::path::{Path, PathBuf};

use metis_tui_tty::keys::{KeyContext, matches_key};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct KeybindingsConfig {
    bindings: HashMap<String, Vec<String>>,
    windows_keybindings: bool,
    native_win32: bool,
    darwin: bool,
    load_error: Option<String>,
}

impl Default for KeybindingsConfig {
    fn default() -> Self {
        Self::load()
    }
}

impl KeybindingsConfig {
    pub fn load() -> Self {
        let windows_keybindings = detect_windows_keybindings();
        let native_win32 = cfg!(windows);
        let darwin = cfg!(target_os = "macos");
        let mut cfg = Self::with_platform_defaults(windows_keybindings, native_win32, darwin);
        if let Some(path) = default_keybindings_path() {
            cfg.apply_file(&path);
        }
        cfg
    }

    pub fn with_platform_defaults(windows_keybindings: bool, native_win32: bool, darwin: bool) -> Self {
        let mut bindings = HashMap::new();
        for &(id, keys) in base_defaults(windows_keybindings, native_win32, darwin).iter() {
            bindings.insert(id.to_string(), keys.iter().map(|s| s.to_string()).collect());
        }
        Self {
            bindings,
            windows_keybindings,
            native_win32,
            darwin,
            load_error: None,
        }
    }

    pub fn from_json_str(raw: &str, windows_keybindings: bool, native_win32: bool, darwin: bool) -> Self {
        let mut cfg = Self::with_platform_defaults(windows_keybindings, native_win32, darwin);
        cfg.apply_json_str(raw);
        cfg
    }

    pub fn reload(&mut self) {
        *self = Self::with_platform_defaults(self.windows_keybindings, self.native_win32, self.darwin);
        if let Some(path) = default_keybindings_path() {
            self.apply_file(&path);
        }
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn apply_file(&mut self, path: &Path) {
        self.load_error = None;
        match std::fs::read_to_string(path) {
            Ok(raw) => self.apply_json_str_with_source(&raw, Some(path)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                self.load_error = Some(format!("Invalid keybindings file {}: {err}", path.display()));
            }
        }
    }

    pub fn apply_json_str(&mut self, raw: &str) {
        self.apply_json_str_with_source(raw, None);
    }

    fn apply_json_str_with_source(&mut self, raw: &str, path: Option<&Path>) {
        self.load_error = None;
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let source = path
            .map(|p| format!("Invalid keybindings file {}", p.display()))
            .unwrap_or_else(|| "Invalid keybindings file".to_string());
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(map)) => self.apply_json_object(&map),
            Ok(_) => {
                self.load_error = Some(format!("{source}: expected a JSON object"));
            }
            Err(err) => {
                self.load_error = Some(format!("{source}: {err}"));
            }
        }
    }

    pub fn apply_json_object(&mut self, map: &serde_json::Map<String, Value>) {
        for (raw_key, val) in map {
            if raw_key == "$schema" {
                continue;
            }
            let canonical = canonical_action_name(raw_key);
            if canonical != raw_key.as_str() && map.contains_key(canonical) {
                continue;
            }
            if let Some(parsed) = parse_binding_value(val) {
                self.bindings.insert(canonical.to_string(), parsed);
            }
        }
    }

    pub fn apply_effective_from_host(&mut self, map: &serde_json::Map<String, Value>) {
        self.apply_json_object(map);
    }

    pub fn keys_for(&self, action: &str) -> &[String] {
        let canonical = canonical_action_name(action);
        self.bindings.get(canonical).map_or(&[], Vec::as_slice)
    }

    pub fn matches(&self, action: &str, seq: &str, ctx: KeyContext) -> bool {
        self.keys_for(action).iter().any(|k| matches_key(seq, k, ctx))
    }

    pub fn is_overridden_or_non_default(&self, action: &str) -> bool {
        let canonical = canonical_action_name(action);
        let cur = self.keys_for(canonical);
        let defs = base_defaults(self.windows_keybindings, self.native_win32, self.darwin);
        match defs.iter().find(|(id, _)| *id == canonical) {
            Some((_, def_keys)) => {
                cur.len() != def_keys.len()
                    || cur
                        .iter()
                        .zip(def_keys.iter())
                        .any(|(a, b)| !a.eq_ignore_ascii_case(b))
            }
            None => !cur.is_empty(),
        }
    }

    pub fn display_keys(&self, action: &str) -> String {
        let keys = self.keys_for(action);
        if keys.is_empty() {
            return "(unbound)".to_string();
        }
        keys.iter()
            .map(|k| format_key_display(k))
            .collect::<Vec<_>>()
            .join(" / ")
    }

    pub fn windows_keybindings(&self) -> bool {
        self.windows_keybindings
    }
}

pub fn canonical_action_name(raw: &str) -> &str {
    match raw {
        "cursorUp" => "tui.editor.cursorUp",
        "cursorDown" => "tui.editor.cursorDown",
        "cursorLeft" => "tui.editor.cursorLeft",
        "cursorRight" => "tui.editor.cursorRight",
        "cursorWordLeft" => "tui.editor.cursorWordLeft",
        "cursorWordRight" => "tui.editor.cursorWordRight",
        "cursorLineStart" => "tui.editor.cursorLineStart",
        "cursorLineEnd" => "tui.editor.cursorLineEnd",
        "jumpForward" => "tui.editor.jumpForward",
        "jumpBackward" => "tui.editor.jumpBackward",
        "pageUp" => "tui.editor.pageUp",
        "pageDown" => "tui.editor.pageDown",
        "deleteCharBackward" => "tui.editor.deleteCharBackward",
        "deleteCharForward" => "tui.editor.deleteCharForward",
        "deleteWordBackward" => "tui.editor.deleteWordBackward",
        "deleteWordForward" => "tui.editor.deleteWordForward",
        "deleteToLineStart" => "tui.editor.deleteToLineStart",
        "deleteToLineEnd" => "tui.editor.deleteToLineEnd",
        "yank" => "tui.editor.yank",
        "yankPop" => "tui.editor.yankPop",
        "undo" => "tui.editor.undo",
        "newLine" => "tui.input.newLine",
        "submit" => "tui.input.submit",
        "tab" => "tui.input.tab",
        "copy" => "app.message.copy",
        "selectUp" => "tui.select.up",
        "selectDown" => "tui.select.down",
        "selectPageUp" => "tui.select.pageUp",
        "selectPageDown" => "tui.select.pageDown",
        "selectConfirm" => "tui.select.confirm",
        "selectCancel" => "tui.select.cancel",
        "interrupt" => "app.interrupt",
        "clear" => "app.clear",
        "exit" => "app.exit",
        "suspend" => "app.suspend",
        "cycleThinkingLevel" => "app.thinking.cycle",
        "cycleModelForward" => "app.model.cycleForward",
        "cycleModelBackward" => "app.model.cycleBackward",
        "selectModel" => "app.model.select",
        "expandTools" => "app.tools.expand",
        "toggleThinking" => "app.thinking.toggle",
        "toggleSessionNamedFilter" => "app.session.toggleNamedFilter",
        "externalEditor" => "app.editor.external",
        "followUp" => "app.message.followUp",
        "dequeue" => "app.message.dequeue",
        "pasteImage" => "app.clipboard.pasteImage",
        "newSession" => "app.session.new",
        "tree" => "app.session.tree",
        "fork" => "app.session.fork",
        "resume" => "app.session.resume",
        "treeFoldOrUp" => "app.tree.foldOrUp",
        "treeUnfoldOrDown" => "app.tree.unfoldOrDown",
        "treeEditLabel" => "app.tree.editLabel",
        "treeToggleLabelTimestamp" => "app.tree.toggleLabelTimestamp",
        "toggleSessionPath" => "app.session.togglePath",
        "toggleSessionSort" => "app.session.toggleSort",
        "renameSession" => "app.session.rename",
        "deleteSession" => "app.session.delete",
        "deleteSessionNoninvasive" => "app.session.deleteNoninvasive",
        other => other,
    }
}

pub fn format_key_display(key: &str) -> String {
    key.split('+')
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "ctrl" => "Ctrl".to_string(),
            "shift" => "Shift".to_string(),
            "alt" => "Alt".to_string(),
            "super" => "Super".to_string(),
            "escape" | "esc" => "Esc".to_string(),
            "enter" | "return" => "Enter".to_string(),
            "tab" => "Tab".to_string(),
            "space" => "Space".to_string(),
            "backspace" => "Backspace".to_string(),
            "delete" => "Delete".to_string(),
            "pageup" => "PageUp".to_string(),
            "pagedown" => "PageDown".to_string(),
            "home" => "Home".to_string(),
            "end" => "End".to_string(),
            "up" => "Up".to_string(),
            "down" => "Down".to_string(),
            "left" => "Left".to_string(),
            "right" => "Right".to_string(),
            other if other.len() == 1 => other.to_ascii_uppercase(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn normalize_key_token(raw: &str) -> String {
    raw.trim()
        .split('+')
        .map(|part| match part.trim().to_ascii_lowercase().as_str() {
            "control" => "ctrl".to_string(),
            "meta" | "opt" | "option" => "alt".to_string(),
            "esc" => "escape".to_string(),
            "return" => "enter".to_string(),
            other => other.to_string(),
        })
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("+")
}

fn parse_binding_value(val: &Value) -> Option<Vec<String>> {
    match val {
        Value::String(s) => {
            let k = normalize_key_token(s);
            if k.is_empty() {
                Some(Vec::new())
            } else {
                Some(vec![k])
            }
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = normalize_key_token(item.as_str()?);
                if !s.is_empty() && !out.contains(&s) {
                    out.push(s);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn detect_windows_keybindings() -> bool {
    if cfg!(windows) {
        return true;
    }
    if cfg!(target_os = "linux") {
        let wsl_name = std::env::var("WSL_DISTRO_NAME")
            .ok()
            .is_some_and(|v| !v.is_empty());
        let wsl_interop = std::env::var("WSL_INTEROP")
            .ok()
            .is_some_and(|v| !v.is_empty());
        return wsl_name || wsl_interop;
    }
    false
}

fn default_keybindings_path() -> Option<PathBuf> {
    Some(metis_sys::resolve_agent_dir()?.join("keybindings.json"))
}

fn base_defaults(
    windows_keybindings: bool,
    native_win32: bool,
    darwin: bool,
) -> Vec<(&'static str, &'static [&'static str])> {
    let suspend_keys: &'static [&'static str] = if native_win32 { &[] } else { &["ctrl+z"] };
    let undo_keys: &'static [&'static str] = if native_win32 {
        &["ctrl+z"]
    } else if windows_keybindings {
        &["alt+z", "ctrl+-", "ctrl+_"]
    } else {
        &["ctrl+-", "ctrl+_"]
    };
    let cycle_back_keys: &'static [&'static str] = if windows_keybindings {
        &["alt+p"]
    } else {
        &["shift+ctrl+p"]
    };
    let follow_up_keys: &'static [&'static str] = if windows_keybindings {
        &["ctrl+q", "alt+enter"]
    } else {
        &["alt+enter"]
    };
    let dequeue_keys: &'static [&'static str] = if windows_keybindings {
        &["alt+q", "alt+up"]
    } else {
        &["alt+up"]
    };
    let paste_keys: &'static [&'static str] = if windows_keybindings {
        &["alt+v", "ctrl+v"]
    } else {
        &["ctrl+v"]
    };
    let prev_prompt_keys: &'static [&'static str] = if windows_keybindings {
        &["ctrl+up", "ctrl+shift+up"]
    } else {
        &["ctrl+shift+up", "ctrl+up"]
    };
    let next_prompt_keys: &'static [&'static str] = if windows_keybindings {
        &["ctrl+down", "ctrl+shift+down"]
    } else {
        &["ctrl+shift+down", "ctrl+down"]
    };
    let search_keys: &'static [&'static str] = if windows_keybindings {
        &["ctrl+f", "ctrl+shift+f"]
    } else {
        &["ctrl+shift+f"]
    };
    let fold_keys: &'static [&'static str] = if darwin {
        &["alt+left", "ctrl+left"]
    } else {
        &["ctrl+left", "alt+left"]
    };
    let unfold_keys: &'static [&'static str] = if darwin {
        &["alt+right", "ctrl+right"]
    } else {
        &["ctrl+right", "alt+right"]
    };

    vec![
        ("tui.editor.cursorUp", &["up"]),
        ("tui.editor.cursorDown", &["down"]),
        ("tui.editor.historyPrevious", &[]),
        ("tui.editor.historyNext", &[]),
        ("tui.editor.cursorLeft", &["left", "ctrl+b"]),
        ("tui.editor.cursorRight", &["right", "ctrl+f"]),
        ("tui.editor.cursorWordLeft", &["alt+left", "ctrl+left", "alt+b"]),
        ("tui.editor.cursorWordRight", &["alt+right", "ctrl+right", "alt+f"]),
        ("tui.editor.cursorLineStart", &["home", "ctrl+a"]),
        ("tui.editor.cursorLineEnd", &["end", "ctrl+e"]),
        ("tui.editor.jumpForward", &["ctrl+]"]),
        ("tui.editor.jumpBackward", &["ctrl+alt+]"]),
        ("tui.editor.pageUp", &["pageup", "ctrl+pageup"]),
        ("tui.editor.pageDown", &["pagedown", "ctrl+pagedown"]),
        ("tui.editor.deleteCharBackward", &["backspace", "shift+backspace"]),
        ("tui.editor.deleteCharForward", &["delete", "shift+delete", "ctrl+d"]),
        ("tui.editor.deleteWordBackward", &["ctrl+w", "alt+backspace"]),
        ("tui.editor.deleteWordForward", &["alt+d", "alt+delete"]),
        ("tui.editor.deleteToLineStart", &["ctrl+u"]),
        ("tui.editor.deleteToLineEnd", &["ctrl+k"]),
        ("tui.editor.yank", &["ctrl+y"]),
        ("tui.editor.yankPop", &["alt+y"]),
        ("tui.editor.undo", undo_keys),
        ("tui.editor.redo", &["ctrl+shift+z"]),
        ("tui.input.newLine", &["shift+enter", "ctrl+j"]),
        ("tui.input.submit", &["enter"]),
        ("tui.input.tab", &["tab"]),
        ("tui.input.copy", &["ctrl+c"]),
        ("tui.select.up", &["up"]),
        ("tui.select.down", &["down"]),
        ("tui.select.pageUp", &["pageup"]),
        ("tui.select.pageDown", &["pagedown"]),
        ("tui.select.confirm", &["enter"]),
        ("tui.select.cancel", &["escape", "ctrl+c"]),
        ("tui.altScreen.pageUp", &["pageup"]),
        ("tui.altScreen.pageDown", &["pagedown"]),
        ("tui.altScreen.halfPageUp", &[]),
        ("tui.altScreen.halfPageDown", &[]),
        ("tui.altScreen.lineUp", &[]),
        ("tui.altScreen.lineDown", &[]),
        ("tui.altScreen.previousPrompt", prev_prompt_keys),
        ("tui.altScreen.nextPrompt", next_prompt_keys),
        ("tui.altScreen.search", search_keys),
        ("tui.altScreen.searchNext", &["enter", "ctrl+g"]),
        ("tui.altScreen.searchPrevious", &["shift+enter", "ctrl+shift+g"]),
        ("tui.altScreen.searchClose", &["escape"]),
        ("tui.altScreen.top", &["ctrl+home"]),
        ("tui.altScreen.bottom", &["ctrl+end"]),
        ("app.interrupt", &["escape"]),
        ("app.clear", &["ctrl+c"]),
        ("app.exit", &["ctrl+d"]),
        ("app.suspend", suspend_keys),
        ("app.thinking.cycle", &["shift+tab"]),
        ("app.thinking.save", &["ctrl+s"]),
        ("app.model.cycleForward", &["ctrl+p"]),
        ("app.model.cycleBackward", cycle_back_keys),
        ("app.model.select", &["ctrl+l"]),
        ("app.tools.expand", &["ctrl+o"]),
        ("app.thinking.toggle", &["ctrl+t"]),
        ("app.session.toggleNamedFilter", &["ctrl+n"]),
        ("app.editor.external", &["ctrl+g"]),
        ("app.message.copy", &["ctrl+x"]),
        ("app.message.followUp", follow_up_keys),
        ("app.message.dequeue", dequeue_keys),
        ("app.clipboard.pasteImage", paste_keys),
        ("app.session.new", &[]),
        ("app.session.tree", &[]),
        ("app.session.fork", &[]),
        ("app.session.resume", &[]),
        ("app.tree.foldOrUp", fold_keys),
        ("app.tree.unfoldOrDown", unfold_keys),
        ("app.tree.editLabel", &["shift+l"]),
        ("app.tree.toggleLabelTimestamp", &["shift+t"]),
        ("app.session.togglePath", &["ctrl+p"]),
        ("app.session.toggleSort", &["ctrl+s"]),
        ("app.session.rename", &["ctrl+r"]),
        ("app.session.delete", &["ctrl+d"]),
        ("app.session.deleteNoninvasive", &["ctrl+backspace"]),
        ("app.models.save", &["ctrl+s"]),
        ("app.models.enableAll", &["ctrl+a"]),
        ("app.models.clearAll", &["ctrl+x"]),
        ("app.models.toggleProvider", &["ctrl+p"]),
        ("app.models.reorderUp", &["alt+up"]),
        ("app.models.reorderDown", &["alt+down"]),
        ("app.tree.filter.default", &["ctrl+d"]),
        ("app.tree.filter.noTools", &["ctrl+t"]),
        ("app.tree.filter.userOnly", &["ctrl+u"]),
        ("app.tree.filter.labeledOnly", &["ctrl+l"]),
        ("app.tree.filter.all", &["ctrl+a"]),
        ("app.tree.filter.cycleForward", &["ctrl+o"]),
        ("app.tree.filter.cycleBackward", &["shift+ctrl+o"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbinds_empty_array_and_applies_canonical_and_legacy_names() {
        let raw = r#"{
            "tui.editor.undo": "ctrl+z",
            "app.suspend": [],
            "cycleThinkingLevel": "alt+t",
            "app.session.new": ["ctrl+shift+n"]
        }"#;
        let kb = KeybindingsConfig::from_json_str(raw, false, false, false);
        let ctx = KeyContext::new(false, false);

        assert!(!kb.matches("app.suspend", "\x1a", ctx));
        assert!(kb.matches("tui.editor.undo", "\x1a", ctx));
        assert!(!kb.matches("app.thinking.cycle", "\x1b[Z", ctx));
        assert!(kb.matches("app.thinking.cycle", "\x1bt", ctx));
        assert!(kb.matches("cycleThinkingLevel", "\x1bt", ctx));
        assert_eq!(kb.keys_for("app.session.new"), &["ctrl+shift+n".to_string()]);
        assert_eq!(kb.display_keys("app.suspend"), "(unbound)");
    }

    #[test]
    fn canonical_name_takes_precedence_over_legacy_alias_in_same_file() {
        let raw = r#"{
            "cycleThinkingLevel": "alt+x",
            "app.thinking.cycle": "alt+y"
        }"#;
        let kb = KeybindingsConfig::from_json_str(raw, false, false, false);
        assert_eq!(kb.keys_for("app.thinking.cycle"), &["alt+y".to_string()]);
        assert_eq!(kb.load_error(), None);
    }

    #[test]
    fn invalid_keybindings_json_records_load_error_and_keeps_defaults() {
        let bad = KeybindingsConfig::from_json_str("{ not valid", false, false, false);
        assert!(bad.load_error().is_some_and(|m| m.contains("Invalid keybindings file")));
        assert_eq!(bad.keys_for("app.interrupt"), &["escape".to_string()]);

        let non_obj = KeybindingsConfig::from_json_str("[]", false, false, false);
        assert!(non_obj.load_error().is_some_and(|m| m.contains("expected a JSON object")));
        assert_eq!(non_obj.keys_for("app.interrupt"), &["escape".to_string()]);
    }
}
