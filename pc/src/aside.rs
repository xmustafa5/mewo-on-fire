//! v4.15: side questions about a session, from the console's Sessions view.
//!
//! A copy of the conversation answers (`claude -p --resume … --fork-session`,
//! not saved): the session itself is not told, and its transcript stays as it
//! is. The copy can read files and nothing else, and runs no hooks, so Mewo
//! does not take it for a session.
//!
//! Kept in memory only: a restart of the daemon ends and forgets them.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::now_ms;
use crate::{history, outbox, runner, suggest, transcript};

/// At once, over all sessions: each reads a whole conversation.
const MAX_RUNNING: usize = 3;
const MAX_KEPT: usize = 60;
const MAX_CHARS: usize = 12_000;
const TIME_LIMIT: Duration = Duration::from_secs(5 * 60);
/// Neither Mewo's hooks nor any other: the copy is nobody's session.
pub const NO_HOOKS: &str = r#"{"disableAllHooks":true}"#;

#[derive(Clone, Debug, PartialEq)]
struct Turn {
    question: String,
    answer: String,
    /// `working`, `done`, `failed` or `stopped`.
    state: &'static str,
    error: String,
}

struct Aside {
    n: u64,
    session: String,
    ts: u64,
    turns: Vec<Turn>,
    child: Option<Arc<Mutex<Child>>>,
}

impl Aside {
    fn working(&self) -> bool {
        self.turns.last().is_some_and(|t| t.state == "working")
    }
}

static ALL: Mutex<Vec<Aside>> = Mutex::new(Vec::new());

fn all() -> MutexGuard<'static, Vec<Aside>> {
    ALL.lock().unwrap_or_else(|p| p.into_inner())
}

fn no(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into()})
}

/// `session_asides`: the side questions of a session, the oldest first.
pub fn list(session: &str) -> Value {
    let asides: Vec<Value> = all()
        .iter()
        .filter(|a| a.session == session)
        .map(|a| {
            let turns: Vec<Value> = a.turns.iter().map(|t| json!({"q": t.question, "a": shown(&t.answer), "state": t.state, "error": t.error})).collect();
            json!({"n": a.n, "ts": a.ts, "turns": turns})
        })
        .collect();
    json!({"ok": true, "asides": asides})
}

/// Without the lines Mewo asks sessions for: the copy has read them, and may
/// write one too.
fn shown(answer: &str) -> String {
    transcript::strip_echo(&suggest::split(&outbox::split(answer).0).0)
}

/// `session_aside`: asks. `after`: the side question it goes on from. The
/// answer is read with `list` while it is written. Blocking (file IO).
pub fn ask(session: &str, text: &str, after: Option<u64>) -> Value {
    let text: String = text.trim().chars().take(MAX_CHARS).collect();
    if text.is_empty() {
        return no("Write a question first");
    }
    if session.is_empty() || !session.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return no("Not a session id");
    }
    if let Err(e) = runner::ready() {
        return no(e);
    }
    let Some(past) = history::find(session) else { return no("Its conversation is not on this computer") };
    if !std::path::Path::new(&past.cwd).is_dir() {
        return no(format!("Its folder is gone: {}", past.cwd));
    }
    let turn = Turn { question: text.clone(), answer: String::new(), state: "working", error: String::new() };
    // Taken before it starts: two clicks cannot both be the third.
    let (n, prompt) = {
        let mut g = all();
        if g.iter().filter(|a| a.working()).count() >= MAX_RUNNING {
            return no(format!("{MAX_RUNNING} side questions are being answered already. Wait for one, or stop one"));
        }
        if let Some(n) = after {
            let Some(a) = g.iter_mut().find(|a| a.n == n && a.session == session) else { return no("That side question is gone. Ask it as a new one") };
            if a.working() {
                return no("It is still answering the one before");
            }
            let prompt = prompt(&a.turns, &text);
            a.turns.push(turn);
            (n, prompt)
        } else {
            let n = now_ms().max(g.iter().map(|a| a.n + 1).max().unwrap_or(0));
            g.push(Aside { n, session: session.to_string(), ts: now_ms(), turns: vec![turn], child: None });
            while g.len() > MAX_KEPT {
                let Some(i) = g.iter().position(|a| !a.working()) else { break };
                g.remove(i);
            }
            (n, prompt(&[], &text))
        }
    };
    match start(&past.cwd, session) {
        Ok(child) => {
            follow(n, child, prompt);
            json!({"ok": true, "n": n})
        }
        Err(e) => {
            finish(n, "failed", &e);
            no(e)
        }
    }
}

/// `session_aside_stop`: stops the answer, or with `remove` takes the side
/// question off the list too.
pub fn stop(n: u64, remove: bool) -> Value {
    let child = {
        let mut g = all();
        let Some(i) = g.iter().position(|a| a.n == n) else { return json!({"ok": true}) };
        if g[i].working() {
            if let Some(t) = g[i].turns.last_mut() {
                t.state = "stopped";
            }
        }
        let child = g[i].child.take();
        if remove {
            g.remove(i);
        }
        child
    };
    if let Some(c) = child {
        let _ = c.lock().unwrap_or_else(|p| p.into_inner()).kill();
    }
    json!({"ok": true})
}

/// The options of the copy. Tools: reading only, and no MCP servers.
fn arguments(session: &str) -> Vec<&str> {
    vec![
        "-p", "--resume", session, "--fork-session", "--no-session-persistence",
        "--tools=Read,Grep,Glob", "--strict-mcp-config", "--permission-mode", "dontAsk", "--settings", NO_HOOKS,
        "--output-format", "stream-json", "--verbose", "--include-partial-messages",
    ]
}

fn start(folder: &str, session: &str) -> Result<Child, String> {
    let bin = runner::claude_bin().ok_or("Claude Code is not installed")?;
    Command::new(bin)
        .args(arguments(session))
        .current_dir(folder)
        .env("PATH", runner::session_path())
        .env_remove("CLAUDECODE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start claude: {e}"))
}

fn prompt(earlier: &[Turn], text: &str) -> String {
    let mut out = String::from(
        "This is a side question from the user about the conversation above. You are a copy of that session: the session itself goes on without you and does not see this. \
         Answer the question directly and briefly, from the conversation and, where it helps, from files you read. \
         Do not go on with the session's work, change nothing, and do not say that you will do something.\n\n",
    );
    let told: Vec<&Turn> = earlier.iter().filter(|t| !t.answer.is_empty()).collect();
    if !told.is_empty() {
        out.push_str("Asked on the side before, with your answers:\n\n");
        for t in told {
            out.push_str(&format!("Question: {}\nAnswer: {}\n\n", t.question, t.answer));
        }
    }
    out.push_str("The side question:\n");
    out.push_str(text);
    out
}

/// Reads the answer to its end, on threads of its own.
fn follow(n: u64, mut child: Child, prompt: String) {
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let child = Arc::new(Mutex::new(child));
    let alone = {
        let mut g = all();
        match g.iter_mut().find(|a| a.n == n && a.working()) {
            Some(a) => {
                a.child = Some(child.clone());
                false
            }
            None => true,
        }
    };
    // Stopped or removed while it was starting.
    if alone {
        let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
    }
    std::thread::spawn(move || {
        if let Some(mut i) = stdin {
            let _ = i.write_all(prompt.as_bytes());
        }
    });
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(e) = stderr {
            let _ = e.take(64 * 1024).read_to_string(&mut text);
        }
        text
    });
    let (watched, began) = (child.clone(), Instant::now());
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(500));
        let mut c = watched.lock().unwrap_or_else(|p| p.into_inner());
        if !matches!(c.try_wait(), Ok(None)) {
            return;
        }
        if began.elapsed() > TIME_LIMIT {
            let _ = c.kill();
            drop(c);
            finish(n, "failed", "It took longer than five minutes");
            return;
        }
    });
    std::thread::spawn(move || {
        let mut heard = Heard::default();
        for line in BufReader::new(stdout.expect("piped")).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if heard.take(&v) {
                if let Some(t) = all().iter_mut().find(|a| a.n == n).and_then(|a| a.turns.last_mut()).filter(|t| t.state == "working") {
                    t.answer = heard.text.clone();
                }
            }
        }
        let said = errors.join().unwrap_or_default();
        match heard.end {
            Some(Ok(())) => finish(n, "done", ""),
            Some(Err(e)) => finish(n, "failed", &e),
            None => finish(n, "failed", said.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("Claude Code ended without an answer")),
        }
    });
}

/// The end of the last turn, unless it was stopped meanwhile.
fn finish(n: u64, state: &'static str, error: &str) {
    if let Some(a) = all().iter_mut().find(|a| a.n == n) {
        if let Some(t) = a.turns.last_mut().filter(|t| t.state == "working") {
            t.state = state;
            t.error = error.chars().take(500).collect();
            a.child = None;
        }
    }
}

/// The answer as the stream tells it.
#[derive(Default)]
struct Heard {
    text: String,
    end: Option<Result<(), String>>,
}

impl Heard {
    /// One line of the stream; whether the text changed.
    fn take(&mut self, v: &Value) -> bool {
        let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or("");
        match s("/type") {
            "stream_event" => match s("/event/type") {
                // Before and after it read a file: two paragraphs.
                "content_block_start" if s("/event/content_block/type") == "text" && !self.text.is_empty() => {
                    self.text.push_str("\n\n");
                    true
                }
                "content_block_delta" if s("/event/delta/type") == "text_delta" => {
                    self.text.push_str(s("/event/delta/text"));
                    true
                }
                _ => false,
            },
            "result" => {
                let words = s("/result").trim();
                let failed = v.get("is_error").and_then(Value::as_bool).unwrap_or(false) || s("/subtype") != "success";
                if failed {
                    self.end = Some(Err(if words.is_empty() { "Claude Code could not answer".to_string() } else { words.to_string() }));
                    return false;
                }
                self.end = Some(Ok(()));
                if self.text.trim().is_empty() {
                    self.text = words.to_string();
                    return true;
                }
                false
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copy_only_reads_and_leaves_the_session_alone() {
        let a = arguments("ab-12");
        for must in ["--fork-session", "--no-session-persistence", "--strict-mcp-config", "--tools=Read,Grep,Glob", NO_HOOKS] {
            assert!(a.contains(&must), "{must}");
        }
        assert!(!a.iter().any(|x| x.contains("dangerously") || x.contains("bypass")));
    }

    #[test]
    fn the_answer_is_read_as_it_is_written() {
        let mut h = Heard::default();
        let delta = |t: &str| json!({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": t}}});
        let block = json!({"type": "stream_event", "event": {"type": "content_block_start", "content_block": {"type": "text"}}});
        assert!(!h.take(&block));
        assert!(h.take(&delta("I look")) && h.take(&block) && h.take(&delta("It is A.")));
        assert_eq!(h.text, "I look\n\nIt is A.");
        assert!(h.end.is_none());
        h.take(&json!({"type": "result", "subtype": "success", "is_error": false, "result": "It is A."}));
        assert_eq!((h.text.as_str(), h.end), ("I look\n\nIt is A.", Some(Ok(()))));
        let mut h = Heard::default();
        h.take(&json!({"type": "result", "subtype": "success", "is_error": true, "result": "Limit reached"}));
        assert_eq!(h.end, Some(Err("Limit reached".to_string())));
    }

    #[test]
    fn a_follow_up_carries_what_was_answered() {
        let t = |q: &str, a: &str| Turn { question: q.into(), answer: a.into(), state: "done", error: String::new() };
        let p = prompt(&[t("Why?", "Because."), t("Lost?", "")], "And then?");
        assert!(p.contains("Question: Why?\nAnswer: Because.") && !p.contains("Lost?") && p.ends_with("The side question:\nAnd then?"));
        assert!(!prompt(&[], "x").contains("before, with your answers"));
    }

    #[test]
    fn a_stopped_answer_stays_stopped() {
        let turn = Turn { question: "q".into(), answer: "half".into(), state: "working", error: String::new() };
        all().push(Aside { n: 7, session: "test-stop".into(), ts: 1, turns: vec![turn], child: None });
        stop(7, false);
        finish(7, "failed", "killed");
        assert_eq!(list("test-stop").pointer("/asides/0/turns/0/state").and_then(Value::as_str), Some("stopped"));
        assert_eq!(list("test-stop").pointer("/asides/0/turns/0/error").and_then(Value::as_str), Some(""));
        stop(7, true);
        assert_eq!(list("test-stop"), json!({"ok": true, "asides": []}));
    }

    /// By hand, with a session of this computer that nobody needs:
    /// MEWO_TEST_SESSION=<id> cargo test real_copy -- --ignored --nocapture
    #[test]
    #[ignore]
    fn a_real_copy_answers_and_goes_on() {
        let id = std::env::var("MEWO_TEST_SESSION").unwrap();
        let before = std::fs::read(history::find(&id).unwrap().path).unwrap();
        let wait = || loop {
            std::thread::sleep(Duration::from_millis(300));
            let l = list(&id);
            if !all().iter().any(|a| a.session == id && a.working()) {
                return l;
            }
        };
        let n = ask(&id, "What is the secret word? The word only.", None)["n"].as_u64().unwrap();
        println!("{}", wait());
        assert_eq!(ask(&id, "Spell it backwards.", Some(n))["ok"], true);
        println!("{}", wait());
        let m = ask(&id, "Write a long essay about it.", None)["n"].as_u64().unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        stop(m, false);
        println!("{}", wait());
        assert_eq!(std::fs::read(history::find(&id).unwrap().path).unwrap(), before);
        println!("{}", crate::commands::list(&id, "").to_string().chars().take(600).collect::<String>());
    }

    #[test]
    fn what_cannot_be_asked_is_refused() {
        assert_eq!(ask("ab", "  ", None)["ok"], false);
        assert_eq!(ask("--help", "x", None)["error"], "Not a session id");
    }
}
