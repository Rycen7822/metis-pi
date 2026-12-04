//! Linux & WSL clipboard backends (Wayland, X11, warmed PowerShell STA bridge).

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine as _;

use crate::kitty_image::{
    ImageDecodeLimits, ImageDimensions, ImageFormatKind, transcode_to_png, validate_image_budget,
};

use super::{
    ClipboardEnv, ClipboardError, encode_powershell_command, prepare_clip_exe_input,
    run_stdin_tool, run_stdout_tool,
};

pub(super) const WSL_WARM_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
try {
  Add-Type -AssemblyName System.Windows.Forms
  [Console]::Out.Write('R')
  [Console]::Out.Flush()
  while ($null -ne ($line = [Console]::ReadLine())) {
    $text = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($line))
    if ($text.Length -eq 0) {
      $cleared = $false
      for ($i = 0; $i -lt 10; $i++) {
        try { [System.Windows.Forms.Clipboard]::Clear(); $cleared = $true; break }
        catch { Start-Sleep -Milliseconds 5 }
      }
      if (-not $cleared) { throw 'clipboard clear failed' }
    } else {
      [System.Windows.Forms.Clipboard]::SetDataObject($text, $true, 10, 5)
    }
    [Console]::Out.Write('K')
    [Console]::Out.Flush()
  }
} catch {
  exit 1
}
"#;

pub(super) const WSL_IMAGE_PASTE_PS_SCRIPT: &str = "\
$ErrorActionPreference = 'Stop'; \
Add-Type -AssemblyName System.Drawing; \
Add-Type -AssemblyName System.Windows.Forms; \
$img = [System.Windows.Forms.Clipboard]::GetImage(); \
if ($null -eq $img) { exit 1 }; \
$ms = New-Object System.IO.MemoryStream; \
$img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
$ms.WriteTo([Console]::OpenStandardOutput())";

/// Reusable warmed Windows PowerShell STA clipboard writer for fast WSL copies.
pub(super) struct WslClipboardBridge {
    child: Child,
    stdin: Option<ChildStdin>,
    acks: mpsc::Receiver<u8>,
    ready: bool,
}

impl WslClipboardBridge {
    pub(super) fn spawn() -> Result<Self, ClipboardError> {
        let encoded = encode_powershell_command(WSL_WARM_PS_SCRIPT);
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-STA", "-EncodedCommand", &encoded])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ClipboardError::Unavailable(format!("powershell.exe: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ClipboardError::Unavailable("missing powershell stdin".to_string()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| ClipboardError::Unavailable("missing powershell stdout".to_string()))?;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut byte = [0u8; 1];
            while stdout.read_exact(&mut byte).is_ok() {
                if tx.send(byte[0]).is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            child,
            stdin: Some(stdin),
            acks: rx,
            ready: false,
        })
    }

    pub(super) fn copy(&mut self, text: &str, timeout: Duration) -> Result<(), ClipboardError> {
        let deadline = Instant::now() + timeout;
        if !self.ready {
            let rem = deadline.saturating_duration_since(Instant::now());
            match self.acks.recv_timeout(rem) {
                Ok(b'R') => self.ready = true,
                _ => return Err(ClipboardError::Unavailable("WSL bridge ready timeout".to_string())),
            }
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| ClipboardError::Unavailable("WSL bridge closed".to_string()))?;
        writeln!(stdin, "{b64}")
            .and_then(|()| stdin.flush())
            .map_err(|e| ClipboardError::Io(format!("WSL bridge write: {e}")))?;

        let rem = deadline.saturating_duration_since(Instant::now());
        match self.acks.recv_timeout(rem) {
            Ok(b'K') => Ok(()),
            _ => Err(ClipboardError::Unavailable("WSL bridge ack timeout".to_string())),
        }
    }
}

impl Drop for WslClipboardBridge {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) fn wsl_copy_fallback(text: &str, timeout: Duration) -> Result<(), ClipboardError> {
    if let Some(clip_in) = prepare_clip_exe_input(text)
        && run_stdin_tool("clip.exe", &[], clip_in.as_bytes(), Duration::from_secs(1)).is_ok()
    {
        return Ok(());
    }
    let script = "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; \
                  $ErrorActionPreference = 'Stop'; \
                  $text = [Console]::In.ReadToEnd(); Set-Clipboard -Value $text";
    run_stdin_tool(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", script],
        text.as_bytes(),
        timeout,
    )
}

pub(super) fn wayland_copy(text: &str) -> Result<(), ClipboardError> {
    run_stdin_tool("wl-copy", &[], text.as_bytes(), Duration::from_secs(2))
}

pub(super) fn x11_copy(text: &str) -> Result<(), ClipboardError> {
    run_stdin_tool(
        "xclip",
        &["-selection", "clipboard", "-i"],
        text.as_bytes(),
        Duration::from_secs(2),
    )
    .or_else(|_| {
        run_stdin_tool(
            "xsel",
            &["--clipboard", "--input"],
            text.as_bytes(),
            Duration::from_secs(2),
        )
    })
}

pub(super) fn read_text(env: &ClipboardEnv) -> Result<String, ClipboardError> {
    if env.is_wsl && !(env.is_ssh && env.has_x11) {
        let script = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Get-Clipboard -Raw";
        if let Ok(bytes) = run_stdout_tool(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", script],
            Duration::from_secs(4),
        ) {
            let s = String::from_utf8_lossy(&bytes).into_owned();
            let cleaned = s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n')).unwrap_or(&s);
            return Ok(cleaned.to_string());
        }
    }
    if env.has_wayland
        && let Ok(bytes) = run_stdout_tool("wl-paste", &["--no-newline"], Duration::from_secs(2))
    {
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    if env.has_x11 {
        let bytes = run_stdout_tool(
            "xclip",
            &["-selection", "clipboard", "-o"],
            Duration::from_secs(2),
        )
        .or_else(|_| {
            run_stdout_tool("xsel", &["--clipboard", "--output"], Duration::from_secs(2))
        })?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    Err(ClipboardError::Unavailable("no Linux/WSL clipboard paste tool available".to_string()))
}

pub(super) fn read_image_png(
    env: &ClipboardEnv,
    limits: &ImageDecodeLimits,
) -> Result<(Vec<u8>, ImageDimensions), ClipboardError> {
    // Prioritize Windows host clipboard on WSL (unless X11 is forwarded over SSH),
    // falling through cleanly to Wayland/X11 if absent.
    if env.is_wsl
        && !(env.is_ssh && env.has_x11)
        && let Ok(data) = run_stdout_tool(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-STA", "-Command", WSL_IMAGE_PASTE_PS_SCRIPT],
            Duration::from_secs(5),
        )
        && let Ok((_, dims)) = validate_image_budget(&data, Some(ImageFormatKind::Png), limits)
    {
        return Ok((data, dims));
    }
    if env.has_wayland
        && let Ok(types_raw) = run_stdout_tool("wl-paste", &["--list-types"], Duration::from_secs(2))
    {
        let types = String::from_utf8_lossy(&types_raw);
        if let Some((mime, fmt)) = pick_image_mime(&types)
            && let Ok(data) = run_stdout_tool("wl-paste", &["--type", mime], Duration::from_secs(4))
            && let Ok(result) = transcode_to_png(&data, Some(fmt), limits)
        {
            return Ok(result);
        }
    }
    if env.has_x11
        && let Ok(targets_raw) = run_stdout_tool(
            "xclip",
            &["-selection", "clipboard", "-t", "TARGETS", "-o"],
            Duration::from_secs(2),
        )
    {
        let targets = String::from_utf8_lossy(&targets_raw);
        if let Some((mime, fmt)) = pick_image_mime(&targets)
            && let Ok(data) = run_stdout_tool(
                "xclip",
                &["-selection", "clipboard", "-t", mime, "-o"],
                Duration::from_secs(4),
            )
            && let Ok(result) = transcode_to_png(&data, Some(fmt), limits)
        {
            return Ok(result);
        }
    }
    Err(ClipboardError::NoContent)
}

fn pick_image_mime(list: &str) -> Option<(&'static str, ImageFormatKind)> {
    let candidates = [
        ("image/png", ImageFormatKind::Png),
        ("image/jpeg", ImageFormatKind::Jpeg),
        ("image/webp", ImageFormatKind::Webp),
        ("image/gif", ImageFormatKind::Gif),
    ];
    for (mime, fmt) in candidates {
        if list.lines().any(|l| l.trim().eq_ignore_ascii_case(mime)) {
            return Some((mime, fmt));
        }
    }
    None
}
