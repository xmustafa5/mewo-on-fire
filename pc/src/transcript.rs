//! Claude Code transcript (JSONL) → chat items (PROTOCOL.md v1.2
//! "Transcript → chat items"). Blocking file IO: call from spawn_blocking.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ask::truncate_chars;
use crate::artifacts;
use crate::outbox;
use crate::suggest;

/// Only the tail of the transcript is read.
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
/// Longest text of one chat item. Large enough that a long report reaches
/// the phone whole (a 48,000-character report was cut at 6000); the 4 MB
/// tail read above still bounds a whole `chat` reply.
pub const MAX_ITEM_CHARS: usize = 200_000;
pub const DEFAULT_LIMIT: usize = 100;
/// Upper bound for a requested `limit`.
pub const MAX_LIMIT: usize = 1000;

/// PROTOCOL.md v1.2 "ChatItem". Field order matches the protocol; `tool`
/// only for role `tool`, `images` (v1.3) only when the message has some.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatItem {
    pub id: String,
    pub ts: u64,
    pub role: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    /// Messages the user may want to send next (v1.5), from the line Claude
    /// ends a reply with when `suggestions` is on; role `assistant` only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
}

/// An image of a chat item; phones fetch it with `get_image` (v1.3).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageRef {
    /// `tr/<line uuid>/<content block index>` for an image in the transcript,
    /// `up/<session short>/<file>` for one sent from a phone.
    pub id: String,
}

/// Something Claude published with its Artifact tool (v1.6): a design
/// canvas, a document, a page… `kind` is `design`, `document`, `page` or
/// `artifact` when the files did not say.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Artifact {
    pub url: String,
    pub title: String,
    pub kind: String,
    pub ts: u64,
    /// The last segment of the url: the folder of the daemon's copy.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// The daemon has the files: `get_artifact` can hand them to a phone.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
    /// What to open in the copy: a design's `canvas.json`, a page, a
    /// document (`.md`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub entry: String,
}

/// At most this many artifacts are kept per session (the newest).
const MAX_ARTIFACTS: usize = 20;
/// At most this many messages to send are kept per transcript (the newest).
const MAX_OUTBOX: usize = 100;

#[derive(Debug, Default)]
pub struct Transcript {
    /// The last `limit` items, oldest first.
    pub items: Vec<ChatItem>,
    /// Artifacts published in this transcript, oldest first (v1.6).
    pub artifacts: Vec<Artifact>,
    /// Where each artifact's files were published from, by url.
    pub artifact_sources: HashMap<String, Vec<artifacts::Source>>,
    /// The model of the last assistant line (v1.7).
    pub model: String,
    /// The first user message, for matching a session to its plan (v1.7).
    pub first_prompt: String,
    /// Last `custom-title` entry's `customTitle` (a session renamed by the
    /// user; the Claude desktop app writes its titles this way too), else the
    /// last `ai-title` entry's `aiTitle`.
    pub title: Option<String>,
    /// After the last role-`user` item, some Agent/Task/Workflow tool_use has
    /// no matching tool_result.
    pub agents_running: bool,
    /// v4.1: the last turn ended without Claude Code's Stop hook.
    pub cut: Option<Cut>,
    /// v4.4: nothing of Claude's follows the last thing said to it (a prompt,
    /// a tool's result).
    pub unanswered: bool,
    /// v4.3: the messages Claude's replies ask the user to send to other
    /// people (outbox.rs), oldest first, each with the time of its line.
    pub outbox: Vec<outbox::Draft>,
    /// v4.11: the last thing Claude did or said, also when no items are read.
    pub last_step: Option<Step>,
}

/// v4.11: one step of a session, for the console's Sessions view.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Step {
    pub ts: u64,
    /// The tool's name; empty for something Claude said.
    pub tool: String,
    pub text: String,
}

/// How much of a step is kept.
const MAX_STEP_CHARS: usize = 300;

/// v4.1: a turn that ended without the Stop hook: the user stopped it, or
/// it ended on an API error (the connection dropped, a limit…).
#[derive(Debug, Clone, PartialEq)]
pub struct Cut {
    /// When, unix ms.
    pub ts: u64,
    /// The API error's text; None when the user stopped the turn.
    pub error: Option<String>,
    /// v4.6: the error is a lost connection (reconnect.rs).
    pub offline: bool,
    /// v4.6: a tool ran to its end since the last thing said to Claude, so
    /// the turn got somewhere before it was cut.
    pub progressed: bool,
}

/// (size, mtime): a cheap "did the file change" key.
pub type FileKey = (u64, SystemTime);

pub fn file_key(path: &str) -> Option<FileKey> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().unwrap_or(UNIX_EPOCH)))
}

/// Read the tail of the transcript at `path`, keeping the last `limit` items
/// (title and agents are computed over the whole tail). A missing or
/// unreadable file gives an empty transcript.
pub fn read(path: &str, limit: usize) -> Transcript {
    match read_tail(Path::new(path)) {
        Ok(bytes) => {
            let mut tr = parse(&bytes, limit);
            // Keep the published files while they exist (v1.6).
            artifacts::snapshot_all(&mut tr.artifacts, &tr.artifact_sources);
            tr
        }
        Err(_) => Transcript::default(),
    }
}

/// The last MAX_READ_BYTES of the file, without the first (partial) line
/// when the file is longer than that.
fn read_tail(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MAX_READ_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.take(MAX_READ_BYTES).read_to_end(&mut buf)?;
    if start > 0 {
        match buf.iter().position(|&b| b == b'\n') {
            Some(nl) => {
                buf.drain(..=nl);
            }
            None => buf.clear(),
        }
    }
    Ok(buf)
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Parse JSONL (bad lines are skipped) into chat items; see the module doc.
fn parse(bytes: &[u8], limit: usize) -> Transcript {
    let mut items: VecDeque<ChatItem> = VecDeque::new();
    let mut ai_title: Option<String> = None;
    let mut custom_title: Option<String> = None;
    // Agent/Task/Workflow tool_use ids without a tool_result since the last
    // role-user item.
    let mut open_agents: HashSet<String> = HashSet::new();
    let mut last_ts: u64 = 0;
    // v1.6: Artifact tool calls whose url only the tool_result tells.
    let mut pending_artifacts: HashMap<String, (String, String, Vec<artifacts::Source>)> = HashMap::new();
    let mut artifacts: Vec<Artifact> = Vec::new();
    let mut artifact_sources: HashMap<String, Vec<artifacts::Source>> = HashMap::new();
    let mut model = String::new();
    let mut first_prompt = String::new();
    let mut cut: Option<Cut> = None;
    let mut unanswered = false;
    let mut progressed = false;
    let mut to_send: VecDeque<outbox::Draft> = VecDeque::new();
    let mut last_step: Option<Step> = None;

    for (n, line) in bytes.split(|&b| b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let v: Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let kind = str_of(&v, "type");
        if kind == "ai-title" {
            let t = str_of(&v, "aiTitle").trim();
            if !t.is_empty() {
                ai_title = Some(t.to_string());
            }
            continue;
        }
        if kind == "custom-title" {
            let t = str_of(&v, "customTitle").trim();
            if !t.is_empty() {
                custom_title = Some(t.to_string());
            }
            continue;
        }
        if !matches!(kind, "user" | "assistant") || flag(&v, "isSidechain") || flag(&v, "isMeta") {
            continue;
        }
        if let Some(ts) = v.get("timestamp").and_then(Value::as_str).and_then(parse_ts) {
            last_ts = ts;
        }
        let base_id = match v.get("uuid").and_then(Value::as_str) {
            Some(u) if !u.is_empty() => u.to_string(),
            _ => format!("line-{n}"),
        };
        let content = v.get("message").and_then(|m| m.get("content"));
        // v4.6: `/model` and its like say nothing to Claude: how the turn
        // before them ended stands.
        if !(kind == "user" && is_local_command(content)) {
            cut = turn_cut(kind, &v, content, last_ts);
            if kind == "user" {
                progressed = has_tool_result(content);
            }
            if let Some(cut) = cut.as_mut() {
                cut.progressed = progressed;
            }
        }
        unanswered = kind == "user";

        // (role, text, tool) for this line.
        let mut found: Vec<(&'static str, String, Option<String>)> = Vec::new();
        // Images of the line's user item; only a line with a uuid can be
        // found again by `image`.
        let mut images: Vec<ImageRef> = Vec::new();
        if kind == "user" {
            artifact_results(content, &mut pending_artifacts, &mut artifacts, &mut artifact_sources, last_ts);
            // A phone message reaches Claude as a hook's feedback, a
            // `<task-notification>` line the user text leaves out.
            if let Some(text) = phone_message(content) {
                open_agents.clear();
                found.push(("phone", text, None));
            } else if let Some((text, blocks)) = user_text(content, &mut open_agents) {
                open_agents.clear();
                found.push(("user", text, None));
                if !base_id.starts_with("line-") {
                    images = blocks
                        .into_iter()
                        .map(|block| ImageRef {
                            id: format!("tr/{base_id}/{block}"),
                        })
                        .collect();
                }
            }
        } else {
            artifact_calls(content, &mut pending_artifacts, &mut artifacts, &mut artifact_sources, str_of(&v, "cwd"), last_ts);
            assistant_items(content, &mut found, &mut open_agents);
            let m = v.get("message").map(|m| str_of(m, "model")).unwrap_or("");
            if !m.is_empty() && !m.starts_with('<') {
                model = m.to_string();
            }
        }
        if first_prompt.is_empty() {
            if let Some((_, text, _)) = found.iter().find(|f| f.0 == "user" || f.0 == "phone") {
                first_prompt = truncate_chars(text, 400);
            }
        }
        // v4.3: a message for another person is listed, and the line that
        // marks it is not part of the text. Here, not with the chat items
        // below: a scan reads no items.
        for (_, text, _) in found.iter_mut().filter(|f| f.0 == "assistant") {
            let (rest, drafts) = outbox::split(text);
            for mut draft in drafts {
                draft.ts = last_ts;
                to_send.push_back(draft);
            }
            while to_send.len() > MAX_OUTBOX {
                to_send.pop_front();
            }
            *text = rest;
        }
        // What was asked of it last starts a new turn: no step of it yet.
        if found.iter().any(|f| f.0 == "user" || f.0 == "phone") {
            last_step = None;
        }
        if let Some((_, text, tool)) = found.iter().rev().find(|f| matches!(f.0, "assistant" | "tool") && !f.1.trim().is_empty()) {
            last_step = Some(Step { ts: last_ts, tool: tool.clone().unwrap_or_default(), text: truncate_chars(text.trim(), MAX_STEP_CHARS) });
        }

        if limit == 0 {
            continue;
        }
        for (i, (role, text, tool)) in found.into_iter().enumerate() {
            let id = if i == 0 {
                base_id.clone()
            } else {
                format!("{base_id}:{i}")
            };
            // The suggestion line is for the phone's buttons, not the text;
            // the quote of a phone message is for the editor (v4.0).
            let (text, suggestions) = if role == "assistant" {
                let (text, suggestions) = suggest::split(&text);
                (strip_echo(&text), suggestions)
            } else {
                (text, Vec::new())
            };
            if text.is_empty() && suggestions.is_empty() && role == "assistant" {
                continue;
            }
            items.push_back(ChatItem {
                id,
                ts: last_ts,
                role: role.to_string(),
                text: truncate_chars(&text, MAX_ITEM_CHARS),
                tool,
                images: std::mem::take(&mut images),
                suggestions,
            });
            while items.len() > limit {
                items.pop_front();
            }
        }
    }

    Transcript {
        items: items.into_iter().collect(),
        artifacts,
        artifact_sources,
        model,
        first_prompt,
        title: custom_title.or(ai_title),
        agents_running: !open_agents.is_empty(),
        cut,
        unanswered,
        outbox: to_send.into_iter().collect(),
        last_step,
    }
}

/// v4.1: the line ends the turn without a Stop hook: the user's stop
/// (`[Request interrupted by user…]`) or Claude Code's API error reply.
fn turn_cut(kind: &str, v: &Value, content: Option<&Value>, ts: u64) -> Option<Cut> {
    let texts: Vec<&str> = match content {
        Some(Value::String(t)) => vec![t.as_str()],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| str_of(b, "type") == "text")
            .map(|b| str_of(b, "text"))
            .collect(),
        _ => Vec::new(),
    };
    if kind == "user" {
        let stopped = flag(v, "interruptedByCancel")
            || texts.iter().any(|t| t.trim_start().starts_with("[Request interrupted by user"));
        return stopped.then_some(Cut { ts, error: None, offline: false, progressed: false });
    }
    if flag(v, "isApiErrorMessage") {
        let text = texts.join("\n").trim().to_string();
        let offline = crate::reconnect::is_connection_error(str_of(v, "apiError"), &text);
        let error = if text.is_empty() { "API Error".to_string() } else { truncate_chars(&text, 500) };
        return Some(Cut { ts, error: Some(error), offline, progressed: false });
    }
    None
}

/// v4.6: a line that only records a slash command, or what it printed.
fn is_local_command(content: Option<&Value>) -> bool {
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) if !blocks.is_empty() && blocks.iter().all(|b| str_of(b, "type") == "text") => {
            blocks.iter().map(|b| str_of(b, "text")).collect::<Vec<_>>().join("\n")
        }
        _ => return false,
    };
    let mut text = text.trim();
    // `!command`: the shell's, with what it printed.
    if text.starts_with("<bash-") {
        while let Some(rest) = text.strip_prefix("<bash-") {
            let Some((name, rest)) = rest.split_once('>') else { return false };
            let Some((_, rest)) = rest.split_once(&format!("</bash-{name}>")) else { return false };
            text = rest.trim_start();
        }
        return text.is_empty();
    }
    ["<command-", "<local-command-"].iter().any(|t| text.starts_with(t)) && strip_wrappers(text).trim().is_empty()
}

fn has_tool_result(content: Option<&Value>) -> bool {
    content.and_then(Value::as_array).is_some_and(|blocks| blocks.iter().any(|b| str_of(b, "type") == "tool_result"))
}

/// v4.0: without the line Claude starts a reply to a phone message with
/// (the message quoted for the editor, listen.rs); the phone shows the
/// message itself.
pub fn strip_echo(text: &str) -> String {
    let t = text.trim_start();
    let end = t.find('\n').unwrap_or(t.len());
    if t[..end].trim_start_matches('>').trim_start().starts_with(crate::listen::ECHO_MARK) {
        t[end..].trim_start().to_string()
    } else {
        text.to_string()
    }
}

/// What an Artifact tool call's input says the artifact is.
fn artifact_kind(input: &Value) -> &'static str {
    let mut names: Vec<String> = Vec::new();
    if let Some(p) = input.get("file_path").and_then(Value::as_str) {
        names.push(p.to_string());
    }
    if let Some(files) = input.get("files") {
        match files {
            Value::Object(m) => names.extend(m.keys().cloned()),
            Value::Array(a) => names.extend(a.iter().filter_map(Value::as_str).map(str::to_string)),
            _ => {}
        }
    }
    if names.iter().any(|n| n.ends_with(".dc.html") || n.ends_with("canvas.json")) {
        "design"
    } else if names.iter().any(|n| n.ends_with(".md")) {
        "document"
    } else if names.iter().any(|n| n.ends_with(".html")) {
        "page"
    } else {
        "artifact"
    }
}

/// The first claude.ai artifact url in [text].
fn artifact_url_in(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(i) = rest.find("https://claude.ai/") {
        let tail = &rest[i..];
        let end = tail
            .find(|c: char| c.is_whitespace() || c == ')' || c == '"' || c == '\'' || c == ',')
            .unwrap_or(tail.len());
        let url = &tail[..end];
        if url.contains("/artifact/") {
            return Some(url.trim_end_matches('.').to_string());
        }
        rest = &tail[1..];
    }
    None
}

fn upsert_artifact(list: &mut Vec<Artifact>, url: String, title: String, kind: &str, ts: u64) {
    if let Some(a) = list.iter_mut().find(|a| a.url == url) {
        a.ts = ts;
        if a.title.is_empty() && !title.is_empty() {
            a.title = title;
        }
        if a.kind == "artifact" && kind != "artifact" {
            a.kind = kind.to_string();
        }
        return;
    }
    list.push(Artifact { url, title, kind: kind.to_string(), ts, ..Artifact::default() });
    while list.len() > MAX_ARTIFACTS {
        list.remove(0);
    }
}

/// Assistant line: `Artifact` tool_use blocks. A call naming its `url`
/// counts at once; a create (`type_url`) or a first publish waits for the
/// url in its tool_result.
fn artifact_calls(
    content: Option<&Value>,
    pending: &mut HashMap<String, (String, String, Vec<artifacts::Source>)>,
    out: &mut Vec<Artifact>,
    sources: &mut HashMap<String, Vec<artifacts::Source>>,
    cwd: &str,
    ts: u64,
) {
    let Some(Value::Array(blocks)) = content else { return };
    for b in blocks {
        if str_of(b, "type") != "tool_use" || str_of(b, "name") != "Artifact" {
            continue;
        }
        let null = Value::Null;
        let input = b.get("input").unwrap_or(&null);
        if matches!(
            str_of(input, "action"),
            "read" | "list" | "delete" | "open" | "pin" | "unpin" | "quickstart"
        ) || flag(input, "asset")
        {
            continue;
        }
        let title = str_of(input, "title").trim().to_string();
        let kind = artifact_kind(input);
        let url = str_of(input, "url");
        let files = call_sources(input, cwd);
        if url.contains("/artifact/") {
            upsert_artifact(out, url.to_string(), title, kind, ts);
            add_sources(sources, url, files);
        } else {
            let id = str_of(b, "id");
            if !id.is_empty() {
                pending.insert(id.to_string(), (title, kind.to_string(), files));
            }
        }
    }
}

/// User line: tool_results of pending Artifact calls carry the url.
fn artifact_results(
    content: Option<&Value>,
    pending: &mut HashMap<String, (String, String, Vec<artifacts::Source>)>,
    out: &mut Vec<Artifact>,
    sources: &mut HashMap<String, Vec<artifacts::Source>>,
    ts: u64,
) {
    let Some(Value::Array(blocks)) = content else { return };
    for b in blocks {
        if str_of(b, "type") != "tool_result" {
            continue;
        }
        let Some((title, kind, files)) = pending.remove(str_of(b, "tool_use_id")) else { continue };
        let text: String = match b.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts.iter().map(|p| str_of(p, "text")).collect::<Vec<_>>().join(" "),
            _ => String::new(),
        };
        if let Some(url) = artifact_url_in(&text) {
            add_sources(sources, &url, files);
            upsert_artifact(out, url, title, &kind, ts);
        }
    }
}

fn add_sources(sources: &mut HashMap<String, Vec<artifacts::Source>>, url: &str, files: Vec<artifacts::Source>) {
    if files.is_empty() {
        return;
    }
    let list = sources.entry(url.to_string()).or_default();
    for f in files {
        list.retain(|s| s.published != f.published);
        list.push(f);
    }
}

/// The files an Artifact tool call publishes and where it took them from:
/// `file_path` is the page itself (`index.html` / `index.md`), or, under
/// `root`, a data file at its path relative to root; `files` maps the
/// published paths to sources relative to root or the session's cwd.
fn call_sources(input: &Value, cwd: &str) -> Vec<artifacts::Source> {
    let cwd = Path::new(cwd);
    let abs = |p: &str| -> PathBuf {
        let p = Path::new(p);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };
    let root: Option<PathBuf> = Some(str_of(input, "root")).filter(|r| !r.is_empty()).map(abs);
    let base = root.clone().unwrap_or_else(|| cwd.to_path_buf());
    let from_base = |p: &str| -> PathBuf {
        let p = Path::new(p);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base.join(p)
        }
    };
    let mut out = Vec::new();
    let fp = str_of(input, "file_path");
    if !fp.is_empty() {
        let from = abs(fp);
        let published = root
            .as_ref()
            .and_then(|r| from.strip_prefix(r).ok())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| if fp.ends_with(".md") { "index.md" } else { "index.html" }.to_string());
        out.push(artifacts::Source { published, from, main: true });
    }
    match input.get("files") {
        Some(Value::Object(m)) => {
            for (published, v) in m {
                let from = match v {
                    Value::String(s) => from_base(s),
                    Value::Object(o) => match o.get("from").and_then(Value::as_str) {
                        Some(s) => from_base(s),
                        None => continue, // copied from another artifact, or removed
                    },
                    _ => continue,
                };
                out.push(artifacts::Source { published: published.clone(), from, main: false });
            }
        }
        Some(Value::Array(a)) => {
            for e in a {
                let p = match e {
                    Value::String(s) => s.as_str(),
                    Value::Object(o) => o.get("path").and_then(Value::as_str).unwrap_or(""),
                    _ => continue,
                };
                if !p.is_empty() {
                    out.push(artifacts::Source { published: p.to_string(), from: from_base(p), main: false });
                }
            }
        }
        _ => {}
    }
    out
}

/// The visible text of a user line and the indexes of its image blocks
/// (None if nothing is left), dropping the tool_results' ids from
/// `open_agents` along the way. Each image also leaves "[image]" in the
/// text, for phones that do not show images yet.
fn user_text(
    content: Option<&Value>,
    open_agents: &mut HashSet<String>,
) -> Option<(String, Vec<usize>)> {
    let mut parts: Vec<String> = Vec::new();
    let mut images: Vec<usize> = Vec::new();
    match content {
        Some(Value::String(s)) => parts.push(strip_wrappers(s)),
        Some(Value::Array(blocks)) => {
            for (index, b) in blocks.iter().enumerate() {
                match str_of(b, "type") {
                    "text" => parts.push(strip_wrappers(str_of(b, "text"))),
                    "image" => {
                        parts.push("[image]".to_string());
                        if image_source(b).is_some() {
                            images.push(index);
                        }
                    }
                    "tool_result" => {
                        open_agents.remove(str_of(b, "tool_use_id"));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let text = parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<&str>>()
        .join("\n\n");
    if text.is_empty() {
        None
    } else {
        Some((text, images))
    }
}

/// (media type, base64 data) of an inline image block.
fn image_source(block: &Value) -> Option<(&str, &str)> {
    let source = block.get("source")?;
    if str_of(source, "type") != "base64" {
        return None;
    }
    let data = str_of(source, "data");
    if data.is_empty() {
        None
    } else {
        Some((str_of(source, "media_type"), data))
    }
}

/// The image of content block `index` of the user line `uuid`: (media type,
/// base64 data). Reads the whole transcript line by line; blocking.
pub fn image(path: &str, uuid: &str, index: usize) -> Option<(String, String)> {
    use std::io::BufRead;
    if uuid.is_empty() {
        return None;
    }
    let needle = format!("\"{uuid}\"");
    let mut reader = std::io::BufReader::new(File::open(path).ok()?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        // Cheap check before parsing megabytes of JSON.
        if !line.windows(needle.len()).any(|w| w == needle.as_bytes()) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if str_of(&v, "uuid") != uuid {
            continue;
        }
        let block = v.get("message")?.get("content")?.get(index)?;
        if str_of(block, "type") != "image" {
            return None;
        }
        let (mime, data) = image_source(block)?;
        return Some((mime.to_string(), data.to_string()));
    }
}

/// Items of an assistant line: `text` blocks and one-liners for `tool_use`
/// blocks (`thinking` is skipped).
fn assistant_items(
    content: Option<&Value>,
    out: &mut Vec<(&'static str, String, Option<String>)>,
    open_agents: &mut HashSet<String>,
) {
    let null = Value::Null;
    match content {
        Some(Value::String(s)) => {
            let t = s.trim();
            if !t.is_empty() {
                out.push(("assistant", t.to_string(), None));
            }
        }
        Some(Value::Array(blocks)) => {
            for b in blocks {
                match str_of(b, "type") {
                    "text" => {
                        let t = str_of(b, "text").trim();
                        if !t.is_empty() {
                            out.push(("assistant", t.to_string(), None));
                        }
                    }
                    "tool_use" => {
                        let name = str_of(b, "name");
                        let input = b.get("input").unwrap_or(&null);
                        if matches!(name, "Agent" | "Task" | "Workflow") {
                            let id = str_of(b, "id");
                            if !id.is_empty() {
                                open_agents.insert(id.to_string());
                            }
                        }
                        out.push(("tool", tool_line(name, input), Some(name.to_string())));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// One-liner for a tool call (PROTOCOL.md v1.2); the tool name when there is
/// nothing better.
fn tool_line(name: &str, input: &Value) -> String {
    let line = match name {
        "Bash" => first_line(str_of(input, "command")),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Read" => {
            first_nonempty(str_of(input, "file_path"), str_of(input, "notebook_path"))
        }
        "Grep" | "Glob" => str_of(input, "pattern"),
        "WebFetch" => str_of(input, "url"),
        "WebSearch" => str_of(input, "query"),
        "Agent" | "Task" => str_of(input, "description"),
        "Workflow" => first_nonempty(str_of(input, "description"), str_of(input, "name")),
        "AskUserQuestion" => input
            .get("questions")
            .and_then(Value::as_array)
            .and_then(|qs| qs.first())
            .map(|q| str_of(q, "question"))
            .unwrap_or(""),
        "TodoWrite" => "update todos",
        _ => "",
    };
    let line = line.trim();
    if !line.is_empty() {
        line.to_string()
    } else if name.is_empty() {
        "tool".to_string()
    } else {
        name.to_string()
    }
}

fn first_nonempty<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.trim().is_empty() {
        b
    } else {
        a
    }
}

fn first_line(s: &str) -> &str {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

/// Where the message starts in what `mewo listen` gives Claude (listen.rs).
pub(crate) const PHONE_MARK: &str = "Treat it exactly as if they had typed it in this session:\n\n";

/// What Mewo adds to a message for Claude, each in brackets and starting
/// with its name, is not the user's.
pub(crate) fn without_notes(text: &str) -> &str {
    text.split("\n\n(Mewo on Fire").next().unwrap_or(text)
}

/// v4.0: the message a `user` line carries from the phone: Claude Code
/// records it as hook feedback, with Mewo's wrapping and instructions.
pub fn phone_message(content: Option<&Value>) -> Option<String> {
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| str_of(b, "type") == "text")
            .map(|b| str_of(b, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let i = text.find(PHONE_MARK)?;
    let rest = without_notes(&text[i + PHONE_MARK.len()..]);
    let rest = rest.split("</system-reminder>").next().unwrap_or(rest);
    let rest = rest.trim();
    (!rest.is_empty()).then(|| rest.to_string())
}

/// Tags removed together with their content from user text; a
/// `task-notification` is Claude Code's note (a background task ended, a
/// hook's feedback), not something the user wrote.
fn is_stripped_tag(name: &str) -> bool {
    matches!(
        name,
        "system-reminder" | "ide_selection" | "ide_opened_file" | "browser_instruction" | "task-notification"
    )
        || name.starts_with("command-")
        || name.starts_with("local-command-")
}

/// Remove `<tag>…</tag>` spans (see is_stripped_tag) by plain string
/// scanning. An opening tag without its closing tag is left as is.
pub fn strip_wrappers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('<') {
        let after = &rest[pos + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(after.len());
        let name = &after[..name_len];
        let tail = &after[name_len..];
        // Offset of the opening tag's '>' within `tail` (attributes allowed).
        let open_end = if tail.starts_with('>') {
            Some(0)
        } else if tail.starts_with(char::is_whitespace) {
            tail.find('>')
        } else {
            None
        };
        if let Some(open_end) = open_end {
            if !name.is_empty() && is_stripped_tag(name) {
                let body_start = pos + 1 + name_len + open_end + 1;
                let close = format!("</{name}>");
                if let Some(end) = rest[body_start..].find(&close) {
                    out.push_str(&rest[..pos]);
                    rest = &rest[body_start + end + close.len()..];
                    continue;
                }
            }
        }
        out.push_str(&rest[..pos + 1]);
        rest = &rest[pos + 1..];
    }
    out.push_str(rest);
    out
}

/// RFC 3339 timestamp ("2026-09-27T10:51:43.353Z") → unix ms.
pub(crate) fn parse_ts(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b't' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        let part = s.get(from..to)?;
        if !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        part.parse::<i64>().ok()
    };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);

    let mut rest = &s[19..];
    let mut ms: i64 = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        for (i, c) in frac.bytes().take(digits.min(3)).enumerate() {
            ms += i64::from(c - b'0') * [100, 10, 1][i];
        }
        rest = &frac[digits..];
    }
    let offset: i64 = match rest.as_bytes().first() {
        Some(&sign) if sign == b'+' || sign == b'-' => {
            let digits: String = rest[1..].chars().filter(char::is_ascii_digit).collect();
            let hh: i64 = digits.get(0..2).and_then(|x| x.parse().ok()).unwrap_or(0);
            let mm: i64 = digits.get(2..4).and_then(|x| x.parse().ok()).unwrap_or(0);
            let o = hh * 3600 + mm * 60;
            if sign == b'-' {
                -o
            } else {
                o
            }
        }
        _ => 0,
    };

    let days = days_from_civil(y, mo, d);
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset;
    if secs < 0 {
        return None;
    }
    Some(secs as u64 * 1000 + ms as u64)
}

/// Howard Hinnant's days-from-civil (days since 1970-01-01).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod echo_tests {
    use super::strip_echo;

    #[test]
    fn the_quote_of_a_phone_message_is_left_out() {
        assert_eq!(strip_echo("> 📱 From your phone: add a login page\n\nDone: the page is in."), "Done: the page is in.");
        assert_eq!(strip_echo("📱 From your phone: hi\nHello."), "Hello.");
        assert_eq!(strip_echo("All tests pass."), "All tests pass.");
        assert_eq!(strip_echo("> 📱 From your phone: only this"), "");
    }
}

#[cfg(test)]
mod phone_tests {
    use super::*;
    use serde_json::json;

    fn jsonl(lines: &[serde_json::Value]) -> Vec<u8> {
        lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n").into_bytes()
    }

    /// v4.1: a turn the user stopped, or that ended on an API error, is cut;
    /// a new prompt after it is not.
    #[test]
    fn stopped_and_failed_turns_are_cut() {
        let prompt = json!({"type": "user", "uuid": "u1", "timestamp": "2026-12-14T10:00:00.000Z", "message": {"role": "user", "content": "run the trial"}});
        let tool = json!({"type": "assistant", "uuid": "a1", "timestamp": "2026-12-14T10:00:05.000Z", "message": {"role": "assistant", "model": "claude-opus-5-5", "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}]}});
        let stop = json!({"type": "user", "uuid": "u2", "timestamp": "2026-12-14T10:01:00.000Z", "interruptedByCancel": true, "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]}});
        let error = json!({"type": "assistant", "uuid": "a2", "timestamp": "2026-12-14T10:02:00.000Z", "isApiErrorMessage": true, "message": {"role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": "API Error: Can't reach the API server"}]}});

        assert_eq!(parse(&jsonl(&[prompt.clone(), tool.clone()]), 0).cut, None);
        let cut = parse(&jsonl(&[prompt.clone(), tool.clone(), stop.clone()]), 0).cut.expect("stopped");
        assert_eq!(cut.error, None);
        assert_eq!(cut.ts, parse_ts("2026-12-14T10:01:00.000Z").unwrap());
        let cut = parse(&jsonl(&[prompt.clone(), error.clone()]), 0).cut.expect("failed");
        assert_eq!(cut.error.as_deref(), Some("API Error: Can't reach the API server"));
        assert!(cut.offline && !cut.progressed);
        assert_eq!(parse(&jsonl(&[prompt.clone(), stop, prompt.clone()]), 0).cut, None);
        // v4.6: a tool came back before the connection went: it got somewhere.
        let result = json!({"type": "user", "uuid": "u3", "timestamp": "2026-12-14T10:00:09.000Z", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}});
        let cut = parse(&jsonl(&[prompt.clone(), tool.clone(), result.clone(), error.clone()]), 0).cut.expect("failed");
        assert!(cut.offline && cut.progressed);
        let cut = parse(&jsonl(&[tool, result, prompt.clone(), error.clone()]), 0).cut.expect("failed");
        assert!(!cut.progressed);
        // v4.6: a command typed while it waits does not start a turn.
        for words in ["<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args></command-args>", "<local-command-stdout>Set model to Opus</local-command-stdout>", "<bash-input>ping example.com</bash-input>", "<bash-stdout>a < b</bash-stdout><bash-stderr></bash-stderr>"] {
            let typed = json!({"type": "user", "uuid": "u4", "timestamp": "2026-12-14T10:05:00.000Z", "message": {"role": "user", "content": words}});
            let after = parse(&jsonl(&[prompt.clone(), error.clone(), typed]), 0).cut.expect("still failed");
            assert_eq!(after, parse(&jsonl(&[prompt.clone(), error.clone()]), 0).cut.unwrap());
        }
        let asked = json!({"type": "user", "uuid": "u5", "timestamp": "2026-12-14T10:05:00.000Z", "message": {"role": "user", "content": "<bash-stdout>x</bash-stdout> what is this?"}});
        assert_eq!(parse(&jsonl(&[prompt.clone(), error.clone(), asked]), 0).cut, None);
        let limit = json!({"type": "assistant", "uuid": "a3", "timestamp": "2026-12-14T10:02:00.000Z", "isApiErrorMessage": true, "apiError": "rate_limit", "message": {"content": [{"type": "text", "text": "API Error: Rate limit reached"}]}});
        assert!(!parse(&jsonl(&[prompt, limit]), 0).cut.expect("failed").offline);
    }

    /// v4.0: Claude Code records a phone message as hook feedback; the chat
    /// shows it as the phone's, and a background task's note not at all.
    #[test]
    fn phone_feedback_is_a_phone_item_and_task_notes_are_left_out() {
        let phone = format!(
            "<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>\n<system-reminder>\nStop hook blocking error from command \"/x/mewo listen\": The user sent this message from their phone (via Mewo on Fire). {PHONE_MARK}check the build\n\n(Mewo on Fire: the user cannot see this message…)\n</system-reminder>"
        );
        let note = "<task-notification>\n<task-id>b1</task-id>\n<summary>Background command done</summary>\n</task-notification>";
        let lines = [
            json!({"type": "user", "uuid": "u1", "message": {"content": phone}}),
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [{"type": "text", "text": "> 📱 From your phone: check the build\n\nIt builds."}]}}),
            json!({"type": "user", "uuid": "u2", "message": {"content": note}}),
            json!({"type": "user", "uuid": "u3", "message": {"content": "thanks"}}),
        ];
        let bytes = lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n");
        let t = parse(bytes.as_bytes(), 50);
        let got: Vec<(&str, &str)> = t.items.iter().map(|i| (i.role.as_str(), i.text.as_str())).collect();
        assert_eq!(got, vec![("phone", "check the build"), ("assistant", "It builds."), ("user", "thanks")]);
        assert_eq!(t.first_prompt, "check the build");
    }
}

#[cfg(test)]
mod outbox_tests {
    use super::*;
    use serde_json::json;

    fn jsonl(lines: &[serde_json::Value]) -> Vec<u8> {
        lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n").into_bytes()
    }

    const REPLY: &str = "The PRD is ready. Send this to Ahmed:\n\n[send]: # \"Ahmed Ali | WhatsApp\"\n```\nHi Ahmed, the PRD is ready for your signature.\n```\n\nTell me when he has signed.\n\n[next]: # \"He signed | Not yet\"";

    fn reply(uuid: &str, timestamp: &str, text: &str) -> serde_json::Value {
        json!({"type": "assistant", "uuid": uuid, "timestamp": timestamp, "message": {"role": "assistant", "model": "claude-opus-5-5", "content": [{"type": "text", "text": text}]}})
    }

    /// v4.3: a scan (no chat items) finds the message a reply asks the user
    /// to send, with the time of its line.
    #[test]
    fn a_scan_finds_the_message_to_send() {
        let prompt = json!({"type": "user", "uuid": "u1", "timestamp": "2026-12-14T10:00:00.000Z", "message": {"role": "user", "content": "is the PRD ready?"}});
        let t = parse(&jsonl(&[prompt, reply("a1", "2026-12-14T10:00:05.000Z", REPLY)]), 0);
        assert!(t.items.is_empty());
        assert_eq!(
            t.outbox,
            vec![outbox::Draft {
                to: "Ahmed Ali".to_string(),
                via: "WhatsApp".to_string(),
                text: "Hi Ahmed, the PRD is ready for your signature.".to_string(),
                ts: parse_ts("2026-12-14T10:00:05.000Z").unwrap(),
            }]
        );
    }

    /// v4.3: the chat shows the message, not the line that marks it; the
    /// suggestions still come off the same reply.
    #[test]
    fn the_chat_shows_the_message_without_its_marker() {
        let lines = [
            reply("a1", "2026-12-14T10:00:05.000Z", REPLY),
            // Only a marker: nothing to show, nothing to send.
            reply("a2", "2026-12-14T10:00:06.000Z", "[send]: # \"Lina | Slack\""),
            json!({"type": "assistant", "uuid": "a3", "message": {"content": "[send]: # \"Lina | Slack\"\n> QA can start."}}),
        ];
        let t = parse(&jsonl(&lines), 50);
        let got: Vec<(&str, &str)> = t.items.iter().map(|i| (i.id.as_str(), i.text.as_str())).collect();
        assert_eq!(
            got,
            vec![
                ("a1", "The PRD is ready. Send this to Ahmed:\n\n```\nHi Ahmed, the PRD is ready for your signature.\n```\n\nTell me when he has signed."),
                ("a3", "> QA can start."),
            ]
        );
        assert_eq!(t.items[0].suggestions, vec!["He signed", "Not yet"]);
        let to: Vec<(&str, u64)> = t.outbox.iter().map(|d| (d.to.as_str(), d.ts)).collect();
        // A line without a time has the time of the line before it.
        let ts = parse_ts("2026-12-14T10:00:06.000Z").unwrap();
        assert_eq!(to, vec![("Ahmed Ali", ts - 1000), ("Lina", ts)]);
    }

    /// v4.3: what a subagent writes is not the session's reply, and what
    /// the user types is not Claude's.
    #[test]
    fn a_subagent_or_the_user_sends_nothing() {
        let mut side = reply("a1", "2026-12-14T10:00:05.000Z", REPLY);
        side["isSidechain"] = json!(true);
        let user = json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": REPLY}});
        let t = parse(&jsonl(&[side, user]), 50);
        assert!(t.outbox.is_empty());
        assert_eq!(t.items.len(), 1);
        assert!(t.items[0].text.contains("[send]: #"));
    }

    /// v4.3: only the newest messages of a long transcript are kept.
    #[test]
    fn the_newest_hundred_messages_are_kept() {
        let lines: Vec<serde_json::Value> = (0..MAX_OUTBOX + 5)
            .map(|n| reply(&format!("a{n}"), "2026-12-14T10:00:05.000Z", &format!("[send]: # \"Person {n}\"\nHello {n}.")))
            .collect();
        let t = parse(&jsonl(&lines), 0);
        assert_eq!(t.outbox.len(), MAX_OUTBOX);
        assert_eq!(t.outbox[0].to, "Person 5");
        assert_eq!(t.outbox[MAX_OUTBOX - 1].text, format!("Hello {}.", MAX_OUTBOX + 4));
    }
}
