//! `mewo listen` — Claude Code Stop hook with `asyncRewake` (PROTOCOL.md
//! v1.2). Runs in the background after every reply and waits for a message
//! from the phone: exit 2 with the message on stderr wakes Claude; anything
//! else exits 0 silently. Never prints to stdout.
//!
//! v4.0: also a SessionStart hook. A new VS Code session gets the first
//! message of a session a phone started (or nothing); a session opened
//! again waits for the phone at once, not only after its next reply.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::control;

/// Bounds sending the request; the reply itself is awaited without a timeout.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// When the daemon is unreachable or drops the connection (restarting, e.g.
/// after `mewo install`), keep trying to re-register for this long.
const RECONNECT_WINDOW: Duration = Duration::from_secs(15);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// A connection that lasted this long was a daemon at work: losing it is a
/// new restart, with a `RECONNECT_WINDOW` of its own. Longer than
/// `WRITE_TIMEOUT`, so a daemon that hangs does not count as one.
const HELD: Duration = Duration::from_secs(5);
const MESSAGE_PREFIX: &str = "The user sent this message from their phone (via Mewo on Fire). Treat it exactly as if they had typed it in this session:\n\n";
/// v4.0: the editor shows a hook's message only as "Stop hook feedback", so
/// Claude quotes it first; the phone's chat leaves that line out
/// (transcript.rs).
pub const ECHO_MARK: &str = "📱 From your phone:";
/// v4.6: what goes before `reconnect::message()` in a reply of the daemon,
/// so it is not handed on as the user's.
const CARRY_ON: char = '\u{0}';
/// Longest quote of the message in that line.
const ECHO_CHARS: usize = 200;

pub fn run() -> ! {
    // Exit code 0 or 2 only, even on panic.
    std::panic::set_hook(Box::new(|_| {}));
    let code = match std::panic::catch_unwind(try_run) {
        // v4.6: the internet is back. Mewo's own words, never the user's.
        Ok(Some(text)) if text.starts_with(CARRY_ON) => {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(text.trim_start_matches(CARRY_ON).as_bytes());
            let _ = stderr.flush();
            2
        }
        Ok(Some(text)) => {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(MESSAGE_PREFIX.as_bytes());
            let _ = stderr.write_all(text.as_bytes());
            let _ = stderr.write_all(echo_instruction(&text).as_bytes());
            // No UserPromptSubmit hook runs for a message from the phone, so
            // what `mewo context` asks of Claude goes here: each in brackets
            // and starting with "Mewo on Fire", where the chat cuts the
            // phone's text (transcript.rs).
            if crate::config::outbox_enabled() {
                let _ = stderr.write_all(b"\n\n(");
                let _ = stderr.write_all(crate::outbox::INSTRUCTION.as_bytes());
                let _ = stderr.write_all(b")");
            }
            if crate::config::suggestions_enabled() {
                let _ = stderr.write_all(b"\n\n(");
                let _ = stderr.write_all(crate::suggest::INSTRUCTION.as_bytes());
                let _ = stderr.write_all(b")");
            }
            let _ = stderr.flush();
            2
        }
        _ => 0,
    };
    std::process::exit(code);
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// "(… start your reply with this line …)": the message, quoted on one line.
fn echo_instruction(text: &str) -> String {
    // The files of attached pictures follow the text (sessions.rs).
    let words = crate::transcript::without_notes(text.split("The user attached").next().unwrap_or(text));
    let mut quote = words.split_whitespace().collect::<Vec<&str>>().join(" ");
    if quote.is_empty() {
        quote = "(a picture)".to_string();
    }
    format!(
        "\n\n(Mewo on Fire: the user cannot see this message in their editor. Start your reply with this line, exactly as written, then a blank line:\n> {ECHO_MARK} {})",
        crate::ask::truncate_chars(&quote, ECHO_CHARS)
    )
}

fn try_run() -> Option<String> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).ok()?;
    let v: Value = serde_json::from_str(&input).ok()?;
    let session_id = str_of(&v, "session_id");
    if session_id.is_empty() {
        return None;
    }
    // v4.0: SessionStart. A new or cleared session may take a phone's first
    // message; a session opened again listens. Compacting changes nothing.
    let start = if str_of(&v, "hook_event_name") == "SessionStart" {
        match str_of(&v, "source") {
            s @ ("startup" | "clear" | "resume") => s,
            _ => return None,
        }
    } else {
        ""
    };
    // v4.6: the turn ended on an error, and no Stop hook comes.
    // Not in a headless run (`claude -p` is `sdk-cli`): it ends with the
    // error, and Claude Code would wait for this hook before it ends. Nor in
    // a program's own session (`sdk-ts`, `sdk-py`): that program sees to it.
    // Mewo Session's chat is a window and sets MEWO_CHAT (runner.rs).
    let failed = str_of(&v, "hook_event_name") == "StopFailure";
    let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default();
    if failed && ((entrypoint.starts_with("sdk-") && std::env::var_os("MEWO_CHAT").is_none()) || std::env::var_os("MEWO_HEADLESS").is_some()) {
        return None;
    }
    let mut cwd = str_of(&v, "cwd").to_string();
    if cwd.is_empty() {
        cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    let req = json!({
        "cmd": "listen",
        "session_id": session_id,
        "cwd": cwd,
        "transcript_path": str_of(&v, "transcript_path"),
        "host_session_id": crate::hook::host_session_id(),
        "start": start,
        "failed": failed,
        // `claude-vscode` in the VS Code extension: only such a session takes
        // the first message of a session a phone started in VS Code.
        "entrypoint": entrypoint,
    });
    wait_for_message(&req)
}

/// Send `listen` and block (no read timeout) until the daemon replies. The
/// phone's text, or None for any other reply.
fn wait_for_message(req: &Value) -> Option<String> {
    wait_with(|| control::request_blocking(req, WRITE_TIMEOUT), RECONNECT_WINDOW, HELD, RECONNECT_DELAY)
}

/// `request` until it has a reply, through any number of daemon restarts;
/// None once the daemon stays away for `window`.
fn wait_with(mut request: impl FnMut() -> anyhow::Result<Value>, window: Duration, held: Duration, delay: Duration) -> Option<String> {
    let mut give_up_at: Option<Instant> = None;
    loop {
        let asked = Instant::now();
        match request() {
            Ok(resp) => return reply_text(&resp),
            Err(_) => {
                if asked.elapsed() >= held {
                    give_up_at = None;
                }
                let deadline = *give_up_at.get_or_insert_with(|| Instant::now() + window);
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(delay);
            }
        }
    }
}

fn reply_text(resp: &Value) -> Option<String> {
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if resp.get("carry_on").and_then(Value::as_bool) == Some(true) {
        return Some(format!("{CARRY_ON}{}", crate::reconnect::message()));
    }
    let text = resp.get("text").and_then(Value::as_str)?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn listens_through_every_restart() {
        // Three daemons that each held the connection longer than the window, then a message.
        let mut n = 0;
        let got = wait_with(
            || {
                n += 1;
                match n {
                    1 | 3 | 5 => {
                        std::thread::sleep(MS(120));
                        anyhow::bail!("the daemon went away")
                    }
                    2 | 4 | 6 => anyhow::bail!("not up yet"),
                    _ => Ok(json!({"ok": true, "text": "hello"})),
                }
            },
            MS(80),
            MS(50),
            MS(5),
        );
        assert_eq!((got.as_deref(), n), (Some("hello"), 7));
    }

    #[test]
    fn gives_up_when_no_daemon_comes_back() {
        let from = Instant::now();
        assert_eq!(wait_with(|| anyhow::bail!("refused"), MS(60), MS(50), MS(5)), None);
        assert!(from.elapsed() >= MS(60));
    }
}
