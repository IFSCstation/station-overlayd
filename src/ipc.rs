//! Unix-socket IPC (M1, PLAN.md §5; docs/notifications.md §7).
//! Socket: `$XDG_RUNTIME_DIR/overlayd.sock`
//! Protocol: one line per connection, one command per connection.
//! Responses: `ok` or `err <message>`.
//!
//! The same binary doubles as a CLI client: `overlayd ctl <command>`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::notify::{Kind, Notification, TrophyLevel};

/// Maximum command line size, excluding the terminating newline.
pub const MAX_LINE: usize = 8192;
/// Bound on a blocking socket read (docs/notifications.md §7).
pub const READ_TIMEOUT: Duration = Duration::from_millis(250);
/// Bound on a blocking socket write.
pub const WRITE_TIMEOUT: Duration = Duration::from_millis(250);

/// Command received over IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcMsg {
    ShowMenu,
    ShowHud,
    Hide,
    Toggle,
    /// Validated notification payload (the daemon decides when it is shown).
    Notify(Notification),
    /// Shut down the daemon (platform-level, not a core command).
    Quit,
}

/// Socket path based on `XDG_RUNTIME_DIR`.
pub fn socket_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map_err(|_| "XDG_RUNTIME_DIR is not set (run under systemd user or export it)")?;
    Ok(runtime_dir.join("overlayd.sock"))
}

/// Bind a UnixListener at the socket path, removing any stale socket first.
/// The socket is made owner-only (`0600`).
pub fn bind_socket() -> Result<UnixListener, Box<dyn std::error::Error>> {
    let path = socket_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Remove the socket file on shutdown.
pub fn cleanup_socket() -> Result<(), Box<dyn std::error::Error>> {
    let path = socket_path()?;
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

/// Wire representation of a notification (docs/notifications.md §7).
#[derive(Debug, Deserialize)]
struct WireNotification {
    kind: Option<String>,
    level: Option<String>,
    title: Option<String>,
    description: Option<String>,
    icon: Option<String>,
    duration_ms: Option<u64>,
    id: Option<String>,
}

/// Validate a parsed JSON object into a runtime `Notification`.
///
/// All limits and enum values are checked here, before any runtime object is
/// constructed. Errors are user-facing strings (`err <reason>`).
fn validate_wire(wire: WireNotification) -> Result<Notification, String> {
    let title = wire
        .title
        .as_deref()
        .map(str::trim)
        .ok_or_else(|| "title is required".to_string())?;
    if title.is_empty() {
        return Err("title must not be empty".into());
    }
    if title.chars().count() > 256 {
        return Err("title is longer than 256 characters".into());
    }
    let title = title.to_string();

    let description = wire.description.unwrap_or_default();
    if description.chars().count() > 512 {
        return Err("description is longer than 512 characters".into());
    }

    let kind_name = wire.kind.as_deref().unwrap_or("generic");
    let kind = match kind_name {
        "generic" => Kind::Generic,
        "trophy" => {
            let level = wire
                .level
                .as_deref()
                .ok_or_else(|| "level is required for trophy notifications".to_string())?;
            let level = TrophyLevel::parse(level)
                .ok_or_else(|| format!("unknown trophy level: {level}"))?;
            Kind::Trophy { level }
        }
        other => return Err(format!("unknown kind: {other}")),
    };

    let duration = match wire.duration_ms {
        None => match kind {
            Kind::Generic => crate::notify::GENERIC_DURATION,
            Kind::Trophy { .. } => crate::notify::TROPHY_DURATION,
        },
        Some(0) => return Err("duration_ms must be greater than 0".into()),
        Some(ms) => Duration::from_millis(ms).min(crate::notify::MAX_DURATION),
    };

    if let Some(icon) = wire.icon.as_deref() {
        if icon.chars().count() > 512 {
            return Err("icon is longer than 512 characters".into());
        }
    }

    let id = wire
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    if id.as_deref().is_some_and(|id| id.chars().count() > 128) {
        return Err("id is longer than 128 characters".into());
    }

    Ok(Notification {
        id,
        kind,
        title,
        description,
        icon: wire.icon,
        duration,
    })
}

/// Build a legacy plain-text notification: generic kind, title only.
fn legacy_notification(text: &str) -> Result<Notification, String> {
    let title = text.trim();
    if title.is_empty() {
        return Err("notify requires text".into());
    }
    if title.chars().count() > 256 {
        return Err("title is longer than 256 characters".into());
    }
    Ok(Notification {
        id: None,
        kind: Kind::Generic,
        title: title.to_string(),
        description: String::new(),
        icon: None,
        duration: crate::notify::GENERIC_DURATION,
    })
}

/// Parse a single line into an `IpcMsg`.
pub fn parse_line(line: &str) -> Result<IpcMsg, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("empty command".into());
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or_default();
    let arg = parts.next().map(str::trim);
    match cmd {
        "show" => match arg {
            Some("menu") => Ok(IpcMsg::ShowMenu),
            Some("hud") => Ok(IpcMsg::ShowHud),
            Some(other) => Err(format!("unknown show subcommand: {other}")),
            None => Err("show requires menu or hud".into()),
        },
        "hide" => Ok(IpcMsg::Hide),
        "toggle" => Ok(IpcMsg::Toggle),
        "notify" => {
            let payload = arg.ok_or_else(|| "notify requires text".to_string())?;
            if payload.is_empty() {
                return Err("notify requires text".into());
            }
            if payload.starts_with('{') {
                let wire: WireNotification =
                    serde_json::from_str(payload).map_err(|e| format!("invalid json: {e}"))?;
                Ok(IpcMsg::Notify(validate_wire(wire)?))
            } else {
                Ok(IpcMsg::Notify(legacy_notification(payload)?))
            }
        }
        "quit" => Ok(IpcMsg::Quit),
        _ => Err(format!("unknown command: {cmd}")),
    }
}

#[derive(Debug)]
enum LineError {
    TooLong,
    InvalidUtf8,
    Io(std::io::Error),
}

/// Read at most one bounded line. Never allocates more than `MAX_LINE + 2`
/// bytes, even when the client sends an oversized line without a newline.
fn read_line_bounded(reader: &mut impl BufRead) -> Result<Option<String>, LineError> {
    let mut buf = Vec::new();
    let mut limited = reader.take((MAX_LINE + 2) as u64);
    let read = limited.read_until(b'\n', &mut buf).map_err(LineError::Io)?;
    if read == 0 {
        return Ok(None);
    }
    let complete = buf.last() == Some(&b'\n');
    if !complete || read > MAX_LINE + 1 {
        return Err(LineError::TooLong);
    }
    buf.pop(); // newline
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| LineError::InvalidUtf8)
}

/// Handle one client connection: read exactly one line, process it, write one
/// response, then close. Extra lines are ignored (no persistent connections).
pub fn handle_client(
    mut stream: UnixStream,
    app: &mut crate::wl::app::App,
) -> Result<(), Box<dyn std::error::Error>> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

    let read = {
        let mut reader = BufReader::new(&stream);
        read_line_bounded(&mut reader)
    };

    let response = match read {
        Ok(None) => return Ok(()),
        Ok(Some(line)) => match parse_line(&line) {
            Ok(msg) => match app.handle_ipc(msg) {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("err {e}"),
            },
            Err(e) => format!("err {e}"),
        },
        Err(LineError::TooLong) => "err line too long".to_string(),
        Err(LineError::InvalidUtf8) => "err invalid utf-8".to_string(),
        Err(LineError::Io(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            "err timeout".to_string()
        }
        Err(LineError::Io(e)) => return Err(e.into()),
    };

    // A disconnected client is not an error: the command already applied.
    let _ = writeln!(stream, "{response}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parse_show_menu() {
        assert_eq!(parse_line("show menu"), Ok(IpcMsg::ShowMenu));
    }

    #[test]
    fn parse_show_hud() {
        assert_eq!(parse_line("show hud"), Ok(IpcMsg::ShowHud));
    }

    #[test]
    fn parse_hide() {
        assert_eq!(parse_line("hide"), Ok(IpcMsg::Hide));
    }

    #[test]
    fn parse_toggle() {
        assert_eq!(parse_line("toggle"), Ok(IpcMsg::Toggle));
    }

    #[test]
    fn parse_quit() {
        assert_eq!(parse_line("quit"), Ok(IpcMsg::Quit));
    }

    #[test]
    fn parse_unknown() {
        assert!(parse_line("frobnicate").is_err());
    }

    #[test]
    fn parse_empty() {
        assert!(parse_line("").is_err());
        assert!(parse_line("   ").is_err());
    }

    #[test]
    fn parse_legacy_notify() {
        let msg = parse_line("notify hello world").unwrap();
        let IpcMsg::Notify(n) = msg else {
            panic!("expected notification");
        };
        assert_eq!(n.title, "hello world");
        assert_eq!(n.kind, Kind::Generic);
        assert_eq!(n.duration, crate::notify::GENERIC_DURATION);
    }

    #[test]
    fn parse_json_generic_defaults() {
        let msg = parse_line(r#"notify {"title":"Update available"}"#).unwrap();
        let IpcMsg::Notify(n) = msg else {
            panic!("expected notification");
        };
        assert_eq!(n.title, "Update available");
        assert_eq!(n.kind, Kind::Generic);
        assert_eq!(n.duration, crate::notify::GENERIC_DURATION);
    }

    #[test]
    fn parse_json_trophy_levels() {
        for (name, level) in [
            ("bronze", TrophyLevel::Bronze),
            ("silver", TrophyLevel::Silver),
            ("gold", TrophyLevel::Gold),
            ("platinum", TrophyLevel::Platinum),
        ] {
            let line = format!(
                r#"notify {{"kind":"trophy","level":"{name}","title":"T","description":"D","duration_ms":7000}}"#
            );
            let IpcMsg::Notify(n) = parse_line(&line).unwrap() else {
                panic!("expected notification");
            };
            assert_eq!(n.kind, Kind::Trophy { level });
            assert_eq!(n.duration, Duration::from_millis(7000));
        }
    }

    #[test]
    fn trophy_requires_known_level() {
        assert!(parse_line(r#"notify {"kind":"trophy","title":"T"}"#).is_err());
        assert!(parse_line(r#"notify {"kind":"trophy","level":"diamond","title":"T"}"#).is_err());
    }

    #[test]
    fn generic_ignores_level() {
        let IpcMsg::Notify(n) =
            parse_line(r#"notify {"kind":"generic","level":"diamond","title":"T"}"#).unwrap()
        else {
            panic!("expected notification");
        };
        assert_eq!(n.kind, Kind::Generic);
    }

    #[test]
    fn rejects_unknown_kind() {
        assert!(parse_line(r#"notify {"kind":"banner","title":"T"}"#).is_err());
    }

    #[test]
    fn rejects_invalid_json() {
        assert!(parse_line(r#"notify {"title":"unterminated"#).is_err());
        assert!(parse_line(r#"notify {"title":"x"} trailing"#).is_err());
    }

    #[test]
    fn validates_dimensions() {
        let title_256 = "a".repeat(256);
        assert!(parse_line(&format!(r#"notify {{"title":"{title_256}"}}"#)).is_ok());
        let title_257 = "a".repeat(257);
        assert!(parse_line(&format!(r#"notify {{"title":"{title_257}"}}"#)).is_err());

        let description_512 = "a".repeat(512);
        assert!(parse_line(&format!(
            r#"notify {{"title":"T","description":"{description_512}"}}"#
        ))
        .is_ok());
        let description_513 = "a".repeat(513);
        assert!(parse_line(&format!(
            r#"notify {{"title":"T","description":"{description_513}"}}"#
        ))
        .is_err());
    }

    #[test]
    fn validates_duration() {
        let duration = |line: &str| match parse_line(line).unwrap() {
            IpcMsg::Notify(n) => n.duration,
            _ => panic!("expected notification"),
        };
        assert_eq!(
            duration(r#"notify {"title":"T","duration_ms":1}"#),
            Duration::from_millis(1)
        );
        assert_eq!(
            duration(r#"notify {"title":"T","duration_ms":30000}"#),
            Duration::from_millis(30000)
        );
        assert_eq!(
            duration(r#"notify {"title":"T","duration_ms":30001}"#),
            Duration::from_millis(30000)
        );
        assert!(parse_line(r#"notify {"title":"T","duration_ms":0}"#).is_err());
    }

    #[test]
    fn id_is_trimmed_and_empty_is_none() {
        let IpcMsg::Notify(n) =
            parse_line(r#"notify {"title":"T","id":"  game:trophy  "}"#).unwrap()
        else {
            panic!("expected notification");
        };
        assert_eq!(n.id.as_deref(), Some("game:trophy"));

        let IpcMsg::Notify(n) = parse_line(r#"notify {"title":"T","id":"   "}"#).unwrap() else {
            panic!("expected notification");
        };
        assert_eq!(n.id, None);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        assert!(parse_line(r#"notify {"title":"T","future":true}"#).is_ok());
    }

    #[test]
    fn invalid_utf8_is_rejected_by_reader() {
        let mut cursor = Cursor::new(vec![0xff, b'\n']);
        assert!(matches!(
            read_line_bounded(&mut cursor),
            Err(LineError::InvalidUtf8)
        ));
    }

    #[test]
    fn bounded_reader_accepts_max_size_line() {
        let mut line = "a".repeat(MAX_LINE);
        line.push('\n');
        let mut cursor = Cursor::new(line);
        let read = read_line_bounded(&mut cursor).unwrap().unwrap();
        assert_eq!(read.len(), MAX_LINE);
    }

    #[test]
    fn bounded_reader_rejects_oversized_line() {
        let mut line = "a".repeat(MAX_LINE + 1);
        line.push('\n');
        let mut cursor = Cursor::new(line);
        assert!(matches!(
            read_line_bounded(&mut cursor),
            Err(LineError::TooLong)
        ));
    }

    #[test]
    fn bounded_reader_rejects_missing_newline() {
        let mut cursor = Cursor::new("no newline".as_bytes().to_vec());
        assert!(matches!(
            read_line_bounded(&mut cursor),
            Err(LineError::TooLong)
        ));
    }

    #[test]
    fn bounded_reader_reports_eof() {
        let mut cursor = Cursor::new(Vec::<u8>::new());
        assert!(matches!(read_line_bounded(&mut cursor), Ok(None)));
    }

    #[test]
    fn bounded_reader_strips_crlf() {
        let mut cursor = Cursor::new(b"hide\r\n".to_vec());
        assert_eq!(read_line_bounded(&mut cursor).unwrap().unwrap(), "hide");
    }

    #[test]
    fn oversized_reader_does_not_allocate_the_whole_line() {
        // A 1 MiB line must be rejected after at most MAX_LINE + 2 bytes.
        let mut cursor = Cursor::new(vec![b'a'; 1024 * 1024]);
        assert!(matches!(
            read_line_bounded(&mut cursor),
            Err(LineError::TooLong)
        ));
        // `read_until` only consumed the bounded prefix; the cursor position
        // proves the rest was never read.
        assert_eq!(cursor.position(), (MAX_LINE + 2) as u64);
    }
}
