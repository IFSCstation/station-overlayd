//! Best-effort OS audio integration.
//!
//! Volume control goes through `wpctl` (PipeWire). Notification sounds are a
//! tiny generated WAV streamed to `pw-play` (or `paplay`/`canberra-gtk-play`
//! as fallbacks). Every operation is best-effort: failures are logged and
//! ignored so a system without an audio server keeps the overlay working.

use std::io::Write;
use std::process::{Child, Command, Stdio};

/// Volume level 0..=100.
pub type Volume = i32;

const BEEP_SAMPLE_RATE: u32 = 48_000;
const BEEP_DURATION_MS: u32 = 140;
const BEEP_FREQUENCY: f32 = 880.0;
const BEEP_AMPLITUDE: f32 = 0.22;

/// Non-blocking handle for notification sound players.
///
/// A player process is spawned with its WAV on stdin and kept here so the
/// event loop never blocks on playback; `reap()` is called from the existing
/// once-per-second clock timer.
pub struct NotificationSound {
    children: Vec<Child>,
}

impl Default for NotificationSound {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationSound {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    /// Play a short, soft beep. Never blocks on the audio server.
    pub fn play(&mut self) {
        self.reap();
        let wav = notification_wav();

        if self.spawn_stdin_player("pw-play", &["--volume=0.5", "-"], &wav) {
            return;
        }
        // paplay reads stdin when no file argument is supplied.
        if self.spawn_stdin_player("paplay", &["--volume=32768"], &wav) {
            return;
        }
        match Command::new("canberra-gtk-play")
            .arg("-i")
            .arg("message")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => self.children.push(child),
            Err(e) => eprintln!(
                "overlayd: audio: no notification sound player available ({e}); tried pw-play, paplay, canberra-gtk-play"
            ),
        }
    }

    /// Collect finished player processes so they do not linger as zombies.
    pub fn reap(&mut self) {
        self.children
            .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
    }

    fn spawn_stdin_player(&mut self, program: &str, args: &[&str], wav: &[u8]) -> bool {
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
        if wrote {
            self.children.push(child);
            true
        } else {
            let _ = child.kill();
            let _ = child.wait();
            false
        }
    }
}

/// Build a mono 16-bit PCM WAV with a short sine beep and fade envelope.
fn notification_wav() -> Vec<u8> {
    let samples_per_channel = (BEEP_SAMPLE_RATE * BEEP_DURATION_MS) / 1000;
    let data_len = (samples_per_channel as usize) * 2; // 16-bit mono
    let mut wav = Vec::with_capacity(44 + data_len);

    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&BEEP_SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(BEEP_SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data_len as u32).to_le_bytes());

    let total = samples_per_channel as f32;
    for i in 0..samples_per_channel {
        let t = i as f32 / BEEP_SAMPLE_RATE as f32;
        // Quick attack and release avoid clicks at the start/end.
        let attack = (i as f32 / (BEEP_SAMPLE_RATE as f32 * 0.008)).min(1.0);
        let release = ((total - i as f32) / (BEEP_SAMPLE_RATE as f32 * 0.035)).min(1.0);
        let envelope = attack.min(release).clamp(0.0, 1.0);
        let sample = (t * BEEP_FREQUENCY * std::f32::consts::TAU).sin() * BEEP_AMPLITUDE * envelope;
        let pcm = (sample * i16::MAX as f32).round() as i16;
        wav.extend_from_slice(&pcm.to_le_bytes());
    }
    wav
}

/// Run `wpctl get-volume <id>` and return the parsed 0..=100 level, or None.
fn get_volume_for_sink(id: u32) -> Option<Volume> {
    let out = Command::new("wpctl")
        .arg("get-volume")
        .arg(id.to_string())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?;
    // Expected format: "Volume: 0.50" or "Volume: 0.50 [muted]"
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
    fn notification_wav_is_well_formed() {
        let wav = notification_wav();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(wav.len(), 44 + data_len);
        assert_eq!(
            data_len,
            (BEEP_SAMPLE_RATE * BEEP_DURATION_MS / 1000) as usize * 2
        );
    }
}
