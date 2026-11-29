//! `overlayd` — lightweight Wayland overlay daemon (PLAN.md).
//!
//! M5: Config file at `$XDG_CONFIG_HOME/overlayd/config.toml`,
//!     systemd user unit at `packaging/overlayd@.service`,
//!     HUD mode via `overlayd ctl show hud`.
//!
//! Usage:
//!   overlayd              # run the daemon
//!   overlayd ctl toggle   # CLI client: send a command and exit

mod audio;
mod config;
mod core;
mod ipc;
mod modules;
mod notify;
mod pad;
mod power;
mod wl;

slint::include_modules!();

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && args[1] == "ctl" {
        return ctl(&args[2..]);
    }
    wl::app::run()
}

fn usage() -> ! {
    eprintln!("usage: overlayd ctl <command>");
    eprintln!("  show menu | show hud | hide | toggle | quit");
    eprintln!("  trophy --level <bronze|silver|gold|platinum> --title <title>");
    eprintln!("         [--description <text>] [--duration-ms <ms>] [--icon <path>] [--id <id>]");
    eprintln!("  notify --title <title> [--description <text>] [--duration-ms <ms>]");
    eprintln!("         [--icon <path>] [--id <id>]");
    eprintln!("  notify <legacy text>");
    eprintln!("  send '<raw json>'");
    std::process::exit(2);
}

/// Collect `--flag value` pairs from a CLI argument slice.
fn parse_flags(args: &[String]) -> Result<Vec<(&str, &str)>, String> {
    let mut flags = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        if !flag.starts_with("--") {
            return Err(format!("unexpected positional argument: {flag}"));
        }
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        flags.push((flag, value.as_str()));
        i += 2;
    }
    Ok(flags)
}

/// Build a structured notification JSON payload from flags.
fn structured_payload(kind: &str, flags: &[(&str, &str)]) -> Result<String, String> {
    let mut object = serde_json::Map::new();
    object.insert("kind".into(), serde_json::Value::String(kind.into()));

    let mut has_title = false;
    let mut has_level = false;
    for (flag, value) in flags {
        match *flag {
            "--level" => {
                if kind != "trophy" {
                    return Err("--level is only valid for trophy".into());
                }
                if !matches!(*value, "bronze" | "silver" | "gold" | "platinum") {
                    return Err(format!("unknown trophy level: {value}"));
                }
                object.insert("level".into(), serde_json::Value::String((*value).into()));
                has_level = true;
            }
            "--title" => {
                object.insert("title".into(), serde_json::Value::String((*value).into()));
                has_title = true;
            }
            "--description" => {
                object.insert(
                    "description".into(),
                    serde_json::Value::String((*value).into()),
                );
            }
            "--icon" => {
                object.insert("icon".into(), serde_json::Value::String((*value).into()));
            }
            "--id" => {
                object.insert("id".into(), serde_json::Value::String((*value).into()));
            }
            "--duration-ms" => {
                let ms: u64 = value
                    .parse()
                    .map_err(|_| format!("invalid --duration-ms: {value}"))?;
                object.insert("duration_ms".into(), serde_json::Value::from(ms));
            }
            other => return Err(format!("unknown flag: {other}")),
        }
    }

    if !has_title {
        return Err("--title is required".into());
    }
    if kind == "trophy" && !has_level {
        return Err("--level is required for trophy".into());
    }

    serde_json::to_string(&object).map_err(|e| e.to_string())
}

/// Convert CLI arguments into the protocol line sent to the daemon.
fn build_line(args: &[String]) -> Result<String, String> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err("missing command".into());
    };
    match command {
        "show" => match args.get(1).map(String::as_str) {
            Some("menu") if args.len() == 2 => Ok("show menu".into()),
            Some("hud") if args.len() == 2 => Ok("show hud".into()),
            Some(other) => Err(format!("unknown show subcommand: {other}")),
            None => Err("show requires menu or hud".into()),
        },
        "hide" | "toggle" | "quit" => {
            if args.len() != 1 {
                return Err(format!("{command} takes no arguments"));
            }
            Ok(command.into())
        }
        "trophy" => {
            let flags = parse_flags(&args[1..])?;
            Ok(format!("notify {}", structured_payload("trophy", &flags)?))
        }
        "notify" => {
            if args.len() == 1 {
                return Err("notify requires text or --title".into());
            }
            if args[1].starts_with("--") {
                let flags = parse_flags(&args[1..])?;
                Ok(format!("notify {}", structured_payload("generic", &flags)?))
            } else {
                // Legacy text: forward the words verbatim. A payload starting
                // with `{` is still parsed as JSON by the daemon; raw JSON
                // examples use `send` to make that intent explicit.
                Ok(format!("notify {}", args[1..].join(" ")))
            }
        }
        "send" => {
            if args.len() < 2 {
                return Err("send requires a raw payload".into());
            }
            Ok(format!("notify {}", args[1..].join(" ")))
        }
        other => Err(format!("unknown command: {other}")),
    }
}

/// CLI client: connect to the daemon's Unix socket, send one command,
/// print the response, exit.
fn ctl(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let line = build_line(args).unwrap_or_else(|e| {
        eprintln!("overlayd ctl: {e}");
        usage();
    });

    let path = ipc::socket_path()?;
    let stream = UnixStream::connect(&path)?;
    {
        let mut writer = stream.try_clone()?;
        writeln!(writer, "{line}")?;
        writer.flush()?;
    }
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response)?;
    print!("{response}");
    if response.starts_with("err") {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::build_line;

    fn line(args: &[&str]) -> Result<String, String> {
        build_line(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn simple_commands() {
        assert_eq!(line(&["show", "menu"]).unwrap(), "show menu");
        assert_eq!(line(&["show", "hud"]).unwrap(), "show hud");
        assert_eq!(line(&["hide"]).unwrap(), "hide");
        assert_eq!(line(&["toggle"]).unwrap(), "toggle");
        assert_eq!(line(&["quit"]).unwrap(), "quit");
    }

    #[test]
    fn trophy_requires_level_and_title() {
        assert!(line(&["trophy", "--title", "T"]).is_err());
        assert!(line(&["trophy", "--level", "gold"]).is_err());
        assert!(line(&["trophy", "--level", "diamond", "--title", "T"]).is_err());
    }

    #[test]
    fn trophy_builds_json() {
        let line = line(&["trophy", "--level", "gold", "--title", "T"]).unwrap();
        assert!(line.starts_with("notify {"));
        assert!(line.contains(r#""kind":"trophy""#));
        assert!(line.contains(r#""level":"gold""#));
        assert!(line.contains(r#""title":"T""#));
    }

    #[test]
    fn notify_structured_vs_legacy() {
        let structured = line(&["notify", "--title", "T"]).unwrap();
        assert!(structured.contains(r#""kind":"generic""#));
        assert_eq!(
            line(&["notify", "hello", "world"]).unwrap(),
            "notify hello world"
        );
    }

    #[test]
    fn positional_arguments_are_rejected_for_trophy() {
        assert!(line(&["trophy", "gold"]).is_err());
    }

    #[test]
    fn send_forwards_raw_payload() {
        assert_eq!(
            line(&["send", r#"{"title":"hi"}"#]).unwrap(),
            r#"notify {"title":"hi"}"#
        );
    }
}
