//! `mewo dashboard`: an operations console in the browser. This process
//! serves one page on localhost and feeds it from the daemon over the
//! control socket (a legacy `ccnotify` daemon works too, with a thinner
//! feed). Nothing listens beyond 127.0.0.1.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::config::now_ms;
use crate::{artifacts, control, desktop, paths, windows};

const HTML: &str = include_str!("../dashboard/index.html");
pub const DEFAULT_PORT: u16 = 47824;
const CACHE: Duration = Duration::from_millis(1000);
const TIMEOUT: Duration = Duration::from_secs(3);

type Cache = Mutex<Option<(Instant, String)>>;

pub fn run(port: u16, open: bool) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("binding 127.0.0.1:{port} (another dashboard running? `mewo dashboard <port>`)"))?;
    let url = format!("http://127.0.0.1:{port}");
    println!("Mewo on Fire operations console: {url}");
    match sockets().into_iter().find(|(p, _)| p.exists()) {
        Some((p, legacy)) => println!(
            "Reading the daemon at {}{}",
            p.display(),
            if legacy { " (legacy ccnotify daemon: no event feed until `mewo install`)" } else { "" }
        ),
        None => println!("No daemon found yet; the page keeps trying."),
    }
    println!("Press Ctrl+C to stop.");
    if open {
        open_browser(&url);
    }
    let cache: Arc<Cache> = Arc::new(Mutex::new(None));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let cache = cache.clone();
        std::thread::spawn(move || {
            let _ = handle(stream, &cache);
        });
    }
    Ok(())
}

fn open_browser(url: &str) {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = crate::runner::with_desktop(&mut Command::new(program))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// A page that is shown apart has no localStorage: asking for it throws,
/// and the rest of its script would not run. It gets one that lasts as long
/// as it is shown.
const STORAGE: &str = "<script>for(const k of ['localStorage','sessionStorage'])try{window[k]}catch(e){const m=new Map();Object.defineProperty(window,k,{value:{getItem:n=>m.has(''+n)?m.get(''+n):null,setItem:(n,v)=>{m.set(''+n,''+v)},removeItem:n=>{m.delete(''+n)},clear:()=>m.clear(),key:i=>[...m.keys()][i]??null,get length(){return m.size}}})}</script>";

/// `STORAGE` before the page's first script: after its doctype, or in front.
fn with_storage(page: Vec<u8>) -> Vec<u8> {
    let start = page.iter().position(|b| !b.is_ascii_whitespace() && !matches!(b, 0xEF | 0xBB | 0xBF)).unwrap_or(0);
    let has_doctype = page[start..].get(..9).is_some_and(|d| d.eq_ignore_ascii_case(b"<!doctype"));
    let at = if has_doctype { page[start..].iter().position(|b| *b == b'>').map_or(start, |i| start + i + 1) } else { start };
    [&page[..at], STORAGE.as_bytes(), &page[at..]].concat()
}

/// v4.11: what a session published is shown apart from the console: its
/// scripts run, but not as this page, so they cannot send it commands
/// (own_page). Its own files still load, as they may be read from anywhere.
const APART: &str = "Content-Security-Policy: sandbox allow-scripts allow-forms allow-popups allow-popups-to-escape-sandbox allow-modals allow-downloads\r\nAccess-Control-Allow-Origin: *\r\n";

fn handle(mut stream: TcpStream, cache: &Cache) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut content_length = 0usize;
    // v4.2: what tells this page's own fetch from another site's (own_page).
    let (mut host, mut origin, mut fetch_site) = (None, None, None);
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        let h = h.to_ascii_lowercase();
        if let Some(v) = h.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0).min(1 << 20);
        } else if let Some(v) = h.strip_prefix("host:") {
            host = Some(v.trim().to_string());
        } else if let Some(v) = h.strip_prefix("origin:") {
            origin = Some(v.trim().to_string());
        } else if let Some(v) = h.strip_prefix("sec-fetch-site:") {
            fetch_site = Some(v.trim().to_string());
        }
    }
    let own = own_page(host.as_deref(), origin.as_deref(), fetch_site.as_deref());
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (status, ctype, body): (&str, &str, Vec<u8>) = match (method, path) {
        // v4.11: what changes something is only for this page: another site's
        // page can send a POST here too, and it would reach the sessions.
        ("POST", _) if !own => {
            // Read all the same: closing with something unread resets the
            // connection before the answer arrives.
            let _ = std::io::copy(&mut std::io::Read::take(&mut reader, content_length as u64), &mut std::io::sink());
            ("403 Forbidden", "text/plain; charset=utf-8", b"only for the console's own page".to_vec())
        }
        ("GET", "/") | ("GET", "/index.html") => ("200 OK", "text/html; charset=utf-8", HTML.as_bytes().to_vec()),
        ("GET", "/api/state") => ("200 OK", "application/json; charset=utf-8", state_json(cache, page_seen(query) && own).into_bytes()),
        // A copy the daemon kept of what a session published (v1.6).
        ("GET", p) if p.starts_with("/artifact/") => {
            let rest = &p["/artifact/".len()..];
            let (id, rel) = rest.split_once('/').unwrap_or((rest, "index.html"));
            match artifacts::file(id, &unpercent(rel)) {
                Some((mime, bytes)) if mime.starts_with("text/html") => ("200 OK", mime, with_storage(bytes)),
                Some((mime, bytes)) => ("200 OK", mime, bytes),
                None => ("404 Not Found", "text/plain; charset=utf-8", b"not found".to_vec()),
            }
        }
        // v1.7: the policy commands, forwarded to the daemon.
        ("POST", "/api/daemon") => {
            let mut raw = vec![0u8; content_length];
            std::io::Read::read_exact(&mut reader, &mut raw)?;
            let req: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            let reply = forward(&req);
            ("200 OK", "application/json; charset=utf-8", reply.to_string().into_bytes())
        }
        // v3.2: a session's Mewo Session window comes forward.
        ("POST", "/api/show_session") => {
            let mut raw = vec![0u8; content_length];
            std::io::Read::read_exact(&mut reader, &mut raw)?;
            let req: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            let reply = match windows::show(req.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e}),
            };
            ("200 OK", "application/json; charset=utf-8", reply.to_string().into_bytes())
        }
        ("POST", "/api/new_session") => {
            let mut raw = vec![0u8; content_length];
            std::io::Read::read_exact(&mut reader, &mut raw)?;
            let req: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
            let prompt = req.get("prompt").and_then(Value::as_str).unwrap_or("");
            let reply = new_session(cwd, prompt);
            ("200 OK", "application/json; charset=utf-8", reply.to_string().into_bytes())
        }
        _ => ("404 Not Found", "text/plain; charset=utf-8", b"not found".to_vec()),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{}Connection: close\r\n\r\n",
        body.len(),
        if path.starts_with("/artifact/") { APART } else { "" }
    )?;
    stream.write_all(&body)?;
    stream.flush()
}

/// `%20` and friends in a path.
pub fn unpercent(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// v4.2: `seen=1` in the query of `/api/state`. The page adds it only while
/// it is on screen (`document.visibilityState` is `visible`), and the daemon
/// then keeps a prompt for it to answer.
fn page_seen(query: &str) -> bool {
    query.split('&').any(|pair| pair == "seen=1")
}

/// v4.2: true when a request looks like this dashboard's own page asking,
/// by its `Host`, `Origin` and `Sec-Fetch-Site` headers (None when absent).
/// Anyone who reaches the port can add `seen=1`, also another site's page
/// with a `no-cors` fetch, and the daemon would keep prompts for a console
/// that is not there. So the Host is this machine by a local name (not a
/// foreign name pointed at it), the browser does not say the fetch came
/// from another site, and an Origin is this page's own. curl and an older
/// WebKitGTK send the Host alone.
fn own_page(host: Option<&str>, origin: Option<&str>, fetch_site: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    // The name without its port; an IPv6 one keeps its brackets.
    let name = match host.find(']') {
        Some(end) if host.starts_with('[') => &host[..=end],
        _ => host.split(':').next().unwrap_or(host),
    };
    let port = &host[name.len()..];
    let local = ["127.0.0.1", "localhost", "[::1]"].iter().any(|own| name.eq_ignore_ascii_case(own))
        && (port.is_empty() || (port.starts_with(':') && port[1..].bytes().all(|b| b.is_ascii_digit())));
    let same_site = fetch_site.map_or(true, |site| site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none"));
    let same_origin = origin.map_or(true, |origin| origin.eq_ignore_ascii_case(&format!("http://{host}")));
    local && same_site && same_origin
}

/// `seen` (v4.2): the page is on screen, which the daemon is told with the
/// `requests` call, or by itself when the answer comes from the cache.
fn state_json(cache: &Cache, seen: bool) -> String {
    let cached = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .filter(|(at, _)| at.elapsed() < CACHE)
        .map(|(_, s)| s.clone());
    if let Some(s) = cached {
        if seen {
            console_here();
        }
        return s;
    }
    let s = collect(seen).to_string();
    *cache.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), s.clone()));
    s
}

/// v4.2: tells this daemon that the page is on screen.
fn console_here() {
    if let Some((path, _)) = sockets().into_iter().find(|(path, legacy)| !legacy && path.exists()) {
        let _ = control::request_at(&path, &json!({"cmd": "requests", "console": true}), TIMEOUT);
    }
}

/// The commands the page is meant to send (v4.3: with the messages to send).
fn allowed(cmd: &str) -> bool {
    matches!(cmd, "features" | "reports" | "report_settled" | "session_send" | "sign" | "plan_status" | "scan" | "set_check" | "start_session" | "request_sign" | "flow_next" | "flow_set" | "estimate" | "estimates_done" | "export_handoff" | "uat_user" | "release" | "close_branches" | "new_feature" | "set_role" | "rollback" | "unsign" | "prds" | "set_prd" | "set_design" | "flow_redo" | "build_set" | "session_detail" | "session_stop" | "session_merge" | "work_hours" | "notes" | "note_add" | "note_set" | "note_remove" | "notes_send" | "peers" | "peer_scan" | "peer_pair" | "peer_remove" | "new_session" | "plane_config" | "plane_test" | "plane_status" | "plane_members" | "plane_projects" | "plane_signin" | "plane_mine" | "plane_tasks" | "plane_task_add" | "plane_task_done" | "plane_sync" | "plane_disconnect" | "console_get" | "console_set" | "answer" | "outbox" | "outbox_set" | "outbox_remove" | "auto_continue" | "session_retry" | "vscode_open" | "relay_set" | "chat" | "session_live" | "session_open" | "session_cancel" | "session_resume" | "session_explain" | "session_commands" | "session_aside" | "session_asides" | "session_aside_stop")
}

/// A control request of the page, to this daemon only, commands the page
/// is meant to send.
fn forward(req: &Value) -> Value {
    let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("");
    if !allowed(cmd) {
        return json!({"ok": false, "error": "not a console command"});
    }
    for (path, legacy) in sockets() {
        if !path.exists() || legacy {
            continue;
        }
        match control::request_at(&path, req, Duration::from_secs(20)) {
            Ok(v) => return v,
            Err(e) => return json!({"ok": false, "error": e.to_string()}),
        }
    }
    json!({"ok": false, "error": "The daemon is not running"})
}

/// The console's "New session": through the daemon when it is this one
/// (so its log sees it), else straight from here (a legacy daemon has no
/// such command).
fn new_session(cwd: &str, prompt: &str) -> Value {
    for (path, legacy) in sockets() {
        if !path.exists() || legacy {
            continue;
        }
        if let Ok(v) = control::request_at(&path, &json!({"cmd": "new_session", "cwd": cwd, "prompt": prompt}), TIMEOUT) {
            return v;
        }
    }
    match crate::runner::open_window(cwd, prompt, "New session") {
        Ok(_) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "error": e}),
    }
}

/// Control sockets to try: this daemon's, then a legacy `ccnotify` one.
fn sockets() -> Vec<(PathBuf, bool)> {
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let mut out = vec![
        (paths::socket_path(), false),
        (paths::legacy_state_dir().join("ccnotify.sock"), true),
        (PathBuf::from(format!("/tmp/ccnotify-{user}.sock")), true),
    ];
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            out.push((PathBuf::from(dir).join("ccnotify.sock"), true));
        }
    }
    out
}

fn field(path: &std::path::Path, cmd: Value, key: &str) -> Value {
    control::request_at(path, &cmd, TIMEOUT)
        .ok()
        .and_then(|v| v.get(key).cloned())
        .unwrap_or(Value::Array(Vec::new()))
}

/// Everything the page shows, from the first daemon that answers. `seen`
/// (v4.2): the page is on screen, said with the `requests` call.
fn collect(seen: bool) -> Value {
    let mut err = String::new();
    for (path, legacy) in sockets() {
        if !path.exists() {
            continue;
        }
        match control::request_at(&path, &json!({"cmd": "status"}), TIMEOUT) {
            Ok(status) => {
                let mut sessions = field(&path, json!({"cmd": "sessions"}), "sessions");
                desktop::tag(&mut sessions);
                windows::tag(&mut sessions);
                let events = field(&path, json!({"cmd": "events", "limit": 120}), "events");
                let requests_cmd = if seen && !legacy { json!({"cmd": "requests", "console": true}) } else { json!({"cmd": "requests"}) };
                let requests = field(&path, requests_cmd, "requests");
                let features_all = if legacy { Value::Null } else { control::request_at(&path, &json!({"cmd": "features"}), Duration::from_secs(20)).unwrap_or(Value::Null) };
                let features = features_all.get("features").cloned().unwrap_or(Value::Array(Vec::new()));
                let features_meta = json!({"roles": features_all.get("roles").cloned().unwrap_or(json!({})), "apps": features_all.get("apps").cloned().unwrap_or(json!({})), "role_names": features_all.get("role_names").cloned().unwrap_or(json!([])), "workspaces": features_all.get("workspaces").cloned().unwrap_or(json!([]))});
                return json!({
                    "ok": true,
                    "daemon": status,
                    "sessions": sessions,
                    "events": events,
                    "requests": requests,
                    "features": features,
                    "features_meta": features_meta,
                    "peers": if legacy { Value::Array(Vec::new()) } else { field(&path, json!({"cmd": "peers"}), "peers") },
                    // v4.3: the messages to send; none from a legacy daemon,
                    // or from one that does not know the command yet.
                    "outbox": if legacy { Value::Array(Vec::new()) } else { field(&path, json!({"cmd": "outbox"}), "items") },
                    "legacy": legacy,
                    "socket": path,
                    "now": now_ms(),
                    "version": env!("CARGO_PKG_VERSION"),
                });
            }
            Err(e) => err = format!("{e:#}"),
        }
    }
    json!({
        "ok": false,
        "error": if err.is_empty() {
            "No daemon found. Is Mewo on Fire installed and running? (`mewo status`)".to_string()
        } else {
            err
        },
        "now": now_ms(),
        "version": env!("CARGO_PKG_VERSION"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_fetch_that_says_seen_counts_as_a_page_on_screen() {
        assert!(page_seen("seen=1"));
        assert!(page_seen("t=1790000000000&seen=1"));
        assert!(page_seen("seen=1&t=1790000000000"));
        assert!(!page_seen(""));
        assert!(!page_seen("seen=0"));
        assert!(!page_seen("seen"));
        assert!(!page_seen("seen=10"));
        assert!(!page_seen("unseen=1"));
    }

    #[test]
    fn only_the_dashboards_own_page_says_that_it_is_on_screen() {
        // The page's own fetch, as a browser sends it.
        assert!(own_page(Some("127.0.0.1:47824"), None, Some("same-origin")));
        assert!(own_page(Some("localhost:47824"), Some("http://localhost:47824"), Some("same-origin")));
        assert!(own_page(Some("[::1]:47824"), Some("http://[::1]:47824"), Some("same-origin")));
        // A Host without a port, and a load the user started.
        assert!(own_page(Some("localhost"), None, Some("none")));
        // curl and an older WebKitGTK say nothing but the Host.
        assert!(own_page(Some("127.0.0.1:47824"), None, None));
        assert!(own_page(Some("LocalHost:47824"), None, None));

        // Another site's page, with or without `no-cors`.
        assert!(!own_page(Some("127.0.0.1:47824"), None, Some("cross-site")));
        assert!(!own_page(Some("127.0.0.1:47824"), Some("https://example.com"), Some("cross-site")));
        assert!(!own_page(Some("127.0.0.1:47824"), Some("https://example.com"), None));
        assert!(!own_page(Some("localhost:47824"), None, Some("same-site")));
        // Another page of this machine, a sandboxed frame, a file.
        assert!(!own_page(Some("127.0.0.1:47824"), Some("http://127.0.0.1:3000"), None));
        assert!(!own_page(Some("127.0.0.1:47824"), Some("http://localhost:47824"), None));
        assert!(!own_page(Some("127.0.0.1:47824"), Some("null"), None));
        assert!(!own_page(Some("127.0.0.1:47824"), Some(""), None));
        // A foreign name that points here, whatever else it says.
        assert!(!own_page(Some("example.com:47824"), None, None));
        assert!(!own_page(Some("example.com:47824"), Some("http://example.com:47824"), Some("same-origin")));
        assert!(!own_page(Some("127.0.0.1.example.com:47824"), None, None));
        assert!(!own_page(Some("localhost.example.com"), None, None));
        assert!(!own_page(Some("[::1].example.com:47824"), None, None));
        assert!(!own_page(Some("127.0.0.1:47824@example.com"), None, None));
        // No Host at all (HTTP/1.0): not a page.
        assert!(!own_page(None, None, None));
        assert!(!own_page(Some(""), None, None));
    }

    #[test]
    fn a_command_the_page_is_not_meant_to_send_is_refused() {
        // Refused before any daemon is asked. Only the daemon's own calls
        // say that a console is on screen, never the page.
        assert_eq!(forward(&json!({"cmd": "ask"})), json!({"ok": false, "error": "not a console command"}));
        assert_eq!(forward(&json!({"cmd": "requests", "console": true})), json!({"ok": false, "error": "not a console command"}));
        assert_eq!(forward(&json!({"cmd": "revoke"})), json!({"ok": false, "error": "not a console command"}));
    }

    #[test]
    fn the_page_may_list_mark_and_remove_the_messages_to_send() {
        for cmd in ["outbox", "outbox_set", "outbox_remove", "chat", "session_live", "session_open", "session_cancel", "session_resume"] {
            assert!(allowed(cmd), "{cmd}");
        }
        // v4.9: a person's answer goes to the session, opened again if need be.
        assert!(allowed("session_send") && allowed("vscode_open"));
        assert!(allowed("relay_set") && allowed("report_settled"));
        let page = |s: &str| String::from_utf8(with_storage(s.as_bytes().to_vec())).unwrap();
        assert_eq!(page("\n<!DOCTYPE html>\n<p>a"), format!("\n<!DOCTYPE html>{STORAGE}\n<p>a"));
        assert_eq!(page("<p>a"), format!("{STORAGE}<p>a"));
        assert_eq!(page(""), STORAGE);
        // The Mac app has a list of its own: whatever works here works there.
        let source = include_str!("dashboard.rs").split_once("matches!(cmd, ").unwrap().1.split_once(')').unwrap().0;
        let mac = include_str!("../console/Sources/DaemonClient.swift").split_once("let allowed = [").unwrap().1.split_once(']').unwrap().0;
        let names = |s: &str| s.split('"').skip(1).step_by(2).map(str::to_string).collect::<Vec<_>>();
        let mac = names(mac);
        assert!(mac.len() > 20);
        for cmd in names(source) {
            assert!(allowed(&cmd) && mac.contains(&cmd), "{cmd} is missing in DaemonClient.swift");
        }
        // What it could before, and what it never could.
        assert!(allowed("features") && allowed("answer") && allowed("console_set") && allowed("session_merge"));
        assert!(!allowed("get_outbox") && !allowed("emit") && !allowed("") && !allowed("pair"));
    }
}
