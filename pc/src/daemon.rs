//! `mewo daemon`: shared state + startup/shutdown orchestration.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot};
use tokio::time::MissedTickBehavior;

use crate::config::{self, now_ms, random_hex, Config, Device};
use crate::requests::{self, AskReply, Request, Requests};
use crate::sessions::{self, ListenStart, Meta, ScanResult, SendOutcome, Session, Sessions};
use crate::store::{Event, Store};
use crate::transcript::{self, ChatItem};
use crate::peers;
use crate::plane;
use crate::policy;
use crate::flow;
use crate::runner;
use crate::{control, mdns, net, paths, prs, relay, server, uploads};

pub const PAIR_TTL: Duration = Duration::from_secs(300);
const BROADCAST_CAPACITY: usize = 256;
const EXPIRE_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// While phones are connected, re-check changed transcripts this often
/// (title, agents running → read_only).
const SESSION_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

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
    tx: broadcast::Sender<Push>,
    pair_codes: Mutex<HashMap<String, Instant>>,
    pub connected: AtomicUsize,
    /// Connected to the relay right now (see relay.rs).
    pub relay_up: AtomicBool,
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
    /// Returns None when the event was dropped as a duplicate: a permission /
    /// elicitation notification for a session that has a pending request.
    pub fn emit(&self, ev: Event, meta: &Meta) -> Option<Event> {
        let duplicate = ev.kind == "needs_input"
            && matches!(ev.detail.as_str(), "permission_prompt" | "elicitation_dialog")
            && lock(&self.requests).has_session(&ev.session);
        let session_state = match ev.kind.as_str() {
            "stop" => "idle",
            "needs_input" => "waiting",
            "session_end" => "ended",
            _ => "",
        };
        let last_text = if ev.kind == "stop" {
            Some(ev.message.clone())
        } else {
            None
        };
        let stored = if duplicate {
            None
        } else {
            let mut store = lock(&self.store);
            let stored = store.append(ev);
            let _ = self.tx.send(Push::Event(stored.clone()));
            Some(stored)
        };
        self.set_session_state(meta, session_state, last_text.as_deref());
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
                    "build": {"on": st.build_auto, "parallel": if st.build_parallel == 0 { 2 } else { st.build_parallel }, "review": !st.build_no_review, "resume_at": st.build_resume_at, "within_hours": crate::clock::within_now(), "merge_on_pass": st.build_merge_on_pass, "attended": st.build_attended},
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
                        st.runs.push(flow::Run { step: 9, started, note: a.session.to_string(), pid: 0, folder: String::new() });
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
                            st.runs.push(flow::Run { step: a.step, started, note, pid: 0, folder: a.folder.clone() });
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
                // Checklist K is the app owner's (policy V1.5).
                let name = if by.is_empty() {
                    flow::role_named(ws, "App owner").map(|r| r.name).filter(|n| !n.is_empty()).or_else(|| Some(f.app_owner.clone()).filter(|n| !n.is_empty())).unwrap_or_else(|| "App owner".to_string())
                } else {
                    by.to_string()
                };
                match flow::release(ws, f, &name) {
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
            "peers": self.peers.summary().into_iter().map(|mut p| { if let Some(o) = p.as_object_mut() { o.remove("sessions"); o.remove("events"); o.remove("requests"); o.remove("features"); } p }).collect::<Vec<_>>(),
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
        let mut requests = lock(&self.requests);
        let (reply_tx, request) = match requests.resolve(id, "phone") {
            Some(x) => x,
            None => return false,
        };
        let _ = reply_tx.send(AskReply::Answer(answer));
        let _ = self.tx.send(Push::Resolved {
            request_id: id.to_string(),
            by: "phone",
        });
        self.request_finished(&requests, &request.session);
        true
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
    // Lock order: store → requests → sessions.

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
    /// whose title / read_only changed.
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
        let mut sessions = lock(&self.sessions);
        for result in results {
            let update = sessions.apply_scan(result);
            self.push_session(update);
        }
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
                    };
                    self.push_session(lock(&self.sessions).apply_scan(result));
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
            let (outcome, update) = sessions.send(session_id, text, client_id, &saved);
            self.push_session(update);
            outcome
        };
        if matches!(outcome, SendOutcome::Rejected(_)) {
            uploads::remove(&saved);
        }
        outcome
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
        let relay = relay::base_url(&self.config.relay);
        if !relay.is_empty() {
            hosts.push(relay);
        }
        hosts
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
            "relay": relay::base_url(&self.config.relay),
            "relay_up": self.relay_up.load(Ordering::SeqCst),
            "pending": self.pending_count(),
            "sessions": session_count,
            "listening": listening,
            "account": account_name(),
            "peers": self.peers.list().len(),
            "peers_connected": self.peers.summary().iter().filter(|p| p.get("connected").and_then(Value::as_bool).unwrap_or(false)).count(),
        })
    }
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
        tx,
        pair_codes: Mutex::new(HashMap::new()),
        connected: AtomicUsize::new(0),
        relay_up: AtomicBool::new(false),
        prs: prs::PrCache::default(),
        peers: peers::Peers::new(),
        starts: Arc::new(Mutex::new(Vec::new())),
    });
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
    tokio::spawn(sessions_loop(state.clone()));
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
                if !st.autopilot && !st.build_auto {
                    continue;
                }
                let mut prs: Vec<Value> = Vec::new();
                for repo in &f.fetched_repos {
                    let dir = ws.join(repo).to_string_lossy().into_owned();
                    prs.extend(state.prs.list_base(&dir, &f.branch).await);
                }
                policy::enrich(&mut f, &sessions, &prs);
                if st.build_auto && f.plan.is_some() {
                    building = true;
                    build_tick(state.clone(), &ws, &f, &st, &sessions).await;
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
async fn build_tick(state: Arc<AppState>, ws: &Path, f: &policy::Feature, st: &flow::FlowState, sessions: &[Session]) {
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
    // Statuses in the plan follow what GitHub says. Only the status word
    // counts ("Merged: <link>" is merged): the sessions record their own, and
    // the daemon corrects one only when the word is wrong, as a commit.
    for s in &plan.sessions {
        let want = policy::status_to_write(&s.status, &s.effective);
        if let Some(w) = want {
            let (ws2, key, n, pr) = (ws.to_path_buf(), f.key.clone(), s.n, s.pr_url.clone());
            let _ = tokio::task::spawn_blocking(move || policy::set_plan_status(&ws2, &key, n, w, &pr)).await;
            if w == "Merged" && !s.repo.is_empty() {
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
        let gone: Vec<(String, u32)> = plan.sessions.iter().filter(|s| s.effective == "merged" && !s.repo.is_empty()).map(|s| (s.repo.clone(), s.n)).collect();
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
        for x in sessions.iter().filter(|x| x.feature == f.key && x.state == "working") {
            let quiet = now.saturating_sub(x.last_ts);
            let dead_run = x.plan_session != 0 && { let p = pid_of(x.plan_session, x.last_ts); p != 0 && !runner::alive(p) };
            let review_n = x.cwd.rsplit('/').next().and_then(|d| d.strip_suffix("-review")).and_then(|d| d.rsplit("-S").next()).and_then(|n| n.parse::<u32>().ok());
            let dead_review = review_n.map(|n| { let p = review_pid_of(n); p != 0 && !runner::alive(p) }).unwrap_or(false);
            if ((dead_run || dead_review) && quiet > 3 * min) || quiet > 90 * min {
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
    // merged by the daemon itself, on your setting.
    if st.build_merge_on_pass {
        for s in plan.sessions.iter().filter(|s| s.effective == "review" && !s.pr_url.is_empty()) {
            let Some(started) = st.reviews.get(&s.n).copied() else { continue };
            let review_pid = st.history.iter().rev().find(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(s.n as u64)).and_then(|j| j.data.get("pid").and_then(Value::as_u64)).unwrap_or(0) as u32;
            if review_pid != 0 && runner::alive(review_pid) {
                continue; // still reviewing
            }
            if st.history.iter().any(|j| (j.kind == "merge" || j.kind == "merge_failed") && j.data.get("pr").and_then(Value::as_str) == Some(s.pr_url.as_str()) && j.ts >= started) {
                continue; // dealt with after this review
            }
            let (log, _) = control::run_log_tail(&format!("{}-S{}-", f.slug, s.n), true, 4000);
            let verdict = log.lines().rev().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("[next]:")).next().unwrap_or("").to_ascii_uppercase();
            if verdict != "PASS" {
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
    // Pull requests open: a reviewer session for each, that merges.
    if !st.build_no_review {
        for s in plan.sessions.iter().filter(|s| s.effective == "review" && !s.pr_url.is_empty()) {
            // Its own session is still at work: it merges the pull request itself.
            if sessions.iter().any(|x| x.feature == f.key && x.plan_session == s.n && x.state == "working") {
                continue;
            }
            let started = st.reviews.get(&s.n).copied().unwrap_or(0);
            if started > 0 && now.saturating_sub(started) < 3 * 60 * min {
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
            let mut prompt = review_prompt(f, s);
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
    for s in ordered.iter().copied().filter(|s| s.effective == "progress" && s.pr_url.is_empty() && s.pr.is_empty() && !held(s.n)) {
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
        if lives.iter().any(|x| matches!(x.state.as_str(), "working" | "waiting")) {
            continue; // busy, or asking you: the phone has the question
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
        if tries(s) < 3 {
            let attempt = tries(s) + 1;
            let prompt = format!("{}\n\n(Attempt {attempt} of this session: the earlier one stopped without a pull request. Continue from the branch as it is, do not redo what is done{}.)", s.prompt, if attempt >= 3 { "; policy 9.1: run this attempt one tier up" } else { "" });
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
            let _ = tokio::task::spawn_blocking(move || policy::set_plan_status(&ws2, &key, n, "Blocked: three attempts without a pull request", "")).await;
            flow::journal(ws, &f.key, "blocked", &format!("Session {} blocked: three attempts without a pull request", s.n), Vec::new(), "", false, json!({"session": s.n}));
            let _ = state.emit(Event { kind: "warning".to_string(), project: f.app.clone(), cwd: ws.to_string_lossy().into_owned(), message: format!("{} / {}: session {} is blocked after three attempts without a pull request. A person decides.", f.app, f.slug, s.n), detail: format!("{}|session|{}", f.key, s.n), ..Event::default() }, &Meta::default());
        }
        return;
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
    let active = |s: &policy::PlanSession| s.effective != "merged" && (hook_running(s) || (live(s.n) && !(st.build_attended && s.effective == "review")) || (s.effective == "progress" && fresh(s.n)));
    let busy = plan.sessions.iter().filter(|s| active(s)).count();
    if busy >= parallel {
        return;
    }
    // Every session runs in its own worktree, so the only limit is `parallel`.
    if let Some(s) = ordered.iter().copied().find(|s| s.effective == "ready" && !s.prompt.is_empty() && !fresh(s.n) && !live(s.n) && !held(s.n)) {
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
    // The repository on the feature branch first (policy 7.2).
    if s.folder != ws.to_string_lossy() {
        let (folder, branch) = (PathBuf::from(&s.folder), f.branch.clone());
        let done = tokio::task::spawn_blocking(move || policy::prepare_repo(&folder, &branch)).await.map_err(|e| e.to_string())??;
        if done != "already on the branch" {
            flow::update(ws, &f.key, |x| x.note(format!("{}: {done}", s.repo)));
        }
    }
    // Its own worktree on its own branch, so sessions of one repository run side by side.
    let mut folder = s.folder.clone();
    let mut prompt = prompt.to_string();
    let mut run_branch = f.branch.clone();
    if !s.repo.is_empty() && s.folder != ws.to_string_lossy() {
        let branch = format!("{}-s{}", f.branch, s.n);
        run_branch = branch.clone();
        let (ws2, repo, n, b2, base) = (ws.to_path_buf(), s.repo.clone(), s.n, branch.clone(), f.branch.clone());
        let wt = tokio::task::spawn_blocking(move || policy::worktree_for(&ws2, &repo, &format!("S{n}"), &b2, &base)).await.map_err(|e| e.to_string())??;
        let who = if attended {
            "Someone is watching this session in its window: where the brief says to ask, or to run grill-me, ask, and wait for the answer.".to_string()
        } else {
            format!("It runs unattended: nobody is there to answer a question tonight. Where the brief says to ask, or to run grill-me, take the most reasonable reading, write the choice and its reason into app-notebooks/{}/features/{}/OPEN_QUESTIONS.md with you as owner, and continue; stop without a pull request only for a blocker you truly cannot work around, and say exactly what it is.", f.app, f.slug)
        };
        prompt = format!("This session runs in its own git worktree of {} at {} , on branch {branch} made from {}; other sessions work in other worktrees of the same repository at the same time. The workspace root (torch-main, with context/, app-notebooks/ and code/) is {}; paths in the brief that start with code/{}/ mean this worktree. Commit on {branch} and open the pull request into {}. {who}\n\n{prompt}", s.repo, wt.display(), f.branch, ws.display(), s.repo.trim_start_matches("code/"), f.branch);
        folder = wt.to_string_lossy().into_owned();
    }
    // The builder merges its own pull request (policy V1.5): the session
    // does not stop at "in review" and wait for another one.
    prompt = format!("{prompt}\n\n{}", own_merge(&f.branch));
    // v3.3: what this run of the build tells every session after its prompt.
    let note = flow::get(ws, &f.key).build_note;
    if !note.trim().is_empty() {
        prompt = format!("{prompt}\n\n{}", note.trim());
    }
    let tag = format!("{}-S{}", f.slug, s.n);
    let pid = if attended {
        // What the session's window shows in its header.
        let model = runner::model_for(tier);
        let info = json!({
            "title": format!("Session {} · {}", s.n, f.slug),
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
        runner::spawn(&folder, &prompt, runner::model_for(tier), &tag)?
    };
    let (ws2, key, n) = (ws.to_path_buf(), f.key.clone(), s.n);
    let _ = tokio::task::spawn_blocking(move || policy::set_plan_status(&ws2, &key, n, "In progress", "")).await;
    let started = now_ms();
    flow::update(ws, &f.key, |x| {
        x.runs.push(flow::Run { step: 9, started, note: s.n.to_string(), pid, folder: folder.clone() });
        x.note(format!("{title} ({}, pid {pid}, {})", if attended { "in a window" } else { "headless" }, folder.rsplit('/').next().unwrap_or("")));
    });
    flow::journal(ws, &f.key, "start", &format!("{title}: {}", s.goal), Vec::new(), "", true, json!({"started": started, "session": s.n, "step": 9, "pid": pid, "headless": !attended, "folder": folder}));
    let _ = state;
    Ok(pid)
}

/// What every build session is told about its pull request: it checks and
/// merges it itself, and only then is done.
pub fn own_merge(branch: &str) -> String {
    format!("Your pull request does not wait for a review: nobody else reads it (TORCH Agentic Development Policy V1.5), you are the builder and you merge it yourself. Once it is open: read your whole diff, run the repository's lint, type check and full test suite, run Checklist F and the \"Before merging\" list of context/templates/PULL_REQUEST.md, tick them in the pull request's description, and merge it with `gh pr merge <number> --squash` into {branch}; never into main. When something does not hold: fix it, push, check again, then merge. Then set this session's Status in SESSION_PLAN.md to Merged with the pull request's link, and end. Only when it truly cannot be fixed in this session: mark the pull request as a draft, leave a comment that lists what blocks it, and end with the word BLOCKED.")
}

/// The check of a session's pull request before it is merged. Policy V1.2
/// on has no second reader: the builder reads the whole diff, runs
/// Checklist F and the pull request template's "Before merging" list (the
/// signs of slop of section 8.5), and merges it. This session does that
/// check for the builder; the builder stays the one who answers for it.
fn review_prompt(f: &policy::Feature, s: &policy::PlanSession) -> String {
    let ds = f.design["name"].as_str().unwrap_or("Glare");
    let spec = if f.spec.is_empty() { String::new() } else { format!(", the pages of the signed spec {}", f.spec) };
    format!(
        "Check the pull request {} of the {} app, feature \"{}\", session {}: \"{}\", before it is merged. Under the TORCH Agentic Development Policy V1.5 nobody else reads a pull request: the builder reads the whole diff, runs Checklist F and the \"Before merging\" list of context/templates/PULL_REQUEST.md (the signs of slop in section 8.5), and merges it. You do that check for the builder. Read the whole diff. Run the repository's lint, type check and full test suite. Check every done-when item of session {} in {}/SESSION_PLAN.md, that the screens match the handoff HTML in {}/handoff/{spec}, and that the change stays inside the session's goal. The feature's design system is {} (see {}/DESIGN_SYSTEM.md); no hardcoded design values. When everything holds: tick Checklist F and the \"Before merging\" list in the pull request's description and merge it with `gh pr merge {} --squash` into {}; never into main. When something does not hold: fix it on the pull request's branch, push, run the checks again, then merge. When it cannot be fixed in this session: leave a comment that lists what blocks it, mark the pull request as a draft, and end with the word BLOCKED. End your report with one word on its own line: PASS when the code holds (whether or not you merged it), BLOCKED when a code problem remains.",
        s.pr_url, f.app, f.slug, s.n, s.goal, s.n, f.dir, f.dir, ds, f.dir, s.pr_url, f.branch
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

/// Drop old sessions, and keep titles / read_only fresh while phones are
/// connected.
async fn sessions_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(SESSION_REFRESH_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        state.prune_sessions();
        if state.connected.load(Ordering::SeqCst) > 0 {
            state.refresh_sessions(None).await;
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
