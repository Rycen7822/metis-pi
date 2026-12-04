//! Translation bridge between `metis-tui-tty` terminal sequences/mouse events and
//! `metis-tui-widgets` normalized `KeyEvent`/`MouseEvent` types.

use metis_tui_tty::keys::{KeyContext, decode_printable_key, parse_key};
use metis_tui_tty::mouse::{MouseAction, MouseButton as TtyMouseButton, MouseEvent as TtyMouseEvent};
use metis_tui_widgets::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton as WidgetMouseButton, MouseEvent as WidgetMouseEvent,
    MouseKind,
};

/// Convert a decoded `metis-tui-tty` input sequence into a `metis-tui-widgets::KeyEvent`.
pub fn tty_seq_to_widget_key(seq: &str, ctx: KeyContext) -> Option<KeyEvent> {
    if seq.is_empty() {
        return None;
    }

    // Preserve literal legacy ESC+<letter> Alt chords (e.g. Alt+P in BtwPanel, Alt+W/Q/E/R in
    // BackgroundShellWidget) before `parse_key`'s readline `alt+up`/`alt+down` aliases.
    let raw_bytes = seq.as_bytes();
    if !ctx.kitty_active
        && raw_bytes.len() == 2
        && raw_bytes[0] == 0x1b
        && raw_bytes[1].is_ascii_lowercase()
    {
        return Some(KeyEvent::new(
            KeyCode::Char(raw_bytes[1] as char),
            KeyModifiers::ALT,
        ));
    }

    if let Some(id) = parse_key(seq, ctx)
        && let Some(ev) = parse_key_id_to_widget_key(&id, seq)
    {
        return Some(ev);
    }

    if let Some(ch) = decode_printable_key(seq) {
        return Some(KeyEvent::char(ch));
    }

    let mut chars = seq.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return None;
    };
    if ch.is_control() {
        None
    } else {
        Some(KeyEvent::char(ch))
    }
}

fn parse_key_id_to_widget_key(id: &str, raw_seq: &str) -> Option<KeyEvent> {
    let mut modifiers = KeyModifiers::NONE;
    let mut rest = id;
    loop {
        if let Some(r) = rest.strip_prefix("ctrl+") {
            modifiers.ctrl = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("alt+") {
            modifiers.alt = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("shift+") {
            modifiers.shift = true;
            rest = r;
        } else {
            break;
        }
    }

    // Preserve shifted printable symbols/uppercase when no Ctrl/Alt modifier is held.
    if !modifiers.ctrl && !modifiers.alt && modifiers.shift {
        if rest == "tab" {
            return Some(KeyEvent::named(KeyCode::BackTab));
        }
        if let Some(ch) = decode_printable_key(raw_seq) {
            return Some(KeyEvent::new(KeyCode::Char(ch), modifiers));
        }
    }

    let code = match rest {
        "escape" => KeyCode::Esc,
        "enter" => KeyCode::Enter,
        "tab" => {
            if modifiers.shift {
                modifiers.shift = false;
                KeyCode::BackTab
            } else {
                KeyCode::Tab
            }
        }
        "backspace" => KeyCode::Backspace,
        "delete" => KeyCode::Delete,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageUp" => KeyCode::PageUp,
        "pageDown" => KeyCode::PageDown,
        "space" => KeyCode::Char(' '),
        other => {
            let mut chars = other.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return None;
            };
            if modifiers.shift && !modifiers.ctrl && !modifiers.alt && ch.is_ascii_lowercase() {
                KeyCode::Char(ch.to_ascii_uppercase())
            } else {
                KeyCode::Char(ch)
            }
        }
    };

    Some(KeyEvent::new(code, modifiers))
}

/// Convert a `metis-tui-tty` mouse event into a `metis-tui-widgets::MouseEvent`.
pub fn tty_mouse_to_widget_mouse(
    ev: TtyMouseEvent,
    kind_override: Option<MouseKind>,
) -> WidgetMouseEvent {
    let kind = kind_override.unwrap_or(match ev.action {
        MouseAction::Press => MouseKind::Press,
        MouseAction::Release => MouseKind::Release,
        MouseAction::Drag => MouseKind::Drag,
        MouseAction::Move => MouseKind::Move,
        MouseAction::WheelUp => MouseKind::WheelUp,
        MouseAction::WheelDown => MouseKind::WheelDown,
        MouseAction::WheelLeft | MouseAction::WheelRight => MouseKind::Move,
    });
    let button = match ev.button {
        TtyMouseButton::Left => WidgetMouseButton::Left,
        TtyMouseButton::Middle => WidgetMouseButton::Middle,
        TtyMouseButton::Right => WidgetMouseButton::Right,
        TtyMouseButton::None => WidgetMouseButton::None,
    };
    let modifiers = KeyModifiers {
        ctrl: ev.modifiers.ctrl,
        alt: ev.modifiers.alt,
        shift: ev.modifiers.shift,
    };
    WidgetMouseEvent {
        kind,
        button,
        x: ev.x,
        y: ev.y,
        modifiers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_common_keys_modifiers_and_unicode() {
        let ctx = KeyContext::new(false, false);
        assert_eq!(tty_seq_to_widget_key("\x1b", ctx), Some(KeyEvent::named(KeyCode::Esc)));
        assert_eq!(tty_seq_to_widget_key("\r", ctx), Some(KeyEvent::named(KeyCode::Enter)));
        assert_eq!(tty_seq_to_widget_key("\x1b[Z", ctx), Some(KeyEvent::named(KeyCode::BackTab)));
        assert_eq!(tty_seq_to_widget_key("\x1d", ctx), Some(KeyEvent::ctrl(']')));
        assert_eq!(tty_seq_to_widget_key("\x1bw", ctx), Some(KeyEvent::alt('w')));
        assert_eq!(tty_seq_to_widget_key("L", ctx), Some(KeyEvent::char('L')));
        assert_eq!(tty_seq_to_widget_key("中", ctx), Some(KeyEvent::char('中')));
        assert_eq!(
            tty_seq_to_widget_key("\x1b[102;6u", KeyContext::new(true, false)),
            Some(KeyEvent::ctrl_shift('f'))
        );
    }
}
