//! Claude Code's own history on this PC (PROTOCOL.md v4.0 "Projects"): every
//! transcript under `~/.claude/projects`, grouped by the folder its session
//! started in. The phone lists the projects, a project's sessions, and opens
//! one in VS Code. Blocking file IO: call from spawn_blocking.
//!
//! Only the head and the tail of a transcript are read (some are hundreds of
//! MB); a file is read again only when its size or time changed.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

use crate::ask::truncate_chars;
use crate::paths;
use crate::transcript;

/// Read from the start of a transcript, line by line, until the folder and
/// the first prompt are found (a first message can carry MBs of context).
const HEAD_BYTES: u64 = 4 * 1024 * 1024;
/// Read from its end: the latest title (Claude Code writes one again and
/// again as the session goes on).
const TAIL_BYTES: u64 = 512 * 1024;
/// At most this many sessions of one project go to a phone (newest).
pub const MAX_PROJECT_SESSIONS: usize = 200;
const FIRST_PROMPT_CHARS: usize = 300;
/// How `mewo listen` hands a phone message to Claude (listen.rs): the first
/// message of a session started from the phone is found after it.
const PHONE_MARK: &str = "Treat it exactly as if they had typed it in this session:\n\n";

/// One past (or running) session, from its transcript.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Past {
    pub id: String,
    /// The folder the session started in (VS Code's workspace for it).
    pub cwd: String,
    pub title: String,
    pub first_prompt: String,
    /// The transcript's last change, unix ms.
    pub last_ts: u64,
    #[serde(skip)]
    pub path: PathBuf,
}

/// A folder Claude Code has sessions in.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Project {
    pub cwd: String,
    pub name: String,
    pub sessions: usize,
    pub last_ts: u64,
    /// Claude Code trusts the folder (or one above it): a session can start
    /// there without anyone clicking "Trust" on the PC.
    pub trusted: bool,
    /// Sessions of it the daemon sees running now (set by the caller).
    pub live: usize,
}

type Key = (u64, SystemTime);

static CACHE: Mutex<Option<HashMap<PathBuf, (Key, Option<Past>)>>> = Mutex::new(None);

/// Claude Code's folder: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_dir() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home().join(".claude"))
}

/// Claude Code's own settings, where it keeps which folders are trusted.
fn claude_json() -> PathBuf {
    match std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join(".claude.json"),
        None => paths::home().join(".claude.json"),
    }
}

/// Sessions a phone may see: not the folders "Build with me" makes for its
/// steps (they show under Windows and Features), not temporary folders, and
/// not folders that are gone.
fn shown(cwd: &str) -> bool {
    !cwd.is_empty() && !cwd.contains("/.worktrees/") && !cwd.starts_with("/tmp/") && Path::new(cwd).is_dir()
}

/// Every session of every shown project, newest first.
pub fn all() -> Vec<Past> {
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(dirs) = std::fs::read_dir(claude_dir().join("projects")) {
        for dir in dirs.flatten() {
            let Ok(entries) = std::fs::read_dir(dir.path()) else { continue };
            for f in entries.flatten() {
                let p = f.path();
                if p.extension().is_some_and(|e| e == "jsonl") && p.is_file() {
                    files.push(p);
                }
            }
        }
    }
    let mut guard = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    let mut out = Vec::new();
    let mut seen = HashMap::new();
    for path in files {
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        let key: Key = (meta.len(), meta.modified().unwrap_or(UNIX_EPOCH));
        let past = match cache.get(&path) {
            Some((k, past)) if *k == key => past.clone(),
            _ => {
                let past = read_past(&path, key);
                cache.insert(path.clone(), (key, past.clone()));
                past
            }
        };
        seen.insert(path, ());
        if let Some(p) = past.filter(|p| shown(&p.cwd)) {
            out.push(p);
        }
    }
    cache.retain(|p, _| seen.contains_key(p));
    out.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
    out
}

/// The projects, the most recently used first.
pub fn projects(all: &[Past]) -> Vec<Project> {
    let trust = trusted_folders();
    let mut by_cwd: HashMap<&str, Project> = HashMap::new();
    for p in all {
        let e = by_cwd.entry(p.cwd.as_str()).or_insert_with(|| Project {
            cwd: p.cwd.clone(),
            name: Path::new(&p.cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.cwd.clone()),
            trusted: is_trusted(&p.cwd, &trust),
            ..Project::default()
        });
        e.sessions += 1;
        e.last_ts = e.last_ts.max(p.last_ts);
    }
    let mut out: Vec<Project> = by_cwd.into_values().collect();
    out.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
    out
}

/// The session with this id, from any project shown or not (its chat can be
/// read even when its folder is gone).
pub fn find(id: &str) -> Option<Past> {
    if id.is_empty() || id.contains('/') || id.contains("..") {
        return None;
    }
    let dirs = std::fs::read_dir(claude_dir().join("projects")).ok()?;
    for dir in dirs.flatten() {
        let path = dir.path().join(format!("{id}.jsonl"));
        if let Ok(meta) = std::fs::metadata(&path) {
            let key: Key = (meta.len(), meta.modified().unwrap_or(UNIX_EPOCH));
            return read_past(&path, key);
        }
    }
    None
}

/// Whether Claude Code trusts `cwd` (or a folder above it).
pub fn trusted(cwd: &str) -> bool {
    is_trusted(cwd, &trusted_folders())
}

fn trusted_folders() -> HashMap<String, bool> {
    let Ok(text) = std::fs::read_to_string(claude_json()) else { return HashMap::new() };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return HashMap::new() };
    let Some(projects) = v.get("projects").and_then(Value::as_object) else { return HashMap::new() };
    projects
        .iter()
        .map(|(k, p)| (k.trim_end_matches('/').to_string(), p.get("hasTrustDialogAccepted").and_then(Value::as_bool).unwrap_or(false)))
        .collect()
}

fn is_trusted(cwd: &str, trust: &HashMap<String, bool>) -> bool {
    let mut dir = Some(Path::new(cwd));
    while let Some(d) = dir {
        if trust.get(d.to_string_lossy().trim_end_matches('/')).copied().unwrap_or(false) {
            return true;
        }
        dir = d.parent();
    }
    false
}

/// The facts of one transcript; None when it has no conversation at all.
fn read_past(path: &Path, key: Key) -> Option<Past> {
    let id = path.file_stem()?.to_string_lossy().into_owned();
    let mut facts = Facts::default();
    let mut file = File::open(path).ok()?;
    let read = read_head(&mut file, &mut facts).ok()?;
    if key.0 > read {
        let start = key.0.saturating_sub(TAIL_BYTES).max(read);
        if file.seek(SeekFrom::Start(start)).is_ok() {
            let mut tail = Vec::new();
            if file.take(TAIL_BYTES).read_to_end(&mut tail).is_ok() {
                for (n, line) in tail.split(|&b| b == b'\n').enumerate() {
                    // The first line starts mid-way unless the head ended there.
                    if n == 0 && start > read {
                        continue;
                    }
                    facts.line(line, false);
                }
            }
        }
    }
    if !facts.talk {
        return None;
    }
    let title = if !facts.custom_title.is_empty() { facts.custom_title } else { facts.ai_title };
    let last_ts = key.1.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    Some(Past { id, cwd: facts.cwd, title, first_prompt: facts.first_prompt, last_ts, path: path.to_path_buf() })
}

#[derive(Default)]
struct Facts {
    cwd: String,
    first_prompt: String,
    talk: bool,
    ai_title: String,
    custom_title: String,
}

impl Facts {
    /// One JSONL line; `head`: from the start of the file (the folder and
    /// the first prompt come from there).
    fn line(&mut self, line: &[u8], head: bool) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else { return };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "ai-title" => {
                if let Some(t) = v.get("aiTitle").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                    self.ai_title = t.trim().to_string();
                }
            }
            "custom-title" => {
                if let Some(t) = v.get("customTitle").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                    self.custom_title = t.trim().to_string();
                }
            }
            "user" | "assistant" => {
                if v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
                    return;
                }
                self.talk = true;
                if head && self.cwd.is_empty() {
                    if let Some(c) = v.get("cwd").and_then(Value::as_str) {
                        self.cwd = c.trim_end_matches('/').to_string();
                    }
                }
                if head && kind == "user" && self.first_prompt.is_empty() {
                    self.first_prompt = prompt_of(&v);
                }
            }
            _ => {}
        }
    }
}

/// Lines from the start until the folder and the first prompt are known, at
/// most `HEAD_BYTES`. Returns how many bytes were read (whole lines).
fn read_head(file: &mut File, facts: &mut Facts) -> std::io::Result<u64> {
    let mut reader = std::io::BufReader::new((&mut *file).take(HEAD_BYTES));
    let mut read = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = std::io::BufRead::read_until(&mut reader, b'\n', &mut line)?;
        if n == 0 || !line.ends_with(b"\n") {
            // The end of the file, or of what may be read: a cut line is not used.
            if n > 0 && read + (n as u64) < HEAD_BYTES {
                facts.line(&line, true);
                read += n as u64;
            }
            break;
        }
        read += n as u64;
        facts.line(&line, true);
        if !facts.cwd.is_empty() && !facts.first_prompt.is_empty() {
            break;
        }
    }
    Ok(read)
}

/// What the user wrote on a `user` line ('' for tool results, meta lines and
/// Claude Code's own notes); a message from the phone counts.
fn prompt_of(v: &Value) -> String {
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    // Claude Code's own lines: meta, and the summary a continued session starts with.
    if flag("isMeta") || flag("isCompactSummary") || flag("isVisibleInTranscriptOnly") {
        return String::new();
    }
    let content = v.get("message").and_then(|m| m.get("content"));
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if let Some(i) = text.find(PHONE_MARK) {
        let rest = &text[i + PHONE_MARK.len()..];
        let rest = rest.split("\n\n(Mewo on Fire").next().unwrap_or(rest);
        let rest = rest.split("</system-reminder>").next().unwrap_or(rest);
        return truncate_chars(rest.trim(), FIRST_PROMPT_CHARS);
    }
    if text.trim_start().starts_with("<task-notification>") {
        return String::new();
    }
    truncate_chars(without_paste_marks(&transcript::strip_wrappers(&text)).trim(), FIRST_PROMPT_CHARS)
}

/// The text without the `<pasted_content id="…">` / `</pasted_content>`
/// marks Claude Code puts around a paste (what was pasted stays).
fn without_paste_marks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("<pasted_content") {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match rest.find('>') {
            Some(end) => rest = &rest[end + 1..],
            None => break,
        }
    }
    out.push_str(rest);
    out.replace("</pasted_content>", "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_of_reads_typed_and_phone_messages() {
        let typed = json!({"type": "user", "message": {"content": "fix the rounding"}});
        assert_eq!(prompt_of(&typed), "fix the rounding");
        let phone = json!({"type": "user", "message": {"content": format!("<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>\n<system-reminder>\nStop hook blocking error from command \"SessionStart:startup\": The user sent this message from their phone (via Mewo on Fire). {PHONE_MARK}add a login page\n\n(Mewo on Fire: start your reply…)\n</system-reminder>")}});
        assert_eq!(prompt_of(&phone), "add a login page");
        let note = json!({"type": "user", "message": {"content": "<task-notification>\n<summary>Background command done</summary>\n</task-notification>"}});
        assert_eq!(prompt_of(&note), "");
    }

    #[test]
    fn paste_marks_are_dropped() {
        assert_eq!(without_paste_marks("<pasted_content id=\"63\">\nThis is trial 1</pasted_content> ok"), "\nThis is trial 1 ok");
    }

    #[test]
    fn trust_covers_folders_below() {
        let mut t = HashMap::new();
        t.insert("/home/u/work".to_string(), true);
        assert!(is_trusted("/home/u/work/app", &t));
        assert!(!is_trusted("/home/u/other", &t));
    }

    /// `cargo test history::tests::scan_this_pc -- --ignored --nocapture`:
    /// the projects of this PC's real history, and how long a scan takes.
    #[test]
    #[ignore]
    fn scan_this_pc() {
        let t = std::time::Instant::now();
        let all = all();
        let first = t.elapsed();
        let t = std::time::Instant::now();
        let again = super::all();
        println!("{} sessions: first scan {first:?}, cached {:?}", all.len(), t.elapsed());
        assert_eq!(all.len(), again.len());
        for p in projects(&all) {
            println!("{:>3} {:5} {}", p.sessions, if p.trusted { "trust" } else { "-" }, p.cwd);
        }
        for p in all.iter().take(8) {
            println!("  {} {:?} | {:?}", &p.id[..8], p.title, p.first_prompt.chars().take(60).collect::<String>());
        }
    }

    #[test]
    fn step_folders_and_tmp_are_hidden() {
        assert!(!shown("/home/u/repo/code/.worktrees/sales-app-S3"));
        assert!(!shown("/tmp/x"));
        assert!(!shown(""));
    }
}
