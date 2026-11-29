//! Best-effort OS audio integration.
//!
//! Volume control goes through `wpctl` (PipeWire). The notification cue is a
//! short WAV file: overlayd loads an installed replacement when one exists and
//! otherwise falls back to the copy embedded in the binary at compile time.
//! Playback runs on a short-lived helper thread so spawning and waiting for an
//! audio player can never stall the Wayland event loop or the toast animation.
//! Failures are logged and ignored so a system without an audio server keeps
//! the overlay working.

use std::borrow::Cow;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Volume level 0..=100.
pub type Volume = i32;

/// Bundled chime used when no installed replacement is found.
const EMBEDDED_NOTIFICATION_WAV: &[u8] = include_bytes!("../assets/notification.wav");
/// Reject absurdly large "installed" files before loading them into memory.
const MAX_WAV_BYTES: usize = 16 * 1024 * 1024;

/// Notification cue selector. Playback itself is detached from the event loop.
pub struct NotificationSound {
    wav: Cow<'static, [u8]>,
}

impl Default for NotificationSound {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationSound {
    pub fn new() -> Self {
        let (wav, source) = load_notification_wav();
        if std::env::var_os("OVERLAYD_DEBUG").is_some() {
            eprintln!("overlayd: audio: notification sound source: {source}");
        }
        Self { wav }
    }

    /// Hand the cue to a helper thread and return immediately.
    pub fn play(&self) {
        let wav = self.wav.to_vec();
        if let Err(e) = std::thread::Builder::new()
            .name("overlayd-sound".into())
            .spawn(move || play_blocking(&wav))
        {
            eprintln!("overlayd: audio: cannot start sound thread: {e}");
        }
    }
}

/// Run the player to completion off the event loop.
fn play_blocking(wav: &[u8]) {
    if play_stdin_player("pw-play", &["--volume=0.5", "-"], wav) {
        return;
    }
    // paplay reads stdin when no file argument is supplied.
    if play_stdin_player("paplay", &["--volume=32768"], wav) {
        return;
    }
    match Command::new("canberra-gtk-play")
        .arg("-i")
        .arg("message")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!("overlayd: audio: canberra-gtk-play exited {status:?}"),
        Err(e) => eprintln!(
            "overlayd: audio: no notification sound player available ({e}); tried pw-play, paplay, canberra-gtk-play"
        ),
    }
}

/// Spawn a player, stream `wav` to its stdin, and wait for it to finish.
/// Returns true only when the player exited successfully.
fn play_stdin_player(program: &str, args: &[&str], wav: &[u8]) -> bool {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let wrote = child
        .stdin
        .take()
        .map(|mut stdin| stdin.write_all(wav).is_ok())
        .unwrap_or(false);
    if !wrote {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    match child.wait() {
        Ok(status) if status.success() => true,
        Ok(status) => {
            if std::env::var_os("OVERLAYD_DEBUG").is_some() {
                eprintln!("overlayd: audio: {program} exited {status:?}");
            }
            false
        }
        Err(e) => {
            eprintln!("overlayd: audio: {program} wait failed: {e}");
            false
        }
    }
}

/// Candidate locations for a replaceable, installed notification WAV.
/// The first readable valid file wins; otherwise the embedded copy is used.
fn notification_sound_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("notification.wav"));
        }
    }
    paths.push(PathBuf::from("/usr/share/overlayd/notification.wav"));
    paths
}

/// Minimal sanity check before handing bytes to an external player.
fn valid_wav(bytes: &[u8]) -> bool {
    bytes.len() >= 44 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

/// Select the installed WAV, falling back to the embedded default.
fn load_notification_wav() -> (Cow<'static, [u8]>, String) {
    for path in notification_sound_paths() {
        match std::fs::read(&path) {
            Ok(bytes) if bytes.len() <= MAX_WAV_BYTES && valid_wav(&bytes) => {
                return (Cow::Owned(bytes), path.display().to_string());
            }
            Ok(bytes) if bytes.len() > MAX_WAV_BYTES => eprintln!(
                "overlayd: audio: ignoring oversized notification WAV {}",
                path.display()
            ),
            Ok(_) => eprintln!(
                "overlayd: audio: ignoring invalid notification WAV {}",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!(
                "overlayd: audio: cannot read notification WAV {}: {e}",
                path.display()
            ),
        }
    }
    (
        Cow::Borrowed(EMBEDDED_NOTIFICATION_WAV),
        "embedded default".to_string(),
    )
}

/// Run `wpctl get-volume <id>` and return its first output line.
/// Expected: "Volume: 0.50" or "Volume: 0.50 [MUTED]".
fn get_volume_line(id: u32) -> Option<String> {
    let out = Command::new("wpctl")
        .arg("get-volume")
        .arg(id.to_string())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().map(str::to_owned)
}

/// Run `wpctl get-volume <id>` and return the parsed 0..=100 level, or None.
fn get_volume_for_sink(id: u32) -> Option<Volume> {
    let line = get_volume_line(id)?;
    let value = line.split_whitespace().nth(1)?.parse::<f32>().ok()?;
    Some((value * 100.0).round() as Volume)
}

/// Return the default sink's node id by parsing `wpctl status`.
fn default_sink_id() -> Option<u32> {
    let out = Command::new("wpctl").arg("status").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut in_audio = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "Audio" {
            in_audio = true;
            continue;
        }
        if in_audio && trimmed.starts_with("└─") {
            // past the audio section
            break;
        }
        if in_audio && trimmed.starts_with("│  *") {
            // "│  *   53. Starship/... [vol: 0.15]" → sink id is 53
            let rest = trimmed.trim_start_matches("│  *").trim();
            let id: u32 = rest.split('.').next()?.trim().parse().ok()?;
            return Some(id);
        }
    }
    None
}

/// Current OS volume level of the default sink, 0..=100. None on failure.
pub fn get_volume() -> Option<Volume> {
    let id = default_sink_id()?;
    get_volume_for_sink(id)
}

/// Whether the default sink is muted. None when PipeWire is unavailable.
pub fn is_muted() -> Option<bool> {
    let id = default_sink_id()?;
    Some(line_is_muted(&get_volume_line(id)?))
}

/// Parse the `[MUTED]` marker from a `wpctl get-volume` line.
fn line_is_muted(line: &str) -> bool {
    line.to_ascii_lowercase().contains("muted")
}

/// Set the default sink's mute state. Best-effort.
pub fn set_mute(muted: bool) {
    let id = match default_sink_id() {
        Some(id) => id,
        None => {
            eprintln!("overlayd: audio: no default sink found");
            return;
        }
    };
    let value = if muted { "1" } else { "0" };
    let status = Command::new("wpctl")
        .arg("set-mute")
        .arg(id.to_string())
        .arg(value)
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!("overlayd: audio: wpctl set-mute exited {s:?}"),
        Err(e) => eprintln!("overlayd: audio: wpctl set-mute error: {e}"),
    }
}

/// Flip the default sink's mute state and return the new state.
pub fn toggle_mute() -> Option<bool> {
    let muted = is_muted()?;
    set_mute(!muted);
    Some(!muted)
}

/// Set the default sink volume to `level` (0..=100). Best-effort.
pub fn set_volume(level: Volume) {
    let level = level.clamp(0, 100);
    let id = match default_sink_id() {
        Some(id) => id,
        None => {
            eprintln!("overlayd: audio: no default sink found");
            return;
        }
    };
    let frac = level as f32 / 100.0;
    let status = Command::new("wpctl")
        .arg("set-volume")
        .arg(id.to_string())
        .arg(format!("{frac:.2}"))
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!("overlayd: audio: wpctl set-volume exited {s:?}"),
        Err(e) => eprintln!("overlayd: audio: wpctl set-volume error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_notification_wav_is_well_formed() {
        let wav = EMBEDDED_NOTIFICATION_WAV;
        assert!(valid_wav(wav));
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(wav.len(), 44 + data_len);
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
    }

    #[test]
    fn valid_wav_rejects_garbage() {
        assert!(!valid_wav(b"not a wav"));
        assert!(!valid_wav(&[0u8; 64]));
    }

    #[test]
    fn parses_wpctl_mute_marker() {
        assert!(!line_is_muted("Volume: 0.36"));
        assert!(line_is_muted("Volume: 0.36 [MUTED]"));
        assert!(line_is_muted("Volume: 0.36 [muted]"));
    }
}
