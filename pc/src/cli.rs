//! User-facing CLI commands that talk to the running daemon.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use qrcode::render::unicode::Dense1x2;
use qrcode::{EcLevel, QrCode};
use serde_json::{json, Value};

use crate::ask;
use crate::config::now_ms;
use crate::control;
use crate::install;
use crate::paths;

const CLI_TIMEOUT: Duration = Duration::from_secs(3);
/// `sessions` / `chat` may read transcripts (up to 4 MB each).
const TRANSCRIPT_TIMEOUT: Duration = Duration::from_secs(15);
const PAIR_WAIT: Duration = Duration::from_secs(300);
const CHAT_ITEMS: u64 = 20;

fn not_running_hint() -> String {
    format!(
        "The Mewo on Fire daemon is not running (no answer on {}).\n\
         Start it with:   {}\n\
         Or install it:   mewo install\n\
         Or run it in a terminal:   mewo daemon",
        paths::socket_path().display(),
        install::start_command()
    )
}

fn too_old_hint() -> String {
    format!(
        "the running daemon is too old for this; restart it: {}",
        install::restart_command()
    )
}

/// Send a request to the daemon; turn transport errors into a friendly hint and
/// `{"ok":false}` into an error.
fn call(req: &Value) -> Result<Value> {
    call_with(req, CLI_TIMEOUT)
}

fn call_with(req: &Value, timeout: Duration) -> Result<Value> {
    let resp = control::request(req, timeout)
        .map_err(|e| anyhow!("{}\n({e:#})", not_running_hint()))?;
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        if err == "unknown_cmd" {
            bail!("{}", too_old_hint());
        }
        bail!("daemon error: {err}");
    }
    Ok(resp)
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// A session's state, or how it ended when that was not in order (v4.4).
fn status_of(session: &Value) -> &str {
    match (str_field(session, "state"), str_field(session, "outcome")) {
        ("idle" | "ended", outcome @ ("failed" | "stopped")) => outcome,
        (state, _) => state,
    }
}

fn u64_field(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn device_ids(resp: &Value) -> HashSet<String> {
    resp.get("devices")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|d| str_field(d, "id").to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn render_qr(payload: &str) -> Result<String> {
    let code = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::L)?;
    // Inverted: light modules (and the quiet zone) are drawn as blocks so the
    // code scans on dark terminal backgrounds.
    Ok(code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

pub fn pair() -> Result<()> {
    let before = device_ids(&call(&json!({"cmd": "devices"}))?);
    let resp = call(&json!({"cmd": "pair"}))?;
    let payload = str_field(&resp, "qr").to_string();
    if payload.is_empty() {
        bail!("daemon returned an empty pairing payload");
    }

    let qr = render_qr(&payload)?;
    println!();
    println!("Scan this QR code with the Mewo on Fire app:");
    println!();
    println!("{qr}");
    println!();
    println!("Or paste this into the app:");
    println!("{payload}");
    println!();

    if let Ok(parsed) = serde_json::from_str::<Value>(&payload) {
        let hosts: Vec<&str> = parsed
            .get("hosts")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if hosts.is_empty() {
            println!("Warning: no LAN IPv4 address found; the phone will have to find this PC via mDNS.");
        } else {
            println!("PC addresses: {}", hosts.join(", "));
        }
    }
    let expires = u64_field(&resp, "expires_in").max(1);
    println!(
        "Code expires in {} minutes. Waiting for the phone to pair... (Ctrl+C to cancel)",
        expires.div_ceil(60)
    );

    let deadline = Instant::now() + PAIR_WAIT.min(Duration::from_secs(expires));
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(1));
        let resp = match control::request(&json!({"cmd": "devices"}), CLI_TIMEOUT) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let new: Vec<&Value> = resp
            .get("devices")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|d| !before.contains(str_field(d, "id")))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(dev) = new.first() {
            println!();
            println!(
                "Paired with {} (device id {})",
                str_field(dev, "name"),
                str_field(dev, "id")
            );
            return Ok(());
        }
    }
    bail!("pairing code expired; run `mewo pair` again")
}

pub fn devices() -> Result<()> {
    let resp = call(&json!({"cmd": "devices"}))?;
    let list = resp
        .get("devices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if list.is_empty() {
        println!("No paired devices. Run `mewo pair` to add one.");
        return Ok(());
    }
    let name_width = list
        .iter()
        .map(|d| str_field(d, "name").chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    println!("{:<10}{:<w$}  PAIRED", "ID", "NAME", w = name_width);
    for d in &list {
        println!(
            "{:<10}{:<w$}  {}",
            str_field(d, "id"),
            str_field(d, "name"),
            format_ms(u64_field(d, "created")),
            w = name_width
        );
    }
    println!();
    println!("Revoke a device with: mewo revoke <ID>");
    Ok(())
}

pub fn revoke(id: &str) -> Result<()> {
    let resp = control::request(&json!({"cmd": "revoke", "id": id}), CLI_TIMEOUT)
        .map_err(|e| anyhow!("{}\n({e:#})", not_running_hint()))?;
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        println!("Revoked device {id}. It will be disconnected and can no longer connect.");
        return Ok(());
    }
    match str_field(&resp, "error") {
        "not_found" => bail!("no paired device with id {id} (see `mewo devices`)"),
        other => bail!("daemon error: {other}"),
    }
}

pub fn status() -> Result<()> {
    let resp = call(&json!({"cmd": "status"}))?;
    let hosts: Vec<String> = resp
        .get("hosts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    // The relay is listed with the addresses for the phones; here it gets a
    // line of its own.
    let hosts: Vec<String> = hosts.into_iter().filter(|h| !h.contains("://")).collect();
    println!("Mewo on Fire daemon: running");
    if !str_field(&resp, "needs").is_empty() {
        println!("\n  {}\n", str_field(&resp, "needs"));
    }
    println!(
        "  PC name:      {} (id {})",
        str_field(&resp, "name"),
        str_field(&resp, "pc_id")
    );
    println!("  Port:         {}", u64_field(&resp, "port"));
    println!(
        "  Addresses:    {}",
        if hosts.is_empty() {
            "(none found)".to_string()
        } else {
            hosts.join(", ")
        }
    );
    let relay = str_field(&resp, "relay");
    if !relay.is_empty() {
        let up = resp.get("relay_up").and_then(Value::as_bool).unwrap_or(false);
        println!(
            "  Relay:        {relay} ({})",
            if up { "connected" } else { "not connected" }
        );
    }
    println!("  Cert SHA-256: {}", str_field(&resp, "fp"));
    println!(
        "  Devices:      {} paired, {} connected",
        u64_field(&resp, "devices"),
        u64_field(&resp, "connected")
    );
    println!("  Last event:   #{}", u64_field(&resp, "last_id"));
    println!(
        "  Pending:      {} request(s) waiting for an answer",
        u64_field(&resp, "pending")
    );
    println!(
        "  Sessions:     {} known, {} listening for phone messages",
        u64_field(&resp, "sessions"),
        u64_field(&resp, "listening")
    );
    println!("  Socket:       {}", paths::socket_path().display());
    Ok(())
}

/// `mewo relay <url>` / `mewo relay off`: where phones outside the
/// LAN connect through. Paired phones learn it the next time they connect.
pub fn relay(url: &str) -> Result<()> {
    let off = matches!(url, "off" | "none" | "");
    let url = if off { String::new() } else { crate::relay::parse_url(url)? };
    // v4.10: a running daemon changes over by itself; an older one, or one
    // that does not answer, reads its config when it starts.
    let live = control::request(&json!({"cmd": "relay_set", "url": url}), CLI_TIMEOUT)
        .is_ok_and(|r| r.get("ok").and_then(Value::as_bool) == Some(true));
    if !live {
        crate::config::set_relay(&url)?;
    }
    if off {
        println!("Relay off: phones connect on the local network only.");
    } else {
        println!("Relay set to {url}.");
    }
    if live {
        println!("`mewo status` shows whether it is connected.");
        return Ok(());
    }
    let restart = install::restart_command();
    let restarted = std::process::Command::new("sh")
        .arg("-c")
        .arg(&restart)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if restarted {
        println!("Daemon restarted. `mewo status` shows the relay.");
    } else {
        println!("Restart the daemon to apply it: {restart}");
    }
    Ok(())
}

/// `mewo suggestions on|off`. The hooks read the setting on every
/// prompt, so it applies from the next one.
pub fn suggestions(on: bool) -> Result<()> {
    crate::config::set_suggestions(on)?;
    if on {
        println!("Suggestions on: Claude ends its replies with suggested next messages,");
        println!("which the app shows as buttons. It applies from your next prompt.");
    } else {
        println!("Suggestions off.");
    }
    Ok(())
}

/// `mewo outbox on|off` (v4.3). The hooks read the setting on every
/// prompt, so it applies from the next one. Messages Claude marked are
/// listed either way.
pub fn outbox(on: bool) -> Result<()> {
    crate::config::set_outbox(on)?;
    if on {
        println!("To send on: when a reply asks you to send someone a message, Claude marks it");
        println!("and Mewo lists it by person (To send). It applies from your next prompt.");
    } else {
        println!("To send off: Claude is no longer asked to mark the messages you have to send.");
    }
    Ok(())
}

/// `mewo auto-continue [on|off]` (v4.6): the tick box of the console. Read
/// when a connection drops, so it applies at once.
pub fn auto_continue(on: Option<bool>) -> Result<()> {
    if let Some(on) = on {
        crate::config::set_auto_continue(on)?;
    }
    if crate::config::auto_continue() {
        println!("Auto-continue on: a session the internet dropped is told to carry on when it is back.");
    } else {
        println!("Auto-continue off: a session the internet dropped waits for you to write in it.");
    }
    Ok(())
}

/// `mewo outbox` (v4.3): the messages the sessions asked the user to send
/// and that are not marked sent, newest first.
pub fn outbox_list() -> Result<()> {
    let resp = call(&json!({"cmd": "outbox"}))?;
    let items = resp
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let unsent: Vec<&Value> = items.iter().filter(|i| u64_field(i, "sent_at") == 0).collect();
    if unsent.is_empty() {
        println!("Nothing to send. When a session asks you to send someone a message, it is listed here.");
        if !items.is_empty() {
            println!("({} already sent: see To send in the app or the console.)", items.len());
        }
        return Ok(());
    }
    let now = now_ms();
    for item in &unsent {
        let to = match str_field(item, "to") {
            "" => "Unknown",
            to => to,
        };
        match str_field(item, "via") {
            "" => println!("{to}"),
            via => println!("{to} · {via}"),
        }
        let session = match (str_field(item, "session_title"), str_field(item, "project")) {
            ("", "") => str_field(item, "session_id").chars().take(8).collect::<String>(),
            (title, "") => title.to_string(),
            ("", project) => project.to_string(),
            (title, project) => format!("{project} / {title}"),
        };
        println!("  {session} · {}", ago(now, u64_field(item, "ts")));
        let text = str_field(item, "text");
        let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        let mut line = ask::truncate_chars(first, 100);
        // More follows the first line.
        if !line.ends_with('…') && text.lines().filter(|l| !l.trim().is_empty()).count() > 1 {
            line.push_str(" …");
        }
        println!("  {line}");
        println!();
    }
    println!("{} to send. Copy a message and mark it sent in the app or the console (To send).", unsent.len());
    Ok(())
}

pub fn test() -> Result<()> {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let event = json!({
        "kind": "stop",
        "project": "mewo-on-fire",
        "cwd": cwd,
        "session": "test",
        "message": "Test notification from Mewo on Fire",
        "detail": "",
    });
    call(&json!({"cmd": "emit", "event": event}))?;
    let connected = call(&json!({"cmd": "status"}))
        .map(|s| u64_field(&s, "connected"))
        .unwrap_or(0);
    println!("Sent test notification ({connected} device(s) connected right now).");
    Ok(())
}

/// The fake hook input of `mewo test-ask [question|plan]` (v4.2) and what
/// the line printed calls it: a Bash permission request when no kind is
/// named, two questions (pick one, select several) or a short plan. None
/// for any other word.
fn test_ask_input(kind: &str, cwd: &str) -> Option<(Value, &'static str)> {
    let (tool, tool_input, what) = match kind {
        "" | "permission" => (
            "Bash",
            json!({
                "command": "echo hello from Mewo on Fire",
                "description": "Test request from `mewo test-ask`",
            }),
            "permission request (Bash: echo hello from Mewo on Fire)",
        ),
        "question" => (
            "AskUserQuestion",
            json!({"questions": [
                {
                    "question": "Which database should the test project use?",
                    "header": "Database",
                    "multiSelect": false,
                    "options": [
                        {"label": "SQLite", "description": "One file, nothing to install."},
                        {"label": "PostgreSQL", "description": "A server, as in production."},
                        {"label": "None yet", "description": "Keep the data in memory for now."},
                    ],
                },
                {
                    "question": "Which checks should run before a commit?",
                    "header": "Checks",
                    "multiSelect": true,
                    "options": [
                        {"label": "Lint", "description": "Style and common mistakes."},
                        {"label": "Type check", "description": "The whole project."},
                        {"label": "Tests", "description": "The full suite."},
                    ],
                },
            ]}),
            "question (two questions from `mewo test-ask question`)",
        ),
        "plan" => (
            "ExitPlanMode",
            json!({"plan": "# Test plan from `mewo test-ask plan`\n\n1. Add a greeting to the README.\n2. Run the tests.\n3. Open a pull request.\n\nNothing is changed: this plan only tests the approval."}),
            "plan approval (a short plan from `mewo test-ask plan`)",
        ),
        _ => return None,
    };
    let mut hook_input = json!({
        "hook_event_name": "PermissionRequest",
        "session_id": "test",
        "cwd": cwd,
        "tool_name": tool,
        "tool_input": tool_input,
    });
    if tool == "Bash" {
        hook_input["permission_suggestions"] = json!([{
            "type": "addRules",
            "rules": [{"toolName": "Bash", "ruleContent": "echo hello from Mewo on Fire"}],
            "behavior": "allow",
            "destination": "localSettings",
        }]);
    }
    Some((hook_input, what))
}

/// Send a fake Bash permission request (or, v4.2, a question or a plan:
/// `mewo test-ask question|plan`) through the same path as the `ask` hook,
/// wait for the answer from a phone or the console and print it with the
/// hook output it would produce.
pub fn test_ask() -> Result<()> {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The kind is read here: main.rs calls this without arguments.
    let kind = std::env::args().nth(2).unwrap_or_default();
    let Some((hook_input, what)) = test_ask_input(kind.trim(), &cwd) else {
        bail!("usage: mewo test-ask [question|plan]");
    };
    let request = ask::map_request(&hook_input);

    println!("Sending a test {what}...");
    println!("Answer it on the phone or in the Mewo console (Ctrl+C to cancel).");
    // Not a Claude Code session of its own: the entrypoint of a session this
    // may be run from (a headless one is not kept for the console) is left out.
    let resp = ask::ask_daemon_from(&request, "", false, "")
        .map_err(|e| anyhow!("{}\n({e:#})", not_running_hint()))?;

    if let Some(answer) = ask::reply_answer(&resp) {
        println!("Answer:      {answer}");
        match ask::hook_output(&hook_input, answer) {
            Some(out) => println!("Hook output: {out}"),
            None => println!("Hook output: (none; the answer does not fit, Claude Code would show its prompt)"),
        }
        return Ok(());
    }
    match str_field(&resp, "error") {
        "no_devices" => {
            println!("No phone is connected and no Mewo console is on screen; the hook would fall back to the normal prompt.");
            Ok(())
        }
        "unknown_cmd" => bail!("{}", too_old_hint()),
        "" => bail!("daemon error: unknown error"),
        other => bail!("daemon error: {other}"),
    }
}

#[cfg(test)]
mod test_ask_tests {
    use super::test_ask_input;
    use crate::ask;
    use serde_json::{json, Value};

    #[test]
    fn test_ask_sends_a_permission_a_question_or_a_plan() {
        let request = |kind: &str| ask::map_request(&test_ask_input(kind, "/tmp/shop").expect("a kind").0);

        // No kind stays the Bash permission request, with "always allow".
        for kind in ["", "permission"] {
            let r = request(kind);
            assert_eq!(r["kind"], "permission");
            assert_eq!(r["tool"], "Bash");
            assert_eq!(r["can_allow_always"], true);
            assert_eq!(r["questions"], json!([]));
        }

        let r = request("question");
        assert_eq!(r["kind"], "question");
        assert_eq!(r["can_allow_always"], false);
        let questions = r["questions"].as_array().unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0]["multiSelect"], false);
        let options = questions[0]["options"].as_array().unwrap();
        assert_eq!(options.len(), 3);
        assert!(options.iter().all(|o| !o["label"].as_str().unwrap().is_empty() && !o["description"].as_str().unwrap().is_empty()));
        assert_eq!(questions[1]["multiSelect"], true);
        assert!(questions.iter().all(|q| !q["question"].as_str().unwrap().is_empty() && !q["header"].as_str().unwrap().is_empty()));

        let r = request("plan");
        assert_eq!(r["kind"], "plan");
        assert_eq!(r["title"], "Approve the plan");
        assert!(r["detail"].as_str().unwrap().contains("1. Add a greeting"));

        assert!(test_ask_input("bash", "/tmp/shop").is_none());
    }

    #[test]
    fn a_console_answer_to_each_test_request_gives_hook_output() {
        let answers: [(&str, Value); 3] = [
            ("", json!({"action": "allow_always"})),
            ("question", json!({"answers": {
                "Which database should the test project use?": "SQLite",
                "Which checks should run before a commit?": "Lint, Tests, and the build",
            }})),
            ("plan", json!({"action": "reject", "message": ""})),
        ];
        for (kind, answer) in answers {
            let (hook_input, _) = test_ask_input(kind, "/tmp/shop").unwrap();
            let request: crate::requests::Request = serde_json::from_value(ask::map_request(&hook_input)).unwrap();
            let checked = crate::requests::console_answer(&request, &answer).unwrap();
            assert!(ask::hook_output(&hook_input, &checked).is_some(), "{kind}");
        }
    }
}

/// List the Claude Code sessions the daemon knows (PROTOCOL.md v1.2).
pub fn sessions() -> Result<()> {
    let resp = call_with(&json!({"cmd": "sessions"}), TRANSCRIPT_TIMEOUT)?;
    let list = resp
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if list.is_empty() {
        println!("No sessions yet. They appear after the next prompt or reply in Claude Code");
        println!("(run `mewo install` once so the v1.2 hooks are in place).");
        return Ok(());
    }
    let now = now_ms();
    let mut any_read_only = false;
    println!(
        "{:<10}{:<10}{:<8}{:<8}{:<10}PROJECT / TITLE",
        "SESSION", "STATE", "LISTEN", "QUEUED", "ACTIVE"
    );
    for s in &list {
        let mut state = status_of(s).to_string();
        if s.get("read_only").and_then(Value::as_bool) == Some(true) {
            state.push('*');
            any_read_only = true;
        }
        let listening = s.get("listening").and_then(Value::as_bool) == Some(true);
        println!(
            "{:<10}{:<10}{:<8}{:<8}{:<10}{} / {}",
            str_field(s, "short"),
            state,
            if listening { "yes" } else { "-" },
            u64_field(s, "queued"),
            ago(now, u64_field(s, "last_ts")),
            str_field(s, "project"),
            str_field(s, "title")
        );
    }
    println!();
    if any_read_only {
        println!("* read-only: Claude is running agents at high effort");
    }
    println!("Show a session's chat with: mewo chat <SESSION>");
    Ok(())
}

/// Print the last chat items of the session whose id starts with `prefix`.
pub fn chat(prefix: &str) -> Result<()> {
    let resp = control::request(
        &json!({"cmd": "chat", "session": prefix, "limit": CHAT_ITEMS}),
        TRANSCRIPT_TIMEOUT,
    )
    .map_err(|e| anyhow!("{}\n({e:#})", not_running_hint()))?;
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        match str_field(&resp, "error") {
            "not_found" => bail!("no session id starts with {prefix} (see `mewo sessions`)"),
            "ambiguous" => bail!("{prefix} matches several sessions; use more characters"),
            "unknown_cmd" => bail!("{}", too_old_hint()),
            "" => bail!("daemon error: unknown error"),
            other => bail!("daemon error: {other}"),
        }
    }
    let empty = json!({});
    let session = resp.get("session").unwrap_or(&empty);
    let mut flags: Vec<String> = Vec::new();
    if session.get("listening").and_then(Value::as_bool) == Some(true) {
        flags.push("listening".to_string());
    }
    if session.get("read_only").and_then(Value::as_bool) == Some(true) {
        flags.push("read-only".to_string());
    }
    let queued = u64_field(session, "queued");
    if queued > 0 {
        flags.push(format!("{queued} queued"));
    }
    println!(
        "{} ({} · {})",
        str_field(session, "title"),
        str_field(session, "project"),
        str_field(session, "id")
    );
    println!(
        "State: {}{}",
        status_of(session),
        if flags.is_empty() {
            String::new()
        } else {
            format!(" ({})", flags.join(", "))
        }
    );
    println!();

    let items = resp
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        println!("(no messages)");
        return Ok(());
    }
    for item in &items {
        let time = format_hm(u64_field(item, "ts"));
        let text = str_field(item, "text");
        let who = match str_field(item, "role") {
            "user" => "you",
            "assistant" => "claude",
            "phone" => "you (phone)",
            "tool" => {
                println!("{time}  [{}] {}", str_field(item, "tool"), text);
                continue;
            }
            other => other,
        };
        println!("{time}  {who}:");
        for line in text.lines() {
            println!("    {line}");
        }
        let images = item.get("images").and_then(Value::as_array).map_or(0, Vec::len);
        if images > 0 && str_field(item, "role") == "phone" {
            println!("    [{images} image(s)]");
        }
    }
    println!();
    println!("(times in UTC)");
    Ok(())
}

/// "12s ago", "5m ago", "3h ago", "2d ago".
pub(crate) fn ago(now: u64, ms: u64) -> String {
    if ms == 0 {
        return "-".to_string();
    }
    let secs = now.saturating_sub(ms) / 1000;
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

/// Unix ms → "HH:MM" (UTC).
fn format_hm(ms: u64) -> String {
    if ms == 0 {
        return "--:--".to_string();
    }
    let rem = (ms / 1000) % 86_400;
    format!("{:02}:{:02}", rem / 3600, (rem % 3600) / 60)
}

/// Unix ms → "YYYY-MM-DD HH:MM UTC" (no timezone database needed).
fn format_ms(ms: u64) -> String {
    if ms == 0 {
        return "-".to_string();
    }
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// Unix ms → "YYYY-MM-DDTHH:MM:SS.000Z", as Claude Code stamps a
/// transcript line.
fn format_rfc3339(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's days-from-civil inverse.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `mewo demo`: a sample Claude Code session (with its chat) and a finished
/// event, so the app has something to show without Claude Code running —
/// for a first look, and for App Review. `mewo test-ask` adds a permission
/// prompt to answer from the phone.
pub fn demo() -> Result<()> {
    let dir = paths::state_dir().join("demo");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let session_id = "de3a0000-0000-4000-8000-00000000d3a0";
    let cwd = dir.join("shop");
    std::fs::create_dir_all(&cwd)?;
    let transcript = dir.join("shop.jsonl");
    // The chat happened just now: a message to send that is older than 90
    // days is not listed (outbox.rs), and the demo has one (v4.3).
    let start = now_ms().saturating_sub(120_000);
    let at = |secs: u64| format_rfc3339(start + secs * 1000);
    let lines = [
        json!({"type":"user","uuid":"d1","timestamp":at(0),"sessionId":session_id,"cwd":cwd,
            "message":{"role":"user","content":"The checkout total is wrong when a coupon is applied twice. Can you find the bug and fix it?"}}),
        json!({"type":"assistant","uuid":"d2","timestamp":at(8),"sessionId":session_id,
            "message":{"role":"assistant","content":[
                {"type":"text","text":"I'll look at how coupons are applied in the cart first."},
                {"type":"tool_use","id":"t1","name":"Grep","input":{"pattern":"applyCoupon","path":"src"}},
                {"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"src/cart/total.ts"}},
                {"type":"tool_use","id":"t3","name":"Bash","input":{"command":"npm test -- cart","description":"Run the cart tests"}}]}}),
        json!({"type":"user","uuid":"d3","timestamp":at(30),"sessionId":session_id,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":"12 passing, 1 failing"}]}}),
        json!({"type":"assistant","uuid":"d4","timestamp":at(55),"sessionId":session_id,
            "message":{"role":"assistant","content":[
                {"type":"text","text":"Found it. `applyCoupon` pushes the coupon onto `cart.coupons` without checking whether it is already there, so the discount is counted twice.\n\nThe fix is a guard at the top of the function:\n\n```ts\nexport function applyCoupon(cart: Cart, code: string) {\n  if (cart.coupons.includes(code)) return cart;\n  cart.coupons.push(code);\n  return recalc(cart);\n}\n```\n\nI also added a test, **applies a coupon only once**, which fails before the change and passes after it."},
                {"type":"tool_use","id":"t4","name":"Edit","input":{"file_path":"src/cart/coupon.ts","old_string":"cart.coupons.push(code);","new_string":"if (cart.coupons.includes(code)) return cart;\n  cart.coupons.push(code);"}},
                {"type":"tool_use","id":"t5","name":"Bash","input":{"command":"npm test -- cart","description":"Run the cart tests again"}}]}}),
        json!({"type":"user","uuid":"d5","timestamp":at(80),"sessionId":session_id,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t5","content":"13 passing"}]}}),
        json!({"type":"assistant","uuid":"d6","timestamp":at(91),"sessionId":session_id,
            "message":{"role":"assistant","content":[{"type":"text","text":"All 13 tests pass now. The double-discount is gone and the change is a one-line guard in `coupon.ts`.\n\nSupport reported this one, so here is a note you can send to Layla:\n\n[send]: # \"Layla Hassan | Slack\"\n```\nHi Layla, the double coupon discount at checkout is fixed. It ships with the next release, and the customers who reported it will not see it again.\n```\n\nDo you want me to commit it?\n\n[next]: # \"Yes, commit it | Show me the diff first\""}]}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    paths::write_atomic(&transcript, text.as_bytes(), 0o644)?;

    let cwd_s = cwd.to_string_lossy().into_owned();
    let tp = transcript.to_string_lossy().into_owned();
    call(&json!({
        "cmd": "session_state", "session_id": session_id, "cwd": cwd_s, "transcript_path": tp, "state": "working",
    }))?;
    let message = "All 13 tests pass now. The double-discount is gone and the change is a one-line guard in coupon.ts.\n\nDo you want me to commit it?";
    let event = json!({
        "kind": "stop", "project": "shop", "cwd": cwd_s, "session": &session_id[..8],
        "message": message, "detail": "", "session_id": session_id,
    });
    call(&json!({"cmd": "emit", "event": event, "session_id": session_id, "transcript_path": tp}))?;
    println!("Demo session \"shop\" is in the app: Sessions → shop shows the chat, History shows the event,");
    println!("To send shows the note the session wrote for a colleague.");
    println!("Run `mewo test-ask` for a permission prompt to answer from the phone, `mewo test` for a notification.");
    Ok(())
}

#[cfg(test)]
mod demo_tests {
    use super::*;

    /// The demo's transcript is stamped the way Claude Code stamps one: the
    /// transcript reader gets the same time back.
    #[test]
    fn a_time_is_written_as_the_transcript_reader_reads_it() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_rfc3339(1_797_242_405_999), "2026-12-14T10:00:05.000Z");
        for ms in [1_797_242_405_000u64, 1_709_251_199_000, 4_102_444_800_000] {
            assert_eq!(crate::transcript::parse_ts(&format_rfc3339(ms)), Some(ms));
        }
    }
}
