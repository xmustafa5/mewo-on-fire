//! `mewo daemon`: shared state + startup/shutdown orchestration.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot, watch};
use tokio::time::MissedTickBehavior;

use crate::config::{self, now_ms, random_hex, Config, Device};
use crate::requests::{self, AskReply, Request, Requests};
use crate::sessions::{self, ListenStart, Meta, ScanResult, SendOutcome, Session, Sessions};
use crate::store::{Event, Store};
use crate::transcript::{self, ChatItem};
use crate::outbox;
use crate::peers;
use crate::plane;
use crate::policy;
use crate::presence;
use crate::flow;
use crate::runner;
use crate::{control, mdns, net, paths, prs, relay, reports, server, uploads};

pub const PAIR_TTL: Duration = Duration::from_secs(300);
const BROADCAST_CAPACITY: usize = 256;
const EXPIRE_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// While phones are connected, re-check changed transcripts this often
/// (title, agents running → read_only).
const SESSION_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
/// v4.4: a turn that failed longer ago is shown, not told: the phones hear
/// of what just happened, not of what a daemon that was down finds.
const FAILURE_FRESH_MS: u64 = 10 * 60 * 1000;
/// v4.2: a console window counts as on screen for this long after it last
/// said so (the Mac app says it every 2 s while its window shows).
const CONSOLE_WINDOW_MS: u64 = 20_000;
/// v4.3: how long after a reply finished (or its session ended) the
/// transcript is read for the messages to send: Claude Code may still be
/// writing the last lines when the hook runs (short in tests, which wait).
const RESCAN_DELAY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// v4.3: the most the list of messages to send weighs as JSON in one reply,
/// so that its frame stays under the relay's message limit (as
/// ARTIFACT_CHUNK in server.rs).
const OUTBOX_REPLY_BYTES: usize = 400_000;

/// Everything pushed live to subscribed phones.
#[derive(Debug, Clone)]
pub enum Push {
    Event(Event),
    Request(Request),
    Resolved {
        request_id: String,
        by: &'static str,
    },
    Session(Session),
    /// v4.3: a message to send that is new, changed, or removed (`removed`).
    Outbox(outbox::Item),
    /// v4.10: the addresses of this PC changed: a phone connects again to
    /// learn them (`hosts` of `hello`).
    Hosts,
}

/// What a new subscriber starts from (see subscribe_since).
pub struct Subscription {
    pub rx: broadcast::Receiver<Push>,
    pub last_id: u64,
    pub backlog: Vec<Event>,
    pub pending: Vec<Request>,
}

pub struct AppState {
    pub config: Config,
    pub fp: String,
    devices: Mutex<Vec<Device>>,
    store: Mutex<Store>,
    requests: Mutex<Requests>,
    sessions: Mutex<Sessions>,
    /// v4.3: the messages the sessions asked the user to send (outbox.rs).
    outbox: Mutex<outbox::Outbox>,
    /// v4.3: the sessions whose transcript is read again in a moment
    /// (`scan_soon`); true once another reply finished while it was read.
    rescans: Mutex<HashMap<String, bool>>,
    tx: broadcast::Sender<Push>,
    pair_codes: Mutex<HashMap<String, Instant>>,
    pub connected: AtomicUsize,
    /// v4.2: when a console window last said it is on screen (ms on the
    /// steady clock, 0 = never). A prompt is kept for it as for a connected
    /// phone.
    pub console_seen: AtomicU64,
    /// Connected to the relay right now (see relay.rs).
    pub relay_up: AtomicBool,
    /// v4.10: the relay in use, changed while the daemon runs (`set_relay`).
    pub relay: watch::Sender<relay::Target>,
    /// v4.10: why the relay is not connected; empty when it is, or is off.
    pub relay_error: Mutex<String>,
    /// Pull requests by repository (prs.rs, v1.6).
    pub prs: prs::PrCache,
    /// The other PCs this one is paired with (peers.rs, v2.0).
    pub peers: peers::Peers,
    /// v4.0: first messages of sessions a phone started in VS Code, waiting
    /// for the new session's SessionStart.
    pub starts: Starts,
}

/// v4.0: a session a phone asked for in VS Code, until its tab starts.
pub struct PendingStart {
    pub cwd: String,
    pub text: String,
    pub client_id: String,
    pub at: Instant,
    /// Told the new session's id when it takes the message.
    pub done: Option<oneshot::Sender<String>>,
}

/// v4.0: the waiting first messages; shared with the task that answers the phone.
pub type Starts = Arc<Mutex<Vec<PendingStart>>>;

/// How long a first message waits for its session to start.
pub const START_WAIT: Duration = Duration::from_secs(150);

/// v4.0: what a new session in VS Code needs: a first message, the folder,
/// and Claude Code's trust in it (else a dialog waits on the PC). The
/// folder to use ('' → the home folder).
pub fn vscode_start_check(cwd: &str, prompt: &str) -> Result<String, String> {
    let mut cwd = cwd.trim().trim_end_matches('/').to_string();
    if cwd.is_empty() {
        cwd = paths::home().to_string_lossy().into_owned();
    }
    let name = crate::hook::project_name(&cwd);
    if prompt.trim().is_empty() {
        Err("Write the first message".to_string())
    } else if !Path::new(&cwd).is_dir() {
        Err(format!("{cwd} is not a folder on this PC"))
    } else if !crate::history::trusted(&cwd) {
        Err(format!("Claude Code does not trust {name} yet. Open it once in VS Code on the PC and choose Trust folder; then start sessions here."))
    } else {
        Ok(cwd)
    }
}

/// v4.0: opens VS Code on `cwd` with a new Claude Code tab and waits until
/// that session takes the first message left with `add_start` (its id), or
/// says why not. The message is dropped when it was not taken.
pub async fn vscode_start(starts: Starts, cwd: String, client_id: String, done: oneshot::Receiver<String>) -> Result<String, String> {
    let name = crate::hook::project_name(&cwd);
    let folder = cwd.clone();
    let opened = tokio::task::spawn_blocking(move || crate::vscode::open(&folder, None))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    let result = match opened {
        Err(e) => Err(e),
        Ok(()) => match tokio::time::timeout(START_WAIT, done).await {
            Ok(Ok(session_id)) => Ok(session_id),
            _ => Err(format!("VS Code opened {name}, but no Claude Code session started there. Look at the PC.")),
        },
    };
    match &result {
        Ok(id) => eprintln!("mewo: new session {} in VS Code in {cwd}", id.chars().take(8).collect::<String>()),
        Err(e) => {
            eprintln!("mewo: no new session in VS Code in {cwd}: {e}");
            lock(&starts).retain(|p| p.client_id != client_id);
        }
    }
    result
}

/// v4.0: opens session `id` in VS Code, in the folder it started in.
pub async fn vscode_open(id: String, fallback_cwd: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        // v4.9: also one the daemon does not keep any more.
        if crate::desktop::map().contains_key(&id) {
            return Err("This session runs in Claude Desktop: open it there.".to_string());
        }
        let cwd = crate::history::find(&id).map(|p| p.cwd).filter(|c| !c.is_empty()).unwrap_or(fallback_cwd);
        if cwd.is_empty() {
            return Err("The folder of this session is not known".to_string());
        }
        crate::vscode::open(&cwd, Some(&id))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
}

fn same_folder(a: &str, b: &str) -> bool {
    !a.is_empty() && a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// The Claude account's display name on this PC (from Claude Code's own
/// config), for the fleet view; empty when unknown.
pub fn account_name() -> String {
    let path = paths::home().join(".claude.json");
    let Ok(text) = std::fs::read_to_string(path) else { return String::new() };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return String::new() };
    let acc = v.get("oauthAccount").cloned().unwrap_or(Value::Null);
    acc.get("displayName")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// v4.0: the chat of a session the daemon does not keep, from Claude Code's
/// history (a phone opened it from a project), as an ended session.
async fn past_chat(session_id: &str, limit: usize) -> Option<(Session, Vec<ChatItem>)> {
    let id = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        let past = crate::history::find(&id)?;
        let tr = transcript::read(&past.path.to_string_lossy(), limit);
        let title = [tr.title.clone().unwrap_or_default(), past.title.clone(), past.first_prompt.clone()]
            .into_iter()
            .find(|t| !t.trim().is_empty())
            .unwrap_or_else(|| crate::hook::project_name(&past.cwd));
        let session = Session {
            short: id.chars().take(8).collect(),
            id,
            project: crate::hook::project_name(&past.cwd),
            cwd: past.cwd,
            title,
            state: "ended".to_string(),
            last_ts: past.last_ts,
            ..Session::default()
        };
        Some((session, tr.items))
    })
    .await
    .ok()
    .flatten()
}

/// v4.4: an event about `s` that no hook sent.
fn session_event(s: &Session, kind: &str, detail: &str, message: &str) -> Event {
    Event {
        kind: kind.to_string(),
        project: s.project.clone(),
        cwd: s.cwd.clone(),
        session: s.short.clone(),
        session_id: s.id.clone(),
        message: message.to_string(),
        detail: detail.to_string(),
        ..Event::default()
    }
}

/// Constant-time byte comparison (for tokens).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl AppState {
    /// Store the event (assigning id/ts) and broadcast it to live clients,
    /// then update the session (`meta`: the hook's private fields).
    /// Broadcast happens under the store lock so subscribe_since() snapshots
    /// are consistent with the live stream.
    /// Returns None when the event was dropped: a reply that only waits for
    /// its agents (v4.13), or a duplicate: a permission /
    /// elicitation notification for a session that has a pending request.
    /// v4.2: the requests keep that one, for give_back_request.
    pub fn emit(&self, mut ev: Event, meta: &Meta) -> Option<Event> {
        // v4.17: Mewo closed its window, not the user, and it says so.
        if ev.kind == "session_end" && crate::tidy::closed_by_mewo(&meta.session_id) {
            ev.detail = "tidied".to_string();
            ev.message = "Mewo closed its window: it is merged and nothing waits for you.".to_string();
        }
        // v4.4: "waiting for your input", a minute after a turn that failed:
        // the phones know, and the session goes on showing that it failed.
        // v4.13: nor while it waits for its agents: it needs nothing.
        let told = ev.kind == "needs_input" && ev.detail == "idle_prompt" && {
            let sessions = lock(&self.sessions);
            sessions.has_failed(&meta.session_id) || sessions.get(&meta.session_id).is_some_and(|s| s.agents > 0)
        };
        // v4.13: a reply that ended to wait for agents: not finished, and
        // nobody is told so. Claude goes on when they report.
        let waits = ev.kind == "stop" && meta.agents > 0;
        let duplicate = told
            || (ev.kind == "needs_input"
                && matches!(ev.detail.as_str(), "permission_prompt" | "elicitation_dialog")
                && lock(&self.requests).keep_dropped(&ev.session, &ev));
        let session_state = match ev.kind.as_str() {
            "stop" => "idle",
            "needs_input" if told => "",
            "needs_input" => "waiting",
            "session_end" => "ended",
            _ => "",
        };
        let last_text = if ev.kind == "stop" {
            Some(ev.message.clone())
        } else {
            None
        };
        let end_reason = ev.detail.clone();
        let stored = if duplicate || waits {
            None
        } else {
            let mut store = lock(&self.store);
            let stored = store.append(ev);
            let _ = self.tx.send(Push::Event(stored.clone()));
            Some(stored)
        };
        if session_state == "ended" {
            // SessionEnd's reason tells a session you left from a closed one.
            self.set_session_state(&Meta { end_reason, ..meta.clone() }, session_state, None);
        } else {
            self.set_session_state(meta, session_state, last_text.as_deref());
        }
        stored
    }

    pub fn last_id(&self) -> u64 {
        lock(&self.store).last_id()
    }

    /// v1.7: one line of a session's self-check.
    pub fn set_check(&self, session_id: &str, index: usize, checked: bool) -> Option<Session> {
        let update = lock(&self.sessions).set_check(session_id, index, checked);
        if let Some(s) = &update {
            let _ = self.tx.send(Push::Session(s.clone()));
        }
        update
    }

    /// v1.8: one feature with its live state, from what is cached (no
    /// GitHub call), for the flow's synchronous commands.
    pub fn feature(&self, ws: &Path, key: &str) -> Option<policy::Feature> {
        let mut f = policy::features(ws).into_iter().find(|f| f.key == key)?;
        let sessions = self.session_list();
        let mut prs: Vec<Value> = Vec::new();
        for repo in &f.fetched_repos {
            let dir = ws.join(repo).to_string_lossy().into_owned();
            prs.extend(self.prs.cached_base(&dir, &f.branch));
        }
        policy::enrich(&mut f, &sessions, &prs);
        Some(f)
    }

    /// The feature as the phones and the console see it: the records plus
    /// the flow (autopilot, next action, estimates, log) and the PRD gate.
    fn feature_json(&self, ws: &Path, f: &policy::Feature, sessions: &[Session]) -> Value {
        let st = flow::get(ws, &f.key);
        let action = flow::next_action(ws, f, &st, sessions);
        let mut v = serde_json::to_value(f).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            // v3.8 (policy V1.5): the App Brief's signature (step 0, the
            // product lead, Checklist M) and the app owner's signature of
            // PRD V1.0 with spec V1.0 (step 5, Checklist N; at the
            // alignment review for a part with no page), as gates of their
            // own. The Register holds no signatures (V1.3).
            if !f.light {
                let pageless = f.spec_none == "no page";
                let owner = if f.app_owner.is_empty() { "signed".to_string() } else { f.app_owner.clone() };
                let prd_done = f.prd_signed && (f.spec_signed || !f.spec_none.is_empty());
                let brief_gate = json!({
                    "id": "brief", "checklist": "M", "title": "App Brief signed", "step": 0, "code": "0",
                    "file": f.brief, "items": [], "roles": policy::signers("brief"),
                    "signatures": if f.brief_signed { json!([{"role": "Product lead", "name": "signed"}]) } else { json!([]) },
                    "date": "", "signed": f.brief_signed, "present": !f.brief.is_empty(),
                });
                let prd_gate = json!({
                    "id": "prd", "checklist": if pageless { "A" } else { "N" },
                    "title": if pageless || f.spec.is_empty() { "PRD V1.0 signed" } else { "PRD and spec V1.0 signed" },
                    "step": if pageless { 3 } else { 5 }, "code": if pageless { "3" } else { "5" },
                    "file": f.prd, "spec": f.spec, "spec_none": f.spec_none, "items": [], "roles": policy::signers("prd"),
                    "signatures": if prd_done { json!([{"role": "App owner", "name": owner}]) } else { json!([]) },
                    "date": "", "signed": prd_done, "present": !f.prd.is_empty(),
                });
                if let Some(gates) = o.get_mut("gates").and_then(Value::as_array_mut) {
                    gates.insert(0, prd_gate);
                    // A PRD signed before V1.5 had no Brief: no gate for it then.
                    if !f.brief.is_empty() || !f.prd_signed {
                        gates.insert(0, brief_gate);
                    }
                }
            }
            let pc = plane::load();
            if pc.configured() {
                o.insert("plane".to_string(), plane::feature_items(&pc, ws, &f.key));
            }
            o.insert(
                "flow".to_string(),
                json!({
                    "autopilot": st.autopilot,
                    "estimates": st.estimates,
                    "estimates_done": st.estimates_done,
                    "build": {"on": st.build_auto, "parallel": if st.build_parallel == 0 { 2 } else { st.build_parallel }, "review": !st.build_no_review, "resume_at": st.build_resume_at, "within_hours": crate::clock::within_now(), "merge_on_pass": st.build_merge_on_pass, "attended": st.build_attended, "model": st.build_model, "hold": st.build_hold, "close_done": if crate::tidy::supported() { json!(st.build_close_done) } else { Value::Null }},
                    "log": st.log,
                    "released_at": st.released_at,
                    "closed_at": st.closed_at,
                    "history": st.history.iter().rev().take(30).collect::<Vec<_>>(),
                    "action": action,
                }),
            );
        }
        v
    }

    /// v2.1: every local feature with its live state, for the Plane sync.
    pub fn local_features(&self) -> Vec<(std::path::PathBuf, policy::Feature)> {
        let mut out = Vec::new();
        for ws in policy::workspaces() {
            for f in policy::features(&ws) {
                if let Some(e) = self.feature(&ws, &f.key) {
                    out.push((ws.clone(), e));
                }
            }
        }
        out
    }

    /// v2.0: the peer a plan session should run on, when its owner's PC
    /// (from `context/roles.md`) is a connected peer that has the feature
    /// with its branch ready. None means this PC.
    pub fn pc_for_session(&self, ws: &Path, f: &policy::Feature, n: u32) -> Option<String> {
        let owner = f.plan.as_ref()?.sessions.iter().find(|s| s.n == n)?.owner.trim().to_string();
        if owner.is_empty() {
            return None;
        }
        let pc_name = flow::roles(ws)
            .into_iter()
            .find(|r| r.name.eq_ignore_ascii_case(&owner) || owner.to_ascii_lowercase().starts_with(&r.name.to_ascii_lowercase()) && !r.name.is_empty())
            .map(|r| r.pc)
            .filter(|p| !p.is_empty())?;
        if pc_name.eq_ignore_ascii_case(&self.config.name) {
            return None;
        }
        let peer = self.peers.summary().into_iter().find(|p| p.get("name").and_then(Value::as_str).map(|n| n.eq_ignore_ascii_case(&pc_name)).unwrap_or(false))?;
        if !peer.get("connected").and_then(Value::as_bool).unwrap_or(false) {
            return None;
        }
        let has = peer
            .get("features")
            .and_then(Value::as_array)
            .map(|l| l.iter().any(|x| x.get("key").and_then(Value::as_str) == Some(f.key.as_str()) && x.get("branches").and_then(Value::as_array).map(|b| !b.is_empty()).unwrap_or(false)))
            .unwrap_or(false);
        if !has {
            return None;
        }
        peer.get("pc_id").and_then(Value::as_str).map(str::to_string)
    }

    /// v1.8: asks a role (its phone, or every phone) to sign a gate.
    pub fn ask_signature(&self, ws: &Path, f: &policy::Feature, gate: &str, role: &str, by: &str) -> Value {
        let title = match gate {
            "prd" if f.spec.is_empty() => "PRD V1.0 signature".to_string(),
            "prd" => "PRD and spec V1.0 signature".to_string(),
            "brief" => "App Brief signature".to_string(),
            _ => f.gates.iter().find(|g| g.id == gate).map(|g| g.title.clone()).unwrap_or_else(|| gate.to_string()),
        };
        // The app owner is a person of the app (policy V1.5 section 2): the
        // PRD names them, so the roles file's "App owner", else whoever in
        // it has that name.
        let who = flow::role_named(ws, role).filter(|r| !r.phone.is_empty() || !r.name.is_empty()).or_else(|| {
            if role.eq_ignore_ascii_case("App owner") && !f.app_owner.is_empty() {
                flow::roles(ws).into_iter().find(|r| !r.name.is_empty() && (r.name.eq_ignore_ascii_case(&f.app_owner) || f.app_owner.to_ascii_lowercase().starts_with(&r.name.to_ascii_lowercase())))
            } else {
                None
            }
        });
        let mut to = who.as_ref().map(|r| r.phone.clone()).unwrap_or_default();
        let mut name = who.as_ref().map(|r| r.name.clone()).filter(|n| !n.is_empty());
        // v2.1: whoever holds the item in Plane is who gets asked.
        let pc = plane::load();
        if pc.configured() {
            let items = plane::feature_items(&pc, ws, &f.key);
            let item_key = if matches!(gate, "prd" | "brief") { gate.to_string() } else { format!("gate:{gate}") };
            if let Some(assignee) = items.get("items").and_then(|i| i.get(&item_key)).and_then(|i| i.get("assignees")).and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str) {
                if let Some(phone) = plane::phone_for_plane(assignee) {
                    to = phone;
                }
                if let Some(p) = pc.people.iter().find(|p| p.plane_id == assignee) {
                    name = Some(p.display.clone());
                }
            }
        }
        let ev = Event {
            kind: "signoff".to_string(),
            project: f.app.clone(),
            cwd: ws.to_string_lossy().into_owned(),
            message: format!(
                "{title} for {} / {}: {} to sign{}",
                f.app,
                f.slug,
                match (&name, role.is_empty()) {
                    (Some(n), _) => format!("{n} ({role})"),
                    (None, false) if role.eq_ignore_ascii_case("App owner") && !f.app_owner.is_empty() => format!("{} (App owner)", f.app_owner),
                    (None, false) => role.to_string(),
                    (None, true) => "a lead".to_string(),
                },
                if by.is_empty() { String::new() } else { format!(" (asked by {by})") }
            ),
            detail: format!("{}|{gate}|{role}", f.key),
            to,
            ..Event::default()
        };
        flow::update(ws, &f.key, |st| {
            st.asked.insert(format!("{gate}|{role}"), now_ms());
            st.note(format!("Asked {} to sign {title}", if role.is_empty() { "the leads" } else { role }));
        });
        match self.emit(ev, &Meta::default()) {
            Some(_) => json!({"ok": true, "to": who.map(|r| r.phone).unwrap_or_default()}),
            None => json!({"ok": false, "error": "not sent"}),
        }
    }

    /// v1.8: performs the flow's next action for a feature (or `action`
    /// when given): starts the session, asks for the signatures, exports
    /// the design, releases.
    pub fn flow_execute(&self, ws: &Path, f: &policy::Feature, action: Option<flow::Action>, by: &str) -> Value {
        let sessions = self.session_list();
        let st = flow::get(ws, &f.key);
        let a = action.unwrap_or_else(|| flow::next_action(ws, f, &st, &sessions));
        match a.kind.as_str() {
            "start" if self.pc_for_session(ws, f, a.session).is_some() => {
                // v2.0: the session's owner works on another PC of the network.
                let pc_id = self.pc_for_session(ws, f, a.session).unwrap_or_default();
                let name = self.peers.get(&pc_id).map(|p| p.name).unwrap_or_else(|| pc_id.clone());
                let frame = json!({"type": "start_session", "feature": f.key, "n": a.session});
                let reply = tokio::runtime::Handle::current().block_on(self.peers.forward(&pc_id, frame));
                if reply.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                    let started = now_ms();
                    flow::update(ws, &f.key, |st| {
                        st.runs.push(flow::Run { step: 9, started, note: a.session.to_string(), pid: 0, folder: String::new(), blocked_at: 0 });
                        st.note(format!("Started session {} on {name}", a.session));
                    });
                    flow::journal(ws, &f.key, "start", &format!("Started session {} on {name}", a.session), Vec::new(), "", true, json!({"started": started, "session": a.session, "step": 9, "pc": pc_id}));
                    json!({"ok": true, "did": "start", "title": a.title, "pc": name})
                } else {
                    json!({"ok": false, "error": format!("{name}: {}", reply.get("error").and_then(Value::as_str).unwrap_or("could not start it"))})
                }
            }
            "run" | "start" => {
                // Sessions of the flow run on the feature branch of torch-main.
                let ws_s = ws.to_string_lossy().into_owned();
                if a.kind == "run" && policy::branch_of(&ws_s) != f.branch {
                    let clean = policy::git(ws, &["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=all"]).map(|s| s.is_empty()).unwrap_or(false);
                    if !clean {
                        return json!({"ok": false, "error": format!("torch-main is on '{}' with uncommitted changes. Commit or stash them, then try again: the session has to run on {}.", policy::branch_of(&ws_s), f.branch)});
                    }
                    let exists = policy::git(ws, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", f.branch)]).is_some();
                    let switched = if exists {
                        policy::git(ws, &["switch", &f.branch]).is_some()
                    } else {
                        // The feature's folder exists but its branch was never made: make it, as new-feature.sh would.
                        policy::git(ws, &["switch", "-c", &f.branch]).is_some()
                    };
                    if !switched {
                        return json!({"ok": false, "error": format!("torch-main is on '{}' and could not be switched to {}.", policy::branch_of(&ws_s), f.branch)});
                    }
                    if !exists {
                        let _ = policy::git(ws, &["add", "--", &f.dir]);
                        let _ = policy::git(ws, &["commit", "-q", "-m", &format!("Start {} feature: {}", f.app, f.slug), "--", &f.dir]);
                        flow::update(ws, &f.key, |st| st.note(format!("Created the branch {} in torch-main", f.branch)));
                    }
                }
                if a.kind == "start" {
                    // A session of the plan opens the way "Build with me" opens one: the repository on the
                    // feature branch, its own worktree, a Mewo session window. Never Claude Desktop.
                    let Some(ps) = f.plan.as_ref().and_then(|p| p.sessions.iter().find(|x| x.n == a.session).cloned()) else {
                        return json!({"ok": false, "error": format!("The plan has no session {}", a.session)});
                    };
                    let title = format!("Start session {}", ps.n);
                    return match tokio::runtime::Handle::current().block_on(start_build_session(self, ws, f, &ps, &ps.prompt, ps.tier, &title, true)) {
                        Ok(_) => json!({"ok": true, "did": "start", "title": a.title}),
                        Err(e) => json!({"ok": false, "error": e}),
                    };
                }
                match runner::open_window(&a.folder, &a.prompt, &format!("{} · {}", a.title, f.slug)) {
                    Ok(_) => {
                        // The spec's run (step 1b) is a step-1 run noted "spec".
                        let note = if a.code == "1b" { format!("spec {}", f.spec) } else { f.prd.clone() };
                        let started = now_ms();
                        flow::update(ws, &f.key, |st| {
                            st.runs.push(flow::Run { step: a.step, started, note, pid: 0, folder: a.folder.clone(), blocked_at: 0 });
                            st.note(format!("Started: {}", a.title));
                        });
                        flow::journal(ws, &f.key, &a.kind, &format!("Started: {}", a.title), Vec::new(), "", true, json!({"started": started, "session": a.session, "step": a.step}));
                        json!({"ok": true, "did": a.kind, "title": a.title})
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "ask" => {
                let roles = if a.roles.is_empty() { vec![String::new()] } else { a.roles.clone() };
                let mut sent = 0;
                for role in &roles {
                    if self.ask_signature(ws, f, &a.gate, role, by).get("ok").and_then(Value::as_bool).unwrap_or(false) {
                        sent += 1;
                    }
                }
                json!({"ok": sent > 0, "did": "ask", "title": a.title, "sent": sent})
            }
            "estimates" => {
                let mut sent = 0;
                for role in &a.roles {
                    let who = flow::role_named(ws, role);
                    let ev = Event {
                        kind: "signoff".to_string(),
                        project: f.app.clone(),
                        cwd: ws.to_string_lossy().into_owned(),
                        message: format!("Estimate for {} / {}: {} to give person-days and assumptions (policy step 2)", f.app, f.slug, who.as_ref().map(|r| format!("{} ({role})", r.name)).unwrap_or_else(|| role.clone())),
                        detail: format!("{}|estimate|{role}", f.key),
                        to: who.map(|r| r.phone).unwrap_or_default(),
                        ..Event::default()
                    };
                    if self.emit(ev, &Meta::default()).is_some() {
                        sent += 1;
                    }
                }
                flow::update(ws, &f.key, |st| {
                    for role in &a.roles {
                        st.asked.insert(format!("estimate|{role}"), now_ms());
                    }
                    st.note("Asked for the estimates");
                });
                json!({"ok": sent > 0, "did": "estimates", "sent": sent})
            }
            "export" => match flow::export_handoff(ws, f, &sessions) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            "release" => {
                // Nobody signs for a person who did not press it: with no
                // name, the signature is the one RELEASE.md holds.
                match flow::release(ws, f, by) {
                    Ok(v) => v,
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "close" => flow::close_branches(ws, f),
            _ => json!({"ok": true, "did": "nothing", "title": a.title, "detail": a.detail}),
        }
    }

    /// v1.7: every feature of the workspaces this PC's sessions work in,
    /// with the live state of their plan sessions.
    pub async fn features_json(&self) -> Value {
        // v4.18: not "no features": the pages and the phones keep what they have.
        if crate::access::waiting() {
            return json!({"ok": false, "error": crate::access::message(), "pc_id": self.config.pc_id, "pc_name": self.config.name});
        }
        let mut workspaces = policy::workspaces();
        for s in self.session_list() {
            if let Some(ws) = policy::workspace_for(&s.cwd) {
                if !workspaces.contains(&ws) {
                    policy::remember_workspace(&ws);
                    workspaces.push(ws);
                }
            }
        }
        let sessions = self.session_list();
        let mut all: Vec<Value> = Vec::new();
        for ws in workspaces {
            let mut feats = if policy::git_blocked() {
                policy::last_known(&ws)
            } else {
                let ws2 = ws.clone();
                let work = tokio::task::spawn_blocking(move || policy::features(&ws2));
                match tokio::time::timeout(Duration::from_secs(12), work).await {
                    Ok(Ok(f)) => f,
                    Ok(Err(_)) => Vec::new(),
                    Err(_) => {
                        policy::mark_blocked();
                        policy::last_known(&ws)
                    }
                }
            };
            for f in &mut feats {
                // Only a plan that is still building needs its pull requests
                // from GitHub; a feature with no plan, or released, reads
                // what is cached (no call). Asking for every feature's
                // branches every time burned the account's API limit.
                let live = f.plan.as_ref().map(|p| !p.sessions.is_empty()).unwrap_or(false) && !f.released;
                let mut prs: Vec<Value> = Vec::new();
                for repo in &f.fetched_repos {
                    let dir = ws.join(repo).to_string_lossy().into_owned();
                    if live {
                        prs.extend(self.prs.list_base(&dir, &f.branch).await);
                    } else {
                        prs.extend(self.prs.cached_base(&dir, &f.branch));
                    }
                }
                policy::enrich(f, &sessions, &prs);
                all.push(self.feature_json(&ws, f, &sessions));
            }
        }
        // Tag ours, then the peers' (v2.0).
        for f in all.iter_mut() {
            if let Some(o) = f.as_object_mut() {
                o.insert("pc_id".to_string(), json!(self.config.pc_id));
                o.insert("pc_name".to_string(), json!(self.config.name));
            }
        }
        for p in self.peers.summary() {
            let pc_id = p.get("pc_id").and_then(Value::as_str).unwrap_or("").to_string();
            let pc_name = p.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            if let Some(list) = p.get("features").and_then(Value::as_array) {
                for f in list {
                    let mut f = f.clone();
                    if let Some(o) = f.as_object_mut() {
                        o.insert("pc_id".to_string(), json!(pc_id));
                        o.insert("pc_name".to_string(), json!(pc_name));
                    }
                    all.push(f);
                }
            }
        }
        let roles: serde_json::Map<String, Value> = policy::workspaces().iter().map(|ws| (ws.to_string_lossy().into_owned(), serde_json::to_value(flow::roles(ws)).unwrap_or(Value::Null))).collect();
        let apps: serde_json::Map<String, Value> = policy::workspaces().iter().map(|ws| (ws.to_string_lossy().into_owned(), json!(policy::apps(ws)))).collect();
        json!({
            "ok": true,
            "features": all,
            "workspaces": policy::workspaces().iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "self_check": policy::SELF_CHECK,
            "review_check": policy::REVIEW_CHECK,
            "warning": if policy::git_blocked() { policy::FOLDER_ACCESS_HINT } else { "" },
            "work": crate::clock::describe_now(),
            "roles": roles,
            "apps": apps,
            "role_names": flow::ROLES,
            "plane": plane::load().public(),
            "pc_id": self.config.pc_id,
            "pc_name": self.config.name,
            "peers": self.peers.summary().into_iter().map(|mut p| { if let Some(o) = p.as_object_mut() { o.remove("sessions"); o.remove("events"); o.remove("requests"); o.remove("features"); o.remove("outbox"); } p }).collect::<Vec<_>>(),
        })
    }

    pub fn events_since(&self, since: u64) -> Vec<Event> {
        lock(&self.store).since(since)
    }

    /// Atomically: subscribe to the live stream, read last_id, snapshot the
    /// stored events after `min(since, last_id)` and the pending requests.
    /// Lock order is store → requests; nothing else holds both.
    pub fn subscribe_since(&self, since: u64) -> Subscription {
        let store = lock(&self.store);
        let requests = lock(&self.requests);
        let rx = self.tx.subscribe();
        let last_id = store.last_id();
        let effective = since.min(last_id);
        Subscription {
            rx,
            last_id,
            backlog: store.since(effective),
            pending: requests.snapshot(),
        }
    }

    // --- phone requests (PROTOCOL.md v1.1) ---------------------------------
    // Broadcasts happen under the requests lock so subscribe_since()
    // snapshots are consistent with the live stream.

    /// Register a request from `mewo ask` (assigning id/ts) and broadcast
    /// it to phones. `agent_id` (private) is set for a prompt from a
    /// subagent. Returns its id and the receiver for the reply.
    pub fn add_request(
        &self,
        mut request: Request,
        agent_id: String,
    ) -> (String, oneshot::Receiver<AskReply>) {
        let mut requests = lock(&self.requests);
        let mut id = random_hex(4);
        while requests.contains(&id) {
            id = random_hex(4);
        }
        request.id = id.clone();
        request.ts = now_ms();
        // The Arabic is ready by the time the phone asks for it.
        crate::translate::early(&request.questions);
        let _ = self.tx.send(Push::Request(request.clone()));
        let session = request.session.clone();
        let reply_rx = requests.insert(request, agent_id);
        self.push_session(lock(&self.sessions).request_pending(&session));
        (id, reply_rx)
    }

    /// Deliver a phone's answer. The first answer wins; false if the request
    /// is unknown or already resolved.
    pub fn answer_request(&self, id: &str, answer: Value) -> bool {
        self.answer_request_by(id, "phone", |_| Ok(answer)).is_ok()
    }

    /// v4.2: deliver an answer as `by` ("phone", or "pc" for a console
    /// window), once `check` has let it through. `check` sees the pending
    /// request and gives the Answer to deliver; its error leaves the request
    /// pending. `Err("gone")` if the request is unknown or already resolved.
    /// One hold of the requests lock, so the first answer wins.
    pub fn answer_request_by(
        &self,
        id: &str,
        by: &'static str,
        check: impl FnOnce(&Request) -> Result<Value, &'static str>,
    ) -> Result<(), &'static str> {
        let mut requests = lock(&self.requests);
        let answer = match requests.get(id) {
            Some(request) => check(request)?,
            None => return Err("gone"),
        };
        let (reply_tx, request) = match requests.resolve(id, by) {
            Some(x) => x,
            None => return Err("gone"),
        };
        let _ = reply_tx.send(AskReply::Answer(answer));
        let _ = self.tx.send(Push::Resolved {
            request_id: id.to_string(),
            by,
        });
        self.request_finished(&requests, &request.session);
        Ok(())
    }

    /// v4.2: an answer from a console window (this PC's, or a hub's for a
    /// request of this PC): checked against the request, then delivered by
    /// "pc". The reply of the control command `answer`.
    pub fn answer_from_console(&self, id: &str, answer: &Value) -> Value {
        match self.answer_request_by(id, "pc", |request| requests::console_answer(request, answer)) {
            Ok(()) => json!({"ok": true}),
            Err("gone") => json!({"ok": false, "error": "gone", "by": self.resolved_by(id)}),
            Err(detail) => json!({"ok": false, "error": "bad_answer", "detail": detail}),
        }
    }

    /// v4.2: a console window is on screen now (its `requests` poll said so).
    pub fn console_here(&self) {
        self.console_seen.store(steady_ms(), Ordering::SeqCst);
    }

    /// v4.2: a console window was on screen a moment ago, so a prompt can be
    /// answered there.
    pub fn console_live(&self) -> bool {
        console_within(self.console_seen.load(Ordering::SeqCst), steady_ms())
    }

    /// Resolve a request without an answer (`by` = "pc" or "timeout"). The
    /// waiting `ask` (if still there) gets `{"ok":false,"error":"cancelled"}`
    /// / `"timeout"`. False if the request was already resolved.
    pub fn cancel_request(&self, id: &str, by: &'static str) -> bool {
        let mut requests = lock(&self.requests);
        let (reply_tx, request) = match requests.resolve(id, by) {
            Some(x) => x,
            None => return false,
        };
        let error = if by == "timeout" { "timeout" } else { "cancelled" };
        let _ = reply_tx.send(AskReply::Error(error));
        let _ = self.tx.send(Push::Resolved {
            request_id: id.to_string(),
            by,
        });
        self.request_finished(&requests, &request.session);
        true
    }

    /// v4.2: a request kept only for the console goes back to the PC (the
    /// give-back of control.rs `handle_ask`, and nothing else). Resolved by
    /// "pc" as cancel_request does. Claude Code may show its own prompt
    /// while the hook still waits, and its `needs_input` for it was dropped
    /// as a duplicate of this request (emit): with the request gone nothing
    /// would tell of a prompt that is still open, and the session would read
    /// working. So that event is stored and sent now, as emit would have,
    /// and the session stays waiting. With none kept the session carries on
    /// as after cancel_request, unless the prompt was asked `again` after a
    /// restart of the daemon: it is open on the PC, and an earlier daemon had
    /// its `needs_input`. False if the request was already resolved.
    pub fn give_back_request(&self, id: &str, again: bool) -> bool {
        let dropped = {
            let mut requests = lock(&self.requests);
            let dropped = requests.take_dropped(id);
            let (reply_tx, request) = match requests.resolve(id, "pc") {
                Some(x) => x,
                None => return false,
            };
            let _ = reply_tx.send(AskReply::Error("cancelled"));
            let _ = self.tx.send(Push::Resolved {
                request_id: id.to_string(),
                by: "pc",
            });
            if dropped.is_none() && !again {
                self.request_finished(&requests, &request.session);
            }
            dropped
        };
        // The requests lock is let go first: emit takes the store's, which
        // comes before it. Another request still pending for the session
        // makes the event a duplicate again, and keeps it in its turn.
        if let Some(ev) = dropped {
            let meta = Meta { session_id: ev.session_id.clone(), ..Meta::default() };
            if let Some(stored) = self.emit(ev, &meta) {
                eprintln!("mewo: event #{} {} [{}] {} (kept while request {id} was pending)", stored.id, stored.kind, stored.project, stored.detail);
            }
        }
        true
    }

    /// Safety net (PROTOCOL.md v1.1): session `short` moved on (Stop,
    /// SessionEnd, a new prompt), so its prompts were answered on the PC —
    /// resolve (by "pc") every request pending for it that did not come from
    /// a subagent. `reason` is for the log.
    pub fn cancel_session_requests(&self, short: &str, reason: &str) {
        let ids = lock(&self.requests).main_chain(short);
        for id in ids {
            if self.cancel_request(&id, "pc") {
                eprintln!("mewo: request {id} resolved by pc ({reason})");
            }
        }
    }

    /// A request of session `short` was resolved: once none is left, the
    /// session is no longer waiting on the user. Called with the requests
    /// lock held (lock order requests → sessions).
    fn request_finished(&self, requests: &Requests, short: &str) {
        if !requests.has_session(short) {
            self.push_session(lock(&self.sessions).requests_done(short));
        }
    }

    /// Drop requests pending for longer than requests::MAX_AGE.
    pub fn expire_requests(&self) {
        let expired = lock(&self.requests).expired(requests::MAX_AGE);
        for id in expired {
            if self.cancel_request(&id, "timeout") {
                eprintln!("mewo: request {id} timed out");
            }
        }
    }

    /// Who resolved a finished request (for a late answer); "pc" if unknown.
    pub fn resolved_by(&self, id: &str) -> &'static str {
        lock(&self.requests).resolved_by(id).unwrap_or("pc")
    }

    pub fn pending_requests(&self) -> Vec<Request> {
        lock(&self.requests).snapshot()
    }

    pub fn pending_count(&self) -> usize {
        lock(&self.requests).count()
    }

    // --- sessions (PROTOCOL.md v1.2) ---------------------------------------
    // Session pushes happen under the sessions lock, like the other pushes.
    // Lock order: store → requests → sessions → outbox (v4.3). Nothing else
    // is locked while the outbox lock is held.

    fn push_session(&self, update: Option<Session>) {
        if let Some(session) = update {
            let _ = self.tx.send(Push::Session(session));
        }
    }

    /// A hook reported a session state (`working` / `idle` / `waiting` /
    /// `ended`); `last_text` is Claude's last reply (Stop).
    pub fn set_session_state(&self, meta: &Meta, state: &str, last_text: Option<&str>) {
        if state.is_empty() {
            return;
        }
        let mut sessions = lock(&self.sessions);
        self.push_session(sessions.hook_state(meta, state, last_text));
    }

    /// Register a `listen` hook. None if the request has no session id.
    /// `resumed` (v4.0): from SessionStart of a session opened again.
    pub fn listen(&self, meta: &Meta, resumed: bool) -> Option<ListenStart> {
        let mut sessions = lock(&self.sessions);
        let (start, update) = sessions.listen(meta, resumed)?;
        self.push_session(update);
        Some(start)
    }

    /// v4.6: the same from the StopFailure hook.
    pub fn listen_failed(&self, meta: &Meta) -> Option<ListenStart> {
        let mut sessions = lock(&self.sessions);
        let (start, update) = sessions.listen_failed(meta)?;
        self.push_session(update);
        Some(start)
    }

    /// v4.6: `mewo headless` about its run (`reconnect`).
    pub fn headless_lost(&self, meta: &Meta, phase: &str) {
        let (update, tell) = lock(&self.sessions).headless_lost(meta, phase);
        self.push_session(update.clone());
        if let (Some(s), Some(text)) = (update, tell) {
            self.tell(session_event(&s, "needs_input", "error", &text));
        }
    }

    /// v4.6: the sessions a dropped connection stopped that can be woken
    /// now. The phones hear of those nothing more is tried for.
    fn lost_sessions(&self) -> Vec<String> {
        let work = lock(&self.sessions).lost_work(config::auto_continue());
        for (session, text) in work.tell {
            self.push_session(Some(session.clone()));
            self.tell(session_event(&session, "needs_input", "error", &text));
        }
        work.ready
    }

    /// v4.0: a phone asked for a new session in VS Code in `cwd`; its first
    /// message waits here for the session's SessionStart.
    pub fn add_start(&self, cwd: &str, text: &str, client_id: &str) -> oneshot::Receiver<String> {
        let (tx, rx) = oneshot::channel();
        let mut starts = lock(&self.starts);
        starts.retain(|p| p.at.elapsed() < START_WAIT);
        starts.push(PendingStart {
            cwd: cwd.to_string(),
            text: text.to_string(),
            client_id: client_id.to_string(),
            at: Instant::now(),
            done: Some(tx),
        });
        rx
    }

    /// v4.0: a new session started in `meta.cwd`: the first message a phone
    /// left for that folder, if any (the oldest). The session is registered
    /// as working, with the message in its chat.
    pub fn claim_start(&self, meta: &Meta) -> Option<String> {
        let pending = {
            let mut starts = lock(&self.starts);
            starts.retain(|p| p.at.elapsed() < START_WAIT);
            let i = starts.iter().position(|p| same_folder(&p.cwd, &meta.cwd))?;
            starts.remove(i)
        };
        {
            let mut sessions = lock(&self.sessions);
            self.push_session(sessions.start_from_phone(meta, &pending.text, &pending.client_id));
        }
        if let Some(done) = pending.done {
            let _ = done.send(meta.session_id.clone());
        }
        Some(pending.text)
    }

    pub fn unlisten(&self, session_id: &str, listener_id: u64) {
        let mut sessions = lock(&self.sessions);
        self.push_session(sessions.unlisten(session_id, listener_id));
    }

    pub fn requeue(&self, session_id: &str, text: String) {
        let mut sessions = lock(&self.sessions);
        self.push_session(sessions.requeue(session_id, text));
    }

    /// All sessions, most recently active first.
    pub fn session_list(&self) -> Vec<Session> {
        lock(&self.sessions).snapshot()
    }

    pub fn find_session(&self, prefix: &str) -> Result<Session, &'static str> {
        lock(&self.sessions).find(prefix)
    }

    /// v2.4: drops a session and its events; `(had the session, events removed)`.
    pub fn forget_session(&self, id: &str) -> (bool, usize) {
        let had = lock(&self.sessions).forget(id);
        let n = lock(&self.store).forget_session(id);
        (had, n)
    }

    pub fn prune_sessions(&self) {
        lock(&self.sessions).prune_and_persist();
    }

    /// Re-read the transcripts that changed since their last scan (`only`
    /// that session, else every session not ended) and push the sessions
    /// whose title / read_only changed. The messages to send they hold go
    /// on that list (v4.3).
    pub async fn refresh_sessions(&self, only: Option<&str>) {
        let targets = lock(&self.sessions).scan_targets(only);
        if targets.is_empty() {
            return;
        }
        // A transcript scan may copy published files from a folder macOS
        // holds the daemon out of: bounded, and remembered (v1.7).
        let work = tokio::task::spawn_blocking(move || sessions::scan(targets));
        let results = match tokio::time::timeout(Duration::from_secs(20), work).await {
            Ok(r) => r.unwrap_or_default(),
            Err(_) => {
                policy::mark_blocked();
                Vec::new()
            }
        };
        // (session id, title, project, messages), fed once the sessions lock
        // is let go.
        let mut found: Vec<(String, String, String, Vec<outbox::Draft>)> = Vec::new();
        let mut failures: Vec<Event> = Vec::new();
        let auto_continue = config::auto_continue();
        {
            let mut sessions = lock(&self.sessions);
            for mut result in results {
                let drafts = std::mem::take(&mut result.outbox);
                let id = result.id.clone();
                failures.extend(self.apply_scan(&mut sessions, result, auto_continue));
                if drafts.is_empty() {
                    continue;
                }
                // The title and project as they are after this scan, also
                // when the scan changed nothing a phone sees. A session
                // forgotten meanwhile lists nothing.
                if let Some((title, project)) = sessions.label(&id) {
                    found.push((id, title, project, drafts));
                }
            }
        }
        for ev in failures {
            self.tell(ev);
        }
        for (id, title, project, drafts) in found {
            self.outbox_feed(&id, &title, &project, &drafts);
        }
    }

    /// Puts a transcript's scan on its session and pushes what changed. An
    /// event for the phones when the scan shows that the turn just ended on
    /// an error (v4.4): Claude Code runs no Stop hook then. To be told once
    /// the sessions lock is let go.
    fn apply_scan(&self, sessions: &mut Sessions, result: ScanResult, auto_continue: bool) -> Option<Event> {
        let id = result.id.clone();
        let just_now = result.cut.as_ref().is_some_and(|c| now_ms().saturating_sub(c.ts) < FAILURE_FRESH_MS);
        let failed_before = sessions.has_failed(&id);
        let update = sessions.apply_scan(result, auto_continue);
        // v4.6: one that Mewo tells to carry on is told about if that fails.
        let failure = update
            .as_ref()
            .filter(|s| s.outcome == "failed" && !s.retrying && !failed_before && just_now && sessions.tell_failure(&id))
            .map(|s| session_event(s, "needs_input", "error", &crate::hook::clean_message(&format!("Stopped on an error: {}", s.last_text))));
        self.push_session(update);
        failure
    }

    /// An event of the daemon's own about a session, whose state is set
    /// already.
    fn tell(&self, ev: Event) {
        if let Some(stored) = self.emit(ev, &Meta::default()) {
            eprintln!("mewo: event #{} {} [{}] {}", stored.id, stored.kind, stored.project, stored.detail);
        }
    }

    /// v4.4: the sessions beside the processes Claude Code runs: a crashed
    /// one is closed, and the phones hear of one that was at work.
    pub async fn check_presence(&self) {
        let work = tokio::task::spawn_blocking(presence::read);
        let Ok(Ok(Some(now))) = tokio::time::timeout(Duration::from_secs(10), work).await else { return };
        self.reconcile(&now);
    }

    /// v4.13: a session whose agents have been silent for long is not
    /// waiting for them any more: finished, and the phones hear of it.
    pub async fn check_agents(&self) {
        let waiting = lock(&self.sessions).waiting_long();
        if waiting.is_empty() {
            return;
        }
        let work = tokio::task::spawn_blocking(move || waiting.into_iter().filter(|(_, path)| sessions::agents_quiet(path)).map(|(id, _)| id).collect::<Vec<String>>());
        let Ok(Ok(silent)) = tokio::time::timeout(Duration::from_secs(10), work).await else { return };
        for id in silent {
            let update = lock(&self.sessions).agents_gone(&id);
            self.push_session(update.clone());
            if let Some(s) = update {
                self.tell(session_event(&s, "stop", "", "It was waiting for its agents, but they have done nothing for 30 minutes."));
            }
        }
    }

    fn reconcile(&self, now: &presence::Presence) {
        let changed = {
            let mut sessions = lock(&self.sessions);
            let changed = sessions.reconcile(now);
            for (session, _) in &changed {
                self.push_session(Some(session.clone()));
            }
            changed
        };
        for (session, at_work) in changed {
            eprintln!("mewo: session {}: {}", session.short, if session.state == "ended" { "its process is gone, closed".to_string() } else { "as its process says: ".to_string() + &session.state });
            if session.state == "ended" {
                self.cancel_session_requests(&session.short, "process gone");
            }
            if at_work {
                self.tell(session_event(&session, "session_end", "gone", "It ended unexpectedly while it was at work: a crash or a forced close."));
            }
        }
    }

    /// v4.3: a reply of `session_id` just finished, or the session ended:
    /// read its transcript again in a moment, so the messages to send it
    /// holds are listed also when nothing is polling and when the session
    /// is over at once (`claude -p`). One task a session at a time, however
    /// many replies finish: one that finishes while the transcript is read
    /// has it read once more.
    pub fn scan_soon(self: &Arc<Self>, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        {
            let mut rescans = lock(&self.rescans);
            if let Some(again) = rescans.get_mut(session_id) {
                *again = true;
                return;
            }
            rescans.insert(session_id.to_string(), false);
        }
        let state = self.clone();
        let id = session_id.to_string();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(RESCAN_DELAY).await;
                // What finished up to now is in the read that follows.
                if let Some(again) = lock(&state.rescans).get_mut(&id) {
                    *again = false;
                }
                state.refresh_sessions(Some(&id)).await;
                let done = {
                    let mut rescans = lock(&state.rescans);
                    let again = rescans.get(&id).copied().unwrap_or(false);
                    if !again {
                        rescans.remove(&id);
                    }
                    !again
                };
                if done {
                    return;
                }
            }
        });
    }

    /// The session and its last `limit` chat items: the transcript merged by
    /// `ts` with the messages sent from phones. None for an unknown session.
    pub async fn chat(&self, session_id: &str, limit: usize) -> Option<(Session, Vec<ChatItem>)> {
        let source = lock(&self.sessions).chat_source(session_id);
        let Some((path, phone)) = source else {
            return past_chat(session_id, limit).await;
        };
        let mut items: Vec<ChatItem> = Vec::new();
        if !path.is_empty() {
            let scanned = tokio::task::spawn_blocking(move || {
                let key = transcript::file_key(&path);
                (key, transcript::read(&path, limit))
            })
            .await
            .ok();
            if let Some((key, tr)) = scanned {
                if let Some(key) = key {
                    let result = ScanResult {
                        id: session_id.to_string(),
                        key,
                        title: tr.title,
                        agents_running: tr.agents_running,
                        artifacts: tr.artifacts,
                        model: tr.model,
                        first_prompt: tr.first_prompt,
                        cut: tr.cut,
                        unanswered: tr.unanswered,
                        // Fed below, with the title this read gives.
                        outbox: Vec::new(),
                        last_step: tr.last_step,
                    };
                    let failure = self.apply_scan(&mut lock(&self.sessions), result, config::auto_continue());
                    if let Some(ev) = failure {
                        self.tell(ev);
                    }
                    // v4.3: the messages to send this read found, as after
                    // a scan (the sessions lock is let go first).
                    if !tr.outbox.is_empty() {
                        let label = lock(&self.sessions).label(session_id);
                        if let Some((title, project)) = label {
                            self.outbox_feed(session_id, &title, &project, &tr.outbox);
                        }
                    }
                }
                items = tr.items;
            }
        }
        // v4.0: a phone message the registry keeps shows once, as the
        // registry has it; the transcript's copy (it may carry the picture
        // files after the text) shows only when the registry lost it.
        items.retain(|item| {
            item.role != "phone"
                || !phone.iter().any(|p| !p.text.trim().is_empty() && item.text.trim().starts_with(p.text.trim()))
        });
        items.extend(phone);
        // Stable: transcript order is kept for equal timestamps.
        items.sort_by_key(|item| item.ts);
        let excess = items.len().saturating_sub(limit);
        if excess > 0 {
            items.drain(..excess);
        }
        let session = lock(&self.sessions).get(session_id)?;
        Some((session, items))
    }

    /// A message from a phone for a session (PROTOCOL.md v1.2 "send rules"),
    /// with its images (v1.3): they are saved first and removed again when
    /// the message is rejected.
    pub async fn send_message(
        &self,
        session_id: &str,
        text: &str,
        client_id: &str,
        images: Vec<uploads::Upload>,
    ) -> SendOutcome {
        // Current agents-running state for read_only.
        self.refresh_sessions(Some(session_id)).await;
        // v4.15: a "/" command that only a person may start says so.
        let mut text = text.to_string();
        if text.trim_start().starts_with('/') {
            let cwd = lock(&self.sessions).get(session_id).map(|s| s.cwd).unwrap_or_default();
            let (typed, id) = (text.clone(), session_id.to_string());
            text.push_str(&tokio::task::spawn_blocking(move || crate::commands::note(&typed, &id, &cwd)).await.unwrap_or_default());
        }
        let saved = if images.is_empty() {
            Vec::new()
        } else {
            let short: String = session_id.chars().take(8).collect();
            // Names the files; a message without a client id gets a random one.
            let stem = if client_id.trim().is_empty() {
                random_hex(8)
            } else {
                client_id.to_string()
            };
            let saved =
                tokio::task::spawn_blocking(move || uploads::save(&short, &stem, &images)).await;
            match saved {
                Ok(Ok(saved)) => saved,
                Ok(Err(e)) => {
                    eprintln!("mewo: saving images from a phone failed: {e}");
                    return SendOutcome::Rejected("The PC could not save the images");
                }
                Err(_) => return SendOutcome::Rejected("The PC could not save the images"),
            }
        };
        let outcome = {
            let mut sessions = lock(&self.sessions);
            let (outcome, update) = sessions.send(session_id, &text, client_id, &saved);
            self.push_session(update);
            outcome
        };
        if matches!(outcome, SendOutcome::Rejected(_)) {
            uploads::remove(&saved);
        }
        outcome
    }

    /// v4.8: "Try again" in the console.
    pub async fn retry_session(&self, session_id: &str) -> SendOutcome {
        self.refresh_sessions(Some(session_id)).await;
        let mut sessions = lock(&self.sessions);
        let (outcome, update) = sessions.retry(session_id, &format!("retry-{}", now_ms()));
        self.push_session(update);
        outcome
    }

    /// v4.11: the last step of each session (sessions.rs `steps`).
    pub fn session_steps(&self) -> Vec<(String, Option<transcript::Step>, bool)> {
        lock(&self.sessions).steps()
    }

    /// v4.11: the console's Cancel ended this session's process.
    pub fn session_cancelled(&self, session_id: &str) {
        let ended = {
            let mut sessions = lock(&self.sessions);
            let ended = sessions.cancelled(session_id);
            self.push_session(ended.clone());
            ended
        };
        if let Some(s) = ended {
            self.cancel_session_requests(&s.short, "cancelled in the console");
        }
    }

    /// An image of a session's chat (PROTOCOL.md v1.3): (media type, base64).
    pub async fn image(&self, session_id: &str, image_id: &str) -> Option<(String, String)> {
        let mut parts = image_id.splitn(3, '/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("up"), Some(short), Some(_)) => {
                // Only uploads of this session.
                if short != session_id.chars().take(8).collect::<String>() {
                    return None;
                }
                let id = image_id.to_string();
                let (mime, data) = tokio::task::spawn_blocking(move || uploads::read(&id))
                    .await
                    .ok()??;
                Some((mime.to_string(), data))
            }
            (Some("tr"), Some(uuid), Some(index)) => {
                let (path, _) = lock(&self.sessions).chat_source(session_id)?;
                let (uuid, index) = (uuid.to_string(), index.parse::<usize>().ok()?);
                tokio::task::spawn_blocking(move || transcript::image(&path, &uuid, index))
                    .await
                    .ok()?
            }
            _ => None,
        }
    }

    // --- messages to send (PROTOCOL.md v4.3) -------------------------------
    // Pushes happen under the outbox lock, so the phones get the changes in
    // the order they were made. The outbox lock is the last in the lock
    // order, and nothing else is locked while it is held.

    /// The list, newest first, removed ones left out.
    pub fn outbox_list(&self) -> Vec<outbox::Item> {
        outbox_fit(lock(&self.outbox).list(), OUTBOX_REPLY_BYTES)
    }

    /// The messages to send a read of a session's transcript found, with
    /// the session's title and project as they are now. The new items and
    /// the ones whose title or project changed go to the phones.
    pub fn outbox_feed(&self, session_id: &str, title: &str, project: &str, drafts: &[outbox::Draft]) {
        if drafts.is_empty() {
            return;
        }
        let mut outbox = lock(&self.outbox);
        for item in outbox.feed(session_id, title, project, drafts, now_ms()) {
            let _ = self.tx.send(Push::Outbox(item));
        }
    }

    /// Mark a message sent or not sent. None for an id that is not listed.
    pub fn outbox_set(&self, id: &str, sent: bool) -> Option<outbox::Item> {
        let mut outbox = lock(&self.outbox);
        let item = outbox.set_sent(id, sent, now_ms())?;
        let _ = self.tx.send(Push::Outbox(item.clone()));
        Some(item)
    }

    /// Take a message off the list for good; the phones get it once more,
    /// with `removed`. False for an id that is not listed.
    pub fn outbox_remove(&self, id: &str) -> bool {
        let mut outbox = lock(&self.outbox);
        match outbox.remove(id) {
            Some(item) => {
                let _ = self.tx.send(Push::Outbox(item));
                true
            }
            None => false,
        }
    }

    // --- pairing codes -----------------------------------------------------

    pub fn new_pair_code(&self) -> String {
        let code = random_hex(8);
        let now = Instant::now();
        let mut codes = lock(&self.pair_codes);
        codes.retain(|_, expiry| *expiry > now);
        codes.insert(code.clone(), now + PAIR_TTL);
        code
    }

    /// Consume a pairing code. True if it existed and had not expired.
    pub fn take_pair_code(&self, code: &str) -> bool {
        let now = Instant::now();
        let mut codes = lock(&self.pair_codes);
        codes.retain(|_, expiry| *expiry > now);
        codes.remove(code).is_some()
    }

    /// What a phone may try: LAN addresses first, then Tailscale and the
    /// configured extras, then the relay (`wss://…`).
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts = net::all_hosts(&self.config.extra_hosts);
        let relay = self.relay.borrow().url.clone();
        if !relay.is_empty() {
            hosts.push(relay);
        }
        hosts
    }

    /// v4.10: turns the relay on at `url`, or off when it is empty, and saves
    /// it. Applies at once: relay.rs connects anew, and the phones that are
    /// connected do too, so they learn the address while they are at home.
    pub fn set_relay(&self, url: &str) -> Result<()> {
        let url = if url.trim().is_empty() { String::new() } else { relay::parse_url(url)? };
        let cfg = config::set_relay(&url)?;
        if self.use_relay(relay::Target::of(&cfg)) {
            eprintln!("mewo: relay {}", if url.is_empty() { "off" } else { &url });
        }
        Ok(())
    }

    /// True when `target` is not the one in use already.
    pub(crate) fn use_relay(&self, target: relay::Target) -> bool {
        let changed = self.relay.send_if_modified(|now| {
            let new = *now != target;
            if new {
                *now = target;
                self.relay_up.store(false, Ordering::SeqCst);
                lock(&self.relay_error).clear();
            }
            new
        });
        if changed {
            let _ = self.tx.send(Push::Hosts);
        }
        changed
    }

    pub fn pair_payload(&self, code: &str) -> String {
        let payload = json!({
            "v": 1,
            "id": self.config.pc_id,
            "name": self.config.name,
            "hosts": self.hosts(),
            "port": self.config.port,
            "fp": self.fp,
            "code": code,
        });
        serde_json::to_string(&payload).unwrap_or_default()
    }

    // --- devices -----------------------------------------------------------

    pub fn add_device(&self, name: &str) -> Result<Device> {
        let mut devices = lock(&self.devices);
        let mut id = random_hex(4);
        while devices.iter().any(|d| d.id == id) {
            id = random_hex(4);
        }
        let device = Device {
            id,
            name: name.to_string(),
            token: random_hex(32),
            created: now_ms(),
        };
        devices.push(device.clone());
        if let Err(e) = config::save_devices(&devices) {
            devices.pop();
            return Err(e);
        }
        Ok(device)
    }

    pub fn device_by_token(&self, token: &str) -> Option<Device> {
        if token.is_empty() {
            return None;
        }
        lock(&self.devices)
            .iter()
            .find(|d| ct_eq(d.token.as_bytes(), token.as_bytes()))
            .cloned()
    }

    pub fn token_valid(&self, token: &str) -> bool {
        self.device_by_token(token).is_some()
    }

    /// Remove a device. Ok(false) if no such id.
    pub fn revoke(&self, id: &str) -> Result<bool> {
        let mut devices = lock(&self.devices);
        let before = devices.len();
        devices.retain(|d| d.id != id);
        if devices.len() == before {
            return Ok(false);
        }
        config::save_devices(&devices)?;
        Ok(true)
    }

    pub fn device_list(&self) -> Vec<Value> {
        lock(&self.devices)
            .iter()
            .map(|d| json!({"id": d.id, "name": d.name, "created": d.created}))
            .collect()
    }

    pub fn status_json(&self) -> Value {
        let device_count = lock(&self.devices).len();
        let (session_count, listening) = {
            let sessions = lock(&self.sessions);
            (sessions.count(), sessions.listening_count())
        };
        json!({
            "ok": true,
            "pc_id": self.config.pc_id,
            "name": self.config.name,
            "port": self.config.port,
            "fp": self.fp,
            "hosts": self.hosts(),
            "devices": device_count,
            "last_id": self.last_id(),
            "connected": self.connected.load(Ordering::SeqCst),
            "relay": self.relay.borrow().url.clone(),
            // v4.10: the address that is kept while it is off.
            "relay_saved": config::saved_relay(),
            "relay_up": self.relay_up.load(Ordering::SeqCst),
            "relay_error": lock(&self.relay_error).clone(),
            "pending": self.pending_count(),
            "sessions": session_count,
            "listening": listening,
            "account": account_name(),
            // v4.18: what the user has to do on this Mac before Mewo can work, or "".
            "needs": crate::access::message(),
            "auto_continue": config::auto_continue(),
            "peers": self.peers.list().len(),
            "peers_connected": self.peers.summary().iter().filter(|p| p.get("connected").and_then(Value::as_bool).unwrap_or(false)).count(),
        })
    }
}

/// v4.2: milliseconds on a clock that only runs forward (from 1, at its first
/// use), so "a moment ago" holds when the wall clock is set or the computer
/// slept: a console that was on screen when the lid closed still is when it
/// opens, and says so again within its next poll.
fn steady_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// v4.2: true when a console said it is on screen at `seen` (steady ms, 0 =
/// never) and `now` is within the window of it.
fn console_within(seen: u64, now: u64) -> bool {
    seen != 0 && now.saturating_sub(seen) <= CONSOLE_WINDOW_MS
}

/// v4.3: `list` (newest first) cut to what one reply carries, `max_bytes`
/// of JSON. A list of an ordinary size is returned whole. From one that is
/// too heavy the messages still to send are kept before the sent ones, and
/// the newest before the oldest; the order stays.
fn outbox_fit(list: Vec<outbox::Item>, max_bytes: usize) -> Vec<outbox::Item> {
    // One more for the comma between two items.
    let sizes: Vec<usize> = list
        .iter()
        .map(|item| serde_json::to_vec(item).map(|json| json.len() + 1).unwrap_or(usize::MAX))
        .collect();
    if sizes.iter().fold(0usize, |sum, size| sum.saturating_add(*size)) <= max_bytes {
        return list;
    }
    let mut keep = vec![false; list.len()];
    let mut left = max_bytes;
    for sent in [false, true] {
        for (n, item) in list.iter().enumerate() {
            if (item.sent_at > 0) == sent && sizes[n] <= left {
                left -= sizes[n];
                keep[n] = true;
            }
        }
    }
    list.into_iter().zip(keep).filter(|(_, keep)| *keep).map(|(item, _)| item).collect()
}

pub fn run() -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting tokio runtime")?;
    rt.block_on(run_async())
}

async fn run_async() -> Result<()> {
    let config = config::load_or_create()?;
    crate::github::set_user(&config.github_user);
    config::remember_work_hours(&config);
    let identity = config::load_or_create_identity()?;
    let devices = config::load_devices();
    let store = Store::load(paths::events_file());
    let mut sessions = Sessions::load(paths::sessions_file());
    let outbox = outbox::Outbox::load(paths::outbox_file());
    if paths::restarted_since_last_start() {
        let closed = sessions.close_unfinished();
        if closed > 0 {
            eprintln!("mewo: the computer restarted: {closed} session(s) it caught at work are closed");
        }
    }
    let acceptor = server::tls_acceptor(&identity)?;

    let control_listener = control::bind()?;
    let tcp_listener = TcpListener::bind(("0.0.0.0", config.port))
        .await
        .with_context(|| format!("binding 0.0.0.0:{}", config.port))?;

    let (tx, _rx) = broadcast::channel::<Push>(BROADCAST_CAPACITY);
    let state = Arc::new(AppState {
        config: config.clone(),
        fp: identity.fp.clone(),
        devices: Mutex::new(devices),
        store: Mutex::new(store),
        requests: Mutex::new(Requests::default()),
        sessions: Mutex::new(sessions),
        outbox: Mutex::new(outbox),
        rescans: Mutex::new(HashMap::new()),
        tx,
        pair_codes: Mutex::new(HashMap::new()),
        connected: AtomicUsize::new(0),
        console_seen: AtomicU64::new(0),
        relay_up: AtomicBool::new(false),
        prs: prs::PrCache::default(),
        peers: peers::Peers::new(),
        starts: Arc::new(Mutex::new(Vec::new())),
        relay: watch::Sender::new(relay::Target::of(&config)),
        relay_error: Mutex::new(String::new()),
    });
    // v4.18: one thread goes into the projects' folders before the others: macOS may ask first.
    let mut projects = policy::workspaces_noted();
    projects.extend(state.session_list().into_iter().map(|s| s.cwd));
    crate::access::start(&projects);

    // v4.0: read Claude Code's history once now, so a phone's first look at
    // the projects does not wait for it.
    tokio::task::spawn_blocking(|| {
        let n = crate::history::all().len();
        eprintln!("mewo: {n} sessions in Claude Code's history");
    });

    eprintln!(
        "mewo: daemon started: name={} pc_id={} port={} devices={} last_id={}",
        config.name,
        config.pc_id,
        config.port,
        lock(&state.devices).len(),
        state.last_id()
    );
    eprintln!("mewo: fp={}", identity.fp);
    eprintln!("mewo: hosts={}", state.hosts().join(", "));
    eprintln!("mewo: control socket {}", paths::socket_path().display());

    let mdns_daemon = mdns::advertise(&config, &state.fp);

    tokio::spawn(control::serve(state.clone(), control_listener));
    tokio::spawn(server::serve(state.clone(), tcp_listener, acceptor));
    tokio::spawn(expire_loop(state.clone()));
    tokio::spawn(access_loop(state.clone()));
    tokio::spawn(sessions_loop(state.clone()));
    tokio::spawn(reconnect_loop(state.clone()));
    tokio::spawn(match_loop(state.clone()));
    tokio::spawn(flow_loop(state.clone()));
    tokio::spawn(peers::run(state.clone()));
    tokio::spawn(fetch_loop(state.clone()));
    tokio::spawn(plane_loop(state.clone()));
    watchdog();
    tokio::spawn(relay::run(state.clone()));

    wait_for_shutdown().await;
    eprintln!("mewo: shutting down");
    mdns::shutdown(mdns_daemon);
    let _ = std::fs::remove_file(paths::socket_path());
    Ok(())
}

/// Periodically drop phone requests nobody answered (PROTOCOL.md: 24 h),
/// and once an hour the images phones sent more than a week ago.
/// A plain thread that asks this daemon's own control socket for its
/// status every 20 s. Three misses in a row mean something inside is
/// wedged: the daemon exits and launchd starts a fresh one.
fn watchdog() {
    std::thread::Builder::new()
        .name("mewo-watchdog".to_string())
        .spawn(|| {
            let mut misses = 0u32;
            // A restart is when macOS may hold the daemon out of the user's
            // folders until it is allowed; killing it then only repeats the
            // wait. No kills in the first five minutes.
            let born = std::time::Instant::now();
            loop {
                std::thread::sleep(Duration::from_secs(20));
                let ok = control::request(&json!({"cmd": "status"}), Duration::from_secs(10)).map(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false)).unwrap_or(false);
                if ok {
                    misses = 0;
                    continue;
                }
                // v4.18: the user has to answer macOS; a restart only asks again.
                if crate::access::waiting() {
                    continue;
                }
                misses += 1;
                eprintln!("mewo: watchdog: no answer from the control socket ({misses}/3)");
                if misses >= 3 && born.elapsed() < Duration::from_secs(300) {
                    eprintln!("mewo: watchdog: still in the first minutes after a start, not restarting (is Files and Folders access allowed?)");
                    continue;
                }
                if misses >= 3 {
                    eprintln!("mewo: watchdog: restarting the daemon");
                    std::process::exit(70);
                }
            }
        })
        .ok();
}

/// v2.1: the board. Every minute, when Plane is connected, the features
/// and their items are brought in line.
async fn plane_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(plane::SYNC_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !plane::load().configured() || policy::git_blocked() {
            continue;
        }
        let feats = state.local_features();
        let r = tokio::task::spawn_blocking(move || plane::sync_once(feats)).await;
        match r {
            Ok(Err(e)) => {
                eprintln!("mewo: plane: {e}");
                plane::record_error(&e);
            }
            Ok(Ok(n)) if n > 0 => eprintln!("mewo: plane: {n} item(s) updated"),
            _ => {}
        }
    }
}

/// v2.0: `git fetch` on every workspace every 90 s, so each feature's
/// ahead/behind against the remote is current.
async fn fetch_loop(_state: Arc<AppState>) {
    let mut tick = tokio::time::interval(Duration::from_secs(90));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if policy::git_blocked() {
            continue;
        }
        for ws in policy::workspaces() {
            let _ = tokio::task::spawn_blocking(move || policy::fetch(&ws)).await;
        }
    }
}

/// v1.8: autopilot. Every half minute, each feature with it on gets its
/// next action done: a session started, signatures asked for (once a
/// day per role), the design exported, the release recorded.
async fn flow_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if policy::git_blocked() {
            continue;
        }
        let sessions = state.session_list();
        let mut building = false;
        for ws in policy::workspaces() {
            let ws2 = ws.clone();
            let feats = match tokio::time::timeout(Duration::from_secs(12), tokio::task::spawn_blocking(move || policy::features(&ws2))).await {
                Ok(Ok(f)) => f,
                _ => continue,
            };
            for mut f in feats {
                let mut st = flow::get(&ws, &f.key);
                // v2.7: a pause that is over turns the build back on.
                if !st.build_auto && st.build_resume_at != 0 && now_ms() >= st.build_resume_at {
                    st = flow::update(&ws, &f.key, |x| {
                        x.build_auto = true;
                        x.build_resume_at = 0;
                        x.note("Build resumed as scheduled");
                    });
                    flow::journal(&ws, &f.key, "build", "Build resumed as scheduled", Vec::new(), "", true, json!({"prev": false, "on": true}));
                }
                // Windows can be left to close after the build is over or paused.
                let tidy = f.plan.is_some() && crate::tidy::wanted(&st);
                if !st.autopilot && !st.build_auto && !tidy {
                    continue;
                }
                let mut prs: Vec<Value> = Vec::new();
                let mut known = true;
                for repo in &f.fetched_repos {
                    let dir = ws.join(repo).to_string_lossy().into_owned();
                    prs.extend(state.prs.list_base(&dir, &f.branch).await);
                    known &= state.prs.knows_base(&dir, &f.branch);
                }
                policy::enrich(&mut f, &sessions, &prs);
                // Before the build autopilot writes over the plan's Blocked.
                crate::tidy::see_blocked(&ws, &f, &st);
                if tidy {
                    crate::tidy::tick(&ws, &f, &st);
                }
                if st.build_auto && f.plan.is_some() {
                    building = true;
                    build_tick(state.clone(), &ws, &f, &st, &sessions, known).await;
                }
                if !st.autopilot {
                    continue;
                }
                let a = flow::next_action(&ws, &f, &st, &sessions);
                if a.kind == "start" {
                    // The flow's autopilot never starts a build session: only
                    // "Build everything" / "Build with me" (the build
                    // autopilot) or a START you click does.
                    continue;
                }
                if !a.auto {
                    continue;
                }
                if a.kind == "ask" || a.kind == "estimates" {
                    let day = 24 * 60 * 60 * 1000;
                    let key = |role: &str| format!("{}|{role}", if a.kind == "ask" { a.gate.clone() } else { "estimate".to_string() });
                    let pending: Vec<String> = a.roles.iter().filter(|r| st.asked.get(&key(r)).map(|t| now_ms().saturating_sub(*t) > day).unwrap_or(true)).cloned().collect();
                    if pending.is_empty() {
                        continue;
                    }
                    let mut a2 = a.clone();
                    a2.roles = pending;
                    let state2 = state.clone();
                    let ws2 = ws.clone();
                    let f2 = f.clone();
                    let _ = tokio::task::spawn_blocking(move || state2.flow_execute(&ws2, &f2, Some(a2), "autopilot")).await;
                    continue;
                }
                let state2 = state.clone();
                let ws2 = ws.clone();
                let f2 = f.clone();
                let r = tokio::task::spawn_blocking(move || state2.flow_execute(&ws2, &f2, Some(a), "autopilot")).await.unwrap_or(Value::Null);
                if r.get("ok").and_then(Value::as_bool) == Some(false) {
                    let err = r.get("error").and_then(Value::as_str).unwrap_or("").to_string();
                    flow::update(&ws, &f.key, |st| st.note(format!("Autopilot could not continue: {err}")));
                }
            }
        }
        runner::keep_awake(building);
    }
}

/// v2.6: one pass of the build autopilot for a feature: plan statuses
/// follow GitHub, open pull requests get a reviewer session, a session
/// without a pull request is reminded, run again, then handed to a
/// person, and ready sessions start, so many at a time.
/// `known`: GitHub's pull requests were read. Until then (Mewo just started,
/// no internet) a session that ran before is not started again: it may be
/// merged, and the working copy's plan may be too old to say so (v4.20).
async fn build_tick(state: Arc<AppState>, ws: &Path, f: &policy::Feature, st: &flow::FlowState, sessions: &[Session], known: bool) {
    let Some(plan) = &f.plan else { return };
    // Nothing can run headless: stop, say why, once.
    if let Err(e) = runner::ready() {
        flow::update(ws, &f.key, |x| {
            x.build_auto = false;
            x.note(format!("Build autopilot stopped: {e}"));
        });
        let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: the build autopilot stopped. {e}", f.app, f.slug), detail: format!("{}|build", f.key), ..Event::default() }, &Meta::default());
        return;
    }
    let now = now_ms();
    let min = 60 * 1000u64;
    let parallel = if st.build_parallel == 0 { 2 } else { st.build_parallel } as usize;
    // v3.3: sessions resumed on purpose count their attempts from here.
    if !st.attempts_reset.is_empty() {
        let bases: Vec<(u32, u32)> = plan.sessions.iter().filter(|s| st.attempts_reset.contains(&s.n)).map(|s| (s.n, s.attempts)).collect();
        flow::update(ws, &f.key, |x| {
            for (n, a) in &bases {
                x.attempts_base.insert(*n, *a);
            }
            x.attempts_reset.clear();
        });
    }
    let tries = |s: &policy::PlanSession| s.attempts.saturating_sub(if st.attempts_reset.contains(&s.n) { s.attempts } else { st.attempts_base.get(&s.n).copied().unwrap_or(0) });
    // v3.3: held sessions never start; the run's order comes first, then the plan's.
    let held = |n: u32| st.build_hold.contains(&n);
    // v4.11: the same, read again right before something starts: `st` is
    // from the start of this look, and a cancel holds a session back before
    // it ends it.
    let held_now = |n: u32| flow::get(ws, &f.key).build_hold.contains(&n);
    let mut ordered: Vec<&policy::PlanSession> = plan.sessions.iter().collect();
    ordered.sort_by_key(|s| st.build_order.iter().position(|n| *n == s.n).unwrap_or(usize::MAX));
    // Work hours: outside them, statuses still follow GitHub, but nothing starts.
    let (hours, days) = config::work_hours();
    let working_hours = crate::clock::within(&hours, &days);
    {
        static NOTED: std::sync::Mutex<Vec<(String, bool)>> = std::sync::Mutex::new(Vec::new());
        let mut noted = NOTED.lock().unwrap_or_else(|p| p.into_inner());
        let was = noted.iter().find(|(k, _)| *k == f.key).map(|(_, w)| *w);
        if was != Some(working_hours) {
            noted.retain(|(k, _)| *k != f.key);
            noted.push((f.key.clone(), working_hours));
            if was.is_some() {
                flow::update(ws, &f.key, |x| x.note(if working_hours { "Work hours: starting sessions again" } else { "Work hours over: what runs finishes, nothing new starts" }));
            }
        }
    }
    // v4.17: a session is still open in its worktree (it can wait for the
    // user, merged or not), or another one is: the folder stays under it.
    let in_use = |s: &policy::PlanSession| {
        let tree = policy::worktree_path(ws, &s.repo, &format!("S{}", s.n));
        st.runs.iter().any(|r| r.step == 9 && r.pid != 0 && Path::new(&r.folder) == tree && runner::alive(r.pid)) || sessions.iter().any(|x| Path::new(&x.cwd).starts_with(&tree) && (x.state != "ended" || crate::desk::opening(&x.id)))
    };
    // Statuses in the plan follow what GitHub says. Only the status word
    // counts ("Merged: <link>" is merged): the sessions record their own, and
    // the daemon corrects one only when the word is wrong, as a commit.
    for s in &plan.sessions {
        let want = policy::status_to_write(&s.status, &s.effective);
        if let Some(w) = want {
            let (ws2, key, n, pr) = (ws.to_path_buf(), f.key.clone(), s.n, s.pr_url.clone());
            let _ = tokio::task::spawn_blocking(move || policy::follow_plan_status(&ws2, &key, n, w, &pr)).await;
            if w == "Merged" && !s.repo.is_empty() && !in_use(s) {
                // Its worktrees are done with.
                let (ws3, repo, n) = (ws.to_path_buf(), s.repo.clone(), s.n);
                let _ = tokio::task::spawn_blocking(move || {
                    policy::remove_worktree(&ws3, &repo, &format!("S{n}"));
                    policy::remove_worktree(&ws3, &repo, &format!("S{n}-review"));
                })
                .await;
            }
        }
    }
    // Worktrees of merged sessions go, whenever they are still there (2.3 GB each on the backend).
    {
        let ws3 = ws.to_path_buf();
        let gone: Vec<(String, u32)> = plan.sessions.iter().filter(|s| s.effective == "merged" && !s.repo.is_empty() && !in_use(s)).map(|s| (s.repo.clone(), s.n)).collect();
        let _ = tokio::task::spawn_blocking(move || {
            for (repo, n) in gone {
                let name = format!("{}-S{n}", repo.rsplit('/').next().unwrap_or(&repo));
                if ws3.join("code").join(".worktrees").join(&name).exists() || ws3.join("code").join(".worktrees").join(format!("{name}-review")).exists() {
                    policy::remove_worktree(&ws3, &repo, &format!("S{n}"));
                    policy::remove_worktree(&ws3, &repo, &format!("S{n}-review"));
                }
            }
        })
        .await;
    }
    // Sessions the hooks still call working whose headless process is gone.
    {
        // The run a session belongs to: the one that was the plan session's latest when it last moved
        // (an earlier attempt is gone even while a later one runs).
        let pid_of = |n: u32, at: u64| {
            let mine = |r: &&flow::Run| r.step == 9 && r.note == n.to_string();
            st.runs.iter().rev().filter(mine).find(|r| r.started <= at + 60_000).or_else(|| st.runs.iter().rev().find(mine)).map(|r| r.pid).unwrap_or(0)
        };
        let review_pid_of = |n: u32| st.history.iter().rev().find(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(n as u64)).and_then(|j| j.data.get("pid").and_then(Value::as_u64)).unwrap_or(0) as u32;
        for x in sessions.iter().filter(|x| x.feature == f.key && matches!(x.state.as_str(), "working" | "waiting")) {
            let quiet = now.saturating_sub(x.last_ts);
            let dead_run = x.plan_session != 0 && { let p = pid_of(x.plan_session, x.last_ts); p != 0 && !runner::alive(p) };
            let review_n = x.cwd.rsplit('/').next().and_then(|d| d.strip_suffix("-review")).and_then(|d| d.rsplit("-S").next()).and_then(|n| n.parse::<u32>().ok());
            let dead_review = review_n.map(|n| { let p = review_pid_of(n); p != 0 && !runner::alive(p) }).unwrap_or(false);
            // v4.4: not while it is open somewhere else (VS Code) after its own window closed.
            let elsewhere = lock(&state.sessions).is_running(&x.id);
            if ((dead_run || dead_review) && !elsewhere && quiet > 3 * min) || (x.state == "working" && x.agents == 0 && quiet > 90 * min) {
                let update = lock(&state.sessions).mark_idle(&x.id);
                state.push_session(update);
            }
        }
    }
    // Every session merged: the build is done.
    if !plan.sessions.is_empty() && plan.sessions.iter().all(|s| s.effective == "merged") {
        flow::update(ws, &f.key, |x| {
            x.build_auto = false;
            x.note("Build done: every session merged");
        });
        flow::journal(ws, &f.key, "build_done", &format!("Build done: {} sessions merged", plan.sessions.len()), Vec::new(), "", false, Value::Null);
        let _ = state.emit(
            Event { kind: "finished".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("Build done for {} / {}: all {} sessions merged. Next: staging.", f.app, f.slug, plan.sessions.len()), detail: format!("{}|build", f.key), ..Event::default() },
            &Meta::default(),
        );
        return;
    }
    if !working_hours {
        return;
    }
    // Merge on pass (v2.9): a pull request whose review ended with PASS is
    // merged by the daemon itself, on your setting. Never one of a session
    // that is blocked, or whose review says that the merge waits.
    // Nor of a held one (v4.11).
    if st.build_merge_on_pass {
        for s in plan.sessions.iter().filter(|s| s.effective == "review" && !s.pr_url.is_empty() && !held_now(s.n)) {
            let Some(started) = st.reviews.get(&s.n).copied() else { continue };
            let review_pid = st.history.iter().rev().find(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(s.n as u64)).and_then(|j| j.data.get("pid").and_then(Value::as_u64)).unwrap_or(0) as u32;
            if review_pid != 0 && runner::alive(review_pid) {
                continue; // still reviewing
            }
            if st.history.iter().any(|j| (j.kind == "merge" || j.kind == "merge_failed") && j.data.get("pr").and_then(Value::as_str) == Some(s.pr_url.as_str()) && j.ts >= started) {
                continue; // dealt with after this review
            }
            let (log, _) = control::run_log_tail(&format!("{}-S{}-", f.slug, s.n), true, usize::MAX);
            let verdict = log.lines().rev().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("[next]:")).next().unwrap_or("").to_ascii_uppercase();
            if verdict != "PASS" {
                continue;
            }
            let (ws2, key, mut s2) = (ws.to_path_buf(), f.key.clone(), s.clone());
            let told: Vec<String> = st.history.iter().filter(|j| j.kind == "merge_held" && j.ts >= started && j.data.get("session").and_then(Value::as_u64) == Some(s.n as u64)).filter_map(|j| Some(j.data.get("why")?.as_str()?.to_string())).collect();
            let state2 = state.clone();
            let held = tokio::task::spawn_blocking(move || {
                // Read again: this tick may just have seen the plan's Blocked.
                let run = flow::get(&ws2, &key).runs.iter().rev().find(|r| r.step == 9 && r.note == s2.n.to_string()).cloned();
                // Its session ran on another PC: no conversation here to ask either.
                let at = run.as_ref().map(|r| r.blocked_at).filter(|at| *at != 0 || run.as_ref().is_some_and(|r| !r.folder.is_empty()));
                let lets = reports::review_lets_merge(&log, s2.n);
                let waits = |s: &policy::PlanSession| merge_waits(s, lets, at, || run.as_ref().and_then(|r| reports::word_of_run(&key, r)));
                let why = waits(&s2);
                if why.is_some_and(|w| told.iter().any(|t| t == w)) {
                    return Hold::Told; // looked at again each time, said once
                }
                // The list can be minutes old, and the review may have merged it itself.
                match prs::pr_now(&s2.folder, &s2.pr_url) {
                    Ok(v) if v["state"] == "OPEN" => s2.pr_draft = v["isDraft"] == true,
                    Ok(v) => {
                        if v["state"] == "MERGED" {
                            state2.prs.merged(&s2.pr_url);
                        }
                        return Hold::Told;
                    }
                    Err(_) => return Hold::Told, // asked again next time
                }
                match waits(&s2) {
                    Some(w) if told.iter().any(|t| t == w) => Hold::Told,
                    Some(w) => Hold::Why(w),
                    None => Hold::No,
                }
            })
            .await
            .unwrap_or(Hold::Told);
            match held {
                Hold::No => {}
                Hold::Told => continue,
                Hold::Why(why) => {
                    let text = format!("Session {} passed its review but is not merged: {why}", s.n);
                    flow::update(ws, &f.key, |x| x.note(text.clone()));
                    flow::journal(ws, &f.key, "merge_held", &text, Vec::new(), "", false, json!({"session": s.n, "pr": s.pr_url, "why": why}));
                    let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: session {} passed its review but is not merged: {why}. {}", f.app, f.slug, s.n, s.pr_url), detail: format!("{}|session|{}", f.key, s.n), ..Event::default() }, &Meta::default());
                    continue;
                }
            }
            if held_now(s.n) {
                continue;
            }
            let (folder, url) = (s.folder.clone(), s.pr_url.clone());
            let merged = tokio::task::spawn_blocking(move || prs::merge_pr(&folder, &url)).await.unwrap_or_else(|e| Err(e.to_string()));
            match merged {
                Ok(_) => {
                    flow::update(ws, &f.key, |x| x.note(format!("Session {} merged on pass: {}", s.n, s.pr_url)));
                    flow::journal(ws, &f.key, "merge", &format!("Session {} merged on the review's PASS", s.n), Vec::new(), "", false, json!({"session": s.n, "pr": s.pr_url}));
                }
                Err(e) => {
                    flow::update(ws, &f.key, |x| x.note(format!("Session {}: the review passed but the merge failed: {e}", s.n)));
                    flow::journal(ws, &f.key, "merge_failed", &format!("Session {}: merge failed after PASS", s.n), Vec::new(), "", false, json!({"session": s.n, "pr": s.pr_url, "error": e}));
                    let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: session {} passed review but could not be merged: {e}", f.app, f.slug, s.n), detail: format!("{}|session|{}", f.key, s.n), ..Event::default() }, &Meta::default());
                }
            }
            return;
        }
    }
    let review_alive = |n: u32| {
        let pid = st.history.iter().rev().find(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(n as u64)).and_then(|j| j.data.get("pid").and_then(Value::as_u64)).unwrap_or(0) as u32;
        pid != 0 && runner::alive(pid)
    };
    // Pull requests open: a reviewer session for each, that merges.
    // Not for a held one (v4.11): cancelled by hand, its pull request is the user's.
    if !st.build_no_review {
        for s in plan.sessions.iter().filter(|s| s.effective == "review" && !s.pr_url.is_empty() && !held(s.n)) {
            // Its own session is still at work: it merges the pull request itself.
            if sessions.iter().any(|x| x.feature == f.key && x.plan_session == s.n && (x.state == "working" || x.retrying)) {
                continue;
            }
            let started = st.reviews.get(&s.n).copied().unwrap_or(0);
            // v4.20: it passed, and the owner merges: said once, and not reviewed again.
            if !st.build_merge_on_pass && started > 0 && !review_alive(s.n) {
                let (slug, n) = (f.slug.clone(), s.n);
                let passed = tokio::task::spawn_blocking(move || reports::review_lets_merge(&control::run_log_tail(&format!("{slug}-S{n}-"), true, usize::MAX).0, n)).await.unwrap_or(false);
                if passed {
                    if !st.history.iter().any(|j| j.kind == "merge_yours" && j.ts >= started && j.data.get("pr").and_then(Value::as_str) == Some(s.pr_url.as_str())) {
                        let text = format!("Session {} passed its review and waits for you to merge it", s.n);
                        flow::update(ws, &f.key, |x| x.note(text.clone()));
                        flow::journal(ws, &f.key, "merge_yours", &text, Vec::new(), "", false, json!({"session": s.n, "pr": s.pr_url}));
                        let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: session {} passed its review and waits for you to merge it: {}", f.app, f.slug, s.n, s.pr_url), detail: format!("{}|session|{}", f.key, s.n), ..Event::default() }, &Meta::default());
                    }
                    continue;
                }
            }
            if started > 0 && now.saturating_sub(started) < 3 * 60 * min {
                continue;
            }
            // v4.6: the last review, or the run that builds it (it merges
            // the pull request itself), may still wait for the internet.
            // An idle window does not: one opened again by hand (v4.11).
            let builds = || st.runs.iter().rev().find(|r| r.step == 9 && r.note == s.n.to_string()).is_some_and(|r| crate::tidy::at_work(r.pid));
            if config::auto_continue() && (review_alive(s.n) || (!st.build_attended && builds())) {
                continue;
            }
            let tries = st.history.iter().filter(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(s.n as u64)).count();
            if tries >= 2 {
                // Two reviews did not merge it: a person decides. Said once.
                if !st.history.iter().any(|j| j.kind == "review_stuck" && j.data.get("session").and_then(Value::as_u64) == Some(s.n as u64)) {
                    flow::journal(ws, &f.key, "review_stuck", &format!("Session {}: the pull request did not merge after two reviews", s.n), Vec::new(), "", false, json!({"session": s.n, "pr": s.pr_url}));
                    let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: session {} did not merge after two reviews. A person decides: {}", f.app, f.slug, s.n, s.pr_url), detail: format!("{}|session|{}", f.key, s.n), ..Event::default() }, &Meta::default());
                }
                continue;
            }
            let mut prompt = review_prompt(f, s, st.build_merge_on_pass);
            let mut folder = s.folder.clone();
            if !s.repo.is_empty() && !s.pr_url.is_empty() {
                // The pull request's branch, in a worktree of its own.
                let head = prs::pr_head(&s.folder, &s.pr_url).unwrap_or_default();
                if !head.is_empty() {
                    let (ws2, repo, n, head2, base) = (ws.to_path_buf(), s.repo.clone(), s.n, head.clone(), f.branch.clone());
                    match tokio::task::spawn_blocking(move || policy::worktree_for(&ws2, &repo, &format!("S{n}-review"), &head2, &base)).await {
                        Ok(Ok(wt)) => {
                            prompt = format!("You review in your own git worktree of {} at {} , on the pull request's branch {head}; other sessions work in other worktrees at the same time. The workspace root (torch-main, with context/, app-notebooks/ and code/) is {}. Push fixes to that branch. {prompt}", s.repo, wt.display(), ws.display());
                            folder = wt.to_string_lossy().into_owned();
                        }
                        Ok(Err(e)) => {
                            flow::update(ws, &f.key, |x| x.note(format!("Review of session {}: {e}; reviewing in the repository itself", s.n)));
                        }
                        Err(_) => {}
                    }
                }
            }
            if held_now(s.n) {
                continue;
            }
            match runner::spawn(&folder, &prompt, None, &format!("{}-S{}-review", f.slug, s.n)) {
                Ok(pid) => {
                    flow::update(ws, &f.key, |x| {
                        x.reviews.insert(s.n, now);
                        x.note(format!("Review of session {} started (headless, pid {pid})", s.n));
                    });
                    flow::journal(ws, &f.key, "review", &format!("Review of session {} started", s.n), Vec::new(), "", false, json!({"session": s.n, "pr": s.pr_url, "pid": pid}));
                }
                Err(e) => {
                    flow::update(ws, &f.key, |x| x.note(format!("Could not start the review of session {}: {e}", s.n)));
                }
            }
            // One session a tick: Claude Desktop takes a moment to open one.
            return;
        }
    }
    // Sessions that ran and have no pull request: remind, run again, then a person.
    for s in ordered.iter().copied().filter(|s| known && s.effective == "progress" && s.pr_url.is_empty() && s.pr.is_empty() && !held(s.n)) {
        let lives: Vec<&Session> = sessions.iter().filter(|x| x.feature == f.key && x.plan_session == s.n).collect();
        let last = st.runs.iter().rev().find(|r| r.step == 9 && r.note == s.n.to_string());
        let last_run = last.map(|r| r.started).unwrap_or(0);
        let pid = last.map(|r| r.pid).unwrap_or(0);
        let headless_ended = pid != 0 && !runner::alive(pid);
        if headless_ended {
            // The process is gone and GitHub shows no pull request: two minutes for it to appear, then it counts as stopped.
            if now.saturating_sub(last_run) < 2 * min {
                continue;
            }
        } else if pid != 0 {
            continue; // still running
        } else if now.saturating_sub(last_run) < 15 * min {
            continue;
        }
        if lives.iter().any(|x| matches!(x.state.as_str(), "working" | "waiting") || x.retrying) {
            continue; // busy, or asking you: the phone has the question; or waiting for the internet (v4.6)
        }
        // v4.11: its conversation goes on in a window that was opened again by hand.
        if headless_ended && lives.iter().any(|x| lock(&state.sessions).is_running(&x.id) && tokio::task::block_in_place(|| crate::reports::stands(&x.id, &f.key, s.n, last_run)).is_some_and(|d| d.own)) {
            continue;
        }
        let latest = lives.iter().map(|x| x.last_ts).max().unwrap_or(last_run);
        let nudged = st.nudged.get(&s.n).copied().unwrap_or(0);
        let finished: Option<&Session> = lives.iter().filter(|x| x.state == "finished").max_by_key(|x| x.last_ts).copied();
        if let (Some(fin), 0, false) = (finished, nudged, headless_ended) {
            if now.saturating_sub(latest) > 15 * min {
                let text = format!("Session {} of the plan has no pull request yet. Finish the done-when checks of session {} in {}/SESSION_PLAN.md, open the pull request using context/templates/PULL_REQUEST.md with the self-check ticked, and say DONE. If something blocks you, say BLOCKED and why.", s.n, s.n, f.dir);
                let _ = state.send_message(&fin.id, &text, &format!("build-{now}"), Vec::new()).await;
                flow::update(ws, &f.key, |x| {
                    x.nudged.insert(s.n, now);
                    x.note(format!("Reminded session {} to open its pull request", s.n));
                });
            }
            continue;
        }
        let gone = headless_ended || lives.is_empty() || lives.iter().all(|x| x.state == "ended");
        let reminded_in_vain = nudged > 0 && now.saturating_sub(nudged) > 30 * min;
        if !(gone || reminded_in_vain) {
            continue;
        }
        if held_now(s.n) {
            continue;
        }
        if tries(s) < 3 {
            let attempt = tries(s) + 1;
            let prompt = format!("{}\n\n(Attempt {attempt} of this session: the earlier one stopped without a pull request. Continue from the branch as it is, do not redo what is done{}.)", s.prompt, if attempt >= 3 && st.build_model.is_empty() { "; policy 9.1: run this attempt one tier up" } else { "" });
            let tier = if attempt >= 3 { s.tier.saturating_sub(1).max(1) } else { s.tier };
            if let Err(e) = start_build_session(&state, ws, f, s, &prompt, tier, &format!("Start session {} again", s.n), st.build_attended).await {
                flow::update(ws, &f.key, |x| x.note(format!("Could not run session {} again: {e}", s.n)));
            } else {
                flow::update(ws, &f.key, |x| {
                    x.nudged.remove(&s.n);
                });
            }
        } else {
            let (ws2, key, n) = (ws.to_path_buf(), f.key.clone(), s.n);
            let _ = tokio::task::spawn_blocking(move || policy::set_plan_status(&ws2, &key, n, &format!("Blocked: {}", policy::NO_PULL_REQUEST), "")).await;
            flow::journal(ws, &f.key, "blocked", &format!("Session {} blocked: three attempts without a pull request", s.n), Vec::new(), "", false, json!({"session": s.n}));
            let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: session {} is blocked after three attempts without a pull request. A person decides.", f.app, f.slug, s.n), detail: format!("{}|session|{}", f.key, s.n), ..Event::default() }, &Meta::default());
        }
        return;
    }
    // v4.18: a session without a prompt cannot start: said once, not passed over in silence.
    let missing = flow::without_prompt(plan, &st.build_hold);
    if missing != st.prompt_told {
        flow::update(ws, &f.key, |x| x.prompt_told = missing.clone());
        if missing.iter().any(|n| !st.prompt_told.contains(n)) {
            let text = flow::no_prompt_text(&missing);
            flow::update(ws, &f.key, |x| x.note(text.clone()));
            let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: {text}", f.app, f.slug), detail: format!("{}|session|{}", f.key, missing[0]), ..Event::default() }, &Meta::default());
        }
    }
    // Ready sessions start, so many at a time, one a tick.
    let last_of = |n: u32| st.runs.iter().rev().find(|r| r.step == 9 && r.note == n.to_string());
    // A headless start gets 15 minutes to show up; a Desktop start (no pid) waits for a person, so only 3.
    let fresh = |n: u32| last_of(n).map(|r| now.saturating_sub(r.started) < if r.pid != 0 { 15 * min } else { 3 * min }).unwrap_or(false);
    let live = |n: u32| last_of(n).map(|r| r.pid != 0 && runner::alive(r.pid)).unwrap_or(false);
    // Counts against "at a time": a live headless run, a fresh start, or a
    // session the hooks still call running (unless its headless process is
    // gone: a Stop event lost in a daemon restart). Merged sessions never.
    let hook_running = |s: &policy::PlanSession| s.running && last_of(s.n).map(|r| r.pid == 0 || runner::alive(r.pid)).unwrap_or(true);
    // A window you watch stays open after its pull request: from then on it holds no slot.
    // Nor does one that was opened again by hand, once it is idle (v4.11).
    let works = |s: &policy::PlanSession| if matches!(s.effective.as_str(), "review" | "blocked") { last_of(s.n).is_some_and(|r| crate::tidy::at_work(r.pid)) } else { live(s.n) };
    let active = |s: &policy::PlanSession| s.effective != "merged" && (hook_running(s) || (works(s) && !(st.build_attended && s.effective == "review")) || (s.effective == "progress" && fresh(s.n)));
    let busy = plan.sessions.iter().filter(|s| active(s)).count();
    if busy >= parallel {
        return;
    }
    // Every session runs in its own worktree, so the only limit is `parallel`.
    if let Some(s) = ordered.iter().copied().find(|s| s.effective == "ready" && !s.prompt.is_empty() && (known || last_of(s.n).is_none()) && !fresh(s.n) && !live(s.n) && !held(s.n) && !held_now(s.n)) {
        if let Err(e) = start_build_session(&state, ws, f, s, &s.prompt, s.tier, &format!("Start session {}", s.n), st.build_attended).await {
            flow::update(ws, &f.key, |x| x.note(format!("Could not start session {}: {e}", s.n)));
        }
    }
}

/// A plan session started by the build autopilot, headless or, with
/// `attended` ("Build with me"), in a terminal window you watch: the plan
/// says In progress, the run is remembered with its pid, History gets the
/// start.
pub(crate) async fn start_build_session(state: &AppState, ws: &Path, f: &policy::Feature, s: &policy::PlanSession, prompt: &str, tier: u8, title: &str, attended: bool) -> Result<u32, String> {
    // v4.20: the owner lifts a hold, in the plan: neither the autopilot nor START goes over it.
    if policy::on_hold(&s.status) {
        return Err(format!("Session {} is on hold in the plan. To lift the hold, set its Status there to Not started", s.n));
    }
    // The repository on the feature branch first (policy 7.2). In a second folder
    // of the workspace the code folders are empty until the first session needs one.
    let first = policy::main_checkout(ws);
    let in_repo = !s.repo.is_empty() && (first.is_some() || s.folder != ws.to_string_lossy());
    if in_repo {
        let (ws2, repo, branch, from) = (ws.to_path_buf(), s.repo.clone(), f.branch.clone(), f.plan.as_ref().map(|p| p.made_from.clone()).unwrap_or_default());
        let done = tokio::task::spawn_blocking(move || policy::ready_repo(&ws2, &repo, &branch, &from)).await.map_err(|e| e.to_string())??;
        if done != policy::READY {
            flow::update(ws, &f.key, |x| x.note(format!("{}: {done}", s.repo)));
        }
    }
    // Its own worktree on its own branch, so sessions of one repository run side by side.
    let mut folder = s.folder.clone();
    let mut prompt = prompt.to_string();
    let mut run_branch = f.branch.clone();
    if in_repo {
        let branch = format!("{}-s{}", f.branch, s.n);
        run_branch = branch.clone();
        let (ws2, repo, n, b2, base) = (ws.to_path_buf(), s.repo.clone(), s.n, branch.clone(), f.branch.clone());
        let wt = tokio::task::spawn_blocking(move || policy::worktree_for(&ws2, &repo, &format!("S{n}"), &b2, &base)).await.map_err(|e| e.to_string())??;
        let who = if attended {
            "Someone is watching this session in its window: where the brief says to ask, or to run grill-me, ask, and wait for the answer.".to_string()
        } else {
            format!("It runs unattended: nobody is there to answer a question tonight. Where the brief says to ask, or to run grill-me, take the most reasonable reading, write the choice and its reason into app-notebooks/{}/features/{}/OPEN_QUESTIONS.md with you as owner, and continue; stop without a pull request only for a blocker you truly cannot work around, and say exactly what it is.", f.app, f.slug)
        };
        prompt = format!("This session runs in its own git worktree of {} at {} , on branch {branch} made from {}; other sessions work in other worktrees of the same repository at the same time. The workspace root (torch-main, with context/, app-notebooks/ and code/) is {}; paths in the brief that start with code/{}/ mean this worktree.{} Commit on {branch} and open the pull request into {}. {who}\n\n{prompt}", s.repo, wt.display(), f.branch, ws.display(), s.repo.trim_start_matches("code/"), first.map(|first| second_folder(ws, &first, &s.repo)).unwrap_or_default(), f.branch);
        folder = wt.to_string_lossy().into_owned();
    }
    // The builder merges its own pull request (policy V1.5): the session
    // does not stop at "in review" and wait for another one.
    // v4.20: only when the owner lets Mewo merge.
    let st = flow::get(ws, &f.key);
    prompt = format!("{prompt}\n\n{}", if st.build_merge_on_pass { own_merge(&f.branch, s.n) } else { owner_merges(&f.branch, s.n) });
    // v3.3: what this run of the build tells every session after its prompt.
    let note = st.build_note;
    if !note.trim().is_empty() {
        prompt = format!("{prompt}\n\n{}", note.trim());
    }
    let tag = format!("{}-S{}", f.slug, s.n);
    // The model picked for this feature, else the tier's.
    let model = runner::pick_model(&st.build_model, tier);
    let pid = if attended {
        // What the session's window shows in its header.
        let info = json!({
            "title": format!("Session {} · {}", s.n, f.slug),
            // Claude Code's own name for the session: the window's title, its list, the phone.
            "name": crate::sessions::plan_title(&short_goal(&s.goal), s.n),
            "n": s.n,
            "goal": s.goal,
            "feature": f.key,
            "workspace": ws.to_string_lossy(),
            "branch": run_branch,
            "model_label": format!("TIER {tier} · {}", model.unwrap_or("default model").to_uppercase()),
        });
        let (folder2, prompt2) = (folder.clone(), prompt.clone());
        tokio::task::spawn_blocking(move || runner::spawn_visible(&folder2, &prompt2, model, &tag, info)).await.map_err(|e| e.to_string())??
    } else {
        runner::spawn(&folder, &prompt, model, &tag)?
    };
    let (ws2, key, n) = (ws.to_path_buf(), f.key.clone(), s.n);
    let _ = tokio::task::spawn_blocking(move || policy::set_plan_status(&ws2, &key, n, "In progress", "")).await;
    let started = now_ms();
    flow::update(ws, &f.key, |x| {
        x.runs.push(flow::Run { step: 9, started, note: s.n.to_string(), pid, folder: folder.clone(), blocked_at: 0 });
        x.note(format!("{title} ({}, pid {pid}, {})", if attended { "in a window" } else { "headless" }, folder.rsplit('/').next().unwrap_or("")));
    });
    flow::journal(ws, &f.key, "start", &format!("{title}: {}", s.goal), Vec::new(), "", true, json!({"started": started, "session": s.n, "step": 9, "pid": pid, "headless": !attended, "folder": folder}));
    let _ = state;
    Ok(pid)
}

/// v4.20: what a session in a second folder of the workspace is told beside
/// where it is: its brief may be written for someone who starts in the first.
fn second_folder(ws: &Path, first: &Path, repo: &str) -> String {
    let name = repo.trim_start_matches("code/");
    let root = ws.strip_prefix(first).ok().map(|p| format!(" So does a path that starts with {}/: it means the workspace root.", p.display())).unwrap_or_default();
    format!("{root} Where the brief or the plan names or has you make another folder or branch of {name} for this work (such as code/.worktrees/{name}-…), this worktree and its branch are it: make no other. {}/{repo} belongs to another branch, and its owner works there: change nothing in it and never switch its branch.", first.display())
}

/// A plan session's goal, short enough for a window's title.
fn short_goal(goal: &str) -> String {
    let goal = goal.split_whitespace().collect::<Vec<_>>().join(" ");
    if goal.chars().count() <= 60 {
        return goal;
    }
    let cut: String = goal.chars().take(60).collect();
    let cut = cut.rsplit_once(' ').map(|(a, _)| a).unwrap_or(&cut);
    format!("{}…", cut.trim_end_matches([',', ':', ';', '.']))
}

/// What every build session is told about its pull request: it checks and
/// merges it itself, and only then is done.
pub fn own_merge(branch: &str, n: u32) -> String {
    format!("Your pull request does not wait for a review: nobody else reads it (TORCH Agentic Development Policy V1.5), you are the builder and you merge it yourself. Once it is open: read your whole diff, run the repository's lint, type check and full test suite, run Checklist F and the \"Before merging\" list of context/templates/PULL_REQUEST.md, tick them in the pull request's description, and merge it with `gh pr merge <number> --squash` into {branch}; never into main. When something does not hold: fix it, push, check again, then merge. Then set this session's Status in SESSION_PLAN.md to Merged with the pull request's link, and end. Only when it truly cannot be fixed in this session: mark the pull request as a draft, leave a comment that lists what blocks it, and start your closing report with \"Session {n} BLOCKED\". When nothing blocks you any more, start that reply with \"Session {n} UNBLOCKED\" (or make it the closing report of a merged session), and correct the Status and the pull request's draft mark if it is not merged: until you do, this window stays open and Mewo does not merge it.\n\n{}", build_report(n))
}

/// v4.20: the same while "Merge on pass" is off: the pull request stays open
/// for the owner.
pub fn owner_merges(branch: &str, n: u32) -> String {
    format!("Do not merge your pull request, also where the brief or the repository's rules say that the builder does: the owner merges it. Never run `gh pr merge`, unless the owner tells you to in this window. Once it is open, into {branch}, never into main: read your whole diff, run the repository's lint, type check and full test suite, run Checklist F and the \"Before merging\" list of context/templates/PULL_REQUEST.md, and tick them in the pull request's description. When something does not hold: fix it, push, check again. Then set this session's Status in SESSION_PLAN.md to In review with the pull request's link, and end. Only when it truly cannot be fixed in this session: mark the pull request as a draft, leave a comment that lists what blocks it, and start your closing report with \"Session {n} BLOCKED\". When nothing blocks you any more, start that reply with \"Session {n} UNBLOCKED\", and correct the Status and the pull request's draft mark: until you do, this window stays open.\n\n{} That the pull request waits for the merge does not belong under \"Waiting for you\": Mewo shows it.", report_after(n, &format!("Session {n} ready to merge: pull request #<number> into the feature branch, not main.")))
}

/// How a build session ends: one report, the same parts in the same order,
/// what needs the owner first. Its first line is what the phone shows.
pub fn build_report(n: u32) -> String {
    report_after(n, &format!("Session {n} merged: pull request #<number> into the feature branch, not main."))
}

fn report_after(n: u32, first: &str) -> String {
    format!(
        "Make your last reply this closing report, nothing else. It is read on its own, later, maybe on a phone, and this window may close: plain words, no tables.\n\nFirst line, no bold, no link: \"{first}\" Otherwise: \"Session {n} BLOCKED: pull request #<number or none>: <what blocks it>.\"\n\nThen these bold labels, each alone on its line, in this order, with an empty line between the parts; at most three one-sentence points each. Under an empty label write \"Nothing\": your word that you looked.\n\n**Waiting for you**: to decide or do, with your advice. The window stays open while anything stands here; once the owner has settled it all, reply with this whole report again, with \"Nothing\" here.\n**One thing to pass on**: to someone outside this feature or a running session; say who.\n**What was not checked**: all you did not run or see for real (no limit).\n**Choices I made**: numbered; where the plan or design was open, or you differ from it (no limit).\n**Worth knowing for the later sessions**: name each session.\n**For release day**: new settings, steps on the server.\n**Checks**: one line; what fails, and whether it failed before.\n**Recap**: what works now; the pull request's link."
    )
}

/// The same for the check of a pull request. Its last line is the verdict
/// the daemon reads.
pub fn review_report(n: u32, merges: bool) -> String {
    let (merged, yes, command) = if merges {
        (format!("\"Session {n} review PASS: pull request #<number> merged into the feature branch, not main.\" or "), "when only the owner's yes is missing (Mewo may then merge it by itself)", ", and the exact command when the merge waits for your yes")
    } else {
        (String::new(), "when it holds: the owner merges it", "; not the merge itself, Mewo shows it")
    };
    format!(
        "Make your last reply this report, nothing else. It is read on its own, later, maybe on a phone: plain words, no tables.\n\nFirst line, no bold, no link, one of: {merged}\"Session {n} review PASS, ready to merge: pull request #<number>.\" {yes}, or \"Session {n} review PASS, not merged: pull request #<number> waits for <what>.\" when anything else has to happen first or \"Session {n} review BLOCKED: pull request #<number>: <the problem that remains>.\"\n\nThen these bold labels, each alone on its line, in this order, with an empty line between the parts; at most three one-sentence points each. Under an empty label write \"Nothing\": your word that you looked.\n\n**Waiting for you**: to decide or do, with your advice{command}.\n**One thing to pass on**: to someone outside this feature or a running session; say who.\n**What was not checked**: all you did not read, run or see for real (no limit).\n**What I found**: each problem, what it would have caused, and whether it is fixed and pushed.\n**Worth knowing for the later sessions**: name each session.\n**Checks**: one line; what fails, whether it failed before, any done-when item not met.\n**Recap**: what the pull request does; its link.\n\nThen, alone on the last line of the report, the bare word PASS or BLOCKED: no bold, no full stop, and nothing after it except the hidden suggestion line when you were asked for one. PASS when the code holds (whether or not you merged it), BLOCKED when a code problem remains."
    )
}

/// Whether merge on pass holds a merge back: no, yes for a reason not said
/// yet, or yes with nothing new to say.
enum Hold {
    No,
    Why(&'static str),
    Told,
}

/// Why merge on pass leaves the pull request of a passed session alone, if
/// it does. `blocked_at`: when the plan last said Blocked in its latest run,
/// None without a run. `word`: what that run's session said last; asked for
/// last, since it reads the conversation.
fn merge_waits(s: &policy::PlanSession, review_lets: bool, blocked_at: Option<u64>, word: impl FnOnce() -> Option<(reports::Word, u64)>) -> Option<&'static str> {
    if !review_lets {
        return Some("its review does not say that it is ready to merge");
    }
    if s.pr_draft {
        return Some("its pull request is a draft");
    }
    if policy::says_blocked(&s.status) {
        return Some(if policy::on_hold(&s.status) { "the plan says it is on hold" } else { "the plan says it is Blocked" });
    }
    // Started by hand: there is no conversation to ask.
    let at = blocked_at?;
    match word() {
        None => Some("its conversation could not be read"),
        Some((reports::Word::Blocked, _)) => Some("its session said BLOCKED and not UNBLOCKED since"),
        Some((w, t)) if at != 0 && (w != reports::Word::Free || t < at) => Some("the plan said Blocked and its session has not said UNBLOCKED since"),
        _ => None,
    }
}

/// The check of a session's pull request before it is merged. Policy V1.2
/// on has no second reader: the builder reads the whole diff, runs
/// Checklist F and the pull request template's "Before merging" list (the
/// signs of slop of section 8.5), and merges it. This session does that
/// check for the builder; the builder stays the one who answers for it.
/// `merges`: "Merge on pass" is on. Off (v4.20), the owner merges what passed.
fn review_prompt(f: &policy::Feature, s: &policy::PlanSession, merges: bool) -> String {
    let (check, holds, fixed) = if merges {
        ("You do that check for the builder.", format!("and merge it with `gh pr merge {} --squash` into {}; never into main", s.pr_url, f.branch), ", then merge")
    } else {
        ("You do that check for the builder, who merges it by hand: never run `gh pr merge` yourself.", "and leave it open".to_string(), "")
    };
    let ds = f.design["name"].as_str().unwrap_or("Glare");
    let spec = if f.spec.is_empty() { String::new() } else { format!(", the pages of the signed spec {}", f.spec) };
    format!(
        "Check the pull request {} of the {} app, feature \"{}\", session {}: \"{}\", before it is merged. Under the TORCH Agentic Development Policy V1.5 nobody else reads a pull request: the builder reads the whole diff, runs Checklist F and the \"Before merging\" list of context/templates/PULL_REQUEST.md (the signs of slop in section 8.5), and merges it. {check} Read the whole diff. Run the repository's lint, type check and full test suite. Check every done-when item of session {} in {}/SESSION_PLAN.md, that the screens match the handoff HTML in {}/handoff/{spec}, and that the change stays inside the session's goal. The feature's design system is {} (see {}/DESIGN_SYSTEM.md); no hardcoded design values. Never merge it while its session is blocked: when the pull request is a draft, or a comment on it or the session's Status in the plan says what blocks it, first see for yourself whether that is over. If it is, mark the pull request ready and set the Status to In review; if not, leave both as they are and report \"PASS, not merged\" with what it waits for. When everything holds: tick Checklist F and the \"Before merging\" list in the pull request's description {holds}. When something does not hold: fix it on the pull request's branch, push, run the checks again{fixed}. When it cannot be fixed in this session: leave a comment that lists what blocks it, mark the pull request as a draft, and report BLOCKED.\n\n{}",
        s.pr_url, f.app, f.slug, s.n, s.goal, s.n, f.dir, f.dir, ds, f.dir, review_report(s.n, merges)
    )
}

/// v1.7: matches sessions to the features of their workspace, off the
/// sessions lock, since that reads folders macOS may hold the daemon out
/// of until the user allows it.
async fn match_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(Duration::from_millis(1500));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if policy::git_blocked() {
            continue;
        }
        let jobs = lock(&state.sessions).take_matches();
        for (id, cwd, branch, first_prompt) in jobs {
            let work = tokio::task::spawn_blocking(move || policy::match_session(&cwd, &branch, &first_prompt));
            match tokio::time::timeout(Duration::from_secs(15), work).await {
                Ok(Ok((feature, n))) => {
                    let update = lock(&state.sessions).set_match(&id, feature, n);
                    state.push_session(update);
                }
                Ok(Err(_)) => {}
                Err(_) => {
                    policy::mark_blocked();
                    break;
                }
            }
        }
    }
}

/// v4.18: tells the phones and the feed when macOS keeps Mewo out of the
/// projects' folders, once for each thing the user has to do.
async fn access_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut told = String::new();
    loop {
        tick.tick().await;
        let now = crate::access::message();
        if now == told {
            continue;
        }
        if now.is_empty() {
            eprintln!("mewo: the projects' folders are open");
        } else {
            let _ = state.emit(Event { kind: "warning".to_string(), project: "Mewo".to_string(), message: now.clone(), detail: "folder_access".to_string(), ..Event::default() }, &Meta::default());
        }
        told = now;
    }
}

async fn expire_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(EXPIRE_CHECK_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut minutes = 0u64;
    loop {
        tick.tick().await;
        state.expire_requests();
        if minutes % 60 == 0 {
            let _ = tokio::task::spawn_blocking(uploads::prune).await;
            let _ = tokio::task::spawn_blocking(crate::artifacts::prune).await;
        }
        minutes += 1;
    }
}

/// Drop old sessions, keep titles / read_only fresh, and notice a turn that
/// failed and a session that crashed: no hook tells of either (v4.4; so also
/// with no phone connected, for the console and for when one comes back).
async fn sessions_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(SESSION_REFRESH_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        state.prune_sessions();
        state.refresh_sessions(None).await;
        state.check_presence().await;
        state.check_agents().await;
    }
}

/// v4.6: wakes the sessions a dropped connection stopped, once the internet
/// is back (reconnect.rs). The network is only looked at while one waits,
/// and has to answer twice: one that comes and goes is not back.
async fn reconnect_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut reached = 0;
    loop {
        tick.tick().await;
        let ready = state.lost_sessions();
        if ready.is_empty() {
            reached = 0;
            continue;
        }
        let look = tokio::task::spawn_blocking(crate::reconnect::online);
        let online = matches!(tokio::time::timeout(Duration::from_secs(15), look).await, Ok(Ok(true)));
        reached = if online { reached + 1 } else { 0 };
        if reached < 2 {
            continue;
        }
        for id in ready {
            let woken = lock(&state.sessions).carry_on(&id);
            eprintln!("mewo: session {}: the internet is back, {}", id.chars().take(8).collect::<String>(), if woken { "told to carry on" } else { "but nothing listens" });
        }
    }
}

async fn wait_for_shutdown() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = term.recv() => {},
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// For tests: the folder `test_state(name)` keeps its files in.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("mewo-daemon-{}-{name}", std::process::id()))
}

/// For tests (here and in control.rs): a daemon's state with nothing in it,
/// no phone and no peer. Its files would be in the temp folder; a test that
/// keeps to requests without a session never writes them (one that lists a
/// message to send does, and removes `test_dir(name)` when it is done).
#[cfg(test)]
pub(crate) fn test_state(name: &str) -> AppState {
    let dir = test_dir(name);
    let (tx, _rx) = broadcast::channel::<Push>(BROADCAST_CAPACITY);
    AppState {
        config: serde_json::from_value(json!({"pc_id": "pc-test", "name": "Test"})).unwrap(),
        fp: String::new(),
        devices: Mutex::new(Vec::new()),
        store: Mutex::new(Store::load(dir.join("events.json"))),
        requests: Mutex::new(Requests::default()),
        sessions: Mutex::new(Sessions::load(dir.join("sessions.json"))),
        outbox: Mutex::new(outbox::Outbox::load(dir.join("outbox.json"))),
        rescans: Mutex::new(HashMap::new()),
        tx,
        pair_codes: Mutex::new(HashMap::new()),
        connected: AtomicUsize::new(0),
        console_seen: AtomicU64::new(0),
        relay_up: AtomicBool::new(false),
        prs: prs::PrCache::default(),
        peers: peers::Peers::default(),
        starts: Arc::new(Mutex::new(Vec::new())),
        relay: watch::Sender::new(relay::Target::default()),
        relay_error: Mutex::new(String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permission() -> Request {
        Request { kind: "permission".to_string(), tool: "Bash".to_string(), ..Request::default() }
    }

    #[test]
    fn merge_on_pass_never_merges_a_blocked_session() {
        use crate::reports::Word;
        let s = |status: &str, draft: bool| policy::PlanSession { n: 19, status: status.to_string(), pr_draft: draft, ..Default::default() };
        let said = |w: Word, at: u64| move || Some((w, at));
        let ok = s("In review: https://x/pull/61", false);
        // Reviewed, and nothing says that it is blocked. By hand: no run.
        assert_eq!(merge_waits(&ok, true, Some(0), said(Word::Nothing, 0)), None);
        assert_eq!(merge_waits(&ok, true, None, || panic!("not asked")), None);
        // Each sign alone is enough.
        assert!(merge_waits(&ok, false, Some(0), said(Word::Free, 90)).is_some());
        assert!(merge_waits(&s("In review", true), true, Some(0), said(Word::Free, 90)).is_some());
        assert!(merge_waits(&s("**Blocked** (question 27)", false), true, Some(0), said(Word::Free, 90)).is_some());
        assert!(merge_waits(&s("Blocked: waits for #525", false), true, None, || None).is_some());
        assert!(merge_waits(&ok, true, Some(0), said(Word::Blocked, 50)).is_some());
        assert!(merge_waits(&ok, true, Some(0), || None).is_some());
        // The plan said it, and the session took it back later, before, never.
        assert_eq!(merge_waits(&ok, true, Some(60), said(Word::Free, 90)), None);
        assert!(merge_waits(&ok, true, Some(60), said(Word::Free, 50)).is_some());
        assert!(merge_waits(&ok, true, Some(60), said(Word::Nothing, 0)).is_some());
    }

    #[test]
    fn nobody_is_told_to_merge_while_merge_on_pass_is_off() {
        let f = policy::Feature { app: "a".into(), slug: "x".into(), dir: "app-notebooks/a/features/x".into(), branch: "feature/a-x".into(), ..Default::default() };
        let s = policy::PlanSession { n: 25, goal: "Goal".into(), pr_url: "https://x/pull/7".into(), ..Default::default() };
        // On: as it was.
        assert!(own_merge("feature/a-x", 25).contains("merge it with `gh pr merge <number> --squash` into feature/a-x; never into main"));
        assert!(own_merge("feature/a-x", 25).contains("\"Session 25 merged: pull request #<number> into the feature branch, not main.\""));
        let on = review_prompt(&f, &s, true);
        assert!(on.contains("in the pull request's description and merge it with `gh pr merge https://x/pull/7 --squash` into feature/a-x; never into main. When something does not hold: fix it on the pull request's branch, push, run the checks again, then merge."), "{on}");
        assert!(on.contains("Session 25 review PASS: pull request #<number> merged"));
        // Off: the command is named only to forbid it.
        for told in [owner_merges("feature/a-x", 25), review_prompt(&f, &s, false)] {
            assert_eq!(told.matches("gh pr merge").count(), 1, "{told}");
            assert!(told.contains("ever run `gh pr merge`") && !told.contains("then merge") && !told.contains("pull request #<number> merged"), "{told}");
            assert!(told.contains("ready to merge: pull request #<number>"), "{told}");
        }
        // What the rest of Mewo reads in its replies.
        assert!(owner_merges("b", 25).contains("\"Session 25 BLOCKED\"") && owner_merges("b", 25).contains("\"Session 25 UNBLOCKED\""));
        assert!(reports::review_lets_merge("Session 25 review PASS, ready to merge: pull request #7.\n\n**Waiting for you**\nNothing\n\nPASS", 25));
    }

    #[test]
    fn a_session_in_a_second_folder_is_told_what_its_brief_means() {
        let (ws, first) = (Path::new("/t/code/.worktrees/two"), Path::new("/t"));
        let told = second_folder(ws, first, "code/App");
        assert!(told.contains("starts with code/.worktrees/two/: it means the workspace root"), "{told}");
        assert!(told.contains("such as code/.worktrees/App-") && told.contains("/t/code/App belongs to another branch"), "{told}");
    }

    #[test]
    fn a_console_counts_as_on_screen_for_twenty_seconds() {
        let seen = 5_000;
        // Never seen, however early it is asked.
        assert!(!console_within(0, 1));
        assert!(!console_within(0, seen));
        assert!(console_within(seen, seen));
        assert!(console_within(seen, seen + 20_000));
        assert!(!console_within(seen, seen + 20_001));
        assert!(!console_within(seen, seen + 3_600_000));

        let state = test_state("console");
        assert!(!state.console_live());
        state.console_here();
        assert_ne!(state.console_seen.load(Ordering::SeqCst), 0);
        assert!(state.console_live());
    }

    #[test]
    fn a_console_answer_that_does_not_fit_leaves_the_request_pending() {
        let state = test_state("bad-answer");
        let mut live = state.tx.subscribe();
        let (id, mut reply_rx) = state.add_request(permission(), String::new());
        assert!(matches!(live.try_recv(), Ok(Push::Request(_))));

        // Always allow is not offered for this request.
        let reply = state.answer_from_console(&id, &json!({"action": "allow_always"}));
        assert_eq!(reply, json!({"ok": false, "error": "bad_answer", "detail": "Always allow is not offered for this request"}));
        assert_eq!(state.pending_count(), 1);
        assert!(reply_rx.try_recv().is_err());
        assert!(live.try_recv().is_err());

        assert_eq!(state.answer_from_console(&id, &json!({"action": "deny", "message": " no "})), json!({"ok": true}));
        assert_eq!(state.pending_count(), 0);
        assert!(matches!(reply_rx.try_recv(), Ok(AskReply::Answer(a)) if a == json!({"action": "deny", "message": "no"})));
        assert!(matches!(live.try_recv(), Ok(Push::Resolved { request_id, by: "pc" }) if request_id == id));
    }

    #[test]
    fn the_first_answer_wins_between_a_phone_and_the_console() {
        let state = test_state("first-wins");
        let (id, mut reply_rx) = state.add_request(permission(), String::new());
        assert_eq!(state.answer_from_console(&id, &json!({"action": "allow"})), json!({"ok": true}));
        assert!(!state.answer_request(&id, json!({"action": "deny"})));
        assert_eq!(state.resolved_by(&id), "pc");
        assert!(matches!(reply_rx.try_recv(), Ok(AskReply::Answer(a)) if a == json!({"action": "allow"})));

        // The other way round: the console is told who had it.
        let (id, mut reply_rx) = state.add_request(permission(), String::new());
        assert!(state.answer_request(&id, json!({"action": "deny"})));
        assert_eq!(state.answer_from_console(&id, &json!({"action": "allow"})), json!({"ok": false, "error": "gone", "by": "phone"}));
        assert!(matches!(reply_rx.try_recv(), Ok(AskReply::Answer(a)) if a == json!({"action": "deny"})));

        let (id, _reply_rx) = state.add_request(permission(), String::new());
        assert!(state.cancel_request(&id, "timeout"));
        assert_eq!(state.answer_from_console(&id, &json!({"action": "allow"})), json!({"ok": false, "error": "gone", "by": "timeout"}));
        // One that never was.
        assert_eq!(state.answer_from_console("ffffffff", &json!({"action": "allow"})), json!({"ok": false, "error": "gone", "by": "pc"}));
    }

    /// v4.2: Claude Code says that its own prompt is open while a request is
    /// pending for it. That is dropped as a duplicate, and must not be lost
    /// when the request goes back to the PC.
    #[test]
    fn a_request_given_back_leaves_the_prompt_on_the_pc_told() {
        let name = "give-back";
        let dir = test_dir(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = test_state(name);
        let id = "5e550000-0000-4000-8000-000000000042";
        let short = &id[..8];
        let meta = Meta { session_id: id.to_string(), cwd: "/w/shop".to_string(), ..Meta::default() };
        let asked = || Request { session: short.to_string(), project: "shop".to_string(), ..permission() };
        let notice = || Event { kind: "needs_input".to_string(), detail: "permission_prompt".to_string(), project: "shop".to_string(), session: short.to_string(), session_id: id.to_string(), message: "Claude needs your permission to use Bash".to_string(), ..Event::default() };
        let shown = |state: &AppState| lock(&state.sessions).get(id).map(|s| s.state).unwrap();
        let stored = |state: &AppState| state.events_since(0).into_iter().map(|e| (e.kind, e.detail, e.session_id)).collect::<Vec<_>>();

        // The prompt is open on the PC while the hook waits.
        state.set_session_state(&meta, "working", None);
        let (request, mut reply_rx) = state.add_request(asked(), String::new());
        assert_eq!(shown(&state), "waiting");
        assert!(state.emit(notice(), &meta).is_none());
        assert!(stored(&state).is_empty());
        let mut live = state.tx.subscribe();
        assert!(state.give_back_request(&request, false));
        assert_eq!(state.pending_count(), 0);
        assert_eq!(state.resolved_by(&request), "pc");
        assert!(matches!(reply_rx.try_recv(), Ok(AskReply::Error("cancelled"))));
        assert_eq!(shown(&state), "waiting");
        assert_eq!(stored(&state), [("needs_input".to_string(), "permission_prompt".to_string(), id.to_string())]);
        // The phones hear of both, the request first.
        assert!(matches!(live.try_recv(), Ok(Push::Resolved { request_id, by: "pc" }) if request_id == request));
        assert!(matches!(live.try_recv(), Ok(Push::Event(e)) if e.id == state.last_id() && e.id != 0 && e.ts != 0 && e.detail == "permission_prompt"));
        // Once only.
        assert!(!state.give_back_request(&request, false));
        assert_eq!(stored(&state).len(), 1);

        // Nothing was said of a prompt on the PC: the session carries on, as
        // after cancel_request.
        state.set_session_state(&meta, "working", None);
        let (request, _reply_rx) = state.add_request(asked(), String::new());
        assert_eq!(shown(&state), "waiting");
        assert!(state.give_back_request(&request, false));
        assert_eq!(shown(&state), "working");
        assert_eq!(stored(&state).len(), 1);

        // Any other end of a request drops what was kept with it: the hook
        // exited, the session moved on, the request expired, an answer from
        // the console, one from a phone.
        for end in 0..5 {
            let (request, mut reply_rx) = state.add_request(asked(), String::new());
            assert!(state.emit(notice(), &meta).is_none());
            assert_eq!(shown(&state), "waiting");
            match end {
                0 => assert!(state.cancel_request(&request, "pc")),
                1 => state.cancel_session_requests(short, "stop"),
                2 => assert!(state.cancel_request(&request, "timeout")),
                3 => assert_eq!(state.answer_from_console(&request, &json!({"action": "allow"})), json!({"ok": true})),
                _ => assert!(state.answer_request(&request, json!({"action": "allow"}))),
            }
            let reply = reply_rx.try_recv();
            match end {
                0 | 1 => assert!(matches!(reply, Ok(AskReply::Error("cancelled"))), "{end}"),
                2 => assert!(matches!(reply, Ok(AskReply::Error("timeout"))), "{end}"),
                _ => assert!(matches!(reply, Ok(AskReply::Answer(a)) if a == json!({"action": "allow"})), "{end}"),
            }
            assert_eq!(state.pending_count(), 0, "{end}");
            assert_eq!(shown(&state), "working", "{end}");
            assert_eq!(stored(&state).len(), 1, "{end}");
        }

        // Two prompts of one session: what was said stays a duplicate while
        // one of them is pending, and is stored once.
        let (first, _first_rx) = state.add_request(asked(), String::new());
        let (second, _second_rx) = state.add_request(asked(), "agent-1".to_string());
        assert!(state.emit(notice(), &meta).is_none());
        assert!(state.give_back_request(&first, false));
        assert_eq!(shown(&state), "waiting");
        assert_eq!(stored(&state).len(), 1);
        assert!(state.give_back_request(&second, false));
        assert_eq!(shown(&state), "waiting");
        assert_eq!(stored(&state).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn draft(to: &str, text: &str) -> outbox::Draft {
        outbox::Draft { to: to.to_string(), via: "WhatsApp".to_string(), text: text.to_string(), ts: 0 }
    }

    /// The next thing the phones were sent, when it is a message to send.
    fn pushed(live: &mut broadcast::Receiver<Push>) -> Option<outbox::Item> {
        match live.try_recv() {
            Ok(Push::Outbox(item)) => Some(item),
            _ => None,
        }
    }

    #[test]
    fn a_message_to_send_reaches_the_phones_when_it_is_new_changed_or_removed() {
        let name = "outbox-push";
        let _ = std::fs::remove_dir_all(test_dir(name));
        let state = test_state(name);
        let mut live = state.tx.subscribe();
        let drafts = [draft("Ahmed Ali", "The PRD is ready."), draft("Lina", "QA can start.")];

        state.outbox_feed("s1", "Checkout fix", "shop", &drafts);
        let ahmed = pushed(&mut live).expect("the first message");
        let lina = pushed(&mut live).expect("the second message");
        assert_eq!((ahmed.to.as_str(), ahmed.session_title.as_str(), ahmed.project.as_str()), ("Ahmed Ali", "Checkout fix", "shop"));
        assert_eq!(ahmed.id, outbox::id_of("s1", "Ahmed Ali", "The PRD is ready."));
        assert_eq!(state.outbox_list().len(), 2);

        // The next scan reads the same transcript: nothing new, nothing sent.
        state.outbox_feed("s1", "Checkout fix", "shop", &drafts);
        state.outbox_feed("s1", "Checkout fix", "shop", &[]);
        assert!(live.try_recv().is_err());
        // A new title goes out with the items it changes.
        state.outbox_feed("s1", "Coupons", "shop", &drafts[..1]);
        assert_eq!(pushed(&mut live).expect("the renamed one").session_title, "Coupons");
        assert!(live.try_recv().is_err());

        let sent = state.outbox_set(&ahmed.id, true).expect("listed");
        assert!(sent.sent_at > 0);
        assert_eq!(pushed(&mut live), Some(sent));
        assert_eq!(state.outbox_set(&ahmed.id, false).expect("listed").sent_at, 0);
        assert_eq!(pushed(&mut live).expect("not sent again").sent_at, 0);

        assert!(state.outbox_remove(&lina.id));
        let gone = pushed(&mut live).expect("the removed one");
        assert!(gone.removed);
        assert_eq!(gone.id, lina.id);
        let left: Vec<String> = state.outbox_list().into_iter().map(|i| i.id).collect();
        assert_eq!(left, [ahmed.id.clone()]);

        // Not listed (any more): said, and the phones hear nothing.
        assert!(!state.outbox_remove(&lina.id));
        assert_eq!(state.outbox_set(&lina.id, true), None);
        assert_eq!(state.outbox_set("0000000000000000", true), None);
        assert!(live.try_recv().is_err());
        // The same transcript again does not bring the removed one back.
        state.outbox_feed("s1", "Coupons", "shop", &drafts);
        assert!(live.try_recv().is_err());
        let _ = std::fs::remove_dir_all(test_dir(name));
    }

    #[test]
    fn a_list_too_heavy_for_one_reply_keeps_what_is_still_to_send() {
        let item = |n: u64, sent_at: u64| outbox::Item {
            id: format!("{n:016x}"),
            session_id: "s1".to_string(),
            to: "Ahmed".to_string(),
            text: "م".repeat(500),
            ts: 2_000_000 - n,
            sent_at,
            ..outbox::Item::default()
        };
        // Newest first: every other one is sent.
        let list: Vec<outbox::Item> = (0..40).map(|n| item(n, if n % 2 == 0 { 0 } else { 7 })).collect();
        let one = serde_json::to_vec(&list[0]).unwrap().len() + 1;
        assert!(one > 1000, "the text counts in bytes");
        let ids = |list: &[outbox::Item]| list.iter().map(|i| i.ts).collect::<Vec<u64>>();

        // Room for all of it: as it is.
        assert_eq!(outbox_fit(list.clone(), OUTBOX_REPLY_BYTES), list);
        assert_eq!(outbox_fit(Vec::new(), 0), Vec::new());
        // Room for 25: the 20 still to send and the 5 newest sent ones, in
        // the order of the list.
        let cut = outbox_fit(list.clone(), 25 * one + one / 2);
        assert_eq!(cut.len(), 25);
        assert_eq!(cut.iter().filter(|i| i.sent_at == 0).count(), 20);
        let sent: Vec<u64> = cut.iter().filter(|i| i.sent_at > 0).map(|i| i.ts).collect();
        assert_eq!(sent, ids(&[item(1, 7), item(3, 7), item(5, 7), item(7, 7), item(9, 7)]));
        assert!(cut.windows(2).all(|w| w[0].ts > w[1].ts));
        // Room for 3: the newest still to send.
        assert_eq!(ids(&outbox_fit(list.clone(), 3 * one)), ids(&[item(0, 0), item(2, 0), item(4, 0)]));
        assert!(outbox_fit(list, one - 1).is_empty());
    }

    /// One line of a transcript: a reply of Claude.
    fn reply(uuid: &str, text: &str) -> String {
        format!("{}\n", json!({"type": "assistant", "uuid": uuid, "message": {"role": "assistant", "model": "claude-opus-5-5", "content": [{"type": "text", "text": text}]}}))
    }

    async fn listed(state: &AppState, count: usize) -> Vec<outbox::Item> {
        for _ in 0..500 {
            let list = state.outbox_list();
            if list.len() >= count && lock(&state.rescans).is_empty() {
                return list;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{count} message(s) to send were not listed");
    }

    /// v4.4: no hook tells of an error or a crash; the phones hear of both.
    #[tokio::test]
    async fn an_error_and_a_crash_are_told_once() {
        let name = "outcomes";
        let dir = test_dir(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = test_state(name);
        let mut live = state.tx.subscribe();
        let mut events = || -> Vec<(String, String, String)> {
            std::iter::from_fn(|| live.try_recv().ok()).filter_map(|p| match p { Push::Event(e) => Some((e.kind, e.detail, e.session_id)), _ => None }).collect()
        };
        let id = "5e550000-0000-4000-8000-000000000002";
        let transcript = dir.join("t.jsonl");
        let error = |ts: &str| format!("{}\n", json!({"type": "assistant", "uuid": "e1", "timestamp": ts, "isApiErrorMessage": true, "message": {"role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": "API Error: Can't reach the API server"}]}}));
        std::fs::write(&transcript, error("2099-01-01T00:00:00.000Z")).unwrap();
        let meta = Meta { session_id: id.to_string(), cwd: "/w/shop".to_string(), transcript_path: transcript.to_string_lossy().into_owned(), ..Meta::default() };
        state.set_session_state(&meta, "working", None);
        state.refresh_sessions(None).await;
        state.refresh_sessions(None).await;
        assert_eq!(events(), [("needs_input".to_string(), "error".to_string(), id.to_string())]);
        let shown = |state: &AppState| lock(&state.sessions).get(id).map(|s| (s.state, s.outcome)).unwrap();
        assert_eq!(shown(&state), ("idle".to_string(), "failed".to_string()));
        // "Claude is waiting for your input", a minute later: known already.
        let idle = Event { kind: "needs_input".to_string(), detail: "idle_prompt".to_string(), session_id: id.to_string(), ..Event::default() };
        assert!(state.emit(idle, &meta).is_none());
        assert_eq!(shown(&state), ("idle".to_string(), "failed".to_string()));
        assert!(events().is_empty());
        // The user types "continue", and Claude Code crashes.
        state.set_session_state(&meta, "working", None);
        let held = presence::Presence { sessions: [(id.to_string(), presence::Held { status: "busy".to_string(), since: 0 })].into(), unsure: false };
        state.reconcile(&held);
        state.reconcile(&presence::Presence::default());
        assert!(events().is_empty());
        lock(&state.sessions).gone_for_a_while(id);
        state.reconcile(&presence::Presence::default());
        state.reconcile(&presence::Presence::default());
        assert_eq!(events(), [("session_end".to_string(), "gone".to_string(), id.to_string())]);
        assert_eq!(shown(&state), ("ended".to_string(), "gone".to_string()));
        // Left with Ctrl+C: the hook's reason reaches the session.
        let end = Event { kind: "session_end".to_string(), detail: "prompt_input_exit".to_string(), ..Event::default() };
        let other = Meta { session_id: "5e550000-0000-4000-8000-000000000003".to_string(), ..Meta::default() };
        state.set_session_state(&other, "idle", None);
        state.emit(end, &other);
        assert_eq!(lock(&state.sessions).get(&other.session_id).map(|s| (s.state, s.outcome)), Some(("ended".to_string(), "stopped".to_string())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_finished_reply_is_read_for_its_messages_to_send() {
        let name = "outbox-scan";
        let dir = test_dir(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shop")).unwrap();
        let state = Arc::new(test_state(name));
        let mut live = state.tx.subscribe();
        let id = "5e550000-0000-4000-8000-000000000001";
        let transcript = dir.join("shop.jsonl");
        let first = format!(
            "{}\n{}{}",
            json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "is the PRD ready?"}}),
            json!({"type": "ai-title", "aiTitle": "Checkout fix"}).to_string() + "\n",
            reply("a1", "It is. Send this to Ahmed:\n\n[send]: # \"Ahmed Ali | WhatsApp\"\n```\nThe PRD is ready for your signature.\n```"),
        );
        std::fs::write(&transcript, &first).unwrap();
        let meta = Meta {
            session_id: id.to_string(),
            cwd: dir.join("shop").to_string_lossy().into_owned(),
            transcript_path: transcript.to_string_lossy().into_owned(),
            ..Meta::default()
        };
        // The Stop hook, then the SessionEnd hook of a headless session: one
        // read serves both, and an ended session is still read.
        state.set_session_state(&meta, "idle", Some("It is."));
        state.scan_soon(id);
        state.set_session_state(&meta, "ended", None);
        state.scan_soon(id);
        state.scan_soon("");
        assert_eq!(lock(&state.rescans).get(id), Some(&true));
        assert_eq!(lock(&state.rescans).len(), 1);

        let list = listed(&state, 1).await;
        assert_eq!(list.len(), 1);
        let item = &list[0];
        assert_eq!((item.to.as_str(), item.via.as_str(), item.text.as_str()), ("Ahmed Ali", "WhatsApp", "The PRD is ready for your signature."));
        assert_eq!((item.session_id.as_str(), item.session_title.as_str(), item.project.as_str()), (id, "Checkout fix", "shop"));
        assert!(item.ts > 0 && item.sent_at == 0);
        let pushes: Vec<Push> = std::iter::from_fn(|| live.try_recv().ok()).collect();
        assert_eq!(pushes.iter().filter(|p| matches!(p, Push::Outbox(i) if i.id == item.id)).count(), 1);

        // A later reply changes nothing a phone sees of the session (the
        // scan pushes no session), and its message is listed all the same.
        let second = reply("a2", "And tell Lina:\n\n[send]: # \"Lina\"\n> QA can start.");
        std::fs::write(&transcript, format!("{first}{second}")).unwrap();
        state.refresh_sessions(Some(id)).await;
        let pushes: Vec<Push> = std::iter::from_fn(|| live.try_recv().ok()).collect();
        assert!(matches!(pushes.as_slice(), [Push::Outbox(i)] if i.to == "Lina" && i.text == "QA can start." && i.session_title == "Checkout fix"));
        assert_eq!(state.outbox_list().len(), 2);

        // Opening the chat reads the transcript too, and lists nothing twice.
        let (_, items) = state.chat(id, 20).await.expect("the session is known");
        assert!(items.iter().all(|i| !i.text.contains("[send]")));
        assert_eq!(state.outbox_list().len(), 2);
        assert!(std::iter::from_fn(|| live.try_recv().ok()).all(|p| !matches!(p, Push::Outbox(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
