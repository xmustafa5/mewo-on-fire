//! Local control socket: newline-delimited JSON, one request per connection.
//! Daemon side (tokio) + a small blocking client used by the CLI and the hook.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

use crate::ask;
use crate::notes;
use crate::config::now_ms;
use crate::daemon::AppState;
use crate::hook;
use crate::paths;
use crate::peers;
use crate::plane;
use crate::policy;
use crate::requests::{AskReply, Request};
use crate::sessions::{ListenReply, ListenStart, Meta};
use crate::store::Event;
use crate::flow;

const MAX_REQUEST_BYTES: u64 = 1 << 20;
/// `mewo chat`: default and maximum number of items.
const CHAT_DEFAULT_LIMIT: usize = 20;
const CHAT_MAX_LIMIT: usize = 1000;
/// v4.2: how often a prompt kept only for the console looks whether the
/// console is still on screen (short in tests, which wait for it).
const CONSOLE_CHECK: Duration = Duration::from_millis(if cfg!(test) { 30 } else { 5000 });

// ---------------------------------------------------------------------------
// Client (blocking)
// ---------------------------------------------------------------------------

/// Send one request and read one response line. `timeout` applies to both
/// the write and the read.
pub fn request(req: &Value, timeout: Duration) -> Result<Value> {
    request_with(&paths::socket_path(), req, Some(timeout), timeout)
}

/// Like `request`, at a given socket (the dashboard also reads a legacy
/// `ccnotify` daemon).
pub fn request_at(path: &Path, req: &Value, timeout: Duration) -> Result<Value> {
    request_with(path, req, Some(timeout), timeout)
}

/// Like `request`, but waits for the reply with no read timeout (`mewo ask` /
/// `mewo listen` block until a phone answers). `write_timeout` bounds the
/// send.
pub fn request_blocking(req: &Value, write_timeout: Duration) -> Result<Value> {
    request_with(&paths::socket_path(), req, None, write_timeout)
}

fn request_with(
    path: &Path,
    req: &Value,
    read_timeout: Option<Duration>,
    write_timeout: Duration,
) -> Result<Value> {
    let mut stream = std::os::unix::net::UnixStream::connect(path)
        .with_context(|| format!("connecting to {}", path.display()))?;
    stream.set_read_timeout(read_timeout)?;
    stream.set_write_timeout(Some(write_timeout))?;

    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp)?;
    let resp = resp.trim();
    if resp.is_empty() {
        bail!("empty response from daemon");
    }
    Ok(serde_json::from_str(resp)?)
}

// ---------------------------------------------------------------------------
// Server (daemon side)
// ---------------------------------------------------------------------------

/// Bind the control socket (removing a stale socket file, refusing to start if
/// another daemon is answering on it) and chmod it 600.
pub fn bind() -> Result<UnixListener> {
    let path = paths::socket_path();
    if fs::symlink_metadata(&path).is_ok() {
        if std::os::unix::net::UnixStream::connect(&path).is_ok() {
            bail!(
                "another Mewo on Fire daemon is already running (socket {} is live)",
                path.display()
            );
        }
        let _ = fs::remove_file(&path);
    }
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("binding control socket {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", path.display()))?;
    Ok(listener)
}

pub async fn serve(state: Arc<AppState>, listener: UnixListener) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_conn(state, stream).await {
                        eprintln!("mewo: control: {e:#}");
                    }
                });
            }
            Err(e) => {
                eprintln!("mewo: control accept error: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

async fn handle_conn(state: Arc<AppState>, stream: tokio::net::UnixStream) -> Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(rd.take(MAX_REQUEST_BYTES));
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .map_err(|_| anyhow!("request read timeout"))??;

    let resp = match serde_json::from_str::<Value>(line.trim()) {
        Ok(req) => {
            let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("");
            match cmd {
                "ask" | "listen" => {
                    // Lift the size cap now that the request line is in, so
                    // the EOF watch cannot mistake an exhausted limit for a
                    // closed socket.
                    reader.get_mut().set_limit(u64::MAX);
                    let resp = if cmd == "ask" {
                        handle_ask(&state, &req, &mut reader).await
                    } else {
                        handle_listen(&state, &req, &mut reader).await
                    };
                    match resp {
                        Some(resp) => resp,
                        // The hook went away (answered on the PC / exited):
                        // nobody to reply to.
                        None => return Ok(()),
                    }
                }
                "sessions" => {
                    state.refresh_sessions(None).await;
                    json!({"ok": true, "sessions": state.session_list()})
                }
                // v4.0: what a phone's "New session" and "Open on PC" do, from
                // here (the reply comes when it is done).
                "vscode_session" => {
                    let prompt = req.get("prompt").and_then(Value::as_str).unwrap_or("").trim().to_string();
                    match crate::daemon::vscode_start_check(req.get("cwd").and_then(Value::as_str).unwrap_or(""), &prompt) {
                        Err(error) => json!({"ok": false, "error": error}),
                        Ok(cwd) => {
                            let client_id = format!("local-{}", crate::config::random_hex(6));
                            let done = state.add_start(&cwd, &prompt, &client_id);
                            match crate::daemon::vscode_start(state.starts.clone(), cwd, client_id, done).await {
                                Ok(id) => json!({"ok": true, "session_id": id}),
                                Err(error) => json!({"ok": false, "error": error}),
                            }
                        }
                    }
                }
                "vscode_open" => {
                    let id = req.get("session_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
                    let fallback = state.session_list().into_iter().find(|s| s.id == id).map(|s| s.cwd).unwrap_or_default();
                    let opened = match tokio::task::block_in_place(|| crate::desk::folder_back(&state, &id)) {
                        Ok(()) => crate::daemon::vscode_open(id, fallback).await,
                        Err(e) => Err(e),
                    };
                    match opened {
                        Ok(()) => json!({"ok": true}),
                        Err(error) => json!({"ok": false, "error": error}),
                    }
                }
                // v2.5: the open notes of a design go to the session that made
                // it, as one review message; to a new session when that one
                // is gone. `dry` only shows the message.
                // v4.9: a person's answer for a session of another PC goes as
                // a phone's message does, which a daemon of any version takes.
                "session_send" if is_for_peer(&state, &req) => {
                    let s = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    let frame = json!({"type": "send", "session_id": s("id"), "text": s("text")});
                    peer_sent(&state.peers.forward(&s("pc_id"), frame).await)
                }
                "session_send" => {
                    let id = req.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let text = req.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                    match state.send_message(&id, &text, &format!("console-{}", crate::config::now_ms()), Vec::new()).await {
                        crate::sessions::SendOutcome::Delivered => json!({"ok": true, "how": "delivered"}),
                        crate::sessions::SendOutcome::Queued => json!({"ok": true, "how": "queued"}),
                        crate::sessions::SendOutcome::Rejected(r) => json!({"ok": false, "error": r.to_string()}),
                    }
                }
                // v4.8: "Try again" on a session that stopped on an error.
                "session_retry" => {
                    let id = req.get("id").and_then(Value::as_str).unwrap_or("");
                    match state.retry_session(id).await {
                        crate::sessions::SendOutcome::Rejected(r) => json!({"ok": false, "error": r}),
                        _ => json!({"ok": true}),
                    }
                }
                // v4.11: the console's Sessions view (desk.rs).
                "session_live" => tokio::task::block_in_place(|| crate::desk::live(&state)),
                "session_open" => crate::desk::open(&state, req.get("id").and_then(Value::as_str).unwrap_or("")).await,
                "session_cancel" => {
                    let seen = req.get("seen").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
                    crate::desk::cancel(&state, req.get("id").and_then(Value::as_str).unwrap_or(""), seen).await
                }
                "session_explain" => crate::desk::explain(&state, req.get("id").and_then(Value::as_str).unwrap_or(""), req.get("text").and_then(Value::as_str).unwrap_or("")).await,
                // v4.15: its "/" commands, and side questions a copy of it answers.
                "session_commands" => {
                    let id = req.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let cwd = state.session_list().into_iter().find(|s| s.id == id).map(|s| s.cwd).unwrap_or_default();
                    tokio::task::spawn_blocking(move || crate::commands::list(&id, &cwd)).await.unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}))
                }
                "session_aside" => {
                    let s = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    let (id, text, after) = (s("id"), s("text"), req.get("after").and_then(Value::as_u64));
                    tokio::task::spawn_blocking(move || crate::aside::ask(&id, &text, after)).await.unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}))
                }
                "session_asides" => crate::aside::list(req.get("id").and_then(Value::as_str).unwrap_or("")),
                "session_aside_stop" => crate::aside::stop(req.get("n").and_then(Value::as_u64).unwrap_or(0), req.get("remove").and_then(Value::as_bool).unwrap_or(false)),
                "session_resume" => crate::desk::resume(&state, req.get("id").and_then(Value::as_str).unwrap_or(""), req.get("retry").and_then(Value::as_bool).unwrap_or(false)).await,
                "notes_send" => {
                    let artifact = req.get("artifact").and_then(Value::as_str).unwrap_or("").trim().to_string();
                    let all = notes::list(&artifact);
                    let wanted: Vec<u64> = req.get("ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
                    let send: Vec<&notes::Note> = all.iter().filter(|n| n.status == "open" && (wanted.is_empty() || wanted.contains(&n.id))).collect();
                    if send.is_empty() {
                        json!({"ok": false, "error": "No open notes to send"})
                    } else {
                        let sessions = state.session_list();
                        let owner = sessions.iter().find(|x| x.artifacts.iter().any(|a| a.id == artifact)).cloned();
                        let art = owner.as_ref().and_then(|x| x.artifacts.iter().find(|a| a.id == artifact).cloned());
                        let title = art.as_ref().map(|a| a.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| req.get("title").and_then(Value::as_str).unwrap_or("").to_string());
                        let url = art.as_ref().map(|a| a.url.clone()).filter(|u| !u.is_empty()).unwrap_or_else(|| req.get("url").and_then(Value::as_str).unwrap_or("").to_string());
                        let text = notes::message(&title, &url, &all, &send);
                        if req.get("dry").and_then(Value::as_bool).unwrap_or(false) {
                            json!({"ok": true, "dry": true, "message": text, "session": owner.as_ref().map(|x| x.id.clone()), "count": send.len()})
                        } else {
                            let ids: Vec<u64> = send.iter().map(|n| n.id).collect();
                            let client_id = format!("notes-{}", crate::config::now_ms());
                            let mut how = String::new();
                            let mut err = String::new();
                            if let Some(sess) = &owner {
                                match state.send_message(&sess.id, &text, &client_id, Vec::new()).await {
                                    crate::sessions::SendOutcome::Delivered => how = "delivered".to_string(),
                                    crate::sessions::SendOutcome::Queued => how = "queued".to_string(),
                                    crate::sessions::SendOutcome::Rejected(r) => err = r.to_string(),
                                }
                            }
                            if how.is_empty() {
                                // A new session, in the design session's folder when known.
                                let cwd = owner.as_ref().map(|x| x.cwd.clone()).unwrap_or_default();
                                let prompt = format!("{text}

The design is the Design artifact{}: open it and apply the notes to its boards.", if url.is_empty() { String::new() } else { format!(" at {url}") });
                                match tokio::task::block_in_place(|| crate::runner::open_window(&cwd, &prompt, "Design notes")) {
                                    Ok(_) => how = "new_session".to_string(),
                                    Err(e) => err = if err.is_empty() { e } else { format!("{err}; {e}") },
                                }
                            }
                            if how.is_empty() {
                                json!({"ok": false, "error": err})
                            } else {
                                notes::mark_sent(&artifact, &ids);
                                json!({"ok": true, "how": how, "count": ids.len(), "session": owner.as_ref().map(|x| x.id.clone())})
                            }
                        }
                    }
                }
                // v2.4: a session gone for good, with its feed events. The
                // transcript itself is the caller's to delete.
                "session_forget" => {
                    let id = req.get("session_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
                    match state.find_session(&id) {
                        Ok(s) => {
                            let removed = state.forget_session(&s.id);
                            json!({"ok": true, "session_id": s.id, "removed": removed.0, "events": removed.1})
                        }
                        Err(e) => json!({"ok": false, "error": e}),
                    }
                }
                // v3.3: the operations console's own settings (what it hides, its filters).
                "console_get" => json!({"ok": true, "prefs": crate::console_prefs::load()}),
                "console_set" => match req.get("prefs") {
                    Some(p) => match crate::console_prefs::save(p) {
                        Ok(()) => json!({"ok": true}),
                        Err(e) => json!({"ok": false, "error": e}),
                    },
                    None => json!({"ok": false, "error": "prefs missing"}),
                },
                "chat" => handle_chat(&state, &req).await,
                // v4.2: the console answers a request of a paired PC. This hub
                // checks the answer, sends it and waits for that PC's word.
                "answer" if is_for_peer(&state, &req) => {
                    let pc_id = req.get("pc_id").and_then(Value::as_str).unwrap_or("").to_string();
                    let id = req.get("request_id").and_then(Value::as_str).unwrap_or("").to_string();
                    let answer = req.get("answer").cloned().unwrap_or(Value::Null);
                    let reply = state.peers.answer(&pc_id, &id, &answer).await;
                    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                        eprintln!("mewo: request {id} of peer {pc_id} answered in the console");
                    }
                    reply
                }
                // v2.0: a command for another PC of the network goes through this hub.
                cmd if is_for_peer(&state, &req) => {
                    let pc_id = req.get("pc_id").and_then(Value::as_str).unwrap_or("").to_string();
                    let mut frame = req.clone();
                    if let Some(o) = frame.as_object_mut() {
                        let ty = match cmd {
                            "features" => "get_features".to_string(),
                            "scan" => "get_scan".to_string(),
                            "outbox" => "get_outbox".to_string(),
                            other => other.to_string(),
                        };
                        o.remove("cmd");
                        o.insert("type".to_string(), json!(ty));
                    }
                    state.peers.forward(&pc_id, frame).await
                }
                "peers" => json!({"ok": true, "pc_id": state.config.pc_id, "name": state.config.name, "account": crate::daemon::account_name(), "peers": state.peers.summary()}),
                "peer_scan" => {
                    let secs = req.get("seconds").and_then(Value::as_u64).unwrap_or(3);
                    json!({"ok": true, "found": peers::scan(secs).await})
                }
                "peer_pair" => {
                    let payload: Option<peers::PairPayload> = match req.get("payload") {
                        Some(Value::String(s)) => serde_json::from_str(s).ok(),
                        Some(v @ Value::Object(_)) => serde_json::from_value(v.clone()).ok(),
                        _ => serde_json::from_value(req.clone()).ok(),
                    };
                    match payload {
                        Some(p) => match peers::pair(&state, &p).await {
                            Ok(peer) => json!({"ok": true, "pc_id": peer.pc_id, "name": peer.name}),
                            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
                        },
                        None => json!({"ok": false, "error": "The pairing text is not what `mewo pair` prints"}),
                    }
                }
                "peer_remove" => {
                    let pc_id = req.get("pc_id").and_then(Value::as_str).unwrap_or("");
                    match state.peers.remove(pc_id) {
                        Ok(true) => json!({"ok": true}),
                        Ok(false) => json!({"ok": false, "error": "no such peer"}),
                        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
                    }
                }
                // v1.7: the TORCH flow.
                "features" => state.features_json().await,
                _ => {
                    let resp = handle_request(&state, &req);
                    // v4.3: a reply just finished, or its session ended: the
                    // transcript is read again in a moment, so the messages
                    // to send it holds are listed with nobody polling.
                    if let Some(session_id) = finished_session(&req, &resp) {
                        state.scan_soon(&session_id);
                    }
                    resp
                }
            }
        }
        Err(_) => json!({"ok": false, "error": "bad_json"}),
    };

    let mut out = serde_json::to_string(&resp)?;
    out.push('\n');
    wr.write_all(out.as_bytes()).await?;
    let _ = wr.shutdown().await;
    Ok(())
}

fn handle_request(state: &AppState, req: &Value) -> Value {
    let s = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    match req.get("cmd").and_then(Value::as_str).unwrap_or("") {
        "emit" => {
            let ev = match req.get("event").cloned().map(serde_json::from_value::<Event>) {
                Some(Ok(ev)) => ev,
                _ => return json!({"ok": false, "error": "bad_event"}),
            };
            if !matches!(ev.kind.as_str(), "stop" | "needs_input" | "session_end" | "warning" | "signoff") {
                return json!({"ok": false, "error": "bad_kind"});
            }
            let mut ev = ev;
            ev.message = hook::clean_message(&ev.message);
            // v1.2 private fields (top level of the request).
            let mut meta = Meta::from_request(req);
            if ev.session_id.is_empty() {
                ev.session_id = meta.session_id.clone();
            } else {
                meta.session_id = ev.session_id.clone();
            }
            if meta.cwd.is_empty() {
                meta.cwd = ev.cwd.clone();
            }
            let session = ev.session.clone();
            let kind = ev.kind.clone();
            match state.emit(ev, &meta) {
                Some(stored) => eprintln!(
                    "mewo: event #{} {} [{}] {}",
                    stored.id, stored.kind, stored.project, stored.detail
                ),
                None if kind == "stop" => eprintln!("mewo: session {session} waits for {} background agents", meta.agents),
                None => eprintln!(
                    "mewo: dropped needs_input for session {session} (request pending)"
                ),
            }
            if matches!(kind.as_str(), "stop" | "session_end") {
                state.cancel_session_requests(&session, &kind);
            }
            json!({"ok": true})
        }
        "session_state" => {
            let meta = Meta::from_request(req);
            let new_state = req.get("state").and_then(Value::as_str).unwrap_or("");
            if meta.session_id.is_empty()
                || !matches!(new_state, "working" | "idle" | "waiting" | "ended")
            {
                return json!({"ok": false, "error": "bad_request"});
            }
            state.set_session_state(&meta, new_state, None);
            if new_state == "working" {
                state.cancel_session_requests(&short_id(&meta.session_id), "new prompt");
            }
            json!({"ok": true})
        }
        "pair" => {
            let code = state.new_pair_code();
            let qr = state.pair_payload(&code);
            json!({"ok": true, "qr": qr, "code": code, "expires_in": 300})
        }
        "devices" => json!({"ok": true, "devices": state.device_list()}),
        "revoke" => {
            let id = req.get("id").and_then(Value::as_str).unwrap_or("");
            match state.revoke(id) {
                Ok(true) => json!({"ok": true}),
                Ok(false) => json!({"ok": false, "error": "not_found"}),
                Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
            }
        }
        "status" => state.status_json(),
        // The dashboard's feed: the last events and the requests waiting.
        "events" => {
            let n = req.get("limit").and_then(Value::as_u64).unwrap_or(50).min(500);
            let last = state.last_id();
            json!({"ok": true, "last_id": last, "events": state.events_since(last.saturating_sub(n))})
        }
        "requests" => {
            // v4.2: a console window that is on screen says so with its poll,
            // and a prompt is then kept for it (handle_ask).
            if req.get("console").and_then(Value::as_bool) == Some(true) {
                state.console_here();
            }
            json!({"ok": true, "requests": state.pending_requests()})
        }
        // v4.2: an answer from the console window. The first answer wins, as
        // for a phone; one that does not fit leaves the request pending.
        "answer" => {
            let id = s("request_id");
            // A request of a PC this one is not paired with (any more).
            let pc_id = s("pc_id");
            if !pc_id.is_empty() && pc_id != state.config.pc_id {
                return json!({"ok": false, "error": "That PC is not paired with this one"});
            }
            let reply = state.answer_from_console(&id, req.get("answer").unwrap_or(&Value::Null));
            if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                eprintln!("mewo: request {id} answered in the console");
            }
            reply
        }
        // v1.7 (TORCH policy): signatures, plan status, the self-check scan,
        // starting a planned session, asking for a signature.
        "plane_config" | "plane_test" | "plane_status" | "plane_members" | "plane_projects" | "plane_signin" | "plane_mine" | "plane_tasks" | "plane_task_add" | "plane_task_done" | "plane_sync" | "plane_disconnect" => {
            tokio::task::block_in_place(|| plane_request(state, req))
        }
        "sign" | "plan_status" | "scan" | "set_check" | "start_session" | "request_sign"
        | "flow_next" | "flow_set" | "estimate" | "estimates_done" | "export_handoff" | "uat_user" | "release" | "close_branches" | "new_feature" | "set_role" | "rollback" | "unsign" | "prds" | "set_prd" | "set_design" | "flow_redo" | "build_set" | "session_detail" | "session_stop" | "session_merge"
        | "windows" | "show_session" | "window_stop"
        // v4.3: the messages to send.
        | "outbox" | "outbox_set" | "outbox_remove" => {
            // git and gh run here: off the async threads.
            tokio::task::block_in_place(|| policy_request(state, req))
        }
        // The Reports tab: how each build session ended.
        "reports" => tokio::task::block_in_place(crate::reports::list),
        // v4.17: what a report left for the user is settled.
        "report_settled" => tokio::task::block_in_place(|| crate::reports::settle(&s("id"), req.get("on").and_then(Value::as_bool).unwrap_or(true))),
        // v2.6: the GitHub account the daemon acts as.
        "github_user" => {
            let user = s("user");
            match crate::config::set_github_user(&user) {
                Ok(()) => {
                    crate::github::set_user(&user);
                    let mut v = crate::github::status();
                    v["ok"] = json!(true);
                    v
                }
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        }
        // v4.6: the tick box: with `on`, sets it; always says what it is.
        "auto_continue" => {
            if let Some(on) = req.get("on").and_then(Value::as_bool) {
                if let Err(e) = crate::config::set_auto_continue(on) {
                    return json!({"ok": false, "error": e.to_string()});
                }
                eprintln!("mewo: auto-continue {}", if on { "on" } else { "off" });
            }
            json!({"ok": true, "on": crate::config::auto_continue()})
        }
        // v4.10: the relay from the console: an address turns it on, an
        // empty one off. `status` says whether it is connected.
        "relay_set" => match req.get("url").and_then(Value::as_str).map(|url| state.set_relay(url)) {
            Some(Ok(())) => json!({"ok": true, "relay": state.relay.borrow().url.clone()}),
            Some(Err(e)) => json!({"ok": false, "error": format!("{e:#}")}),
            None => json!({"ok": false, "error": "url missing"}),
        },
        // v4.6: `mewo headless` about its own run.
        "reconnect" => {
            let meta = Meta::from_request(req);
            let phase = s("phase");
            if meta.session_id.is_empty() || !matches!(phase.as_str(), "waiting" | "gave_up" | "off" | "failed" | "stopped") {
                return json!({"ok": false, "error": "bad_request"});
            }
            state.headless_lost(&meta, &phase);
            json!({"ok": true})
        }
        // v2.7: the work hours of the build autopilot.
        "work_hours" => {
            let hours = s("hours");
            if !hours.is_empty() && crate::clock::parse_hours(&hours).is_none() {
                return json!({"ok": false, "error": "Hours look like 09:00-18:00"});
            }
            let days: Vec<u8> = req.get("days").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).map(|d| d as u8).collect()).unwrap_or_default();
            match crate::config::set_work_hours(&hours, &days) {
                Ok(()) => {
                    let mut v = crate::clock::describe(&hours, &days);
                    v["ok"] = json!(true);
                    v
                }
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        }
        "github_status" => {
            let mut v = crate::github::status();
            v["ok"] = json!(true);
            v
        }
        // v2.5: review notes pinned on a design's boards.
        "notes" => json!({"ok": true, "notes": notes::list(&s("artifact")).iter().map(notes::to_json).collect::<Vec<_>>()}),
        "note_add" => match notes::add(
            &s("artifact"),
            &s("board"),
            &s("board_title"),
            req.get("x").and_then(Value::as_f64).unwrap_or(0.5),
            req.get("y").and_then(Value::as_f64).unwrap_or(0.5),
            &s("text"),
            &s("by"),
        ) {
            Ok(n) => json!({"ok": true, "note": notes::to_json(&n)}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "note_set" => match notes::set(&s("artifact"), req.get("id").and_then(Value::as_u64).unwrap_or(0), req.get("text").and_then(Value::as_str), req.get("status").and_then(Value::as_str)) {
            Ok(n) => json!({"ok": true, "note": notes::to_json(&n)}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "note_remove" => json!({"ok": true, "removed": notes::remove(&s("artifact"), req.get("id").and_then(Value::as_u64).unwrap_or(0))}),
        "new_session" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
            let prompt = req.get("prompt").and_then(Value::as_str).unwrap_or("");
            // A Mewo session window, never Claude Desktop.
            match tokio::task::block_in_place(|| crate::runner::open_window(cwd, prompt, "New session")) {
                Ok(_) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        _ => json!({"ok": false, "error": "unknown_cmd"}),
    }
}

/// The Plane commands (v2.1).
pub(crate) fn plane_request(state: &AppState, req: &Value) -> Value {
    let s = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    match s("cmd").as_str() {
        "plane_status" => {
            let mut v = plane::status();
            if let Some(o) = v.as_object_mut() {
                o.insert("members".to_string(), json!(cached_members(false)));
            }
            v
        }
        "plane_members" => json!({"ok": true, "members": cached_members(true)}),
        "plane_test" | "plane_projects" => {
            let mut c = plane::load();
            if !s("base_url").is_empty() {
                c.base_url = s("base_url");
            }
            if !s("workspace").is_empty() {
                c.workspace = s("workspace");
            }
            if !s("token").is_empty() {
                c.token = s("token");
            }
            if c.base_url.is_empty() || c.token.is_empty() {
                return json!({"ok": false, "error": "The address and a token are needed"});
            }
            let me = match plane::me(&c.base_url, &c.token) {
                Ok(m) => m,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            let projects = if c.workspace.is_empty() { Vec::new() } else { plane::projects(&c).unwrap_or_default() };
            let members = if c.workspace.is_empty() { Vec::new() } else { plane::members(&c).unwrap_or_default() };
            json!({"ok": true, "me": me, "projects": projects, "members": members.len(), "members_list": members})
        }
        "plane_config" => {
            let mut c = plane::load();
            c.base_url = s("base_url").trim_end_matches('/').to_string();
            c.app_url = s("app_url").trim_end_matches('/').to_string();
            c.workspace = s("workspace");
            if c.project_id != s("project_id") {
                c.states.clear();
                c.items_path.clear();
            }
            c.project_id = s("project_id");
            c.project_name = s("project_name");
            if !s("token").is_empty() {
                c.token = s("token");
            }
            match plane::save(&c) {
                Ok(()) => {
                    let _ = cached_members(true);
                    json!({"ok": true, "config": c.public()})
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "plane_disconnect" => match plane::save(&plane::PlaneConfig::default()) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "plane_signin" => match plane::signin(&s("token"), &s("phone")) {
            Ok(who) => json!({"ok": true, "me": who}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "plane_mine" => {
            let plane_id = if !s("plane_id").is_empty() { s("plane_id") } else { plane::person_for_phone(&s("phone")).map(|p| p.plane_id).unwrap_or_default() };
            if plane_id.is_empty() {
                return json!({"ok": false, "error": "Sign in with Plane first (Settings)", "items": []});
            }
            json!({"ok": true, "items": plane::mine(&plane_id), "me": plane::person_for_phone(&s("phone"))})
        }
        "plane_sync" => {
            let feats = state.local_features();
            match plane::sync_once(feats) {
                Ok(n) => json!({"ok": true, "touched": n}),
                Err(e) => {
                    plane::record_error(&e);
                    json!({"ok": false, "error": e})
                }
            }
        }
        "plane_tasks" | "plane_task_add" | "plane_task_done" => {
            if s("cmd") == "plane_task_done" {
                return match plane::set_task_done(&s("id"), req.get("done").and_then(Value::as_bool).unwrap_or(true)) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e}),
                };
            }
            let key = s("feature");
            let Some(ws) = workspace_of(&s("workspace"), &key) else {
                return json!({"ok": false, "error": no_workspace(&format!("No workspace with the feature {key}"))});
            };
            let n = req.get("n").and_then(Value::as_u64).unwrap_or(0) as u32;
            if s("cmd") == "plane_tasks" {
                match plane::tasks(&ws, &key, n) {
                    Ok(t) => json!({"ok": true, "tasks": t}),
                    Err(e) => json!({"ok": false, "error": e, "tasks": []}),
                }
            } else {
                let assignee = plane::person_for_phone(&s("phone")).map(|p| p.plane_id).unwrap_or_default();
                match plane::add_task(&ws, &key, n, &s("name"), &assignee) {
                    Ok(v) => v,
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
        }
        _ => json!({"ok": false, "error": "unknown_cmd"}),
    }
}

/// The workspace's members, kept five minutes (Plane allows 60 calls a minute).
fn cached_members(refresh: bool) -> Vec<Value> {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, Vec<Value>)>> = std::sync::Mutex::new(None);
    if !refresh {
        let g = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, list)) = g.as_ref() {
            if at.elapsed() < std::time::Duration::from_secs(300) {
                return list.clone();
            }
        }
    }
    let c = plane::load();
    if c.base_url.is_empty() || c.workspace.is_empty() || c.token.is_empty() {
        return Vec::new();
    }
    // The network call runs with no lock held.
    let list = plane::members(&c).unwrap_or_default();
    *CACHE.lock().unwrap_or_else(|p| p.into_inner()) = Some((std::time::Instant::now(), list.clone()));
    list
}

/// v4.3: the session whose reply just finished or which just ended, when
/// `req` is the `emit` of a hook that says so (`stop` after a reply,
/// `session_end`) and the daemon took it (`resp`). Its transcript is worth
/// reading now.
fn finished_session(req: &Value, resp: &Value) -> Option<String> {
    if req.get("cmd").and_then(Value::as_str) != Some("emit") || resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let event = req.get("event")?;
    if !matches!(event.get("kind").and_then(Value::as_str), Some("stop" | "session_end")) {
        return None;
    }
    // As the `emit` arm of handle_request: the event's id, else the hook's.
    [event.get("session_id"), req.get("session_id")]
        .into_iter()
        .filter_map(|id| id.and_then(Value::as_str))
        .map(str::trim)
        .find(|id| !id.is_empty())
        .map(str::to_string)
}

/// v4.9: a peer's `send_result` as the reply to `session_send`. What
/// `forward` says itself (not connected, no answer) stays as it is.
fn peer_sent(reply: &Value) -> Value {
    let s = |k: &str| reply.get(k).and_then(Value::as_str).unwrap_or("");
    match s("status") {
        how @ ("delivered" | "queued") => json!({"ok": true, "how": how}),
        "rejected" => json!({"ok": false, "error": s("reason")}),
        _ => json!({"ok": false, "error": if s("error").is_empty() { "No answer" } else { s("error") }}),
    }
}

/// A request carrying another PC's `pc_id` (v2.0).
fn is_for_peer(state: &AppState, req: &Value) -> bool {
    // The peer list itself is managed here, never forwarded.
    if matches!(req.get("cmd").and_then(Value::as_str).unwrap_or(""), "peers" | "peer_scan" | "peer_pair" | "peer_remove") {
        return false;
    }
    match req.get("pc_id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() && id != state.config.pc_id => state.peers.is_peer(id),
        _ => false,
    }
}

/// The policy commands (v1.7). `workspace` names the workspace; when
/// absent, the one feature `feature` is in.
pub(crate) fn policy_request(state: &AppState, req: &Value) -> Value {
    let s = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let cmd = s("cmd");
    // v3.4: the Mewo Session windows, for the phone's Windows tab.
    if cmd == "windows" {
        return json!({"ok": true, "windows": crate::windows::list(&state.session_list())});
    }
    if cmd == "show_session" || cmd == "window_stop" {
        let pid = req.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let r = if cmd == "show_session" { crate::windows::show(pid) } else { crate::windows::stop(pid) };
        return match r {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": e}),
        };
    }
    if cmd == "scan" {
        let session_id = s("session_id");
        let (dir, feature) = if !session_id.is_empty() {
            state
                .session_list()
                .into_iter()
                .find(|x| x.id == session_id)
                .map(|x| (x.cwd, x.feature))
                .unwrap_or_default()
        } else {
            (s("dir"), String::new())
        };
        let base = s("base");
        let feature_branch = if !base.is_empty() {
            base
        } else {
            feature_branch_of(&dir, &feature)
        };
        let ok_words = design_words(&dir, &feature);
        return serde_json::to_value(policy::scan(&dir, &feature_branch, &ok_words)).unwrap_or(Value::Null);
    }
    // v4.3: the messages the sessions asked the user to send.
    if cmd == "outbox" {
        return json!({"ok": true, "items": state.outbox_list()});
    }
    if cmd == "outbox_set" {
        // Sent or not sent has to be said: a frame without it changes nothing.
        let Some(sent) = req.get("sent").and_then(Value::as_bool) else {
            return json!({"ok": false, "error": "bad_request"});
        };
        return match state.outbox_set(&s("id"), sent) {
            Some(item) => json!({"ok": true, "item": item}),
            None => json!({"ok": false, "error": "not_found"}),
        };
    }
    if cmd == "outbox_remove" {
        return if state.outbox_remove(&s("id")) {
            json!({"ok": true})
        } else {
            json!({"ok": false, "error": "not_found"})
        };
    }
    if cmd == "set_check" {
        let index = req.get("index").and_then(Value::as_u64).unwrap_or(99) as usize;
        let checked = req.get("checked").and_then(Value::as_bool).unwrap_or(false);
        return match state.set_check(&s("session_id"), index, checked) {
            Some(session) => json!({"ok": true, "checks": session.checks}),
            None => json!({"ok": false, "error": "unknown session or line"}),
        };
    }
    // Workspace-level commands (v1.8).
    if cmd == "set_role" || cmd == "new_feature" {
        let Some(ws) = (if s("workspace").is_empty() { policy::workspaces().into_iter().next() } else { policy::workspace_for(&s("workspace")) }) else {
            return json!({"ok": false, "error": no_workspace("No workspace known yet")});
        };
        return match cmd.as_str() {
            "set_role" => match flow::set_role(&ws, &s("role"), &s("name"), &s("phone"), &s("pc"), &s("plane")) {
                Ok(list) => json!({"ok": true, "roles": list}),
                Err(e) => json!({"ok": false, "error": e}),
            },
            _ => {
                let light = req.get("light").and_then(Value::as_bool).unwrap_or(false);
                flow::new_feature(&ws, &s("app"), &s("slug"), light)
            }
        };
    }
    let key = s("feature");
    let Some(ws) = workspace_of(&s("workspace"), &key) else {
        return json!({"ok": false, "error": no_workspace(&format!("No workspace with the feature {key}"))});
    };
    match cmd.as_str() {
        // Policy V1.5: the app owner signs PRD V1.0 with spec V1.0, the
        // product lead the App Brief; each becomes a new V1.0 file.
        "sign" if matches!(s("gate").as_str(), "prd" | "spec" | "brief") => match state.feature(&ws, &key) {
            Some(f) => {
                let r = if s("gate") == "brief" { flow::sign_brief(&ws, &f, &s("name")) } else { flow::sign_prd(&ws, &f, &s("name")) };
                match r {
                    Ok(v) => v,
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "sign" => {
            let checks: Vec<bool> = req.get("checks").and_then(Value::as_array).map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect()).unwrap_or_default();
            match policy::sign(&ws, &key, &s("gate"), &s("role"), &s("name"), &checks) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        // v1.8: the flow runner.
        "flow_next" => match state.feature(&ws, &key) {
            Some(f) => state.flow_execute(&ws, &f, None, &s("name")),
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        // v2.6: everything about one plan session: its run, its review, its live
        // Claude sessions with their last steps, timing and a rough estimate.
        "session_detail" => match state.feature(&ws, &key) {
            Some(f) => session_detail(state, &ws, &f, req.get("n").and_then(Value::as_u64).unwrap_or(0) as u32),
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "session_stop" => match state.feature(&ws, &key) {
            Some(f) => {
                let n = req.get("n").and_then(Value::as_u64).unwrap_or(0) as u32;
                let st = flow::get(&ws, &f.key);
                let pid = st.runs.iter().rev().find(|r| r.step == 9 && r.note == n.to_string()).map(|r| r.pid).unwrap_or(0);
                let review_pid = st.history.iter().rev().find(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(n as u64)).and_then(|j| j.data.get("pid").and_then(Value::as_u64)).unwrap_or(0) as u32;
                let mut stopped = Vec::new();
                for p in [pid, review_pid] {
                    if p != 0 && crate::runner::alive(p) {
                        let _ = std::process::Command::new("kill").arg(p.to_string()).status();
                        stopped.push(p);
                    }
                }
                if stopped.is_empty() {
                    json!({"ok": false, "error": "No headless run of this session is alive"})
                } else {
                    flow::update(&ws, &f.key, |x| x.note(format!("Session {n} stopped by hand")));
                    flow::journal(&ws, &f.key, "stop", &format!("Session {n} stopped by hand"), Vec::new(), "", false, json!({"session": n, "pids": stopped}));
                    json!({"ok": true, "stopped": stopped})
                }
            }
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        // The Merge button of a plan session's open pull request.
        "session_merge" => match state.feature(&ws, &key) {
            Some(f) => session_merge(state, &ws, &f, req),
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        // v2.6: the build autopilot.
        "build_set" => match state.feature(&ws, &key) {
            // An option of its own: it changes nothing about the build.
            Some(f) if req.get("close_done").is_some() => match req.get("close_done").and_then(Value::as_bool) {
                Some(on) => crate::tidy::set(&ws, &f, on),
                None => json!({"ok": false, "error": "close_done is true or false"}),
            },
            // v4.11: a session that was held back is the autopilot's again.
            Some(f) if req.get("unhold").is_some() => match req.get("unhold").and_then(Value::as_u64) {
                Some(n) => {
                    flow::update(&ws, &f.key, |x| {
                        x.build_hold.retain(|h| u64::from(*h) != n);
                        x.note(format!("Session {n} given back to the autopilot"));
                    });
                    json!({"ok": true})
                }
                None => json!({"ok": false, "error": "unhold is a session number"}),
            },
            // So is the model of the sessions still to start.
            Some(f) if req.get("model").is_some() => match req.get("model").and_then(Value::as_str) {
                Some(m) => flow::set_build_model(&ws, &f, m),
                None => json!({"ok": false, "error": "model is a name, or empty for the tier's"}),
            },
            Some(f) => {
                let on = req.get("on").and_then(Value::as_bool).unwrap_or(true);
                if on {
                    if let Err(e) = crate::runner::ready() {
                        return json!({"ok": false, "error": e});
                    }
                }
                // Pause: off, with a time to come back (the next work hours, or
                // a given time), and "stop now" ends what runs.
                let (hours, days) = crate::config::work_hours();
                let resume_at = if on {
                    0
                } else if req.get("resume_next_work").and_then(Value::as_bool).unwrap_or(false) {
                    let t = crate::clock::next_start(&hours, &days);
                    if t <= now_ms() + 60_000 { now_ms() + 12 * 60 * 60 * 1000 } else { t }
                } else {
                    req.get("resume_at").and_then(Value::as_u64).unwrap_or(0)
                };
                let mut v = flow::set_build(&ws, &f, on, req.get("parallel").and_then(Value::as_u64).map(|p| p as u8), req.get("review").and_then(Value::as_bool), resume_at, req.get("merge_on_pass").and_then(Value::as_bool), req.get("attended").and_then(Value::as_bool));
                if !on && req.get("stop_running").and_then(Value::as_bool).unwrap_or(false) {
                    let st = flow::get(&ws, &f.key);
                    let pids = flow::alive_pids(&st);
                    for p in &pids {
                        let _ = std::process::Command::new("kill").arg(p.to_string()).status();
                    }
                    if !pids.is_empty() {
                        flow::update(&ws, &f.key, |x| x.note(format!("Stopped {} running session{}", pids.len(), if pids.len() == 1 { "" } else { "s" })));
                        flow::journal(&ws, &f.key, "stop", &format!("Stopped {} running session{} by hand", pids.len(), if pids.len() == 1 { "" } else { "s" }), Vec::new(), "", false, json!({"pids": pids}));
                    }
                    v["stopped"] = json!(pids.len());
                }
                // v3.3: the run's own instructions, when given.
                let nums = |k: &str| req.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).map(|n| n as u32).collect::<Vec<u32>>());
                let note = req.get("note").and_then(Value::as_str).map(str::to_string);
                if note.is_some() || ["hold", "order", "fresh"].iter().any(|k| req.get(*k).is_some()) {
                    v["run"] = flow::set_build_run(&ws, &f, note, nums("hold"), nums("order"), nums("fresh"));
                }
                v
            }
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        // v2.4: a step's session again. `dry` only shows the action.
        "flow_redo" => match state.feature(&ws, &key) {
            Some(f) => {
                // v3.8: a step code ("1b" is the spec); an older client sends a number.
                let code = req.get("code").and_then(Value::as_str).map(str::to_string).filter(|c| !c.is_empty()).unwrap_or_else(|| req.get("step").and_then(Value::as_u64).unwrap_or(0).to_string());
                let step = flow::step_of(&code);
                let st = flow::get(&ws, &f.key);
                match flow::redo_action(&ws, &f, &st, &code) {
                    Some(a) => {
                        if req.get("dry").and_then(Value::as_bool).unwrap_or(false) {
                            return json!({"ok": true, "action": a});
                        }
                        let prev = st.design_since;
                        if code == "4" {
                            flow::update(&ws, &f.key, |st| {
                                st.design_since = crate::config::now_ms();
                                st.note("Design restarted: the earlier boards no longer count");
                            });
                        }
                        let r = state.flow_execute(&ws, &f, Some(a), &s("name"));
                        let ok = r.get("ok").and_then(Value::as_bool).unwrap_or(false);
                        if code == "4" {
                            if ok {
                                flow::journal(&ws, &f.key, "redo", "Design restarted", Vec::new(), "", true, json!({"prev": prev, "step": step}));
                            } else {
                                flow::update(&ws, &f.key, |st| st.design_since = prev);
                            }
                        }
                        r
                    }
                    None => json!({"ok": false, "error": format!("Step {code} has no session to run again")}),
                }
            }
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        // v3.8 (policy V1.5): what a person marks: the spec's decided
        // version (step 1b), a part with no page (no spec), the alignment
        // review held with its design track (step 3). `on: false` clears it.
        "flow_set" if req.get("mark").is_some() => {
            let mark = s("mark");
            let on = req.get("on").and_then(Value::as_bool).unwrap_or(true);
            let track = s("track");
            let prev = flow::get(&ws, &key);
            let title = match (mark.as_str(), on) {
                ("spec_decided", true) => "The spec's decided version is saved".to_string(),
                ("no_page", true) => "The part adds or changes no page: no spec".to_string(),
                ("aligned", true) => format!("Alignment review held{}", if track.is_empty() { String::new() } else { format!("; design track: {track}") }),
                ("spec_decided" | "no_page" | "aligned", false) => format!("Mark removed: {mark}"),
                _ => return json!({"ok": false, "error": format!("Unknown mark: {mark}")}),
            };
            let st = flow::update(&ws, &key, |st| {
                match mark.as_str() {
                    "spec_decided" => st.spec_decided = on,
                    "no_page" => st.no_page = on,
                    _ => {
                        st.aligned_at = if on { crate::config::now_ms() } else { 0 };
                        if on && !track.is_empty() {
                            st.design_track = track.clone();
                        } else if !on {
                            st.design_track = String::new();
                        }
                    }
                }
                st.note(title.clone());
            });
            flow::journal(&ws, &key, "mark", &title, Vec::new(), "", true, json!({"mark": mark, "on": on, "prev_track": prev.design_track, "prev_aligned": prev.aligned_at}));
            policy::invalidate();
            json!({"ok": true, "spec_decided": st.spec_decided, "no_page": st.no_page, "aligned_at": st.aligned_at, "design_track": st.design_track})
        }
        "flow_set" => {
            let on = req.get("autopilot").and_then(Value::as_bool).unwrap_or(false);
            let st = flow::update(&ws, &key, |st| {
                st.autopilot = on;
                st.note(if on { "Autopilot on" } else { "Autopilot off" });
            });
            json!({"ok": true, "autopilot": st.autopilot})
        }
        "estimate" => {
            let days = req.get("days").and_then(Value::as_f64).unwrap_or(0.0);
            let role = s("role");
            if !flow::ESTIMATE_ROLES.iter().any(|r| r.eq_ignore_ascii_case(&role)) {
                return json!({"ok": false, "error": format!("Estimates come from {}", flow::ESTIMATE_ROLES.join(", "))});
            }
            let st = flow::update(&ws, &key, |st| {
                st.estimates.retain(|e| !e.role.eq_ignore_ascii_case(&role));
                st.estimates.push(flow::Estimate { role: role.clone(), name: s("name"), days, assumptions: s("assumptions"), ts: crate::config::now_ms() });
                st.note(format!("Estimate from {}: {} days", role, days));
            });
            flow::journal(&ws, &key, "estimate", &format!("Estimate from {role}: {days} days"), Vec::new(), "", true, json!({"role": role}));
            json!({"ok": true, "estimates": st.estimates})
        }
        "estimates_done" => {
            flow::update(&ws, &key, |st| {
                st.estimates_done = true;
                st.note("Estimates recorded in the PRD");
            });
            flow::journal(&ws, &key, "estimates_done", "Estimates marked as in the PRD", Vec::new(), "", true, Value::Null);
            json!({"ok": true})
        }
        // v2.2: which PRD a feature follows.
        "prds" => match state.feature(&ws, &key) {
            Some(f) => json!({"ok": true, "prd": f.prd, "source": f.prd_source, "prds": policy::prd_choices(&ws, &f.app, &flow::picked_prd(&ws, &f.key))}),
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "set_prd" => match state.feature(&ws, &key) {
            Some(f) => match flow::set_prd(&ws, &f, &s("prd")) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        // v2.3: the design system the feature follows.
        "set_design" => match state.feature(&ws, &key) {
            Some(f) => match flow::set_design(&ws, &f, &s("name"), &s("repo"), &s("dir"), &s("reference")) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "unsign" => match state.feature(&ws, &key) {
            Some(f) => match flow::unsign(&ws, &f, &s("gate"), &s("role")) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "rollback" => match state.feature(&ws, &key) {
            Some(f) => match flow::rollback(&ws, &f, req.get("id").and_then(Value::as_u64).unwrap_or(0)) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "export_handoff" => match state.feature(&ws, &key) {
            Some(f) => match flow::export_handoff(&ws, &f, &state.session_list()) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "uat_user" => match state.feature(&ws, &key) {
            Some(f) => match flow::uat_user(&ws, &f, &s("user"), &s("role"), req.get("unaided").and_then(Value::as_bool).unwrap_or(false), &s("notes")) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "release" => match state.feature(&ws, &key) {
            Some(f) => match flow::release(&ws, &f, &s("name")) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "close_branches" => match state.feature(&ws, &key) {
            Some(f) => flow::close_branches(&ws, &f),
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        "plan_status" => {
            let n = req.get("n").and_then(Value::as_u64).unwrap_or(0) as u32;
            match policy::set_plan_status(&ws, &key, n, &s("status"), &s("pr")) {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "start_session" => {
            let n = req.get("n").and_then(Value::as_u64).unwrap_or(0) as u32;
            let Some(f) = policy::features(&ws).into_iter().find(|f| f.key == key) else {
                return json!({"ok": false, "error": "unknown feature"});
            };
            let Some(ps) = f.plan.as_ref().and_then(|p| p.sessions.iter().find(|x| x.n == n).cloned()) else {
                return json!({"ok": false, "error": format!("The plan has no session {n}")});
            };
            if ps.prompt.is_empty() {
                return json!({"ok": false, "error": format!("Session {n} has no prompt in the plan yet")});
            }
            // The way "Build with me" starts one: the repository on the feature branch, its own worktree,
            // a Mewo session window; the plan says In progress and the run is remembered. Never Claude Desktop.
            let title = format!("Start session {n}");
            match tokio::runtime::Handle::current().block_on(crate::daemon::start_build_session(state, &ws, &f, &ps, &ps.prompt, ps.tier, &title, true)) {
                Ok(pid) => {
                    // v4.11: started by hand, so no longer held back (Cancel does that).
                    flow::update(&ws, &f.key, |x| x.build_hold.retain(|h| *h != n));
                    json!({"ok": true, "folder": ps.folder, "pid": pid})
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "request_sign" => match state.feature(&ws, &key) {
            Some(f) => state.ask_signature(&ws, &f, &s("gate"), &s("role"), &s("name")),
            None => json!({"ok": false, "error": "unknown feature"}),
        },
        _ => json!({"ok": false, "error": "unknown_cmd"}),
    }
}

/// The feature branch a session's changes go into, from its feature.
fn feature_branch_of(dir: &str, feature: &str) -> String {
    if feature.is_empty() {
        return String::new();
    }
    let Some(ws) = policy::workspace_for(dir) else { return String::new() };
    policy::features(&ws).into_iter().find(|f| f.key == feature).map(|f| f.branch).unwrap_or_default()
}

/// The last `max` characters of the newest run log matching `prefix`
/// (and `-review-` only when `review`).
pub(crate) fn run_log_tail(prefix: &str, review: bool, max: usize) -> (String, String) {
    let dir = crate::paths::state_dir().join("runs");
    let Ok(rd) = std::fs::read_dir(&dir) else { return (String::new(), String::new()) };
    let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(prefix) && n.ends_with(".log") && n.contains("-review-") == review).collect();
    names.sort();
    let Some(name) = names.pop() else { return (String::new(), String::new()) };
    let tail = |p: std::path::PathBuf| -> String {
        let t = std::fs::read_to_string(p).unwrap_or_default();
        let start = t.char_indices().rev().nth(max).map(|(i, _)| i).unwrap_or(0);
        t[start..].to_string()
    };
    (tail(dir.join(&name)), tail(dir.join(name.replace(".log", ".err"))))
}

/// The Merge button. The first call merges nothing: it answers `ask` with
/// what speaks against the merge (`doubts`) and the last commit (`head`).
/// The second brings them back as `seen`, `head` and `base`, and merges only
/// when nothing changed since: a person overrules what they were shown.
fn session_merge(state: &AppState, ws: &std::path::Path, f: &policy::Feature, req: &Value) -> Value {
    let no = |e: String| json!({"ok": false, "error": e});
    let n = req.get("n").and_then(Value::as_u64).unwrap_or(0) as u32;
    let Some(ps) = f.plan.as_ref().and_then(|p| p.sessions.iter().find(|x| x.n == n)) else { return no(format!("The plan has no session {n}")) };
    if ps.pr_url.is_empty() {
        return no(format!("Session {n} has no pull request yet"));
    }
    let now = match crate::prs::pr_now(&ps.folder, &ps.pr_url) {
        Ok(v) => v,
        Err(e) => return no(format!("Not merged: {e}")),
    };
    let field = |k: &str| now.get(k).and_then(Value::as_str).unwrap_or("");
    match field("state") {
        "OPEN" => {}
        "MERGED" => {
            state.prs.merged(&ps.pr_url);
            return json!({"ok": true, "merged": true, "already": true});
        }
        _ => return no("Its pull request is closed, so there is nothing to merge".to_string()),
    }
    if field("mergeable") == "CONFLICTING" {
        return no(format!("Not merged: it conflicts with {}. Ask its session to bring it up to date first", field("baseRefName")));
    }
    let st = flow::get(ws, &f.key);
    let run = st.runs.iter().rev().find(|r| r.step == 9 && r.note == n.to_string());
    let review_pid = st.history.iter().rev().find(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(n as u64)).and_then(|j| j.data.get("pid").and_then(Value::as_u64)).unwrap_or(0) as u32;
    let review = if !st.reviews.contains_key(&n) {
        Review::None
    } else if review_pid != 0 && crate::runner::alive(review_pid) {
        Review::Running
    } else if crate::reports::review_lets_merge(&run_log_tail(&format!("{}-S{n}-", f.slug), true, usize::MAX).0, n) {
        Review::Passed
    } else {
        Review::NotPassed
    };
    // Not `ps.running`: a hook's "waiting" is also said of a session that finished.
    let working = ps.live.iter().any(|x| x.get("state").and_then(Value::as_str) == Some("working")) || run.is_some_and(|r| crate::tidy::at_work(r.pid));
    let word = run.map(|r| (r.blocked_at, crate::reports::word_of_run(&f.key, r)));
    let merged: Vec<u32> = f.plan.iter().flat_map(|p| &p.sessions).filter(|x| x.effective == "merged").map(|x| x.n).collect();
    let doubts = merge_doubts(ps, &now, review, working, word, &merged);
    let seen: Option<Vec<&str>> = req.get("seen").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect());
    let head = req.get("head").and_then(Value::as_str).unwrap_or("");
    let agreed = seen.is_some_and(|seen| doubts.iter().all(|d| seen.contains(&d.as_str()))) && !head.is_empty() && head == field("headRefOid") && req.get("base").and_then(Value::as_str) == Some(field("baseRefName"));
    if !agreed {
        return json!({"ok": true, "ask": true, "doubts": doubts, "head": field("headRefOid"), "base": field("baseRefName"), "pr": ps.pr_url, "number": ps.pr_number});
    }
    if let Err(e) = crate::prs::merge_by_hand(&ps.folder, &ps.pr_url, &now) {
        return no(format!("Not merged: {e}"));
    }
    state.prs.merged(&ps.pr_url);
    flow::update(ws, &f.key, |x| x.note(format!("Session {n} merged by hand: {}", ps.pr_url)));
    flow::journal(ws, &f.key, "merge", &format!("Session {n} merged by hand"), Vec::new(), "", false, json!({"session": n, "pr": ps.pr_url, "by_hand": true, "despite": doubts}));
    // The plan follows, as the build autopilot would do it; a commit and a
    // push take their time, and the merge stands without them.
    if policy::status_to_write(&ps.status, "merged").is_some() {
        let (ws, key, pr) = (ws.to_path_buf(), f.key.clone(), ps.pr_url.clone());
        std::thread::spawn(move || {
            if let Err(e) = policy::set_plan_status(&ws, &key, n, "Merged", &pr) {
                flow::update(&ws, &key, |x| x.note(format!("Session {n} is merged, but the plan could not be updated: {e}")));
            }
        });
    }
    json!({"ok": true, "merged": true})
}

#[derive(Clone, Copy, PartialEq)]
enum Review {
    None,
    Running,
    NotPassed,
    Passed,
}

/// What speaks against merging a session's open pull request, in sentences
/// for the person who asked for it. `word`: when the plan last said Blocked
/// during its run, and what its session said; None when Mewo did not start it.
fn merge_doubts(ps: &policy::PlanSession, now: &Value, review: Review, working: bool, word: Option<(u64, Option<(crate::reports::Word, u64)>)>, merged: &[u32]) -> Vec<String> {
    use crate::reports::Word;
    let mut out = Vec::new();
    if policy::says_blocked(&ps.status) {
        out.push(format!("The plan says \"{}\".", ps.status.trim()));
    }
    match word {
        Some((_, Some((Word::Blocked, _)))) => out.push("Its session said BLOCKED and has not said UNBLOCKED since.".to_string()),
        Some((at, Some((w, t)))) if at != 0 && (w != Word::Free || t < at) => out.push("The plan said Blocked, and its session has not said UNBLOCKED since.".to_string()),
        Some((_, None)) => out.push("Mewo could not read whether its session is blocked.".to_string()),
        _ => {}
    }
    if now.get("isDraft").and_then(Value::as_bool).unwrap_or(false) {
        out.push("It is a draft. Merging marks it as ready first.".to_string());
    }
    let after: Vec<String> = ps.depends_on.iter().filter(|d| !merged.contains(d)).map(|d| d.to_string()).collect();
    if !after.is_empty() {
        out.push(format!("It comes after session {}, not merged yet.", after.join(", ")));
    }
    if working {
        out.push("Its session is still at work: what it does next would not be in the merge.".to_string());
    }
    match review {
        Review::None => out.push("No review has checked it.".to_string()),
        Review::Running => out.push("Its review is still running.".to_string()),
        Review::NotPassed => out.push("Its review does not say that it is ready to merge.".to_string()),
        Review::Passed => {}
    }
    let count = |k: &str| now.get(k).and_then(Value::as_u64).unwrap_or(0);
    if count("failed") > 0 {
        out.push("Checks on GitHub failed.".to_string());
    }
    if count("pending") > 0 {
        out.push("Checks on GitHub are still running.".to_string());
    }
    if now.get("mergeable").and_then(Value::as_str) == Some("UNKNOWN") {
        out.push("GitHub does not say yet whether it can be merged.".to_string());
    }
    match now.get("mergeStateStatus").and_then(Value::as_str) {
        Some("BLOCKED") => out.push("GitHub's own rules hold it back (an approval or a check is missing), so GitHub may refuse.".to_string()),
        Some("BEHIND") => out.push("It is behind the branch it goes into, so GitHub may refuse.".to_string()),
        _ => {}
    }
    out
}

/// v2.6: one plan session in full, for the console and the phone.
fn session_detail(state: &AppState, ws: &std::path::Path, f: &policy::Feature, n: u32) -> Value {
    let Some(plan) = &f.plan else { return json!({"ok": false, "error": "no plan"}) };
    let Some(ps) = plan.sessions.iter().find(|s| s.n == n) else { return json!({"ok": false, "error": format!("no session {n}")}) };
    let st = flow::get(ws, &f.key);
    let now = now_ms();
    let runs: Vec<&flow::Run> = st.runs.iter().filter(|r| r.step == 9 && r.note == n.to_string()).collect();
    let run = runs.last().map(|r| {
        let alive = r.pid != 0 && crate::runner::alive(r.pid);
        let (log, err) = run_log_tail(&format!("{}-S{}-", f.slug, n), false, 1600);
        json!({"started": r.started, "pid": r.pid, "headless": r.pid != 0, "alive": alive, "exit": crate::runner::exit_code(r.pid), "elapsed_s": now.saturating_sub(r.started) / 1000, "attempt": runs.len(), "log": log, "err": err, "folder": r.folder})
    });
    let review_pid = st.history.iter().rev().find(|j| j.kind == "review" && j.data.get("session").and_then(Value::as_u64) == Some(n as u64)).and_then(|j| j.data.get("pid").and_then(Value::as_u64)).unwrap_or(0) as u32;
    let review = st.reviews.get(&n).map(|t| {
        let (log, _) = run_log_tail(&format!("{}-S{}-", f.slug, n), true, 1600);
        json!({"started": t, "pid": review_pid, "alive": review_pid != 0 && crate::runner::alive(review_pid), "elapsed_s": now.saturating_sub(*t) / 1000, "log": log})
    });
    // The live Claude sessions, with their last steps.
    let mut live = Vec::new();
    for l in &ps.live {
        let id = l.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let chat = tokio::runtime::Handle::current().block_on(state.chat(id, 14));
        let (sess, items) = match chat {
            Some(x) => x,
            None => continue,
        };
        live.push(json!({
            "id": sess.id, "short": sess.short, "state": sess.state, "outcome": sess.outcome, "title": sess.title, "last_ts": sess.last_ts, "last_text": sess.last_text.chars().take(600).collect::<String>(), "desktop": sess.desktop,
            "chat": items.iter().map(|c| json!({"ts": c.ts, "role": c.role, "tool": c.tool, "text": c.text.chars().take(280).collect::<String>()})).collect::<Vec<_>>(),
        }));
    }
    // Timing: this session's marks, and what sessions of the same tier took.
    let mark = |m: u32, status: &str| st.history.iter().filter(|j| j.kind == "plan_status" && j.data.get("n").and_then(Value::as_u64) == Some(m as u64) && j.data.get("status").and_then(Value::as_str).map(|s| s.eq_ignore_ascii_case(status)).unwrap_or(false)).map(|j| j.ts).min();
    // The run that counts: the last one started before the pull request
    // opened (earlier attempts stopped), else the latest.
    let start_of = |m: u32| -> Option<u64> {
        let review = mark(m, "In review");
        st.runs.iter().filter(|r| r.step == 9 && r.note == m.to_string() && review.map(|t| r.started < t).unwrap_or(true)).map(|r| r.started).max()
    };
    let started_at = start_of(n);
    let in_review_at = mark(n, "In review");
    let merged_at = mark(n, "Merged");
    let mut by_tier: std::collections::HashMap<u8, Vec<u64>> = std::collections::HashMap::new();
    for s in &plan.sessions {
        if let (Some(a), Some(b)) = (start_of(s.n), mark(s.n, "In review")) {
            if b > a {
                by_tier.entry(s.tier).or_default().push((b - a) / 1000);
            }
        }
    }
    let default_s = |tier: u8| -> u64 { match tier { 1 => 25 * 60, 2 => 15 * 60, _ => 8 * 60 } };
    let typical = |tier: u8| -> (u64, usize) { by_tier.get(&tier).filter(|v| !v.is_empty()).map(|v| (v.iter().sum::<u64>() / v.len() as u64, v.len())).unwrap_or((default_s(tier), 0)) };
    let (typical_s, samples) = typical(ps.tier);
    let elapsed_s = started_at.map(|a| (in_review_at.unwrap_or(now).saturating_sub(a)) / 1000).unwrap_or(0);
    let eta_s = if ps.effective == "progress" { Some(typical_s.saturating_sub(elapsed_s)) } else { None };
    let parallel = if st.build_parallel == 0 { 2 } else { st.build_parallel } as u64;
    let remaining: u64 = plan.sessions.iter().filter(|s| s.effective != "merged").map(|s| typical(s.tier).0 + 6 * 60).sum::<u64>() / parallel.max(1);
    let merged = plan.sessions.iter().filter(|s| s.effective == "merged").count();
    json!({
        "ok": true,
        "session": {"n": ps.n, "goal": ps.goal, "level": ps.level, "tier": ps.tier, "repo": ps.repo, "folder": ps.folder, "owner": ps.owner, "status": ps.status, "effective": ps.effective, "depends_on": ps.depends_on, "pr_url": ps.pr_url, "pr_state": ps.pr_state, "attempts": ps.attempts, "done_when": ps.done_when, "load_first": ps.load_first, "warnings": ps.warnings, "note": ps.note, "running": ps.running},
        "run": run,
        "review": review,
        "live": live,
        "timing": {"started_at": started_at, "in_review_at": in_review_at, "merged_at": merged_at, "elapsed_s": elapsed_s, "typical_s": typical_s, "typical_from": samples, "eta_s": eta_s, "build_merged": merged, "build_total": plan.sessions.len(), "build_remaining_s": remaining, "parallel": parallel},
    })
}

/// v2.3: the feature's design system words (its name, its checkout
/// folder) the self-check accepts in a line with a colour, like "glare".
fn design_words(dir: &str, feature: &str) -> Vec<String> {
    if feature.is_empty() {
        return Vec::new();
    }
    let Some(ws) = policy::workspace_for(dir) else { return Vec::new() };
    let Some(f) = policy::features(&ws).into_iter().find(|f| f.key == feature) else { return Vec::new() };
    let mut out = Vec::new();
    for k in ["name", "dir"] {
        let v = f.design[k].as_str().unwrap_or("");
        let base = v.rsplit('/').next().unwrap_or(v).trim();
        if base.len() >= 3 && !base.eq_ignore_ascii_case("glare") {
            out.push(base.to_string());
        }
    }
    out
}

/// Why there is no workspace to work in: macOS holds Mewo out of it (v4.18), or `why`.
fn no_workspace(why: &str) -> String {
    if crate::access::waiting() { crate::access::message() } else { why.to_string() }
}

fn workspace_of(workspace: &str, key: &str) -> Option<std::path::PathBuf> {
    if !workspace.is_empty() {
        return policy::workspace_for(workspace);
    }
    policy::workspaces().into_iter().find(|ws| policy::features(ws).iter().any(|f| f.key == key))
}

/// v4.2: who `ask` keeps a prompt for.
#[derive(Debug, PartialEq)]
enum Kept {
    /// Nobody: the hook gets `no_devices` at once.
    No,
    /// Only a console window on screen: given back when it goes away.
    ForConsole,
    /// A connected phone, or a session that asked to wait for one.
    Yes,
}

/// v4.2: a connected phone or `wait` keeps a prompt as before. With neither,
/// a console window on screen keeps it, except for a headless session
/// (`sdk-…`: `claude -p` is `sdk-cli`, the Agent SDKs are `sdk-ts` and
/// `sdk-py`), which runs unattended and is not made to wait for somebody to
/// look at the console.
fn ask_kept(phones: usize, wait: bool, console_live: bool, entrypoint: &str) -> Kept {
    if phones > 0 || wait {
        Kept::Yes
    } else if console_live && !entrypoint.starts_with("sdk-") {
        Kept::ForConsole
    } else {
        Kept::No
    }
}

/// v4.2: comes back once no phone is connected and no console window is on
/// screen, looked at every CONSOLE_CHECK.
async fn nobody_here(state: &AppState) {
    loop {
        tokio::time::sleep(CONSOLE_CHECK).await;
        if state.connected.load(Ordering::SeqCst) == 0 && !state.console_live() {
            return;
        }
    }
}

/// What the hook is told for a request that was resolved.
fn ask_reply(reply: Option<AskReply>) -> Value {
    match reply {
        Some(AskReply::Answer(answer)) => json!({"ok": true, "answer": answer}),
        // Cancelled (session moved on) or expired.
        Some(AskReply::Error(error)) => json!({"ok": false, "error": error}),
        None => json!({"ok": false, "error": "cancelled"}),
    }
}

/// `ask`: forward a prompt to the connected phones and the console, and block
/// until one answers (or the request is cancelled / expires). Returns None
/// when the client (the hook) hung up first — its transcript watcher exits it
/// when the prompt is answered on the PC.
async fn handle_ask<R>(state: &AppState, req: &Value, reader: &mut R) -> Option<Value>
where
    R: AsyncRead + Unpin,
{
    let mut request = match req.get("request").cloned().map(serde_json::from_value::<Request>) {
        Some(Ok(r)) => r,
        _ => return Some(json!({"ok": false, "error": "bad_request"})),
    };
    if !matches!(request.kind.as_str(), "permission" | "question" | "plan") {
        return Some(json!({"ok": false, "error": "bad_kind"}));
    }
    // A terminal session shows its prompt on the PC: with no phone there is
    // nothing to wait for. A Mewo Session tab (`wait`, v3.4) or a VS Code
    // session (v3.6) keeps it for a phone that connects later, which gets it
    // with the pending requests.
    // v4.2: a console window on screen can answer as a phone does, so the
    // prompt is kept for it too (ask_kept).
    let kept = ask_kept(
        state.connected.load(Ordering::SeqCst),
        req.get("wait").and_then(Value::as_bool) == Some(true),
        state.console_live(),
        req.get("entrypoint").and_then(Value::as_str).unwrap_or(""),
    );
    if kept == Kept::No {
        return Some(json!({"ok": false, "error": "no_devices"}));
    }
    request.summary = hook::clean_message(&request.summary);
    request.detail = ask::truncate_chars(&request.detail, ask::MAX_DETAIL_CHARS);
    let log_line = format!("{} [{}] {}", request.kind, request.project, request.summary);
    // Private: the session safety net leaves subagent prompts alone.
    let agent_id = req
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let (id, mut reply_rx) = state.add_request(request, agent_id);
    eprintln!("mewo: request {id} {log_line}");

    tokio::select! {
        reply = &mut reply_rx => Some(ask_reply(reply.ok())),
        _ = wait_for_eof(reader) => {
            if state.cancel_request(&id, "pc") {
                eprintln!("mewo: request {id} resolved by pc (hook exited)");
            }
            None
        }
        // v4.2: kept only for the console, and the console went off screen
        // with no phone connected: nobody can answer here any more. The hook
        // gets `no_devices`, prints nothing, and Claude Code's own prompt
        // takes over. Where that prompt is open already (Claude Code shows
        // it while the hook waits), its `needs_input` that was dropped for
        // this request is stored now and the session stays waiting.
        _ = nobody_here(state), if kept == Kept::ForConsole => {
            if state.give_back_request(&id, req.get("again").and_then(Value::as_bool) == Some(true)) {
                eprintln!("mewo: request {id} given back to the PC (no console on screen, no phone)");
                Some(json!({"ok": false, "error": "no_devices"}))
            } else {
                // Resolved in the same instant: that reply stands.
                Some(ask_reply(reply_rx.try_recv().ok()))
            }
        }
    }
}

/// `listen` (PROTOCOL.md v1.2): hand over queued phone messages right away,
/// else wait as the session's listener until a phone message arrives, the
/// listener is superseded / cancelled, or the hook goes away (None).
async fn handle_listen<R>(state: &AppState, req: &Value, reader: &mut R) -> Option<Value>
where
    R: AsyncRead + Unpin,
{
    let meta = Meta::from_request(req);
    // v4.0: from SessionStart. A new (or cleared) session takes the first
    // message a phone left for its folder, when it runs in VS Code; it does
    // not wait otherwise. A session opened again waits like after a reply.
    let start = req.get("start").and_then(Value::as_str).unwrap_or("");
    // v4.6: from StopFailure. Since v4.8 also with auto-continue off: nothing
    // wakes the session by itself then, but "Try again" and a phone can.
    let failed = req.get("failed").and_then(Value::as_bool).unwrap_or(false);
    if matches!(start, "startup" | "clear") {
        let in_vscode = req.get("entrypoint").and_then(Value::as_str) == Some("claude-vscode");
        if let Some(text) = in_vscode.then(|| state.claim_start(&meta)).flatten() {
            eprintln!("mewo: session {}: started from a phone in VS Code", short_id(&meta.session_id));
            return Some(json!({"ok": true, "text": text}));
        }
        return Some(json!({"ok": false, "error": "nothing"}));
    }
    let started = if failed { state.listen_failed(&meta) } else { state.listen(&meta, start == "resume") };
    let (listener_id, mut reply_rx) = match started {
        None => return Some(json!({"ok": false, "error": "bad_request"})),
        Some(ListenStart::Now(text)) => {
            eprintln!(
                "mewo: session {}: delivered queued phone message(s)",
                short_id(&meta.session_id)
            );
            return Some(json!({"ok": true, "text": text}));
        }
        Some(ListenStart::Wait(id, rx)) => (id, rx),
    };

    tokio::select! {
        reply = &mut reply_rx => {
            match reply {
                Ok(ListenReply::Text(text)) => Some(json!({"ok": true, "text": text})),
                Ok(ListenReply::CarryOn) => Some(json!({"ok": true, "carry_on": true})),
                Ok(ListenReply::Error(error)) => Some(json!({"ok": false, "error": error})),
                // Listener dropped with its session (pruned).
                Err(_) => Some(json!({"ok": false, "error": "cancelled"})),
            }
        }
        _ = wait_for_eof(reader) => {
            state.unlisten(&meta.session_id, listener_id);
            // A message handed over just as the hook went away: keep it for
            // the next listen.
            if let Ok(ListenReply::Text(text)) = reply_rx.try_recv() {
                state.requeue(&meta.session_id, text);
            }
            None
        }
    }
}

/// `chat` (for `mewo chat`): the last items of the session whose id
/// starts with `session`.
async fn handle_chat(state: &AppState, req: &Value) -> Value {
    let prefix = req.get("session").and_then(Value::as_str).unwrap_or("");
    let limit = req
        .get("limit")
        .and_then(Value::as_u64)
        .map(|l| l as usize)
        .unwrap_or(CHAT_DEFAULT_LIMIT)
        .clamp(1, CHAT_MAX_LIMIT);
    let session = match state.find_session(prefix) {
        Ok(s) => s,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    match state.chat(&session.id, limit).await {
        Some((session, items)) => json!({"ok": true, "session": session, "items": items}),
        None => json!({"ok": false, "error": "not_found"}),
    }
}

fn short_id(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

/// Resolves when the peer closes its end (or the read fails). The client
/// sends nothing after its request line; stray bytes are ignored.
async fn wait_for_eof<R>(reader: &mut R)
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; 256];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::test_state;

    fn ask(entrypoint: &str, wait: bool) -> Value {
        json!({
            "cmd": "ask",
            "request": {"kind": "permission", "tool": "Bash", "title": "Run a command", "summary": "npm test"},
            "agent_id": "",
            "wait": wait,
            "entrypoint": entrypoint,
        })
    }

    /// An `ask` whose hook stays connected, and the reply the hook gets.
    fn asking(state: &Arc<AppState>, req: Value) -> tokio::task::JoinHandle<Option<Value>> {
        let state = state.clone();
        tokio::spawn(async move {
            let (_hook, mut reader) = tokio::io::duplex(64);
            handle_ask(&state, &req, &mut reader).await
        })
    }

    /// The id of the request once it is kept.
    async fn kept_id(state: &AppState) -> String {
        for _ in 0..400 {
            if let Some(request) = state.pending_requests().first() {
                return request.id.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the request was not kept");
    }

    async fn reply_of(hook: tokio::task::JoinHandle<Option<Value>>) -> Option<Value> {
        tokio::time::timeout(Duration::from_secs(5), hook).await.expect("the hook got no reply").unwrap()
    }

    /// Several looks of `nobody_here`.
    async fn a_few_checks() {
        tokio::time::sleep(CONSOLE_CHECK * 6).await;
    }

    #[test]
    fn a_prompt_is_kept_for_a_phone_a_waiting_session_or_a_console_on_screen() {
        assert_eq!(ask_kept(0, false, false, "cli"), Kept::No);
        assert_eq!(ask_kept(1, false, false, "cli"), Kept::Yes);
        assert_eq!(ask_kept(0, true, false, "claude-vscode"), Kept::Yes);
        assert_eq!(ask_kept(0, false, true, "cli"), Kept::ForConsole);
        assert_eq!(ask_kept(0, false, true, "claude-vscode"), Kept::ForConsole);
        // A hook from before v4.2 names no entrypoint.
        assert_eq!(ask_kept(0, false, true, ""), Kept::ForConsole);
        // A headless session does not wait for the console alone: `claude
        // -p`, and the Agent SDKs.
        assert_eq!(ask_kept(0, false, true, "sdk-cli"), Kept::No);
        assert_eq!(ask_kept(0, false, true, "sdk-ts"), Kept::No);
        assert_eq!(ask_kept(0, false, true, "sdk-py"), Kept::No);
        // With a phone or `wait` the console changes nothing.
        assert_eq!(ask_kept(2, false, true, "sdk-cli"), Kept::Yes);
        assert_eq!(ask_kept(0, true, true, "sdk-cli"), Kept::Yes);
        assert_eq!(ask_kept(1, false, true, "sdk-ts"), Kept::Yes);
        assert_eq!(ask_kept(0, true, true, "sdk-py"), Kept::Yes);
    }

    #[tokio::test]
    async fn with_nobody_to_answer_the_hook_is_told_at_once() {
        let state = Arc::new(test_state("ask-nobody"));
        assert_eq!(reply_of(asking(&state, ask("cli", false))).await, Some(json!({"ok": false, "error": "no_devices"})));
        state.console_here();
        assert_eq!(reply_of(asking(&state, ask("sdk-cli", false))).await, Some(json!({"ok": false, "error": "no_devices"})));
        assert_eq!(state.pending_count(), 0);
    }

    #[tokio::test]
    async fn a_console_on_screen_keeps_a_prompt_and_answers_it() {
        let state = Arc::new(test_state("ask-console"));
        state.console_here();
        let hook = asking(&state, ask("cli", false));
        let id = kept_id(&state).await;
        // The console stays on screen: the prompt stays.
        a_few_checks().await;
        assert_eq!(state.pending_count(), 1);

        let reply = handle_request(&state, &json!({"cmd": "answer", "request_id": id, "answer": {"action": "allow_always"}}));
        assert_eq!(reply["error"], "bad_answer");
        assert_eq!(state.pending_count(), 1);
        let reply = handle_request(&state, &json!({"cmd": "answer", "request_id": id, "pc_id": "pc-other", "answer": {"action": "allow"}}));
        assert_eq!(reply["ok"], false);
        assert_eq!(state.pending_count(), 1);

        let reply = handle_request(&state, &json!({"cmd": "answer", "request_id": id, "pc_id": "pc-test", "answer": {"action": "deny", "message": " not now "}}));
        assert_eq!(reply, json!({"ok": true}));
        assert_eq!(reply_of(hook).await, Some(json!({"ok": true, "answer": {"action": "deny", "message": "not now"}})));
        assert_eq!(
            handle_request(&state, &json!({"cmd": "answer", "request_id": id, "answer": {"action": "allow"}})),
            json!({"ok": false, "error": "gone", "by": "pc"})
        );
    }

    #[tokio::test]
    async fn a_prompt_kept_only_for_the_console_is_given_back_when_nobody_is_left() {
        let state = Arc::new(test_state("ask-given-back"));
        state.console_here();
        let hook = asking(&state, ask("cli", false));
        let id = kept_id(&state).await;

        // The console goes off screen while a phone is connected: kept.
        state.connected.store(1, Ordering::SeqCst);
        state.console_seen.store(0, Ordering::SeqCst);
        a_few_checks().await;
        assert_eq!(state.pending_count(), 1);
        assert!(!hook.is_finished());

        // The phone goes too: Claude Code's own prompt takes over.
        state.connected.store(0, Ordering::SeqCst);
        assert_eq!(reply_of(hook).await, Some(json!({"ok": false, "error": "no_devices"})));
        assert_eq!(state.pending_count(), 0);
        assert_eq!(state.resolved_by(&id), "pc");
    }

    #[test]
    fn the_merge_button_says_what_speaks_against_it() {
        use crate::reports::Word;
        let ps = |status: &str| policy::PlanSession { n: 19, status: status.to_string(), depends_on: vec![17, 18], ..Default::default() };
        let now = |draft: bool, failed: u32| json!({"isDraft": draft, "mergeStateStatus": "CLEAN", "mergeable": "MERGEABLE", "failed": failed, "pending": 0});
        let fine = |word| merge_doubts(&ps("In review"), &now(false, 0), Review::Passed, false, word, &[17, 18]);
        assert!(fine(Some((0, Some((Word::Nothing, 0))))).is_empty());
        assert!(fine(None).is_empty());
        assert!(fine(Some((60, Some((Word::Free, 90))))).is_empty());
        for word in [(0, None), (0, Some((Word::Blocked, 50))), (60, Some((Word::Free, 50))), (60, Some((Word::Nothing, 0)))] {
            assert_eq!(fine(Some(word)).len(), 1);
        }
        let all = merge_doubts(&ps("Blocked: waits for #525"), &now(true, 1), Review::None, true, Some((0, Some((Word::Blocked, 50)))), &[17]);
        assert_eq!(all.len(), 7, "{all:?}");
        assert!(all[0].contains("waits for #525") && all[3].contains("session 18,"), "{all:?}");
    }

    /// A prompt asked again after the daemon restarted is open on the PC, and
    /// its `needs_input` went to the daemon before: given back, the session
    /// must not read working.
    #[tokio::test]
    async fn a_prompt_asked_again_leaves_its_session_waiting_when_given_back() {
        let state = Arc::new(test_state("ask-again"));
        let session_id = "5e550000-0000-4000-8000-000000000078";
        assert_eq!(handle_request(&state, &json!({"cmd": "session_state", "session_id": session_id, "cwd": "/w/shop", "state": "working"})), json!({"ok": true}));
        for (again, after) in [(true, "waiting"), (false, "working")] {
            let mut req = ask("cli", false);
            req["request"]["session"] = json!(short_id(session_id));
            req["again"] = json!(again);
            state.console_here();
            let hook = asking(&state, req);
            kept_id(&state).await;
            state.console_seen.store(0, Ordering::SeqCst);
            assert_eq!(reply_of(hook).await, Some(json!({"ok": false, "error": "no_devices"})));
            assert_eq!(state.find_session(session_id).map(|s| s.state).unwrap(), after);
        }
    }

    /// v4.2: Claude Code shows its own prompt while the hook still waits,
    /// and says so. Giving the request back must not lose that.
    #[tokio::test]
    async fn a_prompt_given_back_while_it_is_open_on_the_pc_is_still_told() {
        let name = "ask-given-back-open";
        let dir = crate::daemon::test_dir(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(test_state(name));
        let session_id = "5e550000-0000-4000-8000-000000000077";
        let short = short_id(session_id);
        let working = json!({"cmd": "session_state", "session_id": session_id, "cwd": "/w/shop", "state": "working"});
        let notice = json!({
            "cmd": "emit",
            "event": {"kind": "needs_input", "project": "shop", "cwd": "/w/shop", "session": short, "message": "Claude needs your permission to use Bash", "detail": "permission_prompt", "session_id": session_id},
            "session_id": session_id,
        });
        let mut req = ask("cli", false);
        req["request"]["session"] = json!(short);
        let shown = |state: &AppState| state.find_session(session_id).map(|s| s.state).unwrap();
        let told = |state: &AppState| state.events_since(0).into_iter().map(|e| (e.kind, e.detail, e.session_id)).collect::<Vec<_>>();
        let no_devices = Some(json!({"ok": false, "error": "no_devices"}));

        assert_eq!(handle_request(&state, &working), json!({"ok": true}));
        state.console_here();
        let hook = asking(&state, req.clone());
        let id = kept_id(&state).await;
        assert_eq!(shown(&state), "waiting");
        // Its own prompt is open too: a duplicate while the request is kept.
        assert_eq!(handle_request(&state, &notice), json!({"ok": true}));
        assert!(told(&state).is_empty());
        // The console goes off screen.
        state.console_seen.store(0, Ordering::SeqCst);
        assert_eq!(reply_of(hook).await, no_devices);
        assert_eq!(state.pending_count(), 0);
        assert_eq!(state.resolved_by(&id), "pc");
        assert_eq!(shown(&state), "waiting");
        assert_eq!(told(&state), [("needs_input".to_string(), "permission_prompt".to_string(), session_id.to_string())]);

        // A Claude Code that shows its prompt once the hook is back has said
        // nothing yet: the session carries on, and says it then.
        assert_eq!(handle_request(&state, &working), json!({"ok": true}));
        state.console_here();
        let hook = asking(&state, req.clone());
        kept_id(&state).await;
        state.console_seen.store(0, Ordering::SeqCst);
        assert_eq!(reply_of(hook).await, no_devices);
        assert_eq!(shown(&state), "working");
        assert_eq!(told(&state).len(), 1);
        assert_eq!(handle_request(&state, &notice), json!({"ok": true}));
        assert_eq!(shown(&state), "waiting");
        assert_eq!(told(&state).len(), 2);

        // Answered in the terminal while the hook waited: the hook exits,
        // and what was kept with its request goes with it.
        assert_eq!(handle_request(&state, &working), json!({"ok": true}));
        state.console_here();
        let (terminal, mut reader) = tokio::io::duplex(64);
        let hook = {
            let (state, req) = (state.clone(), req.clone());
            tokio::spawn(async move { handle_ask(&state, &req, &mut reader).await })
        };
        kept_id(&state).await;
        assert_eq!(handle_request(&state, &notice), json!({"ok": true}));
        drop(terminal);
        assert_eq!(reply_of(hook).await, None);
        assert_eq!(state.pending_count(), 0);
        assert_eq!(shown(&state), "working");
        assert_eq!(told(&state).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_prompt_kept_for_a_phone_or_a_waiting_session_is_never_given_back() {
        // `wait`: a phone that connects later gets it.
        let state = Arc::new(test_state("ask-wait"));
        let hook = asking(&state, ask("claude-vscode", true));
        let id = kept_id(&state).await;
        a_few_checks().await;
        assert_eq!(state.pending_count(), 1);
        assert!(!hook.is_finished());
        assert!(state.cancel_request(&id, "pc"));
        assert_eq!(reply_of(hook).await, Some(json!({"ok": false, "error": "cancelled"})));

        // A phone was connected when it arrived, the console too.
        let state = Arc::new(test_state("ask-phone"));
        state.connected.store(1, Ordering::SeqCst);
        state.console_here();
        let hook = asking(&state, ask("cli", false));
        let id = kept_id(&state).await;
        state.connected.store(0, Ordering::SeqCst);
        state.console_seen.store(0, Ordering::SeqCst);
        a_few_checks().await;
        assert_eq!(state.pending_count(), 1);
        assert!(!hook.is_finished());
        assert!(state.answer_request(&id, json!({"action": "allow"})));
        assert_eq!(reply_of(hook).await, Some(json!({"ok": true, "answer": {"action": "allow"}})));
    }

    #[test]
    fn the_emit_of_a_finished_reply_or_an_ended_session_names_the_session_to_read() {
        let ok = json!({"ok": true});
        let emit = |kind: &str| json!({"cmd": "emit", "event": {"kind": kind, "session": "5e550000", "session_id": "5e55-full"}, "session_id": "5e55-full", "transcript_path": "/tmp/t.jsonl"});
        assert_eq!(finished_session(&emit("stop"), &ok), Some("5e55-full".to_string()));
        assert_eq!(finished_session(&emit("session_end"), &ok), Some("5e55-full".to_string()));
        // Nothing was written: the session waits, or the policy warns.
        for kind in ["needs_input", "warning", "signoff", ""] {
            assert_eq!(finished_session(&emit(kind), &ok), None, "{kind}");
        }
        // The daemon did not take it.
        assert_eq!(finished_session(&emit("stop"), &json!({"ok": false, "error": "bad_event"})), None);
        // The id of the event, else the one the hook sent beside it.
        assert_eq!(finished_session(&json!({"cmd": "emit", "event": {"kind": "stop"}, "session_id": " abc "}), &ok), Some("abc".to_string()));
        assert_eq!(finished_session(&json!({"cmd": "emit", "event": {"kind": "stop", "session_id": "ev"}, "session_id": "top"}), &ok), Some("ev".to_string()));
        assert_eq!(finished_session(&json!({"cmd": "emit", "event": {"kind": "stop", "session_id": ""}}), &ok), None);
        assert_eq!(finished_session(&json!({"cmd": "emit"}), &ok), None);
        // Other commands, also one that reports a state.
        assert_eq!(finished_session(&json!({"cmd": "session_state", "session_id": "abc", "state": "idle"}), &ok), None);
        assert_eq!(finished_session(&json!({"cmd": "status"}), &ok), None);
    }

    /// One request over the control socket, as a hook sends it, and its reply.
    async fn over_the_socket(state: &Arc<AppState>, req: Value) -> Value {
        let (daemon_end, mut hook_end) = tokio::net::UnixStream::pair().unwrap();
        let serving = tokio::spawn(handle_conn(state.clone(), daemon_end));
        hook_end.write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let mut reply = String::new();
        hook_end.read_to_string(&mut reply).await.unwrap();
        serving.await.unwrap().unwrap();
        serde_json::from_str(reply.trim()).unwrap()
    }

    /// v4.13: the hooks as Claude Code 2.1.358 runs them around an agent in
    /// the background: one "finished", when the agent has reported.
    #[tokio::test]
    async fn a_reply_that_waits_for_its_agents_is_not_told_as_finished() {
        let name = "control-agents";
        let dir = crate::daemon::test_dir(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(test_state(name));
        let id = "5e550000-0000-4000-8000-000000000013";
        let hook = |mut v: Value| {
            v["session_id"] = json!(id);
            v["cwd"] = json!("/w/shop");
            hook::map_request(&v).expect("forwarded")
        };
        let stop = |text: &str, tasks: Value| hook(json!({"hook_event_name": "Stop", "last_assistant_message": text, "background_tasks": tasks}));
        let shown = || state.find_session(id).map(|s| (s.state, s.agents, s.last_text)).unwrap();
        let is = |state: &str, agents: u32, text: &str| (state.to_string(), agents, text.to_string());
        let running = json!([{"id": "a9d40719898bbf959", "type": "subagent", "status": "running", "description": "Run sleep 25", "agent_type": "general-purpose"}]);
        let first = state.last_id();
        let ok = json!({"ok": true});

        assert_eq!(over_the_socket(&state, hook(json!({"hook_event_name": "UserPromptSubmit", "prompt": "go"}))).await, ok);
        assert_eq!(over_the_socket(&state, stop("WAITING", running)).await, ok);
        assert_eq!(shown(), is("working", 1, "WAITING"));
        // A minute later: Claude Code says it waits for you. It does not.
        let idle = hook(json!({"hook_event_name": "Notification", "message": "Claude is waiting for your input", "notification_type": "idle_prompt"}));
        assert_eq!(over_the_socket(&state, idle.clone()).await, ok);
        assert_eq!(shown(), is("working", 1, "WAITING"));
        assert_eq!(state.last_id(), first, "nobody is told");
        // It reports: Claude goes on, and is done.
        assert_eq!(over_the_socket(&state, hook(json!({"hook_event_name": "UserPromptSubmit", "prompt": "<task-notification>"}))).await, ok);
        assert_eq!(shown(), is("working", 0, "WAITING"));
        assert_eq!(over_the_socket(&state, stop("FINISHED", json!([]))).await, ok);
        assert_eq!(shown(), is("idle", 0, "FINISHED"));
        assert_eq!(state.last_id(), first + 1);
        // Then it does wait for you.
        assert_eq!(over_the_socket(&state, idle).await, ok);
        assert_eq!(shown().0, "waiting");
        assert_eq!(state.last_id(), first + 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_stop_hook_of_a_reply_lists_its_messages_to_send_with_nobody_polling() {
        let name = "control-stop-scan";
        let dir = crate::daemon::test_dir(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shop")).unwrap();
        let state = Arc::new(test_state(name));
        let id = "5e550000-0000-4000-8000-000000000002";
        let transcript = dir.join("shop.jsonl");
        let reply = json!({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "model": "claude-opus-5-5", "content": [
            {"type": "text", "text": "Done. Send this to Layla:\n\n[send]: # \"Layla Hassan | Slack\"\n```\nThe coupon bug is fixed.\n```"},
        ]}});
        std::fs::write(&transcript, format!("{reply}\n")).unwrap();
        let emit = |kind: &str| {
            json!({
                "cmd": "emit",
                "event": {"kind": kind, "project": "shop", "cwd": dir.join("shop"), "session": &id[..8], "message": "Done.", "detail": "", "session_id": id},
                "session_id": id,
                "transcript_path": transcript,
            })
        };

        // A headless session: its Stop, and its SessionEnd right behind. No
        // phone, no hub and no console asks for the sessions.
        assert_eq!(over_the_socket(&state, emit("stop")).await, json!({"ok": true}));
        assert_eq!(over_the_socket(&state, emit("session_end")).await, json!({"ok": true}));
        assert_eq!(state.connected.load(Ordering::SeqCst), 0);
        assert!(state.outbox_list().is_empty(), "the transcript is read a moment later");
        let mut list = Vec::new();
        for _ in 0..500 {
            list = state.outbox_list();
            if !list.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].to.as_str(), list[0].via.as_str(), list[0].text.as_str()), ("Layla Hassan", "Slack", "The coupon bug is fixed."));
        assert_eq!((list[0].session_id.as_str(), list[0].project.as_str()), (id, "shop"));
        assert_eq!(state.find_session(id).map(|s| s.state), Ok("ended".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_peers_word_on_a_persons_answer_is_the_reply_to_session_send() {
        let sent = |status: &str, reason: &str| peer_sent(&json!({"type": "send_result", "client_id": "hub-1-ab", "status": status, "reason": reason}));
        assert_eq!(sent("delivered", ""), json!({"ok": true, "how": "delivered"}));
        assert_eq!(sent("queued", ""), json!({"ok": true, "how": "queued"}));
        assert_eq!(sent("rejected", "Session is closed"), json!({"ok": false, "error": "Session is closed"}));
        // What the hub says itself, and a reply that says nothing.
        assert_eq!(peer_sent(&json!({"ok": false, "error": "No answer from office"})), json!({"ok": false, "error": "No answer from office"}));
        assert_eq!(peer_sent(&json!({})), json!({"ok": false, "error": "No answer"}));
    }

    #[test]
    fn the_messages_to_send_are_listed_marked_and_removed() {
        let name = "control-outbox";
        let _ = std::fs::remove_dir_all(crate::daemon::test_dir(name));
        let state = test_state(name);
        assert_eq!(handle_request(&state, &json!({"cmd": "outbox"})), json!({"ok": true, "items": []}));

        let draft = |to: &str, text: &str, ts: u64| crate::outbox::Draft { to: to.to_string(), via: "WhatsApp".to_string(), text: text.to_string(), ts };
        let now = now_ms();
        state.outbox_feed("s1", "Checkout fix", "shop", &[draft("Ahmed Ali", "The PRD is ready.", now - 2000), draft("Lina", "QA can start.", now - 1000)]);
        let ahmed = crate::outbox::id_of("s1", "Ahmed Ali", "The PRD is ready.");
        let lina = crate::outbox::id_of("s1", "Lina", "QA can start.");
        let unsent = json!({"id": ahmed, "session_id": "s1", "session_title": "Checkout fix", "project": "shop", "to": "Ahmed Ali", "via": "WhatsApp", "text": "The PRD is ready.", "ts": now - 2000});

        // Newest first; the same from a phone, which sends no workspace.
        let list = handle_request(&state, &json!({"cmd": "outbox"}));
        assert_eq!(list["ok"], true);
        assert_eq!(list["items"].as_array().map(Vec::len), Some(2));
        assert_eq!(list["items"][0]["id"], json!(lina));
        assert_eq!(list["items"][1], unsent);
        assert_eq!(policy_request(&state, &json!({"cmd": "outbox", "type": "get_outbox", "client_id": "c1"})), list);

        let reply = handle_request(&state, &json!({"cmd": "outbox_set", "id": ahmed, "sent": true}));
        assert_eq!(reply["ok"], true);
        let sent_at = reply["item"]["sent_at"].as_u64().expect("when it was sent");
        assert!(sent_at >= now);
        let mut sent = unsent.clone();
        sent["sent_at"] = json!(sent_at);
        assert_eq!(reply, json!({"ok": true, "item": sent}));
        assert_eq!(handle_request(&state, &json!({"cmd": "outbox_set", "id": format!(" {ahmed} "), "sent": false})), json!({"ok": true, "item": unsent}));

        // Sent or not has to be said; an id has to be listed.
        for bad in [json!({"cmd": "outbox_set", "id": ahmed}), json!({"cmd": "outbox_set", "id": ahmed, "sent": "true"})] {
            assert_eq!(handle_request(&state, &bad), json!({"ok": false, "error": "bad_request"}));
        }
        assert_eq!(handle_request(&state, &json!({"cmd": "outbox_set", "id": "0000000000000000", "sent": true})), json!({"ok": false, "error": "not_found"}));
        assert_eq!(handle_request(&state, &json!({"cmd": "outbox_remove"})), json!({"ok": false, "error": "not_found"}));

        assert_eq!(handle_request(&state, &json!({"cmd": "outbox_remove", "id": lina})), json!({"ok": true}));
        assert_eq!(handle_request(&state, &json!({"cmd": "outbox_remove", "id": lina})), json!({"ok": false, "error": "not_found"}));
        assert_eq!(handle_request(&state, &json!({"cmd": "outbox_set", "id": lina, "sent": true})), json!({"ok": false, "error": "not_found"}));
        assert_eq!(handle_request(&state, &json!({"cmd": "outbox"})), json!({"ok": true, "items": [unsent]}));
        let _ = std::fs::remove_dir_all(crate::daemon::test_dir(name));
    }

    #[test]
    fn a_requests_poll_says_a_console_is_on_screen_only_when_it_names_it() {
        let state = test_state("requests-poll");
        assert_eq!(handle_request(&state, &json!({"cmd": "requests"})), json!({"ok": true, "requests": []}));
        assert_eq!(handle_request(&state, &json!({"cmd": "requests", "console": false}))["ok"], true);
        assert_eq!(handle_request(&state, &json!({"cmd": "requests", "console": "true"}))["ok"], true);
        assert!(!state.console_live());
        assert_eq!(handle_request(&state, &json!({"cmd": "requests", "console": true})), json!({"ok": true, "requests": []}));
        assert!(state.console_live());
    }
}
