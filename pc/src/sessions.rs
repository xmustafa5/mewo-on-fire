//! Session registry (PROTOCOL.md v1.2): one entry per Claude Code session,
//! driven by the hooks and persisted to sessions.json. Each entry holds the
//! `listen` hook waiting for a phone message, the phone messages queued for
//! the next `listen`, and the phone messages recorded for the chat.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::ask::truncate_chars;
use crate::config::{now_ms, random_hex};
use crate::hook;
use crate::policy;
use crate::paths;
use crate::presence::Presence;
use crate::reconnect;
use crate::transcript::{self, ChatItem, FileKey, ImageRef};
use crate::uploads;

/// Sessions kept (most recently active first).
const MAX_SESSIONS: usize = 50;
/// Ended sessions older than this are dropped.
const ENDED_MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Phone messages recorded per session for the chat.
const MAX_PHONE_MESSAGES: usize = 100;
/// Longest message accepted from a phone: room for a pasted log or API
/// response (the chat shows up to transcript::MAX_ITEM_CHARS of it).
const MAX_SEND_CHARS: usize = 200_000;
/// A Stop arriving this soon after queued messages were handed to a fresh
/// `listen` belongs to the turn that ended right before: the session stays
/// `working` (the Stop `hook` and `listen` hooks run concurrently).
const FLUSH_GRACE: Duration = Duration::from_secs(2);

/// v4.4: a session whose process is gone is closed after this long: time for
/// its SessionEnd hook, which says why.
const GONE_AFTER: Duration = Duration::from_secs(10);
/// v4.4: a session closed for longer than this that still has its process
/// was closed by mistake. A process takes a moment to end after its hook.
const REOPEN_AFTER_MS: u64 = 60 * 1000;

/// v4.4: a session that keeps failing is told about this often.
const FAILURE_QUIET: Duration = Duration::from_secs(2 * 60);

/// v4.6: an error older than this is not taken up when it is first seen.
const LOST_FRESH_MS: u64 = 10 * 60 * 1000;
/// v4.6: a session that no `listen` waits for by now cannot be woken.
const NO_LISTENER_AFTER: Duration = Duration::from_secs(60);
/// v4.6: one that ended is told about after this, unless `mewo headless`
/// says by then that it sees to it.
const ENDED_GRACE: Duration = Duration::from_secs(20);
/// v4.6: `mewo headless` says again that it waits, more often than this.
const HEADLESS_SILENT: Duration = Duration::from_secs(3 * 60);
const LOST_TEXT: &str = "the connection dropped. Write \"continue\" in it to go on.";
const ENDED_TEXT: &str = "Stopped on an error: the connection dropped. Open the session again and write \"continue\" to go on.";
const DROPPED_TEXT: &str = "The connection dropped.";
const WAITING_TEXT: &str = "The internet dropped. Mewo tells it to carry on when it is back.";

/// v4.13: agents that wrote nothing for this long are not waited for any
/// more: they were stopped by hand, or died, and no hook tells of it. Longer
/// than one command of theirs may take.
const AGENTS_QUIET_MS: u64 = 30 * 60 * 1000;

const REASON_CLOSED: &str = "Session is closed";
const REASON_READ_ONLY: &str =
    "Claude is running agents at high effort — read-only until it finishes";
const REASON_NOT_LISTENING: &str = "This session is not listening — run `mewo install` on the PC and send a message from the PC once";
/// v4.4: Claude Code listens again after a turn that ends in order.
const REASON_FAILED: &str = "The session stopped on an error — write in it on the PC to go on";
const REASON_STOPPED: &str = "The session was stopped on the PC — write in it there to go on";
/// v4.8: "Try again" came late.
const REASON_NOT_FAILED: &str = "This session is not stopped on an error any more";
/// v4.8: what "Try again" says to the session: the user's words, by a button.
pub const RETRY_TEXT: &str = "Try again";
const REASON_EMPTY: &str = "Empty message";
const REASON_TOO_LONG: &str = "Message is too long";

/// PROTOCOL.md v1.2 "Session". Field order matches the protocol.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub id: String,
    pub short: String,
    pub project: String,
    pub cwd: String,
    pub title: String,
    pub state: String,
    pub listening: bool,
    pub read_only: bool,
    pub effort: String,
    pub last_ts: u64,
    pub last_text: String,
    pub queued: usize,
    /// v1.6: Claude Desktop's id of the session (`local_…`), when the
    /// session runs inside the desktop app; empty otherwise.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub desktop: String,
    /// v1.6: what the session published with the Artifact tool (designs,
    /// documents, pages), oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<transcript::Artifact>,
    /// v1.7 (TORCH policy): the git branch of `cwd`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// v1.7: the model of the last reply, and its policy tier (1 strongest,
    /// 3 lightest, 0 unknown).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(skip_serializing_if = "is_zero_u8")]
    pub tier: u8,
    /// v1.7: the feature (`app/slug`) the session works on, from its
    /// branch, and the plan session it runs (0 when unmatched).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub feature: String,
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub plan_session: u32,
    /// v1.7: the owner's self-check (Checklist F), one flag per line.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<bool>,
    /// v4.4: how it came to its state, when that was not in order: `failed`
    /// (the turn ended on an error), `stopped` (you interrupted the turn, or
    /// left the session with Ctrl+C, Ctrl+D or /exit), `gone` (the process
    /// ended without a word: a crash, a kill), `restart` (the computer
    /// restarted), `tidied` (Mewo closed its window, v4.17). Empty otherwise, and always while `working` or `waiting`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub outcome: String,
    /// v4.6: `failed` because the internet dropped, and Mewo tells it to
    /// carry on once it is back.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retrying: bool,
    /// v4.13: `working` only in that Claude ended its reply and waits for
    /// this many agents that run in the background. 0 otherwise.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub agents: u32,
    /// No prompt and no reply yet, and not working: a blank Claude tab
    /// (VS Code opens one with a folder's window). The phone is not sent
    /// these; never on the wire.
    #[serde(skip)]
    pub empty: bool,
    /// v4.12: it only explains to the user what another session asks
    /// (desk.rs): no work on the feature, whose next step waits for none.
    #[serde(skip)]
    pub explains: bool,
}

fn is_zero_u8(n: &u8) -> bool {
    *n == 0
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

/// Private session facts from the hooks (`emit`, `session_state`, `listen`).
/// Empty fields leave the stored value alone.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub session_id: String,
    pub cwd: String,
    pub transcript_path: String,
    pub effort: String,
    /// `CLAUDE_CODE_HOST_SESSION_ID` in the hook's environment (v1.6).
    pub desktop: String,
    /// The git branch of `cwd`, read by the hook (v1.7).
    pub branch: String,
    /// Why the session ended: SessionEnd's `reason` (v4.4).
    pub end_reason: String,
    /// The prompt is Mewo's own, after a dropped connection (v4.6).
    pub carry_on: bool,
    /// Agents still running in the background at a Stop (v4.13).
    pub agents: u32,
}

impl Meta {
    /// Top-level `session_id` / `cwd` / `transcript_path` / `effort` of a
    /// control request.
    pub fn from_request(req: &Value) -> Meta {
        let s = |key: &str| {
            req.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        Meta {
            session_id: s("session_id"),
            cwd: s("cwd"),
            transcript_path: s("transcript_path"),
            effort: s("effort"),
            desktop: s("host_session_id"),
            branch: s("branch"),
            end_reason: String::new(),
            carry_on: req.get("carry_on").and_then(Value::as_bool).unwrap_or(false),
            agents: req.get("agents").and_then(Value::as_u64).unwrap_or(0) as u32,
        }
    }
}

/// What a waiting `listen` gets: a phone message, or an error reply
/// (`superseded` / `cancelled`).
#[derive(Debug)]
pub enum ListenReply {
    Text(String),
    /// v4.6: the internet is back (reconnect.rs).
    CarryOn,
    Error(&'static str),
}

/// Result of registering a `listen`.
pub enum ListenStart {
    /// Messages were queued: reply right away.
    Now(String),
    /// Registered as the session's listener (id, reply channel).
    Wait(u64, oneshot::Receiver<ListenReply>),
}

/// Result of a phone `send` (PROTOCOL.md v1.2 "send rules").
#[derive(Debug, Clone, Copy)]
pub enum SendOutcome {
    Delivered,
    Queued,
    Rejected(&'static str),
}

impl SendOutcome {
    pub fn status(&self) -> &'static str {
        match *self {
            SendOutcome::Delivered => "delivered",
            SendOutcome::Queued => "queued",
            SendOutcome::Rejected(_) => "rejected",
        }
    }

    pub fn reason(&self) -> &'static str {
        match *self {
            SendOutcome::Rejected(reason) => reason,
            _ => "",
        }
    }
}

/// What Claude Code gets for a phone message: its text, then the files of
/// the attached images (Claude Code looks at an image by reading the file).
fn delivery_text(text: &str, images: &[uploads::Saved]) -> String {
    if images.is_empty() {
        return text.to_string();
    }
    let mut out = String::new();
    if !text.is_empty() {
        out.push_str(text);
        out.push_str("\n\n");
    }
    out.push_str(if images.len() == 1 {
        "The user attached an image from their phone. Look at it with the Read tool:"
    } else {
        "The user attached images from their phone. Look at them with the Read tool:"
    });
    for image in images {
        out.push('\n');
        out.push_str(&image.path.to_string_lossy());
    }
    out
}

/// A session whose transcript should be checked for changes.
pub struct ScanTarget {
    id: String,
    path: String,
    key: Option<FileKey>,
}

/// Title + agents running from a transcript read at `key`.
pub struct ScanResult {
    pub id: String,
    pub key: FileKey,
    pub title: Option<String>,
    pub agents_running: bool,
    pub artifacts: Vec<transcript::Artifact>,
    pub model: String,
    pub first_prompt: String,
    pub cut: Option<transcript::Cut>,
    pub unanswered: bool,
    /// v4.3: the messages to send the transcript holds, for the list in
    /// outbox.rs (they are not kept on the session).
    pub outbox: Vec<crate::outbox::Draft>,
    /// v4.11: the last thing it did, for the console (`live`).
    pub last_step: Option<transcript::Step>,
}

/// Blocking (spawn_blocking): stat each target's transcript and re-read the
/// ones that changed since their last scan.
pub fn scan(targets: Vec<ScanTarget>) -> Vec<ScanResult> {
    targets
        .into_iter()
        .filter_map(|t| {
            let key = transcript::file_key(&t.path)?;
            if t.key == Some(key) {
                return None;
            }
            let tr = transcript::read(&t.path, 0);
            Some(ScanResult {
                id: t.id,
                key,
                title: tr.title,
                agents_running: tr.agents_running,
                artifacts: tr.artifacts,
                model: tr.model,
                first_prompt: tr.first_prompt,
                cut: tr.cut,
                unanswered: tr.unanswered,
                outbox: tr.outbox,
                last_step: tr.last_step,
            })
        })
        .collect()
}

/// v4.13: blocking. Whether the agents of the session with this transcript
/// have written nothing for AGENTS_QUIET_MS (Claude Code keeps what they do
/// in `<session>/subagents`, a workflow's in folders below that).
pub fn agents_quiet(transcript_path: &str) -> bool {
    fn newest(dir: &Path, depth: u8) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        entries
            .flatten()
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() && depth > 0 => newest(&e.path(), depth - 1),
                Ok(m) => m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0),
                Err(_) => 0,
            })
            .max()
            .unwrap_or(0)
    }
    let dir = Path::new(transcript_path).with_extension("").join("subagents");
    now_ms().saturating_sub(newest(&dir, 3)) > AGENTS_QUIET_MS
}

struct Listener {
    id: u64,
    tx: oneshot::Sender<ListenReply>,
}

/// v4.6: a turn the connection cut, while Mewo sees to it that it goes on.
/// Kept in sessions.json: a restart of the daemon does not start the count
/// over, or take up again what was given up.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
struct Lost {
    /// The time of the error in the transcript, so one error counts once.
    cut_ts: u64,
    /// Tries in a row that got nowhere.
    tries: u32,
    /// All tries since the user wrote, also those that got somewhere.
    total: u32,
    /// Since the error, the last try, or the last word of `mewo headless`.
    #[serde(skip, default = "Instant::now")]
    since: Instant,
    /// Told to carry on, and no new error yet.
    woken: bool,
    /// `mewo headless` resumes it, not the listener.
    headless: bool,
    gave_up: bool,
}

impl Lost {
    /// Nothing more to try: what to tell.
    fn used_up(&self) -> Option<String> {
        // The last try may still be starting.
        if self.woken && self.since.elapsed() < NO_LISTENER_AFTER {
            None
        } else if self.tries >= reconnect::MAX_TRIES {
            Some(format!("The connection failed {} times in a row. Write \"continue\" in it to go on.", reconnect::MAX_TRIES))
        } else if self.total >= reconnect::MAX_TOTAL {
            Some(format!("The connection keeps dropping: Mewo told it to carry on {} times. Write \"continue\" in it to go on.", reconnect::MAX_TOTAL))
        } else {
            None
        }
    }
}

/// v4.6: what there is to do for the sessions a dropped connection stopped.
#[derive(Default)]
pub struct LostWork {
    /// Can be woken once the internet is there.
    pub ready: Vec<String>,
    /// Nothing more is tried: snapshot, and what to tell the phones.
    pub tell: Vec<(Session, String)>,
}

struct Entry {
    /// Public snapshot; `listening` / `read_only` / `queued` kept in sync.
    session: Session,
    transcript_path: String,
    /// Phone messages waiting for the next `listen` (full text).
    queue: Vec<ChatItem>,
    /// Phone messages shown in the chat, oldest first.
    phone: VecDeque<ChatItem>,
    listener: Option<Listener>,
    /// File key of the last transcript scan.
    scan_key: Option<FileKey>,
    /// v4.6: the newest transcript a scan was applied from: a read that
    /// started earlier and comes in later changes no state.
    applied: Option<FileKey>,
    agents_running: bool,
    /// When queued messages were last handed to a `listen`.
    flushed_at: Option<Instant>,
    /// The first user message of the transcript (v1.7, plan matching).
    first_prompt: String,
    /// The feature match is stale (folder, branch or first prompt changed);
    /// the daemon's match loop redoes it off the lock.
    needs_match: bool,
    /// v4.4: a running Claude Code was seen holding this session. Kept in
    /// sessions.json: a process may end while the daemon is down.
    seen: bool,
    /// Since when no process holds it any more.
    missing_since: Option<Instant>,
    /// When a phone was last told that it stopped on an error.
    failure_told: Option<Instant>,
    /// Nothing of Claude's follows the last thing said to it (last scan).
    unanswered: bool,
    /// v4.6: the connection dropped, and auto-continue is on.
    lost: Option<Lost>,
    /// v4.6: the StopFailure hook ran: the error the next scan finds is this
    /// turn's, whatever the order the hooks reached the daemon in.
    turn_failed: bool,
    /// v4.6: the user ended it: an error found later is not taken up.
    by_hand: bool,
    /// v4.11: the last thing it did. Not on the session: it changes with
    /// every step, and a changed session is pushed to the phones.
    last_step: Option<transcript::Step>,
}

impl Entry {
    fn new(id: &str) -> Entry {
        Entry {
            session: Session {
                id: id.to_string(),
                short: id.chars().take(8).collect(),
                state: "idle".to_string(),
                last_ts: now_ms(),
                ..Session::default()
            },
            transcript_path: String::new(),
            queue: Vec::new(),
            phone: VecDeque::new(),
            listener: None,
            scan_key: None,
            applied: None,
            agents_running: false,
            flushed_at: None,
            first_prompt: String::new(),
            needs_match: false,
            seen: false,
            missing_since: None,
            failure_told: None,
            unanswered: false,
            lost: None,
            turn_failed: false,
            by_hand: false,
            last_step: None,
        }
    }

    fn apply_meta(&mut self, meta: &Meta) {
        if !meta.cwd.is_empty() && meta.cwd != self.session.cwd {
            self.needs_match = true;
            let project = hook::project_name(&meta.cwd);
            // The title falls back to the project name until the transcript has one.
            if self.session.title.is_empty() || self.session.title == self.session.project {
                self.session.title = project.clone();
            }
            self.session.project = project;
            self.session.cwd = meta.cwd.clone();
        }
        if !meta.transcript_path.is_empty() && meta.transcript_path != self.transcript_path {
            self.transcript_path = meta.transcript_path.clone();
            self.scan_key = None;
            self.applied = None;
        }
        if !meta.desktop.is_empty() {
            self.session.desktop = meta.desktop.clone();
        }
        if !meta.effort.is_empty() {
            self.session.effort = meta.effort.clone();
        }
        if !meta.branch.is_empty() && meta.branch != self.session.branch {
            self.session.branch = meta.branch.clone();
            self.needs_match = true;
        }
    }

    /// v4.6: the session is closed: nothing is left that could be woken.
    fn drop_lost(&mut self) {
        if self.lost.as_ref().is_some_and(|l| !l.headless) {
            self.lost = None;
            if self.session.last_text == WAITING_TEXT {
                self.session.last_text = DROPPED_TEXT.to_string();
            }
        }
    }

    /// Recompute the derived fields of the snapshot.
    fn sync(&mut self) {
        self.session.listening = self.listener.is_some();
        self.session.queued = self.queue.len();
        if matches!(self.session.state.as_str(), "working" | "waiting") {
            self.session.outcome.clear();
        } else {
            self.session.agents = 0;
        }
        self.session.retrying = self.session.outcome == "failed" && self.lost.as_ref().is_some_and(|l| !l.gave_up);
        let effort = self.session.effort.to_ascii_lowercase();
        self.session.read_only = self.session.state == "working"
            && matches!(effort.as_str(), "xhigh" | "max")
            && self.agents_running;
        if self.session.title.is_empty() {
            self.session.title = self.session.project.clone();
        }
        self.session.empty = self.first_prompt.is_empty()
            && self.session.last_text.is_empty()
            && self.session.model.is_empty()
            && self.phone.is_empty()
            && self.queue.is_empty()
            && !matches!(self.session.state.as_str(), "working" | "waiting");
    }

    /// Answer the waiting `listen` (if any) with an error reply.
    fn release_listener(&mut self, error: &'static str) {
        if let Some(listener) = self.listener.take() {
            let _ = listener.tx.send(ListenReply::Error(error));
        }
    }

    fn record_phone(&mut self, item: &ChatItem) {
        let mut recorded = item.clone();
        recorded.text = truncate_chars(&recorded.text, transcript::MAX_ITEM_CHARS);
        self.phone.push_back(recorded);
        while self.phone.len() > MAX_PHONE_MESSAGES {
            self.phone.pop_front();
        }
    }
}

/// sessions.json
#[derive(Default, Deserialize)]
#[serde(default)]
struct Persisted {
    sessions: Vec<Record>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Record {
    session: Session,
    transcript_path: String,
    queue: Vec<ChatItem>,
    phone: Vec<ChatItem>,
    seen: bool,
    lost: Option<Lost>,
}

#[derive(Serialize)]
struct PersistRef<'a> {
    sessions: Vec<RecordRef<'a>>,
}

#[derive(Serialize)]
struct RecordRef<'a> {
    session: &'a Session,
    transcript_path: &'a str,
    queue: &'a [ChatItem],
    phone: &'a VecDeque<ChatItem>,
    seen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    lost: Option<&'a Lost>,
}

pub struct Sessions {
    path: PathBuf,
    entries: HashMap<String, Entry>,
    next_listener: u64,
}

impl Sessions {
    pub fn load(path: PathBuf) -> Sessions {
        let mut entries: HashMap<String, Entry> = HashMap::new();
        if let Ok(bytes) = std::fs::read(&path) {
            match serde_json::from_slice::<Persisted>(&bytes) {
                Ok(p) => {
                    for r in p.sessions {
                        if r.session.id.is_empty() {
                            continue;
                        }
                        let mut entry = Entry::new(&r.session.id);
                        entry.session = r.session;
                        entry.transcript_path = r.transcript_path;
                        entry.queue = r.queue;
                        entry.seen = r.seen;
                        entry.lost = r.lost;
                        entry.phone = r.phone.into_iter().collect();
                        while entry.phone.len() > MAX_PHONE_MESSAGES {
                            entry.phone.pop_front();
                        }
                        // No listener survives a restart.
                        entry.sync();
                        // One that no feature claimed is looked at again (the match learned worktree branches in v3.1).
                        entry.needs_match = entry.session.feature.is_empty() && !entry.session.branch.is_empty();
                        entries.insert(entry.session.id.clone(), entry);
                    }
                }
                Err(e) => eprintln!(
                    "mewo: warning: ignoring unreadable {}: {e}",
                    path.display()
                ),
            }
        }
        let mut sessions = Sessions {
            path,
            entries,
            next_listener: 1,
        };
        sessions.prune();
        sessions
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn listening_count(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.listener.is_some())
            .count()
    }

    /// All sessions, most recently active first.
    pub fn snapshot(&self) -> Vec<Session> {
        let mut list: Vec<Session> = self.entries.values().map(|e| e.session.clone()).collect();
        list.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
        list
    }

    pub fn get(&self, id: &str) -> Option<Session> {
        self.entries.get(id).map(|e| e.session.clone())
    }

    /// v4.3: a session's title and project, for the messages to send found
    /// in its transcript (outbox.rs).
    pub fn label(&self, id: &str) -> Option<(String, String)> {
        let session = &self.entries.get(id)?.session;
        Some((session.title.clone(), session.project.clone()))
    }

    /// The session whose id starts with `prefix` (an exact id wins).
    /// Err("not_found" | "ambiguous").
    pub fn find(&self, prefix: &str) -> Result<Session, &'static str> {
        let prefix = prefix.trim();
        if prefix.is_empty() {
            return Err("not_found");
        }
        if let Some(entry) = self.entries.get(prefix) {
            return Ok(entry.session.clone());
        }
        let mut matches = self.entries.values().filter(|e| e.session.id.starts_with(prefix));
        match (matches.next(), matches.next()) {
            (Some(entry), None) => Ok(entry.session.clone()),
            (None, _) => Err("not_found"),
            _ => Err("ambiguous"),
        }
    }

    /// Transcript path + recorded phone messages of a session (for the chat).
    pub fn chat_source(&self, id: &str) -> Option<(String, Vec<ChatItem>)> {
        let entry = self.entries.get(id)?;
        Some((
            entry.transcript_path.clone(),
            entry.phone.iter().cloned().collect(),
        ))
    }

    /// Run `f` on the entry for `meta.session_id` (created if missing).
    /// Returns the new snapshot when it changed; any change is persisted.
    fn update<F>(&mut self, meta: &Meta, f: F) -> Option<Session>
    where
        F: FnOnce(&mut Entry),
    {
        if meta.session_id.is_empty() {
            return None;
        }
        let entry = self
            .entries
            .entry(meta.session_id.clone())
            .or_insert_with(|| Entry::new(&meta.session_id));
        let before = entry.session.clone();
        let before_path = entry.transcript_path.clone();
        let before_lost = entry.lost.clone();
        entry.apply_meta(meta);
        f(&mut *entry);
        entry.sync();
        let changed = entry.session != before;
        let dirty = changed || entry.transcript_path != before_path || entry.lost != before_lost;
        let snapshot = entry.session.clone();
        if dirty {
            self.prune();
            self.persist();
        }
        if changed {
            Some(snapshot)
        } else {
            None
        }
    }

    /// A hook reported a state: `working` (UserPromptSubmit), `idle` (Stop,
    /// with Claude's last reply), `waiting` (needs_input), `ended`
    /// (SessionEnd).
    pub fn hook_state(&mut self, meta: &Meta, state: &str, last_text: Option<&str>) -> Option<Session> {
        let state = state.to_string();
        let last_text = last_text.map(str::to_string);
        let left = meta.end_reason == "prompt_input_exit";
        // Ended by the user's hand: nobody has to be told of the error.
        let by_hand = left || matches!(meta.end_reason.as_str(), "clear" | "logout" | "resume");
        let tidied = meta.end_reason == "tidied";
        let carry_on = meta.carry_on;
        let agents = meta.agents;
        self.update(meta, move |e| {
            e.session.last_ts = now_ms();
            if let Some(text) = last_text {
                e.session.last_text = text;
            }
            match state.as_str() {
                "idle" => {
                    let just_flushed = e
                        .flushed_at
                        .map(|t| t.elapsed() < FLUSH_GRACE)
                        .unwrap_or(false);
                    if !(e.session.state == "working" && just_flushed) {
                        // v4.13: its agents still run: not finished yet.
                        e.session.state = if agents > 0 { "working" } else { "idle" }.to_string();
                        e.session.agents = agents;
                        e.session.outcome.clear();
                        e.lost = None;
                        e.turn_failed = false;
                    }
                }
                "working" => {
                    e.release_listener("cancelled");
                    e.session.state = "working".to_string();
                    e.session.agents = 0;
                    e.turn_failed = false;
                    e.by_hand = false;
                    if !carry_on {
                        // The user (or something else) wrote: a new count.
                        e.lost = None;
                    }
                }
                "ended" => {
                    e.release_listener("cancelled");
                    e.queue.clear();
                    e.by_hand = by_hand;
                    if by_hand {
                        e.turn_failed = false;
                        e.drop_lost();
                    } else if let Some(lost) = e.lost.as_mut().filter(|l| !l.headless) {
                        // `mewo headless` may take it over, else it is told.
                        lost.since = Instant::now();
                    }
                    // How its last turn ended stays (`claude -p` ends right
                    // after an error); else whether you left it yourself.
                    if left && e.session.outcome.is_empty() {
                        e.session.outcome = "stopped".to_string();
                    }
                    if tidied && e.session.outcome.is_empty() {
                        e.session.outcome = "tidied".to_string();
                    }
                    e.session.state = "ended".to_string();
                }
                other => e.session.state = other.to_string(),
            }
        })
    }

    /// Register a `listen` hook. Queued messages are handed over right away
    /// (joined by a blank line); otherwise it becomes the session's listener,
    /// superseding the previous one. None if `session_id` is empty.
    /// `resumed` (v4.0): the session was just opened again, so it is not
    /// ended any more.
    pub fn listen(&mut self, meta: &Meta, resumed: bool) -> Option<(ListenStart, Option<Session>)> {
        let id = self.next_listener;
        self.next_listener += 1;
        let mut start: Option<ListenStart> = None;
        let update = self.update(meta, |e| {
            if resumed && e.session.state == "ended" {
                e.session.state = "idle".to_string();
                e.session.outcome.clear();
                e.session.last_ts = now_ms();
            }
            if !e.queue.is_empty() {
                let text = e
                    .queue
                    .drain(..)
                    .map(|m| m.text)
                    .collect::<Vec<String>>()
                    .join("\n\n");
                e.session.state = "working".to_string();
                e.session.agents = 0;
                e.session.last_ts = now_ms();
                e.flushed_at = Some(Instant::now());
                start = Some(ListenStart::Now(text));
                return;
            }
            e.release_listener("superseded");
            let (tx, rx) = oneshot::channel();
            e.listener = Some(Listener { id, tx });
            start = Some(ListenStart::Wait(id, rx));
        });
        start.map(|s| (s, update))
    }

    /// v4.6: a `listen` from the StopFailure hook: the turn ended on an
    /// error. Queued messages stay queued: Claude cannot be reached now, or
    /// refuses. The transcript is read again to learn which error it was.
    pub fn listen_failed(&mut self, meta: &Meta) -> Option<(ListenStart, Option<Session>)> {
        let id = self.next_listener;
        self.next_listener += 1;
        let mut start: Option<ListenStart> = None;
        let update = self.update(meta, |e| {
            e.turn_failed = true;
            e.by_hand = false;
            e.scan_key = None;
            e.release_listener("superseded");
            let (tx, rx) = oneshot::channel();
            e.listener = Some(Listener { id, tx });
            start = Some(ListenStart::Wait(id, rx));
        });
        start.map(|s| (s, update))
    }

    /// v4.6: what to do now for the sessions a dropped connection stopped.
    /// With `on` false (unticked meanwhile) they are given up.
    pub fn lost_work(&mut self, on: bool) -> LostWork {
        let mut work = LostWork::default();
        for e in self.entries.values_mut() {
            if e.session.outcome != "failed" {
                continue;
            }
            let Some(lost) = e.lost.as_mut().filter(|l| !l.gave_up) else { continue };
            let ended = e.session.state == "ended";
            let why = if lost.headless {
                // It says itself how that goes, also when unticked: only
                // when it was killed does nothing come any more.
                if lost.since.elapsed() < HEADLESS_SILENT {
                    continue;
                }
                ENDED_TEXT.to_string()
            } else if ended {
                if lost.since.elapsed() < ENDED_GRACE {
                    continue;
                }
                ENDED_TEXT.to_string()
            } else if !on {
                format!("Stopped on an error: {}", LOST_TEXT)
            } else if let Some(why) = lost.used_up() {
                why
            } else if e.listener.is_none() {
                // Opened before the hook was there, or it did not wake.
                if lost.since.elapsed() < NO_LISTENER_AFTER {
                    continue;
                }
                "The internet dropped and Mewo cannot wake this session by itself. Write \"continue\" in it to go on.".to_string()
            } else {
                if lost.since.elapsed() >= reconnect::wait_before(lost.tries) {
                    work.ready.push(e.session.id.clone());
                }
                continue;
            };
            lost.gave_up = true;
            e.session.last_text = why.clone();
            e.sync();
            work.tell.push((e.session.clone(), why));
        }
        if !work.tell.is_empty() {
            self.persist();
        }
        work
    }

    /// v4.6: the internet is back: wakes the session. Its state changes when
    /// Claude Code says that it works (the UserPromptSubmit hook, or the
    /// transcript), so one that does not wake is not shown at work.
    pub fn carry_on(&mut self, id: &str) -> bool {
        let Some(e) = self.entries.get_mut(id) else { return false };
        let Some(lost) = e.lost.as_mut().filter(|l| !l.gave_up && !l.headless) else { return false };
        let Some(listener) = e.listener.take() else { return false };
        let woken = listener.tx.send(ListenReply::CarryOn).is_ok();
        if woken {
            lost.tries += 1;
            lost.total += 1;
            lost.woken = true;
            lost.since = Instant::now();
        }
        e.sync();
        if woken {
            self.persist();
        }
        woken
    }

    /// v4.6: `mewo headless` says what it does about a dropped connection.
    /// Returns the snapshot, and what to tell the phones when it gave up.
    pub fn headless_lost(&mut self, meta: &Meta, phase: &str) -> (Option<Session>, Option<String>) {
        // "stopped": by hand, while it waited; nobody needs to be told.
        // "waiting" comes again and again while it waits.
        let gave_up = phase != "waiting";
        let outcome = if phase == "stopped" { "stopped" } else { "failed" };
        let tell = match phase {
            "gave_up" => Some("The connection kept failing, so this run stopped.".to_string()),
            "off" | "failed" => Some(ENDED_TEXT.to_string()),
            _ => None,
        };
        let why = tell.clone();
        let update = self.update(meta, |e| {
            let cut_ts = e.lost.as_ref().map(|l| l.cut_ts).unwrap_or(0);
            // The count is its own (reconnect.rs).
            e.lost = Some(Lost { cut_ts, tries: 0, total: 0, since: Instant::now(), woken: false, headless: true, gave_up });
            e.session.state = "ended".to_string();
            e.session.outcome = outcome.to_string();
            e.session.last_text = match why {
                Some(why) => why,
                None if gave_up => "Stopped by hand while it waited for the internet.".to_string(),
                None => WAITING_TEXT.to_string(),
            };
        });
        (update, tell)
    }

    /// v4.0: a session a phone started in VS Code got its first message (at
    /// its SessionStart): it works, and the phone's chat shows the message.
    pub fn start_from_phone(&mut self, meta: &Meta, text: &str, client_id: &str) -> Option<Session> {
        let item = ChatItem {
            id: if client_id.is_empty() { format!("phone-{}", random_hex(8)) } else { format!("phone-{client_id}") },
            ts: now_ms(),
            role: "phone".to_string(),
            text: text.to_string(),
            ..ChatItem::default()
        };
        self.update(meta, |e| {
            e.session.state = "working".to_string();
            e.session.last_ts = item.ts;
            e.record_phone(&item);
        })
    }

    /// The `listen` hook went away: drop it if it is still the listener.
    pub fn unlisten(&mut self, session_id: &str, listener_id: u64) -> Option<Session> {
        let entry = self.entries.get_mut(session_id)?;
        if entry.listener.as_ref().map(|l| l.id) != Some(listener_id) {
            return None;
        }
        entry.listener = None;
        entry.sync();
        Some(entry.session.clone())
    }

    /// Put back a message that reached a `listen` just as its hook went away.
    pub fn requeue(&mut self, session_id: &str, text: String) -> Option<Session> {
        let entry = self.entries.get_mut(session_id)?;
        if entry.session.state == "ended" {
            return None;
        }
        entry.queue.insert(
            0,
            ChatItem {
                id: format!("phone-{}", random_hex(4)),
                ts: now_ms(),
                role: "phone".to_string(),
                text,
                ..ChatItem::default()
            },
        );
        entry.sync();
        let snapshot = entry.session.clone();
        self.persist();
        Some(snapshot)
    }

    /// A message from a phone (PROTOCOL.md v1.2 "send rules"), with the
    /// images saved for it (v1.3). A retried `client_id` gets the first
    /// outcome again instead of a second delivery.
    pub fn send(
        &mut self,
        session_id: &str,
        text: &str,
        client_id: &str,
        images: &[uploads::Saved],
    ) -> (SendOutcome, Option<Session>) {
        let text = text.trim();
        let entry = match self.entries.get_mut(session_id) {
            Some(e) if e.session.state != "ended" => e,
            _ => return (SendOutcome::Rejected(REASON_CLOSED), None),
        };
        if text.is_empty() && images.is_empty() {
            return (SendOutcome::Rejected(REASON_EMPTY), None);
        }
        if text.chars().count() > MAX_SEND_CHARS {
            return (SendOutcome::Rejected(REASON_TOO_LONG), None);
        }
        let client_id = client_id.trim();
        let item_id = if client_id.is_empty() {
            format!("phone-{}", random_hex(8))
        } else {
            format!("phone-{client_id}")
        };
        if !client_id.is_empty() {
            if entry.queue.iter().any(|m| m.id == item_id) {
                return (SendOutcome::Queued, None);
            }
            if entry.phone.iter().any(|m| m.id == item_id) {
                return (SendOutcome::Delivered, None);
            }
        }
        if entry.session.read_only {
            return (SendOutcome::Rejected(REASON_READ_ONLY), None);
        }

        let before = entry.session.clone();
        // Shown in the chat: without the note of a command (v4.15, commands.rs).
        let item = ChatItem {
            id: item_id,
            ts: now_ms(),
            role: "phone".to_string(),
            text: transcript::without_notes(text).to_string(),
            tool: None,
            suggestions: Vec::new(),
            images: images
                .iter()
                .map(|image| ImageRef {
                    id: image.id.clone(),
                })
                .collect(),
        };
        // Handed to Claude Code: the text plus where the images are.
        let delivery = delivery_text(text, images);
        let mut delivered = false;
        if let Some(listener) = entry.listener.take() {
            // Fails only if the listen hook just went away: fall through.
            delivered = listener.tx.send(ListenReply::Text(delivery.clone())).is_ok();
        }
        let outcome = if delivered {
            entry.session.state = "working".to_string();
            entry.session.agents = 0;
            entry.lost = None;
            SendOutcome::Delivered
        } else if matches!(entry.session.state.as_str(), "working" | "waiting") {
            entry.queue.push(ChatItem {
                text: delivery,
                images: Vec::new(),
                ..item.clone()
            });
            SendOutcome::Queued
        } else {
            SendOutcome::Rejected(match entry.session.outcome.as_str() {
                "failed" => REASON_FAILED,
                "stopped" => REASON_STOPPED,
                _ => REASON_NOT_LISTENING,
            })
        };
        if !matches!(outcome, SendOutcome::Rejected(_)) {
            entry.record_phone(&item);
            entry.session.last_ts = item.ts;
        }
        entry.sync();
        let update = if entry.session != before {
            Some(entry.session.clone())
        } else {
            None
        };
        if !matches!(outcome, SendOutcome::Rejected(_)) {
            self.persist();
        }
        (outcome, update)
    }

    /// v4.8: "Try again" in the console, for a session that stopped on an
    /// error. One that goes on meanwhile gets nothing: a message would be
    /// queued and come as a surprise after its turn.
    pub fn retry(&mut self, id: &str, client_id: &str) -> (SendOutcome, Option<Session>) {
        match self.entries.get(id).map(|e| (e.session.state.as_str(), e.session.outcome.as_str())) {
            Some(("idle", "failed")) => self.send(id, RETRY_TEXT, client_id, &[]),
            Some(("ended", _)) | None => (SendOutcome::Rejected(REASON_CLOSED), None),
            _ => (SendOutcome::Rejected(REASON_NOT_FAILED), None),
        }
    }

    /// Id of the most recently active session with this short id.
    fn id_for_short(&self, short: &str) -> Option<String> {
        if short.is_empty() {
            return None;
        }
        self.entries
            .values()
            .filter(|e| e.session.short == short)
            .max_by_key(|e| e.session.last_ts)
            .map(|e| e.session.id.clone())
    }

    /// A v1.1 request is pending for the session with this short id.
    pub fn request_pending(&mut self, short: &str) -> Option<Session> {
        let meta = Meta {
            session_id: self.id_for_short(short)?,
            ..Meta::default()
        };
        self.update(&meta, |e| {
            if e.session.state != "ended" {
                e.session.state = "waiting".to_string();
                e.session.last_ts = now_ms();
            }
        })
    }

    /// The session's last pending v1.1 request was resolved: Claude carries on.
    pub fn requests_done(&mut self, short: &str) -> Option<Session> {
        let meta = Meta {
            session_id: self.id_for_short(short)?,
            ..Meta::default()
        };
        self.update(&meta, |e| {
            if e.session.state == "waiting" {
                e.session.state = "working".to_string();
            }
        })
    }

    /// Sessions to check for transcript changes: `only` that one, else
    /// every session that has not ended.
    pub fn scan_targets(&self, only: Option<&str>) -> Vec<ScanTarget> {
        self.entries
            .values()
            .filter(|e| !e.transcript_path.is_empty())
            .filter(|e| match only {
                Some(id) => e.session.id == id,
                None => e.session.state != "ended",
            })
            .map(|e| ScanTarget {
                id: e.session.id.clone(),
                path: e.transcript_path.clone(),
                key: e.scan_key,
            })
            .collect()
    }

    /// v1.7: the sessions whose feature match is stale: `(id, cwd, branch,
    /// first prompt)`. Clears the flags.
    pub fn take_matches(&mut self) -> Vec<(String, String, String, String)> {
        let mut out = Vec::new();
        for e in self.entries.values_mut() {
            if e.needs_match && !e.session.cwd.is_empty() {
                e.needs_match = false;
                out.push((e.session.id.clone(), e.session.cwd.clone(), e.session.branch.clone(), e.first_prompt.clone()));
            }
        }
        out
    }

    /// v1.7: the result of a match. Returns the snapshot when it changed.
    pub fn set_match(&mut self, id: &str, feature: String, n: u32) -> Option<Session> {
        let entry = self.entries.get_mut(id)?;
        if entry.session.feature == feature && entry.session.plan_session == n {
            return None;
        }
        entry.session.feature = feature;
        entry.session.plan_session = n;
        entry.session.title = plan_title(&entry.session.title, n);
        let snapshot = entry.session.clone();
        self.persist();
        Some(snapshot)
    }

    /// v2.9: a session the hooks still call working whose headless process
    /// is gone (its Stop was lost in a daemon restart): idle, which the
    /// console and the phones show as finished.
    pub fn mark_idle(&mut self, id: &str) -> Option<Session> {
        let entry = self.entries.get_mut(id)?;
        if !matches!(entry.session.state.as_str(), "working" | "waiting") {
            return None;
        }
        entry.session.state = "idle".to_string();
        entry.session.agents = 0;
        let snapshot = entry.session.clone();
        self.persist();
        Some(snapshot)
    }

    /// v4.13: the sessions that have waited for their agents for a while
    /// (id, transcript): whether those still do anything is on the disk.
    pub fn waiting_long(&self) -> Vec<(String, String)> {
        let now = now_ms();
        self.entries
            .values()
            .filter(|e| e.session.state == "working" && e.session.agents > 0 && now.saturating_sub(e.session.last_ts) > AGENTS_QUIET_MS)
            .map(|e| (e.session.id.clone(), e.transcript_path.clone()))
            .collect()
    }

    /// v4.13: its agents are gone without a word: finished. None if it went
    /// on meanwhile.
    pub fn agents_gone(&mut self, id: &str) -> Option<Session> {
        if !self.waiting_long().iter().any(|(x, _)| x == id) {
            return None;
        }
        self.mark_idle(id)
    }

    /// v4.11: the console's Cancel ended it (its process is gone). Like
    /// leaving it by hand: it shows as stopped, nothing takes it up again,
    /// and nobody is told of a crash.
    pub fn cancelled(&mut self, id: &str) -> Option<Session> {
        let e = self.entries.get_mut(id)?;
        e.release_listener("cancelled");
        e.queue.clear();
        e.by_hand = true;
        e.turn_failed = false;
        e.lost = None;
        e.missing_since = None;
        e.session.state = "ended".to_string();
        e.session.outcome = "stopped".to_string();
        e.session.last_ts = now_ms();
        e.sync();
        let snapshot = e.session.clone();
        self.persist();
        Some(snapshot)
    }

    /// v4.11: what the console shows of each session beside its record: the
    /// last step of one at work, and whether it is a blank tab.
    pub fn steps(&self) -> Vec<(String, Option<transcript::Step>, bool)> {
        self.entries.values().map(|e| (e.session.id.clone(), e.last_step.clone(), e.session.empty)).collect()
    }

    /// v4.4: a running Claude Code holds this session, as far as is known.
    pub fn is_running(&self, id: &str) -> bool {
        self.entries.get(id).is_some_and(|e| e.seen && e.missing_since.is_none() && e.session.state != "ended")
    }

    /// For tests: its process has been gone long enough to close it.
    #[cfg(test)]
    pub(crate) fn gone_for_a_while(&mut self, id: &str) {
        if let Some(at) = self.entries.get_mut(id).and_then(|e| e.missing_since.as_mut()) {
            *at = at.checked_sub(GONE_AFTER).expect("the computer runs longer than that");
        }
    }

    /// v3.1: the computer restarted. Nothing that was at work or waiting
    /// for you survived it, and none of it said so: closed. Returns how many.
    pub fn close_unfinished(&mut self) -> usize {
        let mut closed = 0;
        for e in self.entries.values_mut() {
            if matches!(e.session.state.as_str(), "working" | "waiting") {
                e.session.state = "ended".to_string();
                e.session.outcome = "restart".to_string();
                e.session.agents = 0;
                closed += 1;
            }
        }
        if closed > 0 {
            self.persist();
        }
        closed
    }

    /// v4.4: the sessions beside the processes Claude Code runs. One whose
    /// process is gone since `GONE_AFTER` is closed (its SessionEnd hook
    /// would have said so by then); one held as closed that still runs is
    /// open again. Returns those that changed, with whether each was at work
    /// when its process went.
    pub fn reconcile(&mut self, presence: &Presence) -> Vec<(Session, bool)> {
        let now = now_ms();
        let mut changed: Vec<(Session, bool)> = Vec::new();
        let mut dirty = false;
        for e in self.entries.values_mut() {
            if let Some(held) = presence.sessions.get(&e.session.id) {
                dirty |= !e.seen;
                e.seen = true;
                e.missing_since = None;
                if e.session.state == "ended" && now.saturating_sub(e.session.last_ts) > REOPEN_AFTER_MS {
                    e.session.state = match held.status.as_str() {
                        "busy" => "working",
                        "waiting" => "waiting",
                        _ => "idle",
                    }
                    .to_string();
                    e.session.outcome.clear();
                    e.drop_lost();
                    e.sync();
                    changed.push((e.session.clone(), false));
                } else if e.session.state == "working" && e.session.agents == 0 && held.status == "idle" && held.since > e.session.last_ts && now.saturating_sub(held.since) > GONE_AFTER.as_millis() as u64 {
                    // Done, and no Stop hook said so. Stopped before Claude
                    // said a word: that leaves no line in the transcript.
                    // Else the hook was lost (the daemon was down).
                    e.session.state = "idle".to_string();
                    e.session.outcome = if e.unanswered { "stopped" } else { "" }.to_string();
                    e.sync();
                    changed.push((e.session.clone(), false));
                }
                continue;
            }
            if !e.seen || presence.unsure {
                continue;
            }
            if e.session.state == "ended" {
                e.missing_since = None;
                continue;
            }
            if e.missing_since.get_or_insert_with(Instant::now).elapsed() < GONE_AFTER {
                continue;
            }
            e.missing_since = None;
            let at_work = matches!(e.session.state.as_str(), "working" | "waiting");
            e.release_listener("cancelled");
            e.queue.clear();
            e.session.state = "ended".to_string();
            if let Some(lost) = e.lost.as_mut().filter(|l| !l.headless) {
                // Closed without a word while it waited: told (`lost_work`).
                lost.since = Instant::now();
            }
            if at_work {
                e.session.outcome = "gone".to_string();
                e.session.last_ts = now;
            }
            e.sync();
            changed.push((e.session.clone(), at_work));
        }
        if dirty || !changed.is_empty() {
            self.persist();
        }
        changed
    }

    /// v4.4: whether to tell the phones now that this session failed: not
    /// again within `FAILURE_QUIET`, while something keeps trying it.
    pub fn tell_failure(&mut self, id: &str) -> bool {
        let Some(e) = self.entries.get_mut(id) else { return false };
        if e.session.outcome != "failed" || e.failure_told.is_some_and(|t| t.elapsed() < FAILURE_QUIET) {
            return false;
        }
        e.failure_told = Some(Instant::now());
        true
    }

    /// v4.4: its last turn ended on an error and nothing happened since.
    pub fn has_failed(&self, id: &str) -> bool {
        self.entries.get(id).is_some_and(|e| e.session.outcome == "failed")
    }

    /// v1.7: one line of the owner's self-check, from a phone.
    pub fn set_check(&mut self, session_id: &str, index: usize, checked: bool) -> Option<Session> {
        let entry = self.entries.get_mut(session_id)?;
        if index >= policy::SELF_CHECK.len() {
            return None;
        }
        while entry.session.checks.len() < policy::SELF_CHECK.len() {
            entry.session.checks.push(false);
        }
        entry.session.checks[index] = checked;
        let snapshot = entry.session.clone();
        self.persist();
        Some(snapshot)
    }

    /// Store a scan's title / agents running. Returns the snapshot when it
    /// changed.
    /// v4.6: `auto_continue`: a dropped connection is seen to by Mewo.
    pub fn apply_scan(&mut self, r: ScanResult, auto_continue: bool) -> Option<Session> {
        let entry = self.entries.get_mut(&r.id)?;
        let before = entry.session.clone();
        let before_lost = entry.lost.clone();
        // v4.6: the chat and the regular scan read at the same time.
        let stale = entry.applied.is_some_and(|(size, at)| (r.key.1, r.key.0) < (at, size));
        if stale {
            return None;
        }
        entry.scan_key = Some(r.key);
        entry.applied = Some(r.key);
        entry.agents_running = r.agents_running;
        entry.unanswered = r.unanswered;
        entry.last_step = r.last_step;
        if let Some(title) = r.title {
            entry.session.title = plan_title(&title, entry.session.plan_session);
        }
        entry.session.artifacts = r.artifacts;
        if !r.model.is_empty() {
            entry.session.model = r.model;
            entry.session.tier = policy::tier_of(&entry.session.model);
        }
        if !r.first_prompt.is_empty() && r.first_prompt != entry.first_prompt {
            entry.first_prompt = r.first_prompt;
            entry.session.explains = policy::explains(&entry.first_prompt);
            entry.needs_match = true;
        }
        // v4.1: the turn was stopped or failed after the last hook, and no
        // Stop hook will say so: finished (with the error, if any).
        // v4.4: which of the two it was; also for a session that ended
        // before this read (`claude -p` ends right after an error).
        let turn_failed = entry.turn_failed;
        if r.cut.is_none() && !turn_failed && entry.lost.is_some() && entry.session.state == "idle" && entry.session.outcome == "failed" {
            // v4.6: it goes on, woken or by itself.
            // The time stays the error's: the next one has to count as newer.
            entry.session.state = "working".to_string();
        }
        if let Some(cut) = r.cut {
            let at_work = matches!(entry.session.state.as_str(), "working" | "waiting");
            let ended = entry.session.state == "ended" && entry.session.outcome.is_empty();
            if ended || cut.ts >= entry.session.last_ts || (turn_failed && cut.error.is_some()) {
                if at_work {
                    entry.session.state = "idle".to_string();
                    entry.session.last_ts = cut.ts;
                }
                entry.session.outcome = if cut.error.is_some() { "failed" } else { "stopped" }.to_string();
                if cut.error.is_some() {
                    entry.turn_failed = false;
                }
                let seen = entry.lost.as_ref().is_some_and(|l| l.cut_ts == cut.ts);
                // Unticked while it waits: `lost_work` says so and ends it.
                let active = entry.lost.as_ref().is_some_and(|l| !l.gave_up);
                if !cut.offline || (!auto_continue && !active) {
                    entry.lost = None;
                } else if auto_continue && !seen && !entry.by_hand {
                    // Only an error that was seen to happen, not one that a
                    // chat opened again or a new daemon finds.
                    let fresh = now_ms().saturating_sub(cut.ts) < LOST_FRESH_MS;
                    if entry.lost.is_some() || turn_failed || ((at_work || ended) && fresh) {
                        let (tries, total, headless) = entry.lost.as_ref().map(|l| (l.tries, l.total, l.headless)).unwrap_or((0, 0, false));
                        entry.lost = Some(Lost { cut_ts: cut.ts, tries: if cut.progressed { 0 } else { tries }, total, since: Instant::now(), woken: false, headless, gave_up: false });
                    }
                }
                if let Some(error) = cut.error {
                    let held = entry.lost.as_ref().is_some_and(|l| !l.gave_up);
                    if held {
                        entry.session.last_text = WAITING_TEXT.to_string();
                    } else if !seen {
                        entry.session.last_text = error;
                    }
                }
            }
        }
        entry.sync();
        let changed = entry.session != before;
        let dirty = changed || entry.lost != before_lost;
        let snapshot = entry.session.clone();
        if dirty {
            self.persist();
        }
        changed.then_some(snapshot)
    }

    /// Drop ended sessions older than 7 days and keep the MAX_SESSIONS most
    /// recently active. True if anything was dropped (a dropped listener's
    /// hook sees its reply channel close).
    pub fn prune(&mut self) -> bool {
        let now = now_ms();
        let before = self.entries.len();
        self.entries.retain(|_, e| {
            !(e.session.state == "ended" && now.saturating_sub(e.session.last_ts) > ENDED_MAX_AGE_MS)
        });
        if self.entries.len() > MAX_SESSIONS {
            let mut by_age: Vec<(u64, String)> = self
                .entries
                .values()
                .map(|e| (e.session.last_ts, e.session.id.clone()))
                .collect();
            by_age.sort();
            let excess = self.entries.len() - MAX_SESSIONS;
            for (_, id) in by_age.into_iter().take(excess) {
                self.entries.remove(&id);
            }
        }
        self.entries.len() != before
    }

    /// v2.4: drops a session for good (its transcript was deleted); the
    /// phones learn on the next list.
    pub fn forget(&mut self, id: &str) -> bool {
        let had = self.entries.remove(id).is_some();
        if had {
            self.persist();
        }
        had
    }

    pub fn prune_and_persist(&mut self) {
        if self.prune() {
            self.persist();
        }
    }

    fn persist(&self) {
        let mut list: Vec<&Entry> = self.entries.values().collect();
        list.sort_by(|a, b| b.session.last_ts.cmp(&a.session.last_ts));
        let data = PersistRef {
            sessions: list
                .iter()
                .map(|e| RecordRef {
                    session: &e.session,
                    transcript_path: &e.transcript_path,
                    queue: &e.queue,
                    phone: &e.phone,
                    seen: e.seen,
                    lost: e.lost.as_ref(),
                })
                .collect(),
        };
        let result = serde_json::to_vec(&data)
            .map_err(std::io::Error::other)
            .and_then(|bytes| paths::write_atomic(&self.path, &bytes, 0o600));
        if let Err(e) = result {
            eprintln!(
                "mewo: warning: could not write {}: {e}",
                self.path.display()
            );
        }
    }
}

/// A plan session's title starts with which one it is: "Session 7 · …".
/// One that says so already (Mewo names the sessions it starts) stays as it is.
pub fn plan_title(title: &str, n: u32) -> String {
    if n == 0 {
        return title.to_string();
    }
    // Without a number an earlier match gave it.
    let bare = title
        .strip_prefix("Session ")
        .map(|r| r.trim_start_matches(|c: char| c.is_ascii_digit()))
        .filter(|r| r.len() + "Session ".len() < title.len())
        .and_then(|r| r.strip_prefix(" · "))
        .unwrap_or(title)
        .trim();
    if bare.is_empty() { format!("Session {n}") } else { format!("Session {n} · {bare}") }
}

#[cfg(test)]
mod plan_title_tests {
    use super::plan_title;

    #[test]
    fn says_which_session_once() {
        assert_eq!(plan_title("Contact type change, archive, merge", 7), "Session 7 · Contact type change, archive, merge");
        assert_eq!(plan_title("Session 7 · Changes Finance must allow", 7), "Session 7 · Changes Finance must allow");
        assert_eq!(plan_title("Session 7 · x", 17), "Session 17 · x");
        assert_eq!(plan_title("Session notes for the team", 3), "Session 3 · Session notes for the team");
        assert_eq!(plan_title("Contact Center directory S14", 0), "Contact Center directory S14");
        assert_eq!(plan_title("", 4), "Session 4");
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;
    use crate::presence::Held;

    fn registry(name: &str) -> (PathBuf, Sessions) {
        let path = std::env::temp_dir().join(format!("mewo-outcome-{}-{name}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let sessions = Sessions::load(path.clone());
        (path, sessions)
    }

    fn meta(id: &str) -> Meta {
        Meta { session_id: id.to_string(), cwd: "/w/shop".to_string(), ..Meta::default() }
    }

    fn cut(id: &str, ts: u64, error: Option<&str>) -> ScanResult {
        ScanResult {
            id: id.to_string(),
            key: (1, std::time::UNIX_EPOCH),
            title: None,
            agents_running: false,
            artifacts: Vec::new(),
            model: String::new(),
            first_prompt: String::new(),
            cut: Some(transcript::Cut { ts, error: error.map(str::to_string), offline: false, progressed: false }),
            unanswered: false,
            outbox: Vec::new(),
            last_step: None,
        }
    }

    fn running(ids: &[(&str, &str)]) -> Presence {
        Presence { sessions: ids.iter().map(|(id, st)| (id.to_string(), Held { status: st.to_string(), since: 0 })).collect(), unsure: false }
    }

    fn shown(s: &Sessions, id: &str) -> (String, String) {
        let x = s.get(id).expect("known");
        (x.state, x.outcome)
    }

    fn is(state: &str, outcome: &str) -> (String, String) {
        (state.to_string(), outcome.to_string())
    }

    #[test]
    fn an_error_shows_as_failed_until_the_next_prompt() {
        let (path, mut s) = registry("failed");
        s.hook_state(&meta("a"), "working", None);
        let x = s.apply_scan(cut("a", now_ms() + 5, Some("API Error: no connection")), false).expect("changed");
        assert_eq!((x.state.as_str(), x.outcome.as_str(), x.last_text.as_str()), ("idle", "failed", "API Error: no connection"));
        assert!(s.has_failed("a"));
        // Told once, not again while something keeps trying.
        assert!(s.tell_failure("a") && !s.tell_failure("a"));
        // A phone message to it is refused with the reason.
        assert_eq!(s.send("a", "continue", "c1", &[]).0.reason(), REASON_FAILED);
        s.hook_state(&meta("a"), "working", None);
        assert_eq!(shown(&s, "a"), is("working", ""));
        assert!(!s.tell_failure("a"));
        s.hook_state(&meta("a"), "idle", Some("Done."));
        assert_eq!(shown(&s, "a"), is("idle", ""));
        // An old error line does not undo a reply that finished after it.
        s.apply_scan(cut("a", now_ms() - 60_000, Some("API Error")), false);
        assert_eq!(shown(&s, "a"), is("idle", ""));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn ctrl_c_shows_as_stopped_and_a_closed_window_as_closed() {
        let (path, mut s) = registry("stopped");
        // Ctrl+C (or Esc) while Claude works: the session is still open.
        s.hook_state(&meta("a"), "working", None);
        s.apply_scan(cut("a", now_ms() + 5, None), false);
        assert_eq!(shown(&s, "a"), is("idle", "stopped"));
        // Ctrl+C twice at the prompt, and a closed window.
        let end = |id: &str, reason: &str| Meta { end_reason: reason.to_string(), ..meta(id) };
        for id in ["b", "c"] {
            s.hook_state(&meta(id), "working", None);
            s.hook_state(&meta(id), "idle", Some("Done."));
        }
        s.hook_state(&end("b", "prompt_input_exit"), "ended", None);
        s.hook_state(&end("c", "other"), "ended", None);
        assert_eq!(shown(&s, "b"), is("ended", "stopped"));
        assert_eq!(shown(&s, "c"), is("ended", ""));
        // v4.17: Mewo closed its window.
        s.hook_state(&end("t", "tidied"), "ended", None);
        assert_eq!(shown(&s, "t"), is("ended", "tidied"));
        // Opened again: nothing of it is left.
        s.listen(&meta("b"), true);
        assert_eq!(shown(&s, "b"), is("idle", ""));
        // `claude -p`: the error, and the end right behind it, before a read.
        s.hook_state(&meta("d"), "working", None);
        s.hook_state(&end("d", "other"), "ended", None);
        s.apply_scan(cut("d", now_ms() - 5, Some("API Error")), false);
        assert_eq!(shown(&s, "d"), is("ended", "failed"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_session_whose_process_is_gone_is_closed() {
        let (path, mut s) = registry("gone");
        for id in ["busy", "done", "never-seen"] {
            s.hook_state(&meta(id), "working", None);
        }
        s.hook_state(&meta("done"), "idle", Some("Done."));
        assert!(s.reconcile(&running(&[("busy", "busy"), ("done", "idle")])).is_empty());
        assert!(s.is_running("busy") && !s.is_running("never-seen"));
        // Kept over a restart of the daemon.
        let mut s = Sessions::load(path.clone());
        // Gone: its SessionEnd hook gets a moment first.
        assert!(s.reconcile(&running(&[])).is_empty());
        assert_eq!(shown(&s, "busy"), is("working", ""));
        // A record that cannot be read just now: no session is called gone.
        s.gone_for_a_while("busy");
        s.gone_for_a_while("done");
        assert!(s.reconcile(&Presence { unsure: true, ..Presence::default() }).is_empty());
        let mut changed = s.reconcile(&running(&[]));
        changed.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        assert_eq!(changed.iter().map(|(x, at_work)| (x.id.as_str(), *at_work)).collect::<Vec<_>>(), [("busy", true), ("done", false)]);
        assert_eq!(shown(&s, "busy"), is("ended", "gone"));
        assert_eq!(shown(&s, "done"), is("ended", ""));
        // Nothing is known of one no process was ever seen for.
        assert_eq!(shown(&s, "never-seen"), is("working", ""));
        assert!(s.reconcile(&running(&[])).is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_turn_that_ended_without_a_hook_is_not_at_work() {
        let (path, mut s) = registry("no-hook");
        for id in ["early", "lost", "just", "before"] {
            s.hook_state(&meta(id), "working", None);
            s.entries.get_mut(id).unwrap().session.last_ts -= 60_000;
        }
        // Ctrl+C before Claude's first word: the prompt is the last line.
        s.entries.get_mut("early").unwrap().unanswered = true;
        let idle = |ago: u64| Held { status: "idle".to_string(), since: now_ms() - ago };
        let p = Presence {
            sessions: [("early", idle(20_000)), ("lost", idle(20_000)), ("just", idle(2_000)), ("before", idle(90_000))].into_iter().map(|(id, h)| (id.to_string(), h)).collect(),
            unsure: false,
        };
        assert_eq!(s.reconcile(&p).len(), 2);
        assert_eq!(shown(&s, "early"), is("idle", "stopped"));
        assert_eq!(shown(&s, "lost"), is("idle", ""));
        // Its Stop hook may be on its way; idle since before the prompt.
        assert_eq!(shown(&s, "just"), is("working", ""));
        assert_eq!(shown(&s, "before"), is("working", ""));
        let _ = std::fs::remove_file(path);
    }

    /// v4.13: Claude ended its reply to wait for agents in the background.
    #[test]
    fn a_session_that_waits_for_its_agents_is_not_finished() {
        let (path, mut s) = registry("agents");
        let stop = |n: u32| Meta { agents: n, ..meta("a") };
        let of = |s: &Sessions| { let x = s.get("a").unwrap(); (x.state, x.agents) };
        let at = |state: &str, n: u32| (state.to_string(), n);
        s.hook_state(&meta("a"), "working", None);
        s.hook_state(&stop(2), "idle", Some("Waiting for both."));
        assert_eq!(of(&s), at("working", 2));
        assert_eq!(s.get("a").unwrap().last_text, "Waiting for both.");
        // It can be written to, whatever its effort.
        s.entries.get_mut("a").unwrap().session.effort = "max".to_string();
        assert!(!s.get("a").unwrap().read_only);
        // Claude Code calls its process idle meanwhile: that ends nothing.
        s.entries.get_mut("a").unwrap().session.last_ts -= 60_000;
        let idle = Presence { sessions: [("a".to_string(), Held { status: "idle".to_string(), since: now_ms() - 20_000 })].into_iter().collect(), unsure: false };
        assert!(s.reconcile(&idle).is_empty());
        // An agent's question, answered: it waits for the agents again.
        s.request_pending("a");
        assert_eq!(of(&s), at("waiting", 2));
        s.requests_done("a");
        assert_eq!(of(&s), at("working", 2));
        // Kept over a restart of the daemon.
        let mut s = Sessions::load(path.clone());
        assert_eq!(of(&s), at("working", 2));
        // One reports: a turn like any other; then the last one.
        s.hook_state(&meta("a"), "working", None);
        assert_eq!(of(&s), at("working", 0));
        s.hook_state(&stop(1), "idle", None);
        assert_eq!(of(&s), at("working", 1));
        s.hook_state(&meta("a"), "working", None);
        s.hook_state(&stop(0), "idle", Some("Done."));
        assert_eq!(of(&s), at("idle", 0));
        // Closed while it waits.
        s.hook_state(&stop(1), "idle", None);
        s.hook_state(&meta("a"), "ended", None);
        assert_eq!(of(&s), at("ended", 0));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn agents_that_went_silent_are_not_waited_for() {
        let (path, mut s) = registry("silent");
        let dir = path.with_extension("dir");
        let run = dir.join("a/subagents/workflows/wf_1");
        std::fs::create_dir_all(&run).unwrap();
        let file = std::fs::File::create(run.join("agent-1.jsonl")).unwrap();
        let transcript = dir.join("a.jsonl").to_string_lossy().into_owned();
        s.hook_state(&Meta { agents: 1, transcript_path: transcript.clone(), ..meta("a") }, "idle", Some("Waiting."));
        // Just begun to wait: not looked at.
        assert!(s.waiting_long().is_empty() && s.agents_gone("a").is_none());
        s.entries.get_mut("a").unwrap().session.last_ts -= AGENTS_QUIET_MS + 1000;
        assert_eq!(s.waiting_long(), [("a".to_string(), transcript.clone())]);
        // Deep in a workflow's folder one still writes.
        assert!(!agents_quiet(&transcript));
        let old = std::time::SystemTime::now() - std::time::Duration::from_millis(AGENTS_QUIET_MS + 60_000);
        file.set_modified(old).unwrap();
        assert!(agents_quiet(&transcript));
        let x = s.agents_gone("a").expect("finished");
        assert_eq!((x.state.as_str(), x.agents), ("idle", 0));
        assert!(s.agents_gone("a").is_none());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_running_session_held_as_closed_is_open_again() {
        let (path, mut s) = registry("reopen");
        for id in ["a", "b"] {
            s.hook_state(&meta(id), "working", None);
        }
        assert_eq!(s.close_unfinished(), 2);
        assert_eq!(shown(&s, "a"), is("ended", "restart"));
        // Just closed: its process may still be on its way out.
        assert!(s.reconcile(&running(&[("a", "idle"), ("b", "busy")])).is_empty());
        for id in ["a", "b"] {
            s.entries.get_mut(id).unwrap().session.last_ts -= REOPEN_AFTER_MS + 1;
        }
        assert_eq!(s.reconcile(&running(&[("a", "idle"), ("b", "busy")])).len(), 2);
        assert_eq!(shown(&s, "a"), is("idle", ""));
        assert_eq!(shown(&s, "b"), is("working", ""));
        let _ = std::fs::remove_file(path);
    }

    fn dropped(id: &str, ts: u64, progressed: bool) -> ScanResult {
        ScanResult { cut: Some(transcript::Cut { ts, error: Some("API Error: Connection refused".to_string()), offline: true, progressed }), ..cut(id, ts, None) }
    }

    /// The time the next try waits for is over.
    fn later(s: &mut Sessions, id: &str) {
        let l = s.entries.get_mut(id).unwrap().lost.as_mut().expect("lost");
        l.since = l.since.checked_sub(Duration::from_secs(200)).expect("the computer runs longer than that");
    }

    fn own(id: &str) -> Meta {
        Meta { carry_on: true, ..meta(id) }
    }

    fn waiting(start: Option<(ListenStart, Option<Session>)>) -> oneshot::Receiver<ListenReply> {
        match start.expect("registered").0 {
            ListenStart::Wait(_, rx) => rx,
            ListenStart::Now(text) => panic!("handed over {text}"),
        }
    }

    #[test]
    fn a_dropped_session_is_woken_and_given_up_after_three_tries() {
        let (path, mut s) = registry("dropped");
        s.hook_state(&meta("a"), "working", None);
        for n in 1..=reconnect::MAX_TRIES {
            let mut rx = waiting(s.listen_failed(&meta("a")));
            s.apply_scan(dropped("a", now_ms() + n as u64, false), true);
            let x = s.get("a").unwrap();
            assert_eq!((x.outcome.as_str(), x.retrying, x.last_text.as_str()), ("failed", true, WAITING_TEXT));
            // Not at once, and nobody is told.
            let work = s.lost_work(true);
            assert!(work.ready.is_empty() && work.tell.is_empty());
            later(&mut s, "a");
            assert_eq!(s.lost_work(true).ready, ["a"]);
            assert!(s.carry_on("a"));
            assert!(matches!(rx.try_recv(), Ok(ListenReply::CarryOn)));
            // Once per error, and at work only when Claude Code says so.
            assert!(!s.carry_on("a") && s.lost_work(true).ready.is_empty());
            assert_eq!(shown(&s, "a"), is("idle", "failed"));
            s.hook_state(&own("a"), "working", None);
            assert_eq!(shown(&s, "a"), is("working", ""));
        }
        let mut rx = waiting(s.listen_failed(&meta("a")));
        s.apply_scan(dropped("a", now_ms() + 50, false), true);
        let work = s.lost_work(true);
        assert!(work.ready.is_empty() && work.tell.len() == 1 && work.tell[0].1.contains("3 times"));
        assert!(!s.get("a").unwrap().retrying);
        assert!(s.lost_work(true).tell.is_empty(), "told once");
        // The same transcript read again does not start it over.
        s.apply_scan(dropped("a", now_ms() + 50, false), true);
        // A phone can still wake it.
        assert!(matches!(s.send("a", "continue", "c1", &[]).0, SendOutcome::Delivered));
        assert!(matches!(rx.try_recv(), Ok(ListenReply::Text(t)) if t == "continue"));
        assert_eq!(shown(&s, "a"), is("working", ""));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_count_starts_over_when_the_turn_got_somewhere_or_the_user_wrote() {
        let (path, mut s) = registry("count");
        let tries = |s: &Sessions| s.entries["a"].lost.as_ref().map(|l| l.tries);
        let mut at = now_ms();
        let mut round = |s: &mut Sessions, progressed: bool, next: &Meta| {
            at += 1000;
            let _rx = waiting(s.listen_failed(&meta("a")));
            s.apply_scan(dropped("a", at, progressed), true);
            let before = tries(s);
            assert!(s.carry_on("a"));
            s.hook_state(next, "working", None);
            before
        };
        assert_eq!(round(&mut s, false, &own("a")), Some(0));
        assert_eq!(round(&mut s, false, &own("a")), Some(1));
        assert_eq!(round(&mut s, true, &own("a")), Some(0));
        assert_eq!(round(&mut s, false, &meta("a")), Some(1));
        assert_eq!(round(&mut s, false, &own("a")), Some(0));
        s.hook_state(&meta("a"), "idle", Some("Done."));
        assert_eq!(tries(&s), None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn only_a_dropped_connection_is_carried_on_and_only_when_ticked() {
        let (path, mut s) = registry("ticked");
        for id in ["off", "limit", "stopped", "unticked", "deaf"] {
            s.hook_state(&meta(id), "working", None);
            if id != "deaf" {
                std::mem::forget(waiting(s.listen_failed(&meta(id))));
            }
        }
        s.apply_scan(dropped("off", now_ms() + 5, false), false);
        s.apply_scan(cut("limit", now_ms() + 5, Some("API Error: Rate limit reached")), true);
        s.apply_scan(cut("stopped", now_ms() + 5, None), true);
        for id in ["off", "limit", "stopped"] {
            assert!(s.entries[id].lost.is_none() && !s.get(id).unwrap().retrying && !s.carry_on(id), "{id}");
        }
        assert_eq!(s.get("off").unwrap().last_text, "API Error: Connection refused");
        s.apply_scan(dropped("unticked", now_ms() + 5, false), true);
        s.apply_scan(dropped("deaf", now_ms() + 5, false), true);
        // Nothing listens for a minute: said, not tried.
        assert!(s.lost_work(true).tell.is_empty());
        later(&mut s, "deaf");
        let work = s.lost_work(true);
        assert_eq!(work.tell.iter().map(|t| t.0.id.as_str()).collect::<Vec<_>>(), ["deaf"]);
        // Unticked while it waits.
        let work = s.lost_work(false);
        assert_eq!(work.tell.iter().map(|t| t.0.id.as_str()).collect::<Vec<_>>(), ["unticked"]);
        assert!(!s.carry_on("unticked"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn try_again_wakes_a_failed_session_once_also_unticked() {
        let (path, mut s) = registry("again");
        let refused = |r: (SendOutcome, Option<Session>)| matches!(r.0, SendOutcome::Rejected(_)) && r.1.is_none();
        for id in ["a", "limit", "deaf", "stopped"] {
            s.hook_state(&meta(id), "working", None);
        }
        assert!(refused(s.retry("a", "r0")) && refused(s.retry("nobody", "r0")), "at work, or unknown");
        // The internet dropped with the box unticked, and an error of another kind.
        let mut a = waiting(s.listen_failed(&meta("a")));
        s.apply_scan(dropped("a", now_ms() + 5, false), false);
        let mut limit = waiting(s.listen_failed(&meta("limit")));
        s.apply_scan(cut("limit", now_ms() + 5, Some("API Error: Rate limit reached")), false);
        for (id, rx) in [("a", &mut a), ("limit", &mut limit)] {
            let x = s.get(id).unwrap();
            assert!(x.listening && !x.retrying && x.outcome == "failed", "{id}");
            assert!(s.lost_work(false).ready.is_empty(), "nothing by itself");
            assert!(matches!(s.retry(id, "r1").0, SendOutcome::Delivered), "{id}");
            assert!(matches!(rx.try_recv(), Ok(ListenReply::Text(t)) if t == RETRY_TEXT));
            assert_eq!(shown(&s, id), is("working", ""));
            // A second click is not queued behind the turn.
            assert!(refused(s.retry(id, "r2")) && s.get(id).unwrap().queued == 0, "{id}");
        }
        // Nothing listens (opened before the hook was there): refused, still failed.
        s.apply_scan(dropped("deaf", now_ms() + 5, false), false);
        assert!(matches!(s.retry("deaf", "r1").0, SendOutcome::Rejected(REASON_FAILED)));
        assert_eq!(shown(&s, "deaf"), is("idle", "failed"));
        // You stopped it: not an error.
        s.apply_scan(cut("stopped", now_ms() + 5, None), false);
        assert!(refused(s.retry("stopped", "r1")));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_session_that_goes_on_by_itself_is_at_work() {
        let (path, mut s) = registry("itself");
        s.hook_state(&meta("a"), "working", None);
        s.apply_scan(dropped("a", now_ms() + 5, false), true);
        let x = s.apply_scan(ScanResult { cut: None, ..cut("a", 0, None) }, true).expect("changed");
        assert_eq!((x.state.as_str(), x.outcome.as_str(), x.retrying), ("working", "", false));
        // The late UserPromptSubmit hook does not hide the error of its own turn.
        std::mem::forget(waiting(s.listen_failed(&meta("a"))));
        s.apply_scan(dropped("a", now_ms() - 5000, false), true);
        assert_eq!(shown(&s, "a"), is("idle", "failed"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_headless_run_waits_without_a_listener() {
        let (path, mut s) = registry("headless");
        s.hook_state(&meta("a"), "working", None);
        s.hook_state(&Meta { end_reason: "other".to_string(), ..meta("a") }, "ended", None);
        s.apply_scan(dropped("a", now_ms(), false), true);
        let (x, tell) = s.headless_lost(&meta("a"), "waiting");
        let x = x.unwrap_or_else(|| s.get("a").unwrap());
        assert!(x.retrying && x.state == "ended" && tell.is_none());
        let work = s.lost_work(true);
        assert!(work.ready.is_empty() && work.tell.is_empty(), "its own process sees to it");
        // Unticked: the run says so itself, once.
        assert!(s.lost_work(false).tell.is_empty());
        assert_eq!(s.headless_lost(&meta("a"), "off").1.as_deref(), Some(ENDED_TEXT));
        assert!(s.lost_work(false).tell.is_empty());
        // Killed while it waited: not shown as waiting for ever.
        s.headless_lost(&meta("a"), "waiting");
        later(&mut s, "a");
        let work = s.lost_work(true);
        assert!(work.tell.len() == 1 && !work.tell[0].0.retrying);
        let (x, tell) = s.headless_lost(&meta("a"), "gave_up");
        assert!(!x.unwrap().retrying && tell.unwrap().contains("kept failing"));
        s.headless_lost(&meta("a"), "waiting");
        assert!(s.headless_lost(&meta("a"), "stopped").1.is_none());
        assert_eq!(shown(&s, "a"), is("ended", "stopped"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_restart_keeps_the_count_and_takes_up_no_old_error() {
        let (path, mut s) = registry("restart");
        s.hook_state(&meta("a"), "working", None);
        std::mem::forget(waiting(s.listen_failed(&meta("a"))));
        let at = now_ms() + 5;
        s.apply_scan(dropped("a", at, false), true);
        assert!(s.carry_on("a"));
        // One that failed with the option off.
        s.hook_state(&meta("old"), "working", None);
        s.apply_scan(dropped("old", at, false), false);
        let mut s = Sessions::load(path.clone());
        assert!(s.entries["a"].lost.as_ref().is_some_and(|l| l.tries == 1 && l.total == 1 && !l.gave_up));
        assert!(s.get("a").unwrap().retrying);
        s.apply_scan(dropped("old", at, false), true);
        assert!(!s.get("old").unwrap().retrying && s.entries["old"].lost.is_none());
        // Given up stays given up.
        assert_eq!(s.lost_work(false).tell.len(), 1);
        let mut s = Sessions::load(path.clone());
        s.apply_scan(dropped("a", at, false), true);
        assert!(!s.get("a").unwrap().retrying && s.lost_work(true).tell.is_empty());
        // Its hook asks again after the restart: a session that waits is woken.
        std::mem::forget(waiting(s.listen_failed(&meta("old"))));
        s.apply_scan(dropped("old", at, false), true);
        assert!(s.get("old").unwrap().retrying);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_run_that_is_cut_again_and_again_ends() {
        let (path, mut s) = registry("total");
        s.hook_state(&meta("a"), "working", None);
        for n in 0..reconnect::MAX_TOTAL {
            std::mem::forget(waiting(s.listen_failed(&meta("a"))));
            s.apply_scan(dropped("a", now_ms() + n as u64, true), true);
            assert!(s.lost_work(true).tell.is_empty());
            assert!(s.carry_on("a"));
            // The last try may still start: not told yet.
            assert!(s.lost_work(true).tell.is_empty());
            s.hook_state(&own("a"), "working", None);
        }
        std::mem::forget(waiting(s.listen_failed(&meta("a"))));
        s.apply_scan(dropped("a", now_ms() + 100, true), true);
        assert!(s.lost_work(true).tell[0].1.contains("10 times"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_late_read_of_an_older_transcript_changes_nothing() {
        let (path, mut s) = registry("late");
        s.hook_state(&meta("a"), "working", None);
        let read = |size: u64, r: ScanResult| ScanResult { key: (size, std::time::UNIX_EPOCH + Duration::from_secs(size)), ..r };
        std::mem::forget(waiting(s.listen_failed(&meta("a"))));
        let at = now_ms() + 5;
        s.apply_scan(read(20, dropped("a", at, false)), true);
        assert!(s.apply_scan(read(10, ScanResult { cut: None, ..cut("a", 0, None) }), true).is_none());
        assert!(s.get("a").unwrap().retrying);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_session_that_ends_while_it_waits_is_told_once_unless_you_ended_it() {
        let (path, mut s) = registry("ends");
        let end = |id: &str, reason: &str| Meta { end_reason: reason.to_string(), ..meta(id) };
        // Your own `claude -p`, and a window you left.
        for (id, reason) in [("run", "other"), ("left", "prompt_input_exit")] {
            s.hook_state(&meta(id), "working", None);
            s.apply_scan(dropped(id, now_ms() + 5, false), true);
            s.hook_state(&end(id, reason), "ended", None);
        }
        let x = s.get("left").unwrap();
        assert_eq!((x.retrying, x.last_text.as_str()), (false, DROPPED_TEXT));
        assert!(s.lost_work(true).tell.is_empty(), "`mewo headless` may still take it over");
        later(&mut s, "run");
        let work = s.lost_work(true);
        assert_eq!(work.tell.iter().map(|t| (t.0.id.as_str(), t.1.as_str())).collect::<Vec<_>>(), [("run", ENDED_TEXT)]);
        assert!(s.lost_work(true).tell.is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unticked_while_the_chat_is_read_is_still_told() {
        let (path, mut s) = registry("chat-read");
        s.hook_state(&meta("a"), "working", None);
        let at = now_ms() + 5;
        s.apply_scan(dropped("a", at, false), true);
        s.apply_scan(dropped("a", at, false), false);
        assert_eq!(s.lost_work(false).tell.len(), 1);
        assert!(!s.get("a").unwrap().retrying);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_session_you_leave_right_after_the_error_is_not_taken_up() {
        let (path, mut s) = registry("leave");
        for (id, reason) in [("exit", "prompt_input_exit"), ("clear", "clear")] {
            s.hook_state(&meta(id), "working", None);
            let at = now_ms();
            std::mem::forget(waiting(s.listen_failed(&meta(id))));
            std::thread::sleep(Duration::from_millis(3));
            // Before the scan that finds the error.
            s.hook_state(&Meta { end_reason: reason.to_string(), ..meta(id) }, "ended", None);
            s.apply_scan(dropped(id, at, false), true);
            assert!(!s.get(id).unwrap().retrying && s.entries[id].lost.is_none(), "{id}");
        }
        assert_eq!(shown(&s, "exit"), is("ended", "stopped"));
        assert!(s.lost_work(true).tell.is_empty());
        // Opened again, it is like any other.
        s.hook_state(&meta("exit"), "working", None);
        s.apply_scan(dropped("exit", now_ms() + 5, false), true);
        assert!(s.get("exit").unwrap().retrying);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_session_whose_process_dies_while_it_waits_is_told_about() {
        let (path, mut s) = registry("dies");
        s.hook_state(&meta("a"), "working", None);
        s.apply_scan(dropped("a", now_ms() + 5, false), true);
        let e = s.entries.get_mut("a").unwrap();
        e.seen = true;
        e.missing_since = Instant::now().checked_sub(GONE_AFTER * 2);
        s.reconcile(&Presence::default());
        assert_eq!(shown(&s, "a"), is("ended", "failed"));
        assert!(s.lost_work(true).tell.is_empty());
        later(&mut s, "a");
        assert_eq!(s.lost_work(true).tell[0].1, ENDED_TEXT);
        let _ = std::fs::remove_file(path);
    }
}
