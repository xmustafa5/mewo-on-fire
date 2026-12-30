//! v4.15: the "/" commands of a session, for the console's Sessions view.
//!
//! The list is Claude Code's own: started in the session's folder and asked
//! for it (`initialize`), it answers without a message, a session or a hook.
//!
//! A message from the console wakes Claude as a hook's note, so Claude runs
//! a command with its Skill tool. Claude Code's own ones (/compact, /model…)
//! only run where they are typed, and are listed as `window`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{aside, history, paths, runner};

const FRESH: Duration = Duration::from_secs(10 * 60);
const TIME_LIMIT: Duration = Duration::from_secs(15);

/// Those of Claude Code's own that Claude can run by itself. Any other is
/// taken for one of the window's: said so, and not sent in vain.
const BUILT_IN: [&str; 15] = [
    "claude-api", "claude-approvals", "code-review", "dataviz", "eval-builder", "fewer-permission-prompts", "init", "loop",
    "plugin-authoring", "run", "schedule", "security-review", "simplify", "update-config", "workflow-authoring",
];

static LISTS: Mutex<Option<HashMap<String, (Instant, Vec<Value>)>>> = Mutex::new(None);

/// `session_commands`: what can be typed after "/" in this session.
/// Blocking, a few seconds the first time in a folder.
pub fn list(session: &str, cwd: &str) -> Value {
    let folder = history::find(session).map(|p| p.cwd).filter(|c| Path::new(c).is_dir()).unwrap_or_else(|| cwd.to_string());
    if !Path::new(&folder).is_dir() {
        return json!({"ok": false, "error": "Its folder is gone"});
    }
    if let Some((_, l)) = LISTS.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(&folder)).filter(|(t, _)| t.elapsed() < FRESH) {
        return json!({"ok": true, "commands": l});
    }
    match ask(&folder) {
        Ok(l) => {
            LISTS.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(folder, (Instant::now(), l.clone()));
            json!({"ok": true, "commands": l})
        }
        Err(e) => json!({"ok": false, "error": e}),
    }
}

fn ask(folder: &str) -> Result<Vec<Value>, String> {
    let bin = runner::claude_bin().ok_or("Claude Code is not installed")?;
    let mut child = Command::new(bin)
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--no-session-persistence", "--strict-mcp-config", "--settings", aside::NO_HOOKS])
        .current_dir(folder)
        .env("PATH", runner::session_path())
        .env_remove("CLAUDECODE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start claude: {e}"))?;
    // Kept open until the answer is there: Claude Code ends with its input.
    let mut stdin = child.stdin.take();
    if let Some(i) = stdin.as_mut() {
        let _ = i.write_all(b"{\"type\":\"control_request\",\"request_id\":\"mewo-commands\",\"request\":{\"subtype\":\"initialize\"}}\n");
    }
    let (tx, rx) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let found = serde_json::from_str::<Value>(&line).ok().and_then(|v| v.pointer("/response/response/commands").and_then(Value::as_array).cloned());
                if let Some(c) = found {
                    let _ = tx.send(c);
                    return;
                }
            }
        });
    }
    let got = rx.recv_timeout(TIME_LIMIT);
    let _ = child.kill();
    let _ = child.wait();
    got.map(|c| tidy(&c)).map_err(|_| "Claude Code did not say which commands it has".to_string())
}

/// What the page needs of each: `name`, `about`, `hint`, `aliases`, and
/// `window` for one that only its own window takes.
fn tidy(all: &[Value]) -> Vec<Value> {
    all.iter()
        .filter_map(|c| {
            let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").trim();
            let (name, about) = (s("name"), s("description"));
            // Claude Code's internal ones, and those it only keeps for their old name.
            if name.is_empty() || name.starts_with("__") || name == "workflow-launch-exec" || about.starts_with("(removed)") || about.starts_with("Renamed to") {
                return None;
            }
            let about = if s("menuDescription").is_empty() { about } else { s("menuDescription") };
            let own = c.get("builtin").and_then(Value::as_bool).unwrap_or(false) && !BUILT_IN.contains(&name);
            let mut out = json!({"name": name, "about": crate::ask::truncate_chars(about, 160)});
            if !s("argumentHint").is_empty() {
                out["hint"] = s("argumentHint").into();
            }
            if let Some(a) = c.get("aliases").and_then(Value::as_array).filter(|a| !a.is_empty()) {
                out["aliases"] = a.clone().into();
            }
            if own {
                out["window"] = true.into();
            }
            Some(out)
        })
        .collect()
}

/// What goes with a message that is a command Claude may not start by
/// itself (`disable-model-invocation`): the user typed it, but Claude's
/// Skill tool cannot tell and refuses. Empty for anything else.
pub fn note(text: &str, session: &str, cwd: &str) -> String {
    let Some(name) = typed(text) else { return String::new() };
    let mut roots: Vec<PathBuf> = Vec::new();
    for start in [history::find(session).map(|p| p.cwd).unwrap_or_default(), cwd.to_string()] {
        roots.extend(Path::new(&start).ancestors().filter(|p| p.is_absolute() && p.parent().is_some()).map(|p| p.join(".claude")));
    }
    roots.push(paths::home().join(".claude"));
    match by_hand(&roots, name) {
        Some(file) => format!(
            "\n\n(Mewo on Fire: the user typed this command themself, which the Skill tool cannot see and may refuse. Read {} and follow it, with the words after the command as its arguments.)",
            file.display()
        ),
        None => String::new(),
    }
}

/// The command a message starts with: `/name`, not a path.
fn typed(text: &str) -> Option<&str> {
    let name = text.trim_start().strip_prefix('/')?.split_whitespace().next()?;
    (!name.contains("..") && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))).then_some(name)
}

/// The file of a command that only a person may start.
fn by_hand(roots: &[PathBuf], name: &str) -> Option<PathBuf> {
    let nested = name.replace(':', "/");
    roots.iter().flat_map(|r| [r.join("skills").join(name).join("SKILL.md"), r.join("commands").join(format!("{nested}.md"))]).find(|p| p.is_file()).filter(|p| std::fs::read_to_string(p).is_ok_and(|t| only_by_hand(&t)))
}

fn only_by_hand(file: &str) -> bool {
    let Some(rest) = file.trim_start_matches('\u{feff}').strip_prefix("---") else { return false };
    rest.split("\n---").next().unwrap_or("").lines().any(|l| l.split_once(':').is_some_and(|(k, v)| k.trim() == "disable-model-invocation" && v.trim().trim_matches(['"', '\'']).eq_ignore_ascii_case("true")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_says_what_only_a_window_takes() {
        let l = tidy(&[
            json!({"name": "deploy", "description": "Ships it", "argumentHint": "[env]", "source": "project"}),
            json!({"name": "compact", "description": "Free up context", "builtin": true}),
            json!({"name": "code-review", "description": "Long", "menuDescription": "Short", "aliases": ["review"], "builtin": true}),
            json!({"name": "__remote", "description": "x", "builtin": true}),
            json!({"name": "agents", "description": "(removed) Ask", "builtin": true}),
        ]);
        assert_eq!(l, vec![
            json!({"name": "deploy", "about": "Ships it", "hint": "[env]"}),
            json!({"name": "compact", "about": "Free up context", "window": true}),
            json!({"name": "code-review", "about": "Short", "aliases": ["review"]}),
        ]);
    }

    #[test]
    fn a_path_is_not_a_command() {
        assert_eq!(typed("/deploy now"), Some("deploy"));
        assert_eq!(typed(" /figma:use\nx"), Some("figma:use"));
        for t in ["/Users/x/file", "deploy", "/", "/../x", "a /deploy", "/a..b"] {
            assert_eq!(typed(t), None, "{t}");
        }
    }

    #[test]
    fn finds_the_command_only_a_person_may_start() {
        let root = std::env::temp_dir().join(format!("mewo-commands-{}", std::process::id()));
        for (name, flag) in [("mine", "true"), ("free", "false")] {
            let d = root.join("skills").join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndisable-model-invocation: {flag}\n---\nText\ndisable-model-invocation: true\n")).unwrap();
        }
        let roots = [root.clone()];
        assert_eq!(by_hand(&roots, "mine"), Some(root.join("skills/mine/SKILL.md")));
        assert_eq!(by_hand(&roots, "free"), None);
        assert_eq!(by_hand(&roots, "gone"), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
