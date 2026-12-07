mod runtime;
mod state;

use std::io;
use std::time::{Duration, Instant};

use metis_tui_protocol::{Message, WireEnvelope};
use metis_tui_tty::writer::EnvLookup;
use metis_tui_visual::{
    CLIPBOARD_SINK_ENV, ClipboardError, OSC52_MAX_RAW_BYTES, Osc52Target, format_osc52,
    write_atomic_sink,
};
use metis_tui_widgets::ExternalEditTarget;

pub use runtime::{process_stdin_events, run_tui};
pub use state::AppState;

pub const ENV_METIS_CLIPBOARD_SINK: &str = CLIPBOARD_SINK_ENV;
pub const MAX_OSC52_RAW_BYTES: usize = OSC52_MAX_RAW_BYTES;

#[derive(Debug, Clone, PartialEq)]
pub enum AppCommand {
    SendEnvelope(Box<WireEnvelope>),
    OpenExternalEditor,
    OpenExternalEditorForQuestionnaire {
        target: ExternalEditTarget,
        initial_value: String,
    },
    Suspend,
    CopyToClipboard(String),
    PasteFromClipboard,
    WriteTerminalRaw(String),
    SetTitle(String),
    OpenUrl(String),
    RefreshGitChanges,
    QuerySearchDaemon { query: String, limit: u32 },
    LoadTurnImages {
        local_entry_id: String,
        images: Vec<(u32, std::path::PathBuf)>,
    },
    LocalBootResumeSelect {
        session_path: std::path::PathBuf,
        session_cwd: Option<String>,
    },
    LocalBootResumeScope {
        scope: metis_tui_widgets::ResumeScope,
    },
    LocalBootResumeDelete {
        session_path: std::path::PathBuf,
    },
    Hibernate,
    Quit { exit_dump: bool },
}

impl AppCommand {
    pub fn control(id: Option<String>, message: Message) -> Self {
        Self::SendEnvelope(Box::new(WireEnvelope::control(id, None, message)))
    }
}

/// Shortens any longer pending deadline whenever a faster animation starts, and clears to `None`
/// when completely idle (zero idle timers).
pub fn clamp_animation_deadline(
    existing: Option<Instant>,
    now: Instant,
    interval: Option<Duration>,
) -> Option<Instant> {
    let candidate = now + interval?;
    Some(existing.map_or(candidate, |prev| prev.min(candidate)))
}

pub fn detect_kitty_graphics(env: &impl EnvLookup) -> bool {
    if let Some(val) = env.get("METIS_KITTY_GRAPHICS") {
        return matches!(val.as_str(), "1" | "true" | "on");
    }
    if env.get("KITTY_WINDOW_ID").is_some()
        || env.get("GHOSTTY_RESOURCES_DIR").is_some()
        || env.get("WEZTERM_PANE").is_some()
    {
        return true;
    }
    let term_prog = env.get("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
    if matches!(term_prog.as_str(), "kitty" | "ghostty" | "wezterm") {
        return true;
    }
    let term = env.get("TERM").unwrap_or_default().to_ascii_lowercase();
    term.contains("kitty") || term.contains("ghostty")
}

pub fn copy_to_clipboard(
    text: &str,
    env: &impl EnvLookup,
    write_raw: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(sink_path) = env.get(ENV_METIS_CLIPBOARD_SINK)
        && !sink_path.trim().is_empty()
    {
        return write_atomic_sink(std::path::Path::new(&sink_path), text).map_err(clipboard_err_to_io);
    }
    let target = if env.get("TMUX").is_some() {
        Osc52Target::TmuxPassthrough
    } else if env.get("STY").is_some() {
        Osc52Target::ScreenPassthrough
    } else {
        Osc52Target::Direct
    };
    let seq = format_osc52(text, target).map_err(clipboard_err_to_io)?;
    write_raw(seq.as_bytes())
}

fn clipboard_err_to_io(err: ClipboardError) -> io::Error {
    let kind = match err {
        ClipboardError::PayloadTooLarge { .. } => io::ErrorKind::InvalidInput,
        ClipboardError::Unavailable(_) => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, err.to_string())
}
