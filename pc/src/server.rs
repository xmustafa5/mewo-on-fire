//! Phone-facing wss:// server: TLS (self-signed, pinned by the phone) +
//! WebSocket. First frame decides pairing vs. subscription.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::time::{interval_at, timeout, Instant, MissedTickBehavior};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::config::{Device, Identity};
use crate::daemon::{AppState, Push, Subscription};
use crate::outbox;
use crate::requests::Request;
use crate::sessions::Session;
use crate::store::Event;
use crate::transcript;
use crate::translate;
use crate::uploads;
use crate::artifacts;
use crate::control;
use crate::history;

type Ws = WebSocketStream<TlsStream<TcpStream>>;
type WsSink = SplitSink<Ws, Message>;
type WsStream = SplitStream<Ws>;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// Drop a subscriber we have heard nothing from (no pong/ping/frame) for this long.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_DEVICE_NAME_CHARS: usize = 64;
/// v4.3: how many messages to send a phone that fell behind gets again.
const OUTBOX_RESEND: usize = 100;

pub fn tls_acceptor(identity: &Identity) -> Result<TlsAcceptor> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("TLS protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| anyhow!("TLS certificate/key: {e}"))?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub async fn serve(state: Arc<AppState>, listener: TcpListener, acceptor: TlsAcceptor) {
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("mewo: accept error: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let state = state.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(state, acceptor, tcp).await {
                eprintln!("mewo: client {peer}: {e:#}");
            }
        });
    }
}

async fn handle(state: Arc<AppState>, acceptor: TlsAcceptor, tcp: TcpStream) -> Result<()> {
    let tls = timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp))
        .await
        .map_err(|_| anyhow!("TLS handshake timeout"))?
        .map_err(|e| anyhow!("TLS handshake: {e}"))?;
    let ws: Ws = timeout(HANDSHAKE_TIMEOUT, tokio_tungstenite::accept_async(tls))
        .await
        .map_err(|_| anyhow!("WebSocket handshake timeout"))?
        .map_err(|e| anyhow!("WebSocket handshake: {e}"))?;
    let (mut sink, mut stream): (WsSink, WsStream) = ws.split();

    let first = match timeout(FIRST_FRAME_TIMEOUT, read_first(&mut stream)).await {
        Ok(Some(v)) => v,
        _ => {
            close(&mut sink).await;
            return Ok(());
        }
    };

    match first.get("type").and_then(Value::as_str) {
        Some("pair") => handle_pair(&state, &mut sink, &first).await,
        Some("auth") => handle_auth(&state, sink, stream, &first).await,
        _ => {
            let _ = send_json(&mut sink, &json!({"type": "error", "error": "bad_request"})).await;
            close(&mut sink).await;
            Ok(())
        }
    }
}

/// Read frames until the first text/binary JSON frame.
async fn read_first(stream: &mut WsStream) -> Option<Value> {
    while let Some(msg) = stream.next().await {
        match msg.ok()? {
            Message::Text(text) => return serde_json::from_str(&text).ok(),
            Message::Binary(bytes) => return serde_json::from_slice(&bytes).ok(),
            Message::Close(_) => return None,
            _ => continue,
        }
    }
    None
}

async fn send_json(sink: &mut WsSink, v: &Value) -> Result<()> {
    let text = serde_json::to_string(v)?;
    timeout(SEND_TIMEOUT, sink.send(Message::Text(text)))
        .await
        .map_err(|_| anyhow!("send timeout"))?
        .map_err(|e| anyhow!("send: {e}"))?;
    Ok(())
}

async fn send_event(sink: &mut WsSink, ev: &Event) -> Result<()> {
    send_json(sink, &json!({"type": "event", "event": ev})).await
}

async fn send_request(sink: &mut WsSink, req: &Request) -> Result<()> {
    send_json(sink, &json!({"type": "request", "request": req})).await
}

async fn send_resolved(sink: &mut WsSink, request_id: &str, by: &str) -> Result<()> {
    send_json(
        sink,
        &json!({"type": "resolved", "request_id": request_id, "by": by}),
    )
    .await
}

async fn send_session(sink: &mut WsSink, session: &Session) -> Result<()> {
    send_json(sink, &json!({"type": "session", "session": session})).await
}

/// v4.3: a message to send that is new, changed, or removed (`removed`).
async fn send_outbox_item(sink: &mut WsSink, item: &outbox::Item) -> Result<()> {
    send_json(sink, &json!({"type": "outbox_item", "item": item})).await
}

/// v4.3: what a phone that fell behind the live stream gets again of the
/// messages to send (`list`: all of them, newest first): the ones still to
/// send, at most OUTBOX_RESEND.
fn outbox_resend(list: Vec<outbox::Item>) -> Vec<outbox::Item> {
    list.into_iter()
        .filter(|item| item.sent_at == 0 && !item.removed)
        .take(OUTBOX_RESEND)
        .collect()
}

async fn close(sink: &mut WsSink) {
    let _ = timeout(CLOSE_TIMEOUT, sink.close()).await;
}

async fn handle_pair(state: &AppState, sink: &mut WsSink, msg: &Value) -> Result<()> {
    let code = msg
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if code.is_empty() || !state.take_pair_code(&code) {
        eprintln!("mewo: pairing attempt with invalid code");
        let _ = send_json(sink, &json!({"type": "error", "error": "invalid_code"})).await;
        close(sink).await;
        return Ok(());
    }

    let raw_name = msg
        .get("device_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let name: String = if raw_name.is_empty() {
        "Phone".to_string()
    } else {
        raw_name.chars().take(MAX_DEVICE_NAME_CHARS).collect()
    };

    let device = match state.add_device(&name) {
        Ok(d) => d,
        Err(e) => {
            let _ = send_json(sink, &json!({"type": "error", "error": "internal"})).await;
            close(sink).await;
            return Err(e);
        }
    };
    eprintln!("mewo: paired device {} ({})", device.id, device.name);

    let reply = json!({
        "type": "paired",
        "device_id": device.id,
        "token": device.token,
        "pc_id": state.config.pc_id,
        "name": state.config.name,
        "last_id": state.last_id(),
    });
    let result = send_json(sink, &reply).await;
    close(sink).await;
    result
}

/// Decrements the connected counter when a subscriber goes away.
struct ConnGuard<'a>(&'a AtomicUsize);

impl<'a> ConnGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        ConnGuard(counter)
    }
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn handle_auth(
    state: &Arc<AppState>,
    mut sink: WsSink,
    mut stream: WsStream,
    msg: &Value,
) -> Result<()> {
    let token = msg.get("token").and_then(Value::as_str).unwrap_or("");
    let device = match state.device_by_token(token) {
        Some(d) => d,
        None => {
            let _ = send_json(&mut sink, &json!({"type": "error", "error": "unauthorized"})).await;
            close(&mut sink).await;
            return Ok(());
        }
    };
    let since = msg.get("since").and_then(Value::as_u64).unwrap_or(0);

    let sub = state.subscribe_since(since);
    send_json(
        &mut sink,
        &json!({
            "type": "hello",
            "pc_id": state.config.pc_id,
            "name": state.config.name,
            "last_id": sub.last_id,
            "hosts": state.hosts(),
            "account": crate::daemon::account_name(),
        }),
    )
    .await?;

    let _guard = ConnGuard::new(&state.connected);
    eprintln!(
        "mewo: device {} ({}) connected, since={} replay={} pending={}",
        device.id,
        device.name,
        since,
        sub.backlog.len(),
        sub.pending.len()
    );

    let result = subscriber_loop(state, &device, &mut sink, &mut stream, sub, since).await;
    close(&mut sink).await;
    eprintln!("mewo: device {} ({}) disconnected", device.id, device.name);
    result
}

async fn subscriber_loop(
    state: &Arc<AppState>,
    device: &Device,
    sink: &mut WsSink,
    stream: &mut WsStream,
    sub: Subscription,
    since: u64,
) -> Result<()> {
    let Subscription {
        mut rx,
        last_id,
        backlog,
        pending,
    } = sub;
    let mut last_sent = since.min(last_id);
    for ev in backlog {
        if !ev.to.is_empty() && ev.to != device.name {
            continue;
        }
        send_event(sink, &ev).await?;
        last_sent = ev.id;
    }
    for req in &pending {
        send_request(sink, req).await?;
    }

    let mut ping = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_seen = Instant::now();
    // Replies that take a while (a translation, v3.7) come back here, so the
    // loop keeps serving the phone meanwhile.
    let (later_tx, mut later_rx) = mpsc::unbounded_channel::<Value>();

    loop {
        tokio::select! {
            Some(v) = later_rx.recv() => send_json(sink, &v).await?,
            received = rx.recv() => {
                match received {
                    Ok(Push::Event(ev)) => {
                        if ev.id > last_sent {
                            last_sent = ev.id;
                            // v1.8: an event for one phone goes to that phone only.
                            if ev.to.is_empty() || ev.to == device.name {
                                send_event(sink, &ev).await?;
                            }
                        }
                    }
                    Ok(Push::Request(req)) => send_request(sink, &req).await?,
                    Ok(Push::Resolved { request_id, by }) => {
                        send_resolved(sink, &request_id, by).await?
                    }
                    Ok(Push::Session(session)) if !session.empty => send_session(sink, &session).await?,
                    Ok(Push::Session(_)) => {}
                    Ok(Push::Outbox(item)) => send_outbox_item(sink, &item).await?,
                    // It connects again within a second or so and gets a
                    // `hello` with the addresses, which every app reads.
                    Ok(Push::Hosts) => return Ok(()),
                    Err(RecvError::Lagged(_)) => {
                        // Fell behind the live stream: catch up from the store
                        // and re-send the pending requests, the sessions and
                        // the messages still to send (the phone dedupes them
                        // by id).
                        for ev in state.events_since(last_sent) {
                            send_event(sink, &ev).await?;
                            last_sent = ev.id;
                        }
                        for req in state.pending_requests() {
                            send_request(sink, &req).await?;
                        }
                        for session in state.session_list().into_iter().filter(|s| !s.empty) {
                            send_session(sink, &session).await?;
                        }
                        for item in outbox_resend(state.outbox_list()) {
                            send_outbox_item(sink, &item).await?;
                        }
                    }
                    Err(RecvError::Closed) => return Ok(()),
                }
            }
            _ = ping.tick() => {
                if !state.token_valid(&device.token) {
                    let _ = send_json(sink, &json!({"type": "error", "error": "unauthorized"})).await;
                    return Ok(());
                }
                if last_seen.elapsed() > IDLE_TIMEOUT {
                    return Err(anyhow!("idle timeout"));
                }
                timeout(SEND_TIMEOUT, sink.send(Message::Ping(Vec::new())))
                    .await
                    .map_err(|_| anyhow!("ping timeout"))?
                    .map_err(|e| anyhow!("ping: {e}"))?;
            }
            incoming = stream.next() => {
                match incoming {
                    None | Some(Ok(Message::Close(_))) => return Ok(()),
                    Some(Ok(Message::Text(text))) => {
                        last_seen = Instant::now();
                        handle_frame(state, device, sink, &later_tx, &text).await?;
                    }
                    Some(Ok(_)) => last_seen = Instant::now(),
                    Some(Err(e)) => return Err(anyhow!("read: {e}")),
                }
            }
        }
    }
}

/// A text frame from a subscribed phone: `answer` (v1.1), `sessions`,
/// `get_chat`, `send` (v1.2), `get_image` (v1.3), `get_prs` (v1.6). Other
/// frames are ignored. `later` takes the replies that come after other
/// frames were served (`translate`, v3.7).
async fn handle_frame(
    state: &Arc<AppState>,
    device: &Device,
    sink: &mut WsSink,
    later: &mpsc::UnboundedSender<Value>,
    text: &str,
) -> Result<()> {
    let msg: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    match msg.get("type").and_then(Value::as_str).unwrap_or("") {
        "answer" => handle_answer(state, device, sink, &msg).await,
        "sessions" => {
            state.refresh_sessions(None).await;
            // Blank sessions (no prompt yet) are left out (v4.1).
            let sessions: Vec<Session> = state.session_list().into_iter().filter(|s| !s.empty).collect();
            send_json(sink, &json!({"type": "sessions", "sessions": sessions})).await
        }
        "get_chat" => handle_get_chat(state, sink, &msg).await,
        "get_image" => handle_get_image(state, sink, &msg).await,
        "send" => handle_send(state, device, sink, &msg).await,
        "get_prs" => {
            // GitHub takes a second or two, up to GH_TIMEOUT: the phone's
            // answers and Claude's questions do not wait for it (v4.14).
            let (state, later) = (state.clone(), later.clone());
            let session_id = str_field(&msg, "session_id").to_string();
            tokio::spawn(async move {
                let _ = later.send(prs_reply(&state, &session_id).await);
            });
            Ok(())
        }
        "get_artifact" => handle_get_artifact(state, sink, &msg).await,
        "new_session" => handle_new_session(state, device, sink, later, &msg).await,
        // v4.0: the projects of Claude Code's history, and VS Code on the PC.
        "get_projects" => handle_projects(state, sink, &msg).await,
        "get_project_sessions" => handle_project_sessions(state, sink, &msg).await,
        "open_on_pc" => handle_open_on_pc(state, device, later, &msg).await,
        // v4.16: a new session explains what this one asks or wrote.
        "explain" => {
            handle_explain(state, device, later, &msg);
            Ok(())
        }
        // v3.7: Claude's questions in plain Arabic, with the option to pick.
        "translate" => {
            let client_id = str_field(&msg, "client_id").to_string();
            let questions = msg.get("questions").cloned().unwrap_or(Value::Null);
            eprintln!("mewo: device {} ({}) asked for the questions in Arabic", device.id, device.name);
            let later = later.clone();
            tokio::spawn(async move {
                let _ = later.send(translate::reply(client_id, questions).await);
            });
            Ok(())
        }
        // v1.7: the TORCH flow.
        "get_features" => {
            let mut v = state.features_json().await;
            if let Some(o) = v.as_object_mut() {
                o.insert("type".to_string(), json!("features"));
            }
            // Another PC that asks as a hub shows and starts what it gets: all of it.
            if !str_field(&msg, "client_id").starts_with("hub-") {
                v = features_for_phone(v, str_field(&msg, "have"));
            }
            send_json(sink, &v).await
        }
        "sign" | "plan_status" | "start_session" | "request_sign" | "get_scan" | "set_check"
        | "flow_next" | "flow_set" | "estimate" | "estimates_done" | "export_handoff" | "uat_user" | "release" | "close_branches" | "new_feature" | "set_role" | "rollback" | "unsign" | "prds" | "set_prd" | "set_design" | "flow_redo" | "build_set" | "session_detail" | "session_stop" | "session_merge" | "work_hours"
        | "plane_signin" | "plane_mine" | "plane_tasks" | "plane_task_add" | "plane_task_done" | "plane_status"
        // v3.4: the Mewo Session windows on the phone.
        | "get_windows" | "show_session" | "window_stop"
        // v4.3: the messages to send.
        | "get_outbox" | "outbox_set" | "outbox_remove" => handle_policy(state, device, sink, &msg).await,
        _ => Ok(()),
    }
}

/// `new_session` → `new_session_result` (v1.6; v4.0: in VS Code): VS Code
/// opens the project and a Claude Code tab, and the tab's SessionStart takes
/// the phone's text as its first message (control.rs `listen`). The result
/// comes once the session has it (with its `session_id`), or with why not.
/// Only this phone request opens VS Code: "Build with me" and the PC's
/// console keep their Mewo Session windows.
async fn handle_new_session(
    state: &AppState,
    device: &Device,
    sink: &mut WsSink,
    later: &mpsc::UnboundedSender<Value>,
    msg: &Value,
) -> Result<()> {
    let prompt = str_field(msg, "prompt").trim().to_string();
    let mut client_id = str_field(msg, "client_id").to_string();
    let cwd = match crate::daemon::vscode_start_check(str_field(msg, "cwd"), &prompt) {
        Ok(cwd) => cwd,
        Err(error) => {
            return send_json(sink, &json!({"type": "new_session_result", "client_id": client_id, "ok": false, "error": error})).await;
        }
    };
    if client_id.is_empty() {
        client_id = format!("ns-{}", crate::config::random_hex(6));
    }
    let done = state.add_start(&cwd, &prompt, &client_id);
    let starts = state.starts.clone();
    let later = later.clone();
    eprintln!("mewo: device {} ({}) asked for a new session in VS Code in {cwd}", device.id, device.name);
    tokio::spawn(async move {
        let result = crate::daemon::vscode_start(starts, cwd, client_id.clone(), done).await;
        let _ = later.send(json!({
            "type": "new_session_result",
            "client_id": client_id,
            "ok": result.is_ok(),
            "session_id": result.as_ref().cloned().unwrap_or_default(),
            "error": result.err().unwrap_or_default(),
        }));
    });
    Ok(())
}

/// `get_projects` → `projects_result` (v4.0): the folders Claude Code has
/// sessions in (its history on this PC), newest first, with how many of
/// their sessions run now.
async fn handle_projects(state: &AppState, sink: &mut WsSink, msg: &Value) -> Result<()> {
    let client_id = str_field(msg, "client_id").to_string();
    let live: std::collections::HashSet<String> =
        state.session_list().into_iter().filter(|s| s.state != "ended" && !s.empty).map(|s| s.id).collect();
    let projects = tokio::task::spawn_blocking(move || {
        let all = history::all();
        let mut projects = history::projects(&all);
        for p in &mut projects {
            p.live = all.iter().filter(|s| s.cwd == p.cwd && live.contains(&s.id)).count();
        }
        projects
    })
    .await
    .unwrap_or_default();
    send_json(sink, &json!({"type": "projects_result", "client_id": client_id, "ok": true, "projects": projects})).await
}

/// `get_project_sessions` → `project_sessions_result` (v4.0): the sessions
/// that started in `cwd`, newest first; `state` is the daemon's for a
/// session it keeps ('' for an old one).
async fn handle_project_sessions(state: &AppState, sink: &mut WsSink, msg: &Value) -> Result<()> {
    let client_id = str_field(msg, "client_id").to_string();
    let cwd = str_field(msg, "cwd").trim().trim_end_matches('/').to_string();
    let known: std::collections::HashMap<String, Session> =
        state.session_list().into_iter().map(|s| (s.id.clone(), s)).collect();
    let folder = cwd.clone();
    let (pasts, trusted) = tokio::task::spawn_blocking(move || {
        let pasts: Vec<history::Past> =
            history::all().into_iter().filter(|p| p.cwd == folder).take(history::MAX_PROJECT_SESSIONS).collect();
        (pasts, history::trusted(&folder))
    })
    .await
    .unwrap_or_default();
    let sessions: Vec<Value> = pasts
        .iter()
        .map(|p| {
            let live = known.get(&p.id);
            let title = [live.map(|s| s.title.clone()).unwrap_or_default(), p.title.clone(), p.first_prompt.clone()]
                .into_iter()
                .find(|t| !t.trim().is_empty() && *t != crate::hook::project_name(&p.cwd))
                .unwrap_or_default();
            json!({
                "id": p.id,
                "title": title,
                "first_prompt": p.first_prompt,
                "last_ts": p.last_ts.max(live.map(|s| s.last_ts).unwrap_or(0)),
                "state": live.map(|s| s.state.clone()).unwrap_or_default(),
                "outcome": live.map(|s| s.outcome.clone()).unwrap_or_default(),
            })
        })
        .collect();
    send_json(
        sink,
        &json!({"type": "project_sessions_result", "client_id": client_id, "ok": true, "cwd": cwd, "trusted": trusted, "sessions": sessions}),
    )
    .await
}

/// `open_on_pc` → `open_on_pc_result` (v4.0): VS Code opens the session's
/// project and the session in a Claude Code tab, starting VS Code when it is
/// closed. The result comes once the link is handed to VS Code.
async fn handle_open_on_pc(state: &Arc<AppState>, device: &Device, later: &mpsc::UnboundedSender<Value>, msg: &Value) -> Result<()> {
    let client_id = str_field(msg, "client_id").to_string();
    let id = str_field(msg, "session_id").to_string();
    let known = state.session_list().into_iter().find(|s| s.id == id);
    let (state, later) = (state.clone(), later.clone());
    if known.as_ref().is_some_and(|s| !s.desktop.is_empty()) {
        let _ = later.send(json!({"type": "open_on_pc_result", "client_id": client_id, "ok": false, "error": "This session runs in Claude Desktop: open it there."}));
        return Ok(());
    }
    let fallback = known.map(|s| s.cwd).unwrap_or_default();
    eprintln!("mewo: device {} ({}) opens session {} in VS Code", device.id, device.name, id.chars().take(8).collect::<String>());
    tokio::spawn(async move {
        let result = match tokio::task::block_in_place(|| crate::desk::folder_back(&state, &id)) {
            Ok(()) => crate::daemon::vscode_open(id, fallback).await,
            Err(e) => Err(e),
        };
        if let Err(e) = &result {
            eprintln!("mewo: could not open a session in VS Code: {e}");
        }
        let _ = later.send(json!({
            "type": "open_on_pc_result",
            "client_id": client_id,
            "ok": result.is_ok(),
            "error": result.err().unwrap_or_default(),
        }));
    });
    Ok(())
}

/// How long the phone's answer waits for the new session to report itself:
/// its chat is empty until then.
const EXPLAIN_SEEN: Duration = Duration::from_secs(20);

/// `explain` → `explain_result` (v4.16): the console's "Explain it in a new
/// session" (desk.rs) from the phone. The window opens on this PC; the result
/// comes once Mewo knows the new session, with its `session_id` so the phone
/// opens its chat, or with an empty one when it has not reported yet.
fn handle_explain(state: &Arc<AppState>, device: &Device, later: &mpsc::UnboundedSender<Value>, msg: &Value) {
    let field = |k: &str| str_field(msg, k).to_string();
    let (client_id, id, text) = (field("client_id"), field("session_id"), field("text"));
    eprintln!("mewo: device {} ({}) has session {} explained", device.id, device.name, id.chars().take(8).collect::<String>());
    let (state, later) = (state.clone(), later.clone());
    tokio::spawn(async move {
        let mut v = crate::desk::explain(&state, &id, &text).await;
        let new = str_field(&v, "session_id").to_string();
        if !new.is_empty() && !wait_until(EXPLAIN_SEEN, || state.session_list().iter().any(|s| s.id == new && !s.empty)).await {
            v["session_id"] = json!("");
        }
        v["type"] = json!("explain_result");
        v["client_id"] = json!(client_id);
        let _ = later.send(v);
    });
}

/// Whether `seen` came true within `limit`; looked at twice a second.
async fn wait_until(limit: Duration, seen: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !seen() {
        if start.elapsed() >= limit {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    true
}

/// `get_prs` → `prs` (v1.6): the open pull requests of the session's
/// repository, from `gh` on this PC.
async fn prs_reply(state: &AppState, session_id: &str) -> Value {
    let cwd = state
        .session_list()
        .into_iter()
        .find(|s| s.id == session_id)
        .map(|s| s.cwd)
        .unwrap_or_default();
    let mut v = state.prs.list(&cwd).await;
    if let Some(obj) = v.as_object_mut() {
        obj.insert("type".to_string(), json!("prs"));
        obj.insert("session_id".to_string(), json!(session_id));
    }
    v
}

/// v4.14: the features as a phone needs them. Of a session's prompt it only
/// asks whether there is one, and what a session loads first it never shows:
/// together 61% of the reply. `rev` marks the content; a phone that has it
/// already (`have`) is told so, in place of the list.
fn features_for_phone(mut v: Value, have: &str) -> Value {
    for f in v.get_mut("features").and_then(Value::as_array_mut).into_iter().flatten() {
        let sessions = f.get_mut("plan").and_then(|p| p.get_mut("sessions")).and_then(Value::as_array_mut);
        for s in sessions.into_iter().flatten().filter_map(Value::as_object_mut) {
            s.remove("load_first");
            if let Some(Value::String(p)) = s.get_mut("prompt") {
                // Not empty: apps from before v4.14 offer Start only with a prompt.
                p.truncate(p.char_indices().nth(1).map_or(p.len(), |(i, _)| i));
            }
        }
    }
    let mut hash = Sha256::new();
    for (k, part) in v.as_object().into_iter().flatten() {
        // The time of day, and when a paired PC was last seen, change by themselves.
        if k != "work" && k != "peers" {
            hash.update(k.as_bytes());
            digest(part, &mut hash);
        }
    }
    let rev = hex::encode(&hash.finalize()[..12]);
    if rev == have {
        return json!({"type": "features", "ok": true, "same": true, "rev": rev, "work": v["work"]});
    }
    if let Some(o) = v.as_object_mut() {
        o.insert("rev".to_string(), json!(rev));
    }
    v
}

/// Feeds a value to the hash, an object's fields by name: some come out of a
/// map in another order each time.
fn digest(v: &Value, hash: &mut Sha256) {
    match v {
        Value::Object(o) => {
            let mut fields: Vec<_> = o.iter().collect();
            fields.sort_by_key(|(k, _)| k.as_str());
            hash.update(b"{");
            for (k, v) in fields {
                digest(&Value::String(k.clone()), hash);
                digest(v, hash);
            }
            hash.update(b"}");
        }
        Value::Array(a) => {
            hash.update(b"[");
            a.iter().for_each(|v| digest(v, hash));
            hash.update(b"]");
        }
        Value::String(s) => {
            hash.update((s.len() as u64).to_le_bytes());
            hash.update(s.as_bytes());
        }
        other => {
            hash.update(b"=");
            hash.update(other.to_string().as_bytes());
            hash.update(b";");
        }
    }
}

/// The policy frames (v1.7): each answers with the same shape as the
/// control command, typed `<frame>_result` and carrying `client_id` back
/// (`get_outbox` → `outbox_result`, v4.3: a `get_` in front is left off).
async fn handle_policy(state: &AppState, device: &Device, sink: &mut WsSink, msg: &Value) -> Result<()> {
    let frame = str_field(msg, "type").to_string();
    let client_id = str_field(msg, "client_id").to_string();
    // v2.0: a frame for another PC of the network goes through this hub.
    let pc_id = str_field(msg, "pc_id").to_string();
    if !pc_id.is_empty() && pc_id != state.config.pc_id && state.peers.is_peer(&pc_id) {
        let mut v = state.peers.forward(&pc_id, msg.clone()).await;
        if let Some(o) = v.as_object_mut() {
            o.insert("type".to_string(), json!(format!("{}_result", frame.trim_start_matches("get_"))));
            o.insert("client_id".to_string(), json!(client_id));
            o.insert("pc_id".to_string(), json!(pc_id));
        }
        return send_json(sink, &v).await;
    }
    let mut req = msg.clone();
    if let Some(o) = req.as_object_mut() {
        let cmd = match frame.as_str() {
            "get_scan" => "scan",
            "get_windows" => "windows",
            "get_outbox" => "outbox",
            other => other,
        };
        o.insert("cmd".to_string(), json!(cmd));
        // A role set from a phone reaches that phone (v1.8).
        if (frame == "set_role" || frame.starts_with("plane_")) && str_field(msg, "phone").is_empty() {
            o.insert("phone".to_string(), json!(device.name));
        }
    }
    let mut v = tokio::task::block_in_place(|| if frame.starts_with("plane_") { control::plane_request(state, &req) } else { control::policy_request(state, &req) });
    if frame == "set_check" {
        // The session push carries the checks; a small ack is enough.
        v = json!({"ok": v.get("ok").and_then(Value::as_bool).unwrap_or(false)});
    }
    if let Some(o) = v.as_object_mut() {
        o.insert("type".to_string(), json!(format!("{}_result", frame.trim_start_matches("get_"))));
        o.insert("client_id".to_string(), json!(client_id));
    }
    send_json(sink, &v).await
}

/// `get_artifact` → the files of an artifact the daemon kept a copy of:
/// one `artifact_file` per chunk, then `artifact_end` (v1.6).
async fn handle_get_artifact(state: &AppState, sink: &mut WsSink, msg: &Value) -> Result<()> {
    use base64::Engine as _;
    let client_id = str_field(msg, "client_id").to_string();
    let session_id = str_field(msg, "session_id");
    let url = str_field(msg, "url");
    let by_id = str_field(msg, "id").to_string();
    let found = if !by_id.is_empty() && by_id == artifacts::id_of(&format!("x/{by_id}")) && artifacts::dir(&by_id).is_dir() {
        // A folder the daemon exposed itself (a feature's handoff, v1.7).
        Some(transcript::Artifact { id: by_id.clone(), local: true, entry: str_field(msg, "entry").to_string(), kind: "page".to_string(), title: str_field(msg, "title").to_string(), ..transcript::Artifact::default() })
    } else {
        state
            .session_list()
            .into_iter()
            .find(|s| s.id == session_id)
            .and_then(|s| s.artifacts.into_iter().find(|a| a.url == url))
            .filter(|a| a.local && !a.id.is_empty())
    };
    let Some(a) = found else {
        let v = json!({"type": "artifact_end", "client_id": client_id, "ok": false, "error": "The files are no longer on the PC"});
        return send_json(sink, &v).await;
    };
    let id = a.id.clone();
    let files = tokio::task::spawn_blocking(move || artifacts::files(&id)).await.unwrap_or_default();
    if files.is_empty() {
        let v = json!({"type": "artifact_end", "client_id": client_id, "ok": false, "error": "The files are no longer on the PC"});
        return send_json(sink, &v).await;
    }
    for (path, bytes) in files {
        let text = if artifacts::is_text(&path) { String::from_utf8(bytes.clone()).ok() } else { None };
        let (encoding, payload) = match text {
            Some(t) => ("text", t),
            None => ("base64", base64::engine::general_purpose::STANDARD.encode(&bytes)),
        };
        let parts = chunks(&payload, ARTIFACT_CHUNK);
        let n = parts.len();
        for (i, data) in parts.into_iter().enumerate() {
            let v = json!({"type": "artifact_file", "client_id": client_id, "path": path, "part": i, "parts": n, "encoding": encoding, "data": data});
            send_json(sink, &v).await?;
        }
    }
    let v = json!({"type": "artifact_end", "client_id": client_id, "ok": true, "id": a.id, "kind": a.kind, "entry": a.entry, "title": a.title});
    send_json(sink, &v).await
}

/// Bytes per `artifact_file` frame: under the relay's message limit.
const ARTIFACT_CHUNK: usize = 600_000;

/// `s` in pieces of at most `max` bytes, on char boundaries; one empty
/// piece for an empty string.
fn chunks(s: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < s.len() {
        let mut end = (start + max).min(s.len());
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push(s[start..end].to_string());
        start = end;
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn str_field<'a>(msg: &'a Value, key: &str) -> &'a str {
    msg.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `get_chat` → `chat` (empty for an unknown session).
async fn handle_get_chat(state: &AppState, sink: &mut WsSink, msg: &Value) -> Result<()> {
    let session_id = str_field(msg, "session_id");
    let limit = msg
        .get("limit")
        .and_then(Value::as_u64)
        .map(|l| l as usize)
        .unwrap_or(transcript::DEFAULT_LIMIT)
        .clamp(1, transcript::MAX_LIMIT);
    let (title, items) = match state.chat(session_id, limit).await {
        Some((session, items)) => (session.title, items),
        None => (String::new(), Vec::new()),
    };
    send_json(
        sink,
        &json!({"type": "chat", "session_id": session_id, "title": title, "items": items}),
    )
    .await
}

/// `get_image` → `image` with the data, or with `error` when it is gone.
async fn handle_get_image(state: &AppState, sink: &mut WsSink, msg: &Value) -> Result<()> {
    let session_id = str_field(msg, "session_id");
    let image_id = str_field(msg, "image_id");
    let reply = match state.image(session_id, image_id).await {
        Some((mime, data)) => json!({
            "type": "image", "session_id": session_id, "image_id": image_id,
            "mime": mime, "data": data,
        }),
        None => json!({
            "type": "image", "session_id": session_id, "image_id": image_id,
            "error": "not_found",
        }),
    };
    send_json(sink, &reply).await
}

/// `send` → deliver / queue / reject (PROTOCOL.md v1.2), then `send_result`.
async fn handle_send(
    state: &AppState,
    device: &Device,
    sink: &mut WsSink,
    msg: &Value,
) -> Result<()> {
    let session_id = str_field(msg, "session_id");
    let client_id = str_field(msg, "client_id");
    let outcome = match uploads::decode(msg.get("images")) {
        Ok(images) => {
            state
                .send_message(session_id, str_field(msg, "text"), client_id, images)
                .await
        }
        Err(reason) => crate::sessions::SendOutcome::Rejected(reason),
    };
    let short: String = session_id.chars().take(8).collect();
    eprintln!(
        "mewo: phone message for session {short} from device {} ({}): {} {}",
        device.id,
        device.name,
        outcome.status(),
        outcome.reason()
    );
    send_json(
        sink,
        &json!({
            "type": "send_result",
            "client_id": client_id,
            "status": outcome.status(),
            "reason": outcome.reason(),
        }),
    )
    .await
}

/// `answer` for a pending v1.1 request.
async fn handle_answer(
    state: &AppState,
    device: &Device,
    sink: &mut WsSink,
    msg: &Value,
) -> Result<()> {
    let request_id = msg.get("request_id").and_then(Value::as_str).unwrap_or("");
    // v4.2: from the console of a hub this PC is paired with (a phone's
    // frame has no `from`).
    if str_field(msg, "from") == "console" {
        return match console_answer_reply(state, device, msg) {
            Some(reply) => send_json(sink, &reply).await,
            None => Ok(()),
        };
    }
    let answer = match msg.get("answer") {
        Some(a) if a.is_object() => a.clone(),
        _ => {
            eprintln!(
                "mewo: device {} sent a malformed answer for request {request_id}",
                device.id
            );
            return Ok(());
        }
    };
    if state.answer_request(request_id, answer) {
        eprintln!(
            "mewo: request {request_id} answered by device {} ({})",
            device.id, device.name
        );
        return Ok(());
    }
    // Unknown or already resolved: tell this phone only.
    send_resolved(sink, request_id, state.resolved_by(request_id)).await
}

/// v4.2: an `answer` frame from a hub's console. The answer is checked here
/// too (requests.rs `console_answer`) and resolves the request by "pc". The
/// frame to send back: `answer_result` for the frame's `client_id` (ok, or
/// `gone` with who had it, or `bad_answer` with why). Without a `client_id`
/// nobody waits for an ack: a request that is gone gets the `resolved` a
/// phone gets, anything else nothing.
fn console_answer_reply(state: &AppState, device: &Device, msg: &Value) -> Option<Value> {
    let request_id = str_field(msg, "request_id");
    let mut reply = state.answer_from_console(request_id, msg.get("answer").unwrap_or(&Value::Null));
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        eprintln!(
            "mewo: request {request_id} answered in the console of device {} ({})",
            device.id, device.name
        );
    }
    let client_id = str_field(msg, "client_id");
    if client_id.is_empty() {
        return (str_field(&reply, "error") == "gone")
            .then(|| json!({"type": "resolved", "request_id": request_id, "by": reply.get("by")}));
    }
    if let Some(o) = reply.as_object_mut() {
        o.insert("type".to_string(), json!("answer_result"));
        o.insert("client_id".to_string(), json!(client_id));
    }
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::test_state;
    use crate::requests::AskReply;

    fn hub() -> Device {
        Device { id: "d1".to_string(), name: "Hub: Office".to_string(), token: String::new(), created: 0 }
    }

    fn permission() -> Request {
        Request { kind: "permission".to_string(), tool: "Bash".to_string(), ..Request::default() }
    }

    #[test]
    fn a_phone_gets_the_features_without_the_prompts_and_only_once() {
        let reply = |goal: &str, now: u64| {
            json!({
                "ok": true, "type": "features", "work": {"next_start": now},
                "features": [
                    {"key": "a/b", "plan": {"sessions": [
                        {"n": 1, "goal": goal, "prompt": "\u{0645}rompt of many words", "load_first": ["CLAUDE.md"], "done_when": ["it works"]},
                        {"n": 2, "goal": "later", "prompt": "", "load_first": []},
                    ]}},
                    {"key": "a/c", "plan": null},
                ],
            })
        };
        let first = features_for_phone(reply("one", 1), "");
        let sessions = &first["features"][0]["plan"]["sessions"];
        assert_eq!(sessions[0], json!({"n": 1, "goal": "one", "prompt": "\u{0645}", "done_when": ["it works"]}));
        assert_eq!(sessions[1]["prompt"], "");
        let rev = first["rev"].as_str().unwrap();
        assert!(!rev.is_empty());

        // The time moves on, the features do not.
        assert_eq!(features_for_phone(reply("one", 2), rev), json!({"type": "features", "ok": true, "same": true, "rev": rev, "work": {"next_start": 2}}));
        let changed = features_for_phone(reply("two", 2), rev);
        assert!(changed["same"].is_null() && changed["rev"] != first["rev"] && changed["features"][0]["plan"]["sessions"][0]["goal"] == "two");
        // The order of an object's fields says nothing.
        let hash = |v: Value| { let mut h = Sha256::new(); digest(&v, &mut h); h.finalize() };
        assert_eq!(hash(json!({"a": 1, "b": 2})), hash(json!({"b": 2, "a": 1})));
        assert_ne!(hash(json!(["ab", "c"])), hash(json!(["a", "bc"])));
    }

    /// v4.16: whatever comes of it, the phone that asked gets one answer.
    #[tokio::test]
    async fn a_phone_that_wants_something_explained_is_answered() {
        let state = Arc::new(test_state("server-explain"));
        let (tx, mut rx) = mpsc::unbounded_channel();
        for (text, error) in [("Which one?", "does not know this session"), ("  ", "nothing to explain")] {
            handle_explain(&state, &hub(), &tx, &json!({"type": "explain", "client_id": "c1", "session_id": "5e55", "text": text}));
            let v = timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
            assert_eq!((&v["type"], &v["client_id"], &v["ok"]), (&json!("explain_result"), &json!("c1"), &json!(false)));
            assert!(v["error"].as_str().unwrap().contains(error), "{v}");
        }
        assert!(wait_until(Duration::ZERO, || true).await && !wait_until(Duration::ZERO, || false).await);
    }

    #[test]
    fn a_hub_console_answer_is_checked_resolved_by_pc_and_acknowledged() {
        let state = test_state("server-console-answer");
        let (id, mut reply_rx) = state.add_request(permission(), String::new());
        let frame = |answer: Value| json!({"type": "answer", "request_id": id, "answer": answer, "from": "console", "client_id": "hub-7-ab12"});

        // One that does not fit is refused and the request stays.
        assert_eq!(
            console_answer_reply(&state, &hub(), &frame(json!({"action": "allow_always"}))),
            Some(json!({"ok": false, "error": "bad_answer", "detail": "Always allow is not offered for this request", "type": "answer_result", "client_id": "hub-7-ab12"}))
        );
        assert_eq!(state.pending_count(), 1);

        assert_eq!(
            console_answer_reply(&state, &hub(), &frame(json!({"action": "deny", "extra": 1}))),
            Some(json!({"ok": true, "type": "answer_result", "client_id": "hub-7-ab12"}))
        );
        assert!(matches!(reply_rx.try_recv(), Ok(AskReply::Answer(a)) if a == json!({"action": "deny", "message": "Denied in the Mewo console"})));
        assert_eq!(state.resolved_by(&id), "pc");

        // Too late: told who had it.
        assert_eq!(
            console_answer_reply(&state, &hub(), &frame(json!({"action": "allow"}))),
            Some(json!({"ok": false, "error": "gone", "by": "pc", "type": "answer_result", "client_id": "hub-7-ab12"}))
        );
    }

    #[test]
    fn a_phone_that_fell_behind_gets_the_messages_still_to_send() {
        let item = |n: u64, sent_at: u64, removed: bool| outbox::Item {
            id: format!("{n:016x}"),
            session_id: "s1".to_string(),
            to: "Ahmed".to_string(),
            text: format!("message {n}"),
            ts: 1_000_000 - n,
            sent_at,
            removed,
            ..outbox::Item::default()
        };
        let ids = |list: Vec<outbox::Item>| list.into_iter().map(|i| i.id).collect::<Vec<String>>();
        assert!(outbox_resend(Vec::new()).is_empty());
        // Sent and removed ones are left out; the order stays.
        let list = vec![item(1, 0, false), item(2, 500, false), item(3, 0, true), item(4, 0, false)];
        assert_eq!(ids(outbox_resend(list)), [format!("{:016x}", 1), format!("{:016x}", 4)]);
        // The newest hundred of a long list.
        let long: Vec<outbox::Item> = (0..250).map(|n| item(n, if n % 2 == 1 { 9 } else { 0 }, false)).collect();
        let again = outbox_resend(long);
        assert_eq!(again.len(), OUTBOX_RESEND);
        assert_eq!(again[0].id, format!("{:016x}", 0));
        assert_eq!(again[OUTBOX_RESEND - 1].id, format!("{:016x}", 198));
        assert!(again.iter().all(|i| i.sent_at == 0));
    }

    #[test]
    fn a_console_answer_without_a_client_id_gets_no_ack() {
        let state = test_state("server-console-no-ack");
        let (id, _reply_rx) = state.add_request(permission(), String::new());
        let frame = |answer: Value| json!({"type": "answer", "request_id": id, "answer": answer, "from": "console"});
        assert_eq!(console_answer_reply(&state, &hub(), &frame(json!({"action": "approve"}))), None);
        assert_eq!(state.pending_count(), 1);
        assert_eq!(console_answer_reply(&state, &hub(), &frame(json!({"action": "allow"}))), None);
        assert_eq!(state.pending_count(), 0);
        // Gone: the `resolved` a phone gets.
        assert_eq!(
            console_answer_reply(&state, &hub(), &frame(json!({"action": "allow"}))),
            Some(json!({"type": "resolved", "request_id": id, "by": "pc"}))
        );
    }
}
