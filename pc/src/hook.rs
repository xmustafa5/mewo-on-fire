//! `mewo hook` — invoked by Claude Code with the hook JSON on stdin.
//! Always exits 0 and never blocks long (daemon down = drop). It prints
//! nothing, except the refusal of a Bash command (PreToolUse).
//!
//! `mewo context` (v4.3) — the UserPromptSubmit hook that is not async:
//! it prints what Mewo asks of Claude in its reply (outbox.rs, suggest.rs),
//! which Claude Code adds to the prompt. `mewo hook` used to print it, but
//! it is registered async (install.rs), and what an async hook prints does
//! not reach Claude in that turn.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::control;
use crate::outbox;
use crate::policy;
use crate::suggest;

pub const MAX_MESSAGE_CHARS: usize = 200;

pub fn run() -> ! {
    // Never print anything, even on panic.
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| {
        let _ = try_run();
    });
    std::process::exit(0);
}

fn try_run() -> Option<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).ok()?;
    let v: Value = serde_json::from_str(&input).ok()?;
    let event = v.get("hook_event_name").and_then(Value::as_str).unwrap_or("");
    // v1.7 (TORCH policy): a Bash command that would commit to main of a
    // code repository is refused; the phone hears why.
    if event == "PreToolUse" {
        if field(&v, "tool_name") == "Bash" {
            let command = v.get("tool_input").map(|t| field(t, "command")).unwrap_or_default();
            let cwd = hook_cwd(&v);
            let reason = if crate::main_lock::allowed() {
                None
            } else {
                policy::guard_command(&cwd, &command).or_else(|| crate::main_lock::check(&cwd, &command))
            };
            if let Some(reason) = reason {
                println!(
                    "{}",
                    json!({
                        "hookSpecificOutput": {
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "deny",
                            "permissionDecisionReason": reason,
                        }
                    })
                );
                let _ = control::request(&warning_request(&v, &reason, "blocked"), Duration::from_secs(1));
            }
        }
        return Some(());
    }
    if event == "SessionStart" {
        if let Some(text) = policy::session_warning(&hook_cwd(&v)) {
            let _ = control::request(&warning_request(&v, &text, "branch"), Duration::from_secs(1));
        }
        return Some(());
    }
    let req = map_request(&v)?;
    control::request(&req, Duration::from_secs(1)).ok()?;
    Some(())
}

/// `mewo context`: never contacts the daemon, always exits 0, and prints
/// one JSON object or nothing.
pub fn context() -> ! {
    // Never print anything else, even on panic.
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| {
        // The hook JSON: read so Claude Code can finish writing it; nothing
        // in it is needed.
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let output = context_output(crate::config::outbox_enabled(), crate::config::suggestions_enabled());
        if let Some(output) = output {
            let _ = writeln!(std::io::stdout().lock(), "{output}");
        }
    });
    std::process::exit(0);
}

/// What `mewo context` prints: the instructions of the features that are
/// on, a blank line between them, as the prompt's `additionalContext`.
/// None when none is on.
fn context_output(outbox: bool, suggestions: bool) -> Option<Value> {
    let mut instructions: Vec<&str> = Vec::new();
    if outbox {
        instructions.push(outbox::INSTRUCTION);
    }
    // Last: it asks for the line that ends the reply.
    if suggestions {
        instructions.push(suggest::INSTRUCTION);
    }
    if instructions.is_empty() {
        return None;
    }
    Some(json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": instructions.join("\n\n"),
        }
    }))
}

fn field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// The control request for a hook payload: `session_state` (working) for
/// UserPromptSubmit, else `emit` with the private session fields
/// (PROTOCOL.md v1.2; never forwarded to phones). None for hook events we do
/// not forward.
pub fn map_request(v: &Value) -> Option<Value> {
    let name = v.get("hook_event_name")?.as_str()?;
    let session_id = field(v, "session_id");
    let transcript_path = field(v, "transcript_path");
    let effort = effort_level(v);
    let host = host_session_id();
    let cwd = hook_cwd(v);
    // v1.7: the branch, read here rather than by the daemon (which may not
    // be allowed into the folder by macOS).
    let branch = policy::branch_of(&cwd);
    if name == "UserPromptSubmit" {
        return Some(json!({
            "cmd": "session_state",
            "session_id": session_id,
            "cwd": cwd,
            "transcript_path": transcript_path,
            "effort": effort,
            "host_session_id": host,
            "branch": branch,
            "state": "working",
            // v4.6: Mewo's own message after a dropped connection, not the user's.
            "carry_on": field(v, "prompt").contains(crate::reconnect::MARK),
        }));
    }
    let event = map_event(v)?;
    Some(json!({
        "cmd": "emit",
        "event": event,
        "agents": if name == "Stop" { background_agents(v) } else { 0 },
        "session_id": session_id,
        "transcript_path": transcript_path,
        "effort": effort,
        "host_session_id": host,
        "branch": branch,
    }))
}

/// A `warning` event (v1.7) for the phones: what the policy objects to.
fn warning_request(v: &Value, text: &str, detail: &str) -> Value {
    let cwd = hook_cwd(v);
    let session_id = field(v, "session_id");
    json!({
        "cmd": "emit",
        "event": {
            "kind": "warning",
            "project": project_name(&cwd),
            "cwd": cwd,
            "session": session_id.chars().take(8).collect::<String>(),
            "message": text,
            "detail": detail,
            "session_id": session_id,
        },
        "session_id": session_id,
        "transcript_path": field(v, "transcript_path"),
        "host_session_id": host_session_id(),
        "branch": policy::branch_of(&cwd),
    })
}

/// Claude Desktop's id of the session the hook runs in (v1.6): the app
/// puts it in the environment of every Claude Code it starts. Empty in a
/// terminal.
pub fn host_session_id() -> String {
    std::env::var("CLAUDE_CODE_HOST_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("local_") && s.len() < 80)
        .unwrap_or_default()
}

/// `effort.level` from the hook input ("" if absent).
fn effort_level(v: &Value) -> String {
    match v.get("effort") {
        Some(Value::String(level)) => level.trim().to_string(),
        Some(effort) => field(effort, "level").trim().to_string(),
        None => String::new(),
    }
}

/// v4.13: how many agents and workflows still run in the background at a
/// Stop: Claude ended its reply to wait for them, and goes on by itself when
/// one reports. Background shell commands do not count: a dev server never
/// ends. 0 from a Claude Code that does not list them.
fn background_agents(v: &Value) -> u32 {
    let Some(tasks) = v.get("background_tasks").and_then(Value::as_array) else { return 0 };
    tasks
        .iter()
        .filter(|t| {
            let kind = field(t, "type");
            field(t, "status") == "running" && (kind.contains("agent") || kind.contains("workflow"))
        })
        .count() as u32
}

/// `cwd` from the hook input, else the current directory.
fn hook_cwd(v: &Value) -> String {
    let cwd = field(v, "cwd");
    if !cwd.is_empty() {
        return cwd;
    }
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Map a Claude Code hook payload to a protocol event (without id/ts).
/// Returns None for hook events we do not forward.
pub fn map_event(v: &Value) -> Option<Value> {
    let name = v.get("hook_event_name")?.as_str()?;
    let (kind, message, detail) = match name {
        // Without the suggestion line and the lines that mark a message to
        // send (v4.3): this is the notification's text.
        "Stop" => (
            "stop",
            crate::transcript::strip_echo(&suggest::split(&outbox::split(&field(v, "last_assistant_message")).0).0),
            String::new(),
        ),
        "Notification" => (
            "needs_input",
            field(v, "message"),
            field(v, "notification_type"),
        ),
        "SessionEnd" => {
            let reason = field(v, "reason");
            ("session_end", end_message(&reason).to_string(), reason)
        }
        _ => return None,
    };

    let cwd = hook_cwd(v);
    let project = project_name(&cwd);
    let session_id = field(v, "session_id");
    let session: String = session_id.chars().take(8).collect();

    Some(json!({
        "kind": kind,
        "project": project,
        "cwd": cwd,
        "session": session,
        "message": clean_message(&message),
        "detail": detail,
        "session_id": session_id,
    }))
}

/// v4.4: why a session ended, in words (the notification's text).
fn end_message(reason: &str) -> &'static str {
    match reason {
        // Ctrl+C, Ctrl+D and /exit all give this one.
        "prompt_input_exit" => "You stopped it in the terminal (Ctrl+C or /exit).",
        "clear" => "Cleared with /clear.",
        "resume" => "Another session was opened in its place.",
        "logout" => "Logged out of Claude Code.",
        _ => "The session was closed.",
    }
}

/// Basename of cwd.
pub fn project_name(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string())
}

/// Collapse all whitespace runs to single spaces and keep at most 200 chars
/// (char-safe). When truncated, the 200th char is an ellipsis.
pub fn clean_message(s: &str) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<&str>>().join(" ");
    if collapsed.chars().count() <= MAX_MESSAGE_CHARS {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(MAX_MESSAGE_CHARS - 1).collect();
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out.push('…');
    out
}

#[cfg(test)]
mod context_tests {
    use super::*;

    /// v4.3: one object with every instruction that is on, or nothing.
    #[test]
    fn context_holds_the_instructions_that_are_on() {
        assert_eq!(context_output(false, false), None);
        let text = |outbox, suggestions| {
            let v = context_output(outbox, suggestions).expect("something is on");
            assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
            v["hookSpecificOutput"]["additionalContext"].as_str().expect("text").to_string()
        };
        assert_eq!(text(true, false), outbox::INSTRUCTION);
        assert_eq!(text(false, true), suggest::INSTRUCTION);
        assert_eq!(text(true, true), format!("{}\n\n{}", outbox::INSTRUCTION, suggest::INSTRUCTION));
    }

    /// v4.13: as Claude Code 2.1.358 sends it.
    #[test]
    fn a_stop_tells_how_many_agents_still_run() {
        let stop = |tasks: Value| {
            let v = json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": "/w/shop", "last_assistant_message": "WAITING", "background_tasks": tasks});
            map_request(&v).expect("forwarded")["agents"].clone()
        };
        let task = |kind: &str, status: &str| json!({"id": "a9d4", "type": kind, "status": status, "description": "x"});
        assert_eq!(stop(json!([task("subagent", "running"), task("workflow", "running")])), 2);
        assert_eq!(stop(json!([task("local_workflow", "running")])), 1);
        assert_eq!(stop(json!([task("shell", "running"), task("subagent", "completed")])), 0);
        assert_eq!(stop(json!([])), 0);
        // An older Claude Code does not list them.
        assert_eq!(stop(Value::Null), 0);
    }

    /// v4.3: the notification of a finished reply shows the message, not
    /// the line that marks it.
    #[test]
    fn a_finished_reply_is_told_without_its_hidden_lines() {
        let stop = json!({
            "hook_event_name": "Stop",
            "session_id": "0123456789abcdef",
            "cwd": "/home/me/shop",
            "last_assistant_message": "Send this to Ahmed:\n\n[send]: # \"Ahmed Ali | WhatsApp\"\n```\nThe PRD is ready.\n```\n\n[next]: # \"He signed | Not yet\"",
        });
        let event = map_event(&stop).expect("a stop event");
        assert_eq!(event["kind"], "stop");
        assert_eq!(event["message"], "Send this to Ahmed: ``` The PRD is ready. ```");
        assert_eq!(event["project"], "shop");
    }
}
