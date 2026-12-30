//! Peers (v2.0): the other PCs' daemons this one pairs with, as a phone
//! does, and stays connected to. Their sessions, features, events and
//! messages to send (v4.3) show up here, and commands go to them. The PC
//! the console talks to is the hub of its network; any PC can be one.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;

use crate::config::{now_ms, random_hex};
use crate::daemon::AppState;
use crate::paths;
use crate::requests::{console_answer, Request};
use crate::sessions::Session;
use crate::store::Event;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const REPLY_TIMEOUT: Duration = Duration::from_secs(25);
const FEATURES_EVERY: Duration = Duration::from_secs(30);
const PING_EVERY: Duration = Duration::from_secs(25);
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const MAX_EVENTS: usize = 60;
/// v4.2: how long the console's answer waits for the peer's word, and how
/// often it looks whether the request left (short in tests, which wait).
const ANSWER_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 6000 });
const ANSWER_POLL: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 200 });
/// v4.2: how many resolved requests of a peer to remember who resolved.
const RECENT_RESOLVED: usize = 64;
/// v4.3: the `client_id` of the hub's own `get_outbox`; the answer that
/// carries it is kept here and is nobody's forwarded reply.
const HUB_OUTBOX: &str = "hub-outbox";

/// A paired PC, as `peers.json` keeps it (mode 600: it holds the token).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Peer {
    pub pc_id: String,
    pub name: String,
    pub hosts: Vec<String>,
    pub port: u16,
    pub fp: String,
    pub token: String,
    pub device_id: String,
    pub added: u64,
}

/// What we know of a peer right now.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Live {
    pub connected: bool,
    pub error: String,
    pub host: String,
    pub last_seen: u64,
    pub since: u64,
    pub latency_ms: u64,
    pub account: String,
    pub sessions: Vec<Session>,
    #[serde(skip)]
    pub features: Value,
    pub events: VecDeque<Event>,
    pub requests: Vec<Value>,
    /// v4.2: who resolved the requests that left lately (request id, `by`),
    /// for a console answer that comes too late.
    #[serde(skip)]
    pub resolved: VecDeque<(String, String)>,
    /// v4.3: the peer's messages to send (OutboxItem), newest first, as its
    /// last `outbox_result` and the `outbox_item`s since have them. Empty
    /// for a peer on an older daemon, which never answers.
    pub outbox: Vec<Value>,
}

#[derive(Default)]
pub struct Peers {
    list: Mutex<Vec<Peer>>,
    live: Mutex<HashMap<String, Live>>,
    outbound: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    waits: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    seq: AtomicU64,
    /// Woken when the list changes, so loops start or stop.
    pub changed: Notify,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn file() -> std::path::PathBuf {
    paths::config_dir().join("peers.json")
}

/// v4.3: the id of a message to send as a peer sent it; None without one.
fn outbox_id(item: &Value) -> Option<&str> {
    item.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
}

fn load() -> Vec<Peer> {
    fs::read_to_string(file())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save(list: &[Peer]) -> Result<()> {
    let text = serde_json::to_string_pretty(list)?;
    paths::write_atomic(&file(), format!("{text}\n").as_bytes(), 0o600).context("writing peers.json")
}

impl Peers {
    pub fn new() -> Peers {
        let list = load();
        let mut live = HashMap::new();
        for p in &list {
            live.insert(p.pc_id.clone(), Live::default());
        }
        Peers { list: Mutex::new(list), live: Mutex::new(live), ..Peers::default() }
    }

    pub fn list(&self) -> Vec<Peer> {
        lock(&self.list).clone()
    }

    pub fn get(&self, pc_id: &str) -> Option<Peer> {
        lock(&self.list).iter().find(|p| p.pc_id == pc_id).cloned()
    }

    pub fn is_peer(&self, pc_id: &str) -> bool {
        self.get(pc_id).is_some()
    }

    /// The peers with their live state, for the console and the phones.
    pub fn summary(&self) -> Vec<Value> {
        let list = self.list();
        let live = lock(&self.live);
        list.iter()
            .map(|p| {
                let l = live.get(&p.pc_id).cloned().unwrap_or_default();
                let working = l.sessions.iter().filter(|s| s.state == "working").count();
                let waiting = l.sessions.iter().filter(|s| s.state == "waiting").count();
                json!({
                    "pc_id": p.pc_id, "name": p.name, "hosts": p.hosts, "port": p.port, "added": p.added,
                    "connected": l.connected, "error": l.error, "host": l.host, "last_seen": l.last_seen,
                    "latency_ms": l.latency_ms, "account": l.account,
                    "sessions": l.sessions, "working": working, "waiting": waiting,
                    "events": l.events, "requests": l.requests,
                    "features": l.features.get("features").cloned().unwrap_or(json!([])),
                    "outbox": l.outbox,
                })
            })
            .collect()
    }

    /// Every peer's sessions, tagged with the PC.
    pub fn sessions(&self) -> Vec<(String, String, Session)> {
        let list = self.list();
        let live = lock(&self.live);
        let mut out = Vec::new();
        for p in list {
            if let Some(l) = live.get(&p.pc_id) {
                for s in &l.sessions {
                    out.push((p.pc_id.clone(), p.name.clone(), s.clone()));
                }
            }
        }
        out
    }

    /// A peer's last `features` reply.
    pub fn features(&self, pc_id: &str) -> Value {
        lock(&self.live).get(pc_id).map(|l| l.features.clone()).unwrap_or(Value::Null)
    }

    pub fn add(&self, peer: Peer) -> Result<()> {
        let mut list = lock(&self.list);
        list.retain(|p| p.pc_id != peer.pc_id);
        list.push(peer.clone());
        save(&list)?;
        lock(&self.live).insert(peer.pc_id.clone(), Live::default());
        self.changed.notify_waiters();
        Ok(())
    }

    pub fn remove(&self, pc_id: &str) -> Result<bool> {
        let mut list = lock(&self.list);
        let before = list.len();
        list.retain(|p| p.pc_id != pc_id);
        let removed = list.len() != before;
        if removed {
            save(&list)?;
            lock(&self.live).remove(pc_id);
            lock(&self.outbound).remove(pc_id);
            self.changed.notify_waiters();
        }
        Ok(removed)
    }

    fn update<F: FnOnce(&mut Live)>(&self, pc_id: &str, f: F) {
        let mut live = lock(&self.live);
        let entry = live.entry(pc_id.to_string()).or_default();
        f(entry);
    }

    /// Sends a frame to a peer and waits for its reply (by `client_id`).
    pub async fn forward(&self, pc_id: &str, mut frame: Value) -> Value {
        let name = self.get(pc_id).map(|p| p.name).unwrap_or_else(|| pc_id.to_string());
        let sender = match lock(&self.outbound).get(pc_id).cloned() {
            Some(s) => s,
            None => return json!({"ok": false, "error": format!("{name} is not connected")}),
        };
        let client_id = format!("hub-{}-{}", self.seq.fetch_add(1, Ordering::SeqCst), random_hex(2));
        if let Some(o) = frame.as_object_mut() {
            o.insert("client_id".to_string(), json!(client_id));
        }
        let (tx, rx) = oneshot::channel();
        lock(&self.waits).insert(client_id.clone(), tx);
        if sender.send(frame).await.is_err() {
            lock(&self.waits).remove(&client_id);
            return json!({"ok": false, "error": format!("{name} is not connected")});
        }
        match tokio::time::timeout(REPLY_TIMEOUT, rx).await {
            Ok(Ok(v)) => v,
            _ => {
                lock(&self.waits).remove(&client_id);
                json!({"ok": false, "error": format!("No answer from {name}")})
            }
        }
    }

    fn resolve(&self, client_id: &str, v: Value) -> bool {
        match lock(&self.waits).remove(client_id) {
            Some(tx) => tx.send(v).is_ok(),
            None => false,
        }
    }

    /// A request a peer is waiting on, as the peer sent it.
    fn pending_request(&self, pc_id: &str, request_id: &str) -> Option<Value> {
        let live = lock(&self.live);
        live.get(pc_id)?
            .requests
            .iter()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(request_id))
            .cloned()
    }

    /// Who resolved a request of a peer that left lately.
    fn resolved_by(&self, pc_id: &str, request_id: &str) -> Option<String> {
        let live = lock(&self.live);
        live.get(pc_id)?
            .resolved
            .iter()
            .rev()
            .find(|(id, _)| id == request_id)
            .map(|(_, by)| by.clone())
    }

    /// A peer's `resolved` frame: the request leaves the list, and who
    /// resolved it is kept for an answer that comes too late (v4.2).
    fn request_resolved(&self, pc_id: &str, id: &Value, by: &str) {
        self.update(pc_id, |l| {
            l.requests.retain(|x| x.get("id") != Some(id));
            if let Some(id) = id.as_str().filter(|_| !by.is_empty()) {
                l.resolved.retain(|(rid, _)| rid != id);
                l.resolved.push_back((id.to_string(), by.to_string()));
                while l.resolved.len() > RECENT_RESOLVED {
                    l.resolved.pop_front();
                }
            }
        });
    }

    /// v4.2: a peer sends every pending request again after its `hello`.
    /// Once it has (`ids`: the ones it named), the others go: they were
    /// resolved while the link was down, and no `resolved` came for them.
    fn requests_resent(&self, pc_id: &str, ids: &[Value]) {
        self.update(pc_id, |l| l.requests.retain(|x| x.get("id").map(|id| ids.contains(id)).unwrap_or(false)));
    }

    /// v4.3: takes a peer's frame that is about its messages to send: the
    /// answer to the hub's own `get_outbox` (`outbox_result` with the hub's
    /// `client_id`) and every `outbox_item`. False for any other frame, an
    /// `outbox_result` somebody waits for among them: that one is a
    /// forwarded reply.
    fn outbox_frame(&self, pc_id: &str, ty: &str, v: &Value) -> bool {
        match ty {
            "outbox_result" if v.get("client_id").and_then(Value::as_str) == Some(HUB_OUTBOX) => {
                self.outbox_listed(pc_id, v);
                true
            }
            "outbox_item" => {
                if let Some(item) = v.get("item") {
                    self.outbox_changed(pc_id, item);
                }
                true
            }
            _ => false,
        }
    }

    /// v4.3: a peer's answer to the hub's `get_outbox`: its whole list of
    /// messages to send. One that carries no list (a refusal) changes nothing.
    fn outbox_listed(&self, pc_id: &str, reply: &Value) {
        if let Some(items) = reply.get("items").and_then(Value::as_array) {
            let items: Vec<Value> = items.iter().filter(|i| outbox_id(i).is_some()).cloned().collect();
            self.update(pc_id, |l| l.outbox = items);
        }
    }

    /// v4.3: a peer's `outbox_item`: a new message joins the list (newest
    /// first), a changed one takes its place, a removed one leaves.
    fn outbox_changed(&self, pc_id: &str, item: &Value) {
        let Some(id) = outbox_id(item) else { return };
        let removed = item.get("removed").and_then(Value::as_bool) == Some(true);
        self.update(pc_id, |l| {
            let at = l.outbox.iter().position(|x| outbox_id(x) == Some(id));
            match (at, removed) {
                (Some(at), true) => {
                    l.outbox.remove(at);
                }
                (Some(at), false) => l.outbox[at] = item.clone(),
                (None, true) => {}
                (None, false) => {
                    l.outbox.push(item.clone());
                    // Stable: the messages of one reply stay in its order.
                    l.outbox.sort_by_key(|x| std::cmp::Reverse(x.get("ts").and_then(Value::as_u64).unwrap_or(0)));
                }
            }
        });
    }

    /// v4.2: the console's answer to a request of a peer. It is checked here
    /// against the request as the peer sent it (requests.rs `console_answer`)
    /// and goes over the device link as an `answer` frame from the console.
    /// Then the peer's word is waited for: the `answer_result` ack of a v4.2
    /// peer, or the request leaving with a `resolved`, which is all an older
    /// peer says when it applies an answer. The reply of the control command.
    pub async fn answer(&self, pc_id: &str, request_id: &str, answer: &Value) -> Value {
        let name = self.get(pc_id).map(|p| p.name).unwrap_or_else(|| pc_id.to_string());
        let gone = |by: Option<String>| json!({"ok": false, "error": "gone", "by": by.unwrap_or_else(|| "pc".to_string())});
        let stored = match self.pending_request(pc_id, request_id) {
            Some(r) => r,
            None => return gone(self.resolved_by(pc_id, request_id)),
        };
        let checked = serde_json::from_value::<Request>(stored)
            .map_err(|_| "This request cannot be read")
            .and_then(|request| console_answer(&request, answer));
        let answer = match checked {
            Ok(a) => a,
            Err(detail) => return json!({"ok": false, "error": "bad_answer", "detail": detail}),
        };
        let sender = match lock(&self.outbound).get(pc_id).cloned() {
            Some(s) => s,
            None => return json!({"ok": false, "error": format!("{name} is not connected")}),
        };
        let client_id = format!("hub-{}-{}", self.seq.fetch_add(1, Ordering::SeqCst), random_hex(2));
        let (tx, mut rx) = oneshot::channel();
        lock(&self.waits).insert(client_id.clone(), tx);
        let frame = json!({"type": "answer", "request_id": request_id, "answer": answer, "from": "console", "client_id": client_id});
        if sender.send(frame).await.is_err() {
            lock(&self.waits).remove(&client_id);
            return json!({"ok": false, "error": format!("{name} is not connected")});
        }
        let sent = Instant::now();
        let mut look = tokio::time::interval(ANSWER_POLL);
        let mut seen_gone = false;
        let reply = loop {
            tokio::select! {
                // An ack that is there counts before anything the list says.
                biased;
                ack = &mut rx => break match ack {
                    Ok(v) => self.answer_ack(pc_id, request_id, &name, v),
                    Err(_) => json!({"ok": false, "error": format!("No answer from {name}")}),
                },
                _ = look.tick() => {
                    if self.pending_request(pc_id, request_id).is_none() {
                        // Gone without an ack. One more look first: a v4.2
                        // peer's ack comes right behind the `resolved` of
                        // whoever was faster.
                        if !seen_gone {
                            seen_gone = true;
                            continue;
                        }
                        // An older peer resolves an answer by "phone"; by
                        // "pc" or "timeout" it was not this answer.
                        break match self.resolved_by(pc_id, request_id) {
                            Some(by) if by == "pc" || by == "timeout" => gone(Some(by)),
                            _ => json!({"ok": true}),
                        };
                    } else if sender.is_closed() {
                        break json!({"ok": false, "error": format!("{name} is not connected")});
                    } else if sent.elapsed() >= ANSWER_TIMEOUT {
                        // v4.2: the frame is on the link: the peer applies
                        // it when it gets to it, so this is not a refusal.
                        break json!({"ok": false, "error": format!("{name} has not confirmed the answer yet. It may still apply.")});
                    }
                }
            }
        };
        lock(&self.waits).remove(&client_id);
        reply
    }

    /// A peer's `answer_result`, as the control reply. Answered or gone, the
    /// request is not listed any more.
    fn answer_ack(&self, pc_id: &str, request_id: &str, name: &str, mut ack: Value) -> Value {
        if let Some(o) = ack.as_object_mut() {
            o.remove("type");
            o.remove("client_id");
        }
        let ok = match ack.get("ok").and_then(Value::as_bool) {
            Some(ok) => ok,
            None => return json!({"ok": false, "error": format!("No answer from {name}")}),
        };
        if ok || ack.get("error").and_then(Value::as_str) == Some("gone") {
            self.update(pc_id, |l| l.requests.retain(|x| x.get("id").and_then(Value::as_str) != Some(request_id)));
        }
        ack
    }
}

// ---------------------------------------------------------------------------
// TLS: the peer's self-signed certificate, pinned by its fingerprint
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Pinned {
    fp: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let got = Sha256::digest(end_entity.as_ref());
        if got.as_slice() == self.fp.as_slice() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the PC's certificate is not the one it was paired with".to_string()))
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn connector(fp_hex: &str) -> Result<Connector> {
    let fp = hex::decode(fp_hex.trim()).context("the fingerprint is not hex")?;
    if fp.len() != 32 {
        return Err(anyhow!("the fingerprint is not a SHA-256"));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("TLS protocol versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { fp, provider }))
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

/// The WebSocket address of a host from a pairing payload: an IP or name
/// with the port, or a relay base.
fn url_for(host: &str, port: u16, pc_id: &str) -> String {
    if host.starts_with("wss://") || host.starts_with("https://") {
        let base = host.replacen("https://", "wss://", 1);
        format!("{}/pc/{pc_id}/connect", base.trim_end_matches('/'))
    } else if host.contains(':') && !host.starts_with('[') {
        format!("wss://[{host}]:{port}/")
    } else {
        format!("wss://{host}:{port}/")
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(hosts: &[String], port: u16, pc_id: &str, fp: &str) -> Result<(Ws, String)> {
    let conn = connector(fp)?;
    let mut last = anyhow!("no host to try");
    // LAN addresses only: the relay carries a phone's own TLS tunnel, which
    // a peer does not speak.
    let ordered: Vec<&String> = hosts.iter().filter(|h| !h.starts_with("wss://") && !h.starts_with("https://")).collect();
    if ordered.is_empty() {
        return Err(anyhow!("no LAN address for this PC"));
    }
    for host in ordered {
        let url = url_for(host, port, pc_id);
        match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async_tls_with_config(url.clone(), None, false, Some(conn.clone()))).await {
            Ok(Ok((ws, _))) => return Ok((ws, host.clone())),
            Ok(Err(e)) => last = anyhow!("{host}: {e}"),
            Err(_) => last = anyhow!("{host}: no answer"),
        }
    }
    Err(last)
}

// ---------------------------------------------------------------------------
// pairing and discovery
// ---------------------------------------------------------------------------

/// A pairing payload as `mewo pair` prints it (`{"v":1,"id","name","hosts","port","fp","code"}`).
#[derive(Debug, Clone, Deserialize)]
pub struct PairPayload {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub fp: String,
    #[serde(default)]
    pub code: String,
}

/// Pairs with another PC as a device named after this hub.
pub async fn pair(state: &AppState, p: &PairPayload) -> Result<Peer> {
    if p.code.trim().is_empty() {
        return Err(anyhow!("The pairing code is missing"));
    }
    if p.hosts.is_empty() || p.fp.is_empty() {
        return Err(anyhow!("The pairing text needs the PC's address and certificate fingerprint; paste the whole line `mewo pair` prints"));
    }
    if p.id == state.config.pc_id {
        return Err(anyhow!("That is this PC"));
    }
    let (ws, host) = connect(&p.hosts, p.port, &p.id, &p.fp).await?;
    let (mut sink, mut stream) = ws.split();
    let device_name = format!("Hub: {}", state.config.name);
    sink.send(Message::Text(json!({"type": "pair", "code": p.code.trim(), "device_name": device_name}).to_string())).await?;
    let reply = tokio::time::timeout(CONNECT_TIMEOUT, stream.next()).await.map_err(|_| anyhow!("no answer to the pairing"))?.ok_or_else(|| anyhow!("the PC closed the connection"))??;
    let v: Value = match reply {
        Message::Text(t) => serde_json::from_str(&t).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    if v.get("type").and_then(Value::as_str) != Some("paired") {
        let err = v.get("error").and_then(Value::as_str).unwrap_or("the PC refused");
        return Err(anyhow!("Pairing failed: {}", if err == "invalid_code" { "wrong or expired code (run `mewo pair` on that PC again)" } else { err }));
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let peer = Peer {
        pc_id: if s("pc_id").is_empty() { p.id.clone() } else { s("pc_id") },
        name: if s("name").is_empty() { p.name.clone() } else { s("name") },
        hosts: {
            let extra: Vec<String> = p.hosts.iter().filter(|x| **x != host).cloned().collect();
            let mut h = vec![host];
            h.extend(extra);
            h
        },
        port: p.port,
        fp: p.fp.clone(),
        token: s("token"),
        device_id: s("device_id"),
        added: now_ms(),
    };
    state.peers.add(peer.clone())?;
    Ok(peer)
}

/// PCs advertising `_ccnotify._tcp` on the LAN, for a few seconds.
pub async fn scan(secs: u64) -> Vec<Value> {
    let found: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
    let found2 = found.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(daemon) = mdns_sd::ServiceDaemon::new() else { return };
        let Ok(rx) = daemon.browse(crate::mdns::SERVICE_TYPE) else { return };
        let until = Instant::now() + Duration::from_secs(secs.clamp(1, 10));
        while Instant::now() < until {
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                    let id = info.get_property_val_str("id").unwrap_or("").to_string();
                    let fp = info.get_property_val_str("fp").unwrap_or("").to_string();
                    let name = info.get_fullname().split('.').next().unwrap_or("").replace("\\032", " ");
                    let hosts: Vec<String> = info.get_addresses().iter().filter(|a| a.is_ipv4()).map(|a| a.to_string()).collect();
                    let key = if id.is_empty() { name.clone() } else { id.clone() };
                    lock(&found2).insert(key, json!({"id": id, "name": name, "hosts": hosts, "port": info.get_port(), "fp": fp}));
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        let _ = daemon.shutdown();
    })
    .await;
    let mut out: Vec<Value> = lock(&found).values().cloned().collect();
    out.sort_by_key(|v| v.get("name").and_then(Value::as_str).unwrap_or("").to_string());
    out
}

// ---------------------------------------------------------------------------
// staying connected
// ---------------------------------------------------------------------------

/// Keeps a connection to every paired PC for as long as the daemon runs.
pub async fn run(state: Arc<AppState>) {
    let mut running: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    loop {
        let list = state.peers.list();
        for p in &list {
            if !running.get(&p.pc_id).map(|h| !h.is_finished()).unwrap_or(false) {
                let st = state.clone();
                let id = p.pc_id.clone();
                running.insert(p.pc_id.clone(), tokio::spawn(async move { peer_loop(st, id).await }));
            }
        }
        for (id, h) in running.iter() {
            if !list.iter().any(|p| &p.pc_id == id) {
                h.abort();
            }
        }
        running.retain(|id, _| list.iter().any(|p| &p.pc_id == id));
        let _ = tokio::time::timeout(Duration::from_secs(30), state.peers.changed.notified()).await;
    }
}

async fn peer_loop(state: Arc<AppState>, pc_id: String) {
    let mut backoff = Duration::from_secs(2);
    loop {
        let Some(peer) = state.peers.get(&pc_id) else { return };
        let started = Instant::now();
        let result = session(&state, &peer).await;
        state.peers.update(&pc_id, |l| {
            l.connected = false;
            if let Err(e) = &result {
                l.error = format!("{e:#}");
            }
        });
        lock(&state.peers.outbound).remove(&pc_id);
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(2);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn session(state: &Arc<AppState>, peer: &Peer) -> Result<()> {
    let (ws, host) = connect(&peer.hosts, peer.port, &peer.pc_id, &peer.fp).await?;
    let (mut sink, mut stream) = ws.split();
    let since = lock(&state.peers.live).get(&peer.pc_id).map(|l| l.since).unwrap_or(0);
    sink.send(Message::Text(json!({"type": "auth", "token": peer.token, "since": since}).to_string())).await?;
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    lock(&state.peers.outbound).insert(peer.pc_id.clone(), tx);
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut features_tick = tokio::time::interval(FEATURES_EVERY);
    let mut heard = Instant::now();
    let mut pinged_at: Option<Instant> = None;
    let mut hello = false;
    // v4.2: the ids of the pending requests the peer sends again after its
    // `hello`, until its first `sessions` reply, which comes after them.
    let mut resent: Option<Vec<Value>> = None;
    loop {
        tokio::select! {
            msg = stream.next() => {
                let msg = match msg {
                    Some(m) => m.with_context(|| format!("reading from {}", peer.name))?,
                    None => return Err(anyhow!("{} closed the connection", peer.name)),
                };
                heard = Instant::now();
                match msg {
                    Message::Text(t) => {
                        let v: Value = match serde_json::from_str(&t) { Ok(v) => v, Err(_) => continue };
                        let ty = v.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                        match ty.as_str() {
                            "hello" => {
                                hello = true;
                                resent = Some(Vec::new());
                                let account = v.get("account").and_then(Value::as_str).unwrap_or("").to_string();
                                state.peers.update(&peer.pc_id, |l| { l.connected = true; l.error.clear(); l.host = host.clone(); l.last_seen = now_ms(); l.account = account; });
                                eprintln!("mewo: peer {} connected via {host}", peer.name);
                                sink.send(Message::Text(json!({"type": "sessions"}).to_string())).await?;
                                sink.send(Message::Text(json!({"type": "get_features", "client_id": "hub-features"}).to_string())).await?;
                                // v4.3: its messages to send. A peer on an older daemon never answers.
                                sink.send(Message::Text(json!({"type": "get_outbox", "client_id": HUB_OUTBOX}).to_string())).await?;
                            }
                            "error" => {
                                let e = v.get("error").and_then(Value::as_str).unwrap_or("error").to_string();
                                return Err(anyhow!("{} said: {}", peer.name, if e == "unauthorized" { "unauthorized (pair again)".to_string() } else { e }));
                            }
                            "sessions" => {
                                let list: Vec<Session> = v.get("sessions").and_then(|s| serde_json::from_value(s.clone()).ok()).unwrap_or_default();
                                state.peers.update(&peer.pc_id, |l| { l.sessions = list; l.last_seen = now_ms(); });
                                // v4.2: what was resolved while the link was down goes.
                                if let Some(ids) = resent.take() {
                                    state.peers.requests_resent(&peer.pc_id, &ids);
                                }
                            }
                            "session" => {
                                if let Some(s) = v.get("session").and_then(|s| serde_json::from_value::<Session>(s.clone()).ok()) {
                                    state.peers.update(&peer.pc_id, |l| {
                                        l.sessions.retain(|x| x.id != s.id);
                                        l.sessions.push(s);
                                        l.sessions.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
                                        l.last_seen = now_ms();
                                    });
                                }
                            }
                            "event" => {
                                if let Some(ev) = v.get("event").and_then(|e| serde_json::from_value::<Event>(e.clone()).ok()) {
                                    state.peers.update(&peer.pc_id, |l| {
                                        l.since = l.since.max(ev.id);
                                        l.events.push_back(ev);
                                        while l.events.len() > MAX_EVENTS { l.events.pop_front(); }
                                        l.last_seen = now_ms();
                                    });
                                }
                            }
                            "request" => {
                                if let Some(r) = v.get("request").cloned() {
                                    if let (Some(ids), Some(id)) = (resent.as_mut(), r.get("id")) {
                                        ids.push(id.clone());
                                    }
                                    state.peers.update(&peer.pc_id, |l| { l.requests.retain(|x| x.get("id") != r.get("id")); l.requests.push(r); });
                                }
                            }
                            "resolved" => {
                                let id = v.get("request_id").cloned().unwrap_or(Value::Null);
                                state.peers.request_resolved(&peer.pc_id, &id, v.get("by").and_then(Value::as_str).unwrap_or(""));
                            }
                            "features" => {
                                if v.get("client_id").and_then(Value::as_str) == Some("hub-features") || v.get("client_id").is_none() {
                                    state.peers.update(&peer.pc_id, |l| { l.features = v.clone(); });
                                } else if let Some(cid) = v.get("client_id").and_then(Value::as_str) {
                                    state.peers.resolve(cid, v.clone());
                                }
                            }
                            // v4.3: the peer's messages to send, kept here. An
                            // `outbox_result` for anybody else is a forwarded
                            // reply, below.
                            "outbox_result" | "outbox_item" if state.peers.outbox_frame(&peer.pc_id, &ty, &v) => {}
                            _ => {
                                if let Some(cid) = v.get("client_id").and_then(Value::as_str) {
                                    state.peers.resolve(cid, v.clone());
                                }
                            }
                        }
                    }
                    Message::Pong(_) => {
                        if let Some(at) = pinged_at.take() {
                            let ms = at.elapsed().as_millis() as u64;
                            state.peers.update(&peer.pc_id, |l| l.latency_ms = ms);
                        }
                    }
                    Message::Ping(p) => { sink.send(Message::Pong(p)).await?; }
                    Message::Close(_) => return Err(anyhow!("{} closed the connection", peer.name)),
                    _ => {}
                }
            }
            out = rx.recv() => {
                let Some(frame) = out else { return Err(anyhow!("hub channel closed")) };
                sink.send(Message::Text(frame.to_string())).await?;
            }
            _ = ping.tick() => {
                if heard.elapsed() > IDLE_TIMEOUT {
                    return Err(anyhow!("{} went quiet", peer.name));
                }
                pinged_at = Some(Instant::now());
                sink.send(Message::Ping(Vec::new())).await?;
            }
            _ = features_tick.tick() => {
                if hello {
                    sink.send(Message::Text(json!({"type": "get_features", "client_id": "hub-features"}).to_string())).await?;
                    sink.send(Message::Text(json!({"type": "sessions"}).to_string())).await?;
                    sink.send(Message::Text(json!({"type": "get_outbox", "client_id": HUB_OUTBOX}).to_string())).await?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC: &str = "pc-studio";

    /// A hub with one paired PC that waits on a permission request and a
    /// question, and what the hub sends that PC.
    fn hub() -> (Arc<Peers>, mpsc::Receiver<Value>) {
        let peers = Peers::default();
        lock(&peers.list).push(Peer { pc_id: PC.to_string(), name: "Studio".to_string(), ..Peer::default() });
        peers.update(PC, |l| {
            l.connected = true;
            l.requests = vec![
                json!({"id": "aa11bb22", "kind": "permission", "tool": "Bash", "summary": "npm test", "can_allow_always": false, "questions": []}),
                json!({"id": "cc33dd44", "kind": "question", "questions": [{"question": "Which database?", "options": [{"label": "SQLite"}]}]}),
            ];
        });
        let (tx, rx) = mpsc::channel::<Value>(8);
        lock(&peers.outbound).insert(PC.to_string(), tx);
        (Arc::new(peers), rx)
    }

    /// The console's answer on its way, and the frame the peer gets.
    async fn answering(peers: &Arc<Peers>, link: &mut mpsc::Receiver<Value>, id: &str, answer: Value) -> (tokio::task::JoinHandle<Value>, Value) {
        let (hub, id) = (peers.clone(), id.to_string());
        let reply = tokio::spawn(async move { hub.answer(PC, &id, &answer).await });
        let frame = tokio::time::timeout(Duration::from_secs(5), link.recv()).await.expect("no frame for the peer").unwrap();
        (reply, frame)
    }

    fn listed(peers: &Peers) -> Vec<String> {
        lock(&peers.live)[PC].requests.iter().map(|r| r["id"].as_str().unwrap_or("").to_string()).collect()
    }

    #[tokio::test]
    async fn an_answer_for_a_peer_is_checked_before_it_is_sent() {
        let (peers, mut link) = hub();
        assert_eq!(peers.answer(PC, "ffffffff", &json!({"action": "allow"})).await, json!({"ok": false, "error": "gone", "by": "pc"}));
        assert_eq!(
            peers.answer(PC, "aa11bb22", &json!({"action": "allow_always"})).await,
            json!({"ok": false, "error": "bad_answer", "detail": "Always allow is not offered for this request"})
        );
        assert_eq!(peers.answer(PC, "cc33dd44", &json!({"answers": {}})).await["error"], "bad_answer");
        assert!(link.try_recv().is_err());
        assert_eq!(listed(&peers), ["aa11bb22", "cc33dd44"]);

        // The link is down: said at once, the request stays listed.
        lock(&peers.outbound).remove(PC);
        assert_eq!(peers.answer(PC, "aa11bb22", &json!({"action": "allow"})).await, json!({"ok": false, "error": "Studio is not connected"}));
    }

    #[tokio::test]
    async fn a_peer_acknowledges_the_answer_of_the_console() {
        let (peers, mut link) = hub();
        let (reply, frame) = answering(&peers, &mut link, "cc33dd44", json!({"answers": {"Which database?": " SQLite "}, "extra": 1})).await;
        let client_id = frame["client_id"].as_str().unwrap().to_string();
        assert!(client_id.starts_with("hub-"));
        assert_eq!(frame, json!({"type": "answer", "request_id": "cc33dd44", "answer": {"answers": {"Which database?": "SQLite"}}, "from": "console", "client_id": client_id}));
        assert!(peers.resolve(&client_id, json!({"type": "answer_result", "client_id": client_id, "ok": true})));
        assert_eq!(reply.await.unwrap(), json!({"ok": true}));
        assert_eq!(listed(&peers), ["aa11bb22"]);

        // A phone of that PC was first: its ack says so.
        let (reply, frame) = answering(&peers, &mut link, "aa11bb22", json!({"action": "deny"})).await;
        assert_eq!(frame["answer"], json!({"action": "deny", "message": "Denied in the Mewo console"}));
        let client_id = frame["client_id"].as_str().unwrap().to_string();
        peers.request_resolved(PC, &json!("aa11bb22"), "phone");
        peers.resolve(&client_id, json!({"type": "answer_result", "client_id": client_id, "ok": false, "error": "gone", "by": "phone"}));
        assert_eq!(reply.await.unwrap(), json!({"ok": false, "error": "gone", "by": "phone"}));
        // Asked again, the hub knows by itself.
        assert_eq!(peers.answer(PC, "aa11bb22", &json!({"action": "allow"})).await, json!({"ok": false, "error": "gone", "by": "phone"}));
        assert!(lock(&peers.waits).is_empty());
    }

    #[tokio::test]
    async fn a_refusal_of_the_peer_leaves_the_request_listed() {
        let (peers, mut link) = hub();
        let (reply, frame) = answering(&peers, &mut link, "aa11bb22", json!({"action": "allow"})).await;
        let client_id = frame["client_id"].as_str().unwrap().to_string();
        peers.resolve(&client_id, json!({"type": "answer_result", "client_id": client_id, "ok": false, "error": "bad_answer", "detail": "Always allow is not offered for this request"}));
        assert_eq!(reply.await.unwrap(), json!({"ok": false, "error": "bad_answer", "detail": "Always allow is not offered for this request"}));
        assert_eq!(listed(&peers), ["aa11bb22", "cc33dd44"]);
    }

    #[tokio::test]
    async fn an_older_peer_answers_with_its_resolved_alone() {
        let (peers, mut link) = hub();
        let started = Instant::now();
        let (reply, _frame) = answering(&peers, &mut link, "aa11bb22", json!({"action": "allow"})).await;
        // It applies the answer as a phone's and sends no ack.
        peers.request_resolved(PC, &json!("aa11bb22"), "phone");
        assert_eq!(reply.await.unwrap(), json!({"ok": true}));
        assert!(started.elapsed() < ANSWER_TIMEOUT, "it does not wait the whole time");

        // The prompt was answered in the session in the same instant: not this answer.
        let (reply, _frame) = answering(&peers, &mut link, "cc33dd44", json!({"answers": {"Which database?": "SQLite"}})).await;
        peers.request_resolved(PC, &json!("cc33dd44"), "pc");
        assert_eq!(reply.await.unwrap(), json!({"ok": false, "error": "gone", "by": "pc"}));
        assert!(lock(&peers.waits).is_empty());
    }

    #[tokio::test]
    async fn a_peer_that_says_nothing_is_reported() {
        let (peers, mut link) = hub();
        let (reply, _frame) = answering(&peers, &mut link, "aa11bb22", json!({"action": "allow"})).await;
        // Not confirmed in time, and still on the link: it is not refused.
        assert_eq!(reply.await.unwrap(), json!({"ok": false, "error": "Studio has not confirmed the answer yet. It may still apply."}));
        assert_eq!(listed(&peers), ["aa11bb22", "cc33dd44"]);
        assert!(lock(&peers.waits).is_empty());

        // The link drops while the answer waits.
        let (reply, _frame) = answering(&peers, &mut link, "aa11bb22", json!({"action": "allow"})).await;
        drop(link);
        assert_eq!(reply.await.unwrap(), json!({"ok": false, "error": "Studio is not connected"}));
    }

    fn to_send(peers: &Peers) -> Vec<String> {
        lock(&peers.live)[PC].outbox.iter().map(|i| i["id"].as_str().unwrap_or("").to_string()).collect()
    }

    #[test]
    fn a_peers_messages_to_send_follow_its_list_and_its_changes() {
        let (peers, _link) = hub();
        let item = |id: &str, ts: u64| json!({"id": id, "session_id": "s1", "to": "Ahmed Ali", "via": "WhatsApp", "text": "Hi Ahmed.", "ts": ts});
        assert!(to_send(&peers).is_empty());
        assert_eq!(peers.summary()[0]["outbox"], json!([]));

        // The answer to the hub's own question is the list.
        let list = json!({"type": "outbox_result", "client_id": HUB_OUTBOX, "ok": true, "items": [item("b2", 2000), item("a1", 1000), {"to": "no id"}]});
        assert!(peers.outbox_frame(PC, "outbox_result", &list));
        assert_eq!(to_send(&peers), ["b2", "a1"]);

        // A new one joins by its time, a changed one takes its place.
        assert!(peers.outbox_frame(PC, "outbox_item", &json!({"type": "outbox_item", "item": item("c3", 1500)})));
        assert_eq!(to_send(&peers), ["b2", "c3", "a1"]);
        let mut sent = item("c3", 1500);
        sent["sent_at"] = json!(1600);
        assert!(peers.outbox_frame(PC, "outbox_item", &json!({"type": "outbox_item", "item": sent})));
        assert_eq!(to_send(&peers), ["b2", "c3", "a1"]);
        assert_eq!(peers.summary()[0]["outbox"][1]["sent_at"], 1600);

        // A removed one leaves; one that was never listed is not added.
        let mut removed = item("b2", 2000);
        removed["removed"] = json!(true);
        assert!(peers.outbox_frame(PC, "outbox_item", &json!({"type": "outbox_item", "item": removed.clone()})));
        assert_eq!(to_send(&peers), ["c3", "a1"]);
        assert!(peers.outbox_frame(PC, "outbox_item", &json!({"type": "outbox_item", "item": removed})));
        assert!(peers.outbox_frame(PC, "outbox_item", &json!({"type": "outbox_item", "item": {"text": "no id"}})));
        assert!(peers.outbox_frame(PC, "outbox_item", &json!({"type": "outbox_item"})));
        assert_eq!(to_send(&peers), ["c3", "a1"]);

        // A refusal keeps the list; the next answer replaces it.
        assert!(peers.outbox_frame(PC, "outbox_result", &json!({"type": "outbox_result", "client_id": HUB_OUTBOX, "ok": false, "error": "unknown_cmd"})));
        assert_eq!(to_send(&peers), ["c3", "a1"]);
        assert!(peers.outbox_frame(PC, "outbox_result", &json!({"type": "outbox_result", "client_id": HUB_OUTBOX, "ok": true, "items": []})));
        assert!(to_send(&peers).is_empty());
    }

    #[tokio::test]
    async fn a_forwarded_outbox_reply_goes_to_who_asked_not_to_the_hubs_list() {
        let (peers, mut link) = hub();
        let hub = peers.clone();
        let asked = tokio::spawn(async move { hub.forward(PC, json!({"type": "get_outbox", "pc_id": PC})).await });
        let frame = tokio::time::timeout(Duration::from_secs(5), link.recv()).await.expect("no frame for the peer").unwrap();
        let client_id = frame["client_id"].as_str().unwrap().to_string();
        assert_ne!(client_id, HUB_OUTBOX);
        assert_eq!(frame, json!({"type": "get_outbox", "pc_id": PC, "client_id": client_id}));

        let reply = json!({"type": "outbox_result", "client_id": client_id, "ok": true, "items": [{"id": "a1", "to": "Ahmed", "text": "Hi.", "ts": 1}]});
        assert!(!peers.outbox_frame(PC, "outbox_result", &reply));
        assert!(to_send(&peers).is_empty());
        assert!(peers.resolve(&client_id, reply.clone()));
        assert_eq!(asked.await.unwrap(), reply);

        // The acks of the two changes are forwarded replies as well.
        assert!(!peers.outbox_frame(PC, "outbox_set_result", &json!({"type": "outbox_set_result", "client_id": HUB_OUTBOX, "ok": true})));
        assert!(!peers.outbox_frame(PC, "outbox_remove_result", &json!({"type": "outbox_remove_result", "client_id": "hub-3-ab", "ok": true})));
    }

    #[test]
    fn requests_resolved_while_the_link_was_down_leave_when_the_peer_sends_them_again() {
        let (peers, _link) = hub();
        // After its hello the peer named one request it still waits on.
        peers.requests_resent(PC, &[json!("cc33dd44")]);
        assert_eq!(listed(&peers), ["cc33dd44"]);
        peers.requests_resent(PC, &[]);
        assert!(listed(&peers).is_empty());
    }
}
