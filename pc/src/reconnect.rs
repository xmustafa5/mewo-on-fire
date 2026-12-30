//! v4.6: carrying on after the internet dropped, when the user ticked it
//! (`auto_continue` in config.json, off unless set; PROTOCOL.md v4.6).
//!
//! Claude Code ends the turn with an API error when the connection drops
//! for longer than its own retries last, and then waits for a message.
//! - A session with a window: its StopFailure hook runs `mewo listen`, and
//!   the daemon wakes it through that hook once the internet is back
//!   (sessions.rs keeps the count, `reconnect_loop` in daemon.rs the time).
//! - A headless run (`claude -p`) ends with the error, so nothing is left to
//!   wake: `mewo headless` stands around it, waits for the internet and
//!   resumes the same conversation. Its pid is the run's pid all along, so
//!   the build autopilot sees one run and counts one attempt.

use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::{config, control, history, transcript};

/// Tries in a row that get nowhere, with the internet there, before a
/// person is asked.
pub const MAX_TRIES: u32 = 3;
/// Tries in all since the user wrote: one that got a step further each time
/// and was cut again does not go on for ever.
pub const MAX_TOTAL: u32 = 10;

/// How the message that wakes a session starts: how the hooks tell it from
/// a prompt of the user's.
pub const MARK: &str = "Mewo on Fire: the connection to Claude dropped";

/// What wakes a session. Not the user's words, and it says so.
pub fn message() -> String {
    format!("{MARK} in the middle of your last turn, and the internet is back. Carry on where you left off. The last step may be half done: look before you do it again. A question or a permission that was open is still open: this message is automatic, the user did not write it and it answers nothing.")
}

/// How long after the drop (or after a try that failed) the next try waits.
pub fn wait_before(tries: u32) -> Duration {
    Duration::from_secs(match tries {
        0 => 10,
        1 => 60,
        _ => 180,
    })
}

/// Is this API error the connection, so that trying again can help? Not a
/// limit, the sign-in or a refused request; and not a certificate or a
/// network that wants a sign-in, which waiting does not mend. `api_error` is
/// Claude Code's own word for it in the transcript, when it gives one.
pub fn is_connection_error(api_error: &str, text: &str) -> bool {
    let t = text.to_lowercase();
    if ["certificate", "ssl", "sign in to", "redirected"].iter().any(|s| t.contains(s)) {
        return false;
    }
    api_error == "connection_failed"
        || [
            "connection lost",
            "connection refused",
            "connection dropped",
            "connection closed",
            "connection reset",
            "connection error",
            "connection timed out",
            "can't reach the api server",
            "no internet",
            "unable to connect to api",
            "request timed out",
            "econnrefused",
            "econnreset",
            "enotfound",
            "eai_again",
            "etimedout",
            "enetunreach",
            "enetdown",
            "ehostunreach",
        ]
        .iter()
        .any(|s| t.contains(s))
}

/// Host and port of the server Claude Code talks to.
fn server(base_url: &str) -> (String, u16) {
    let default = ("api.anthropic.com".to_string(), 443);
    let (rest, port) = match base_url.trim() {
        u if u.starts_with("https://") => (&u[8..], 443),
        u if u.starts_with("http://") => (&u[7..], 80),
        _ => return default,
    };
    let host = rest.split(['/', '?']).next().unwrap_or("");
    match host.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap_or(port)),
        _ if host.is_empty() => default,
        _ => (host.to_string(), port),
    }
}

/// Can that server be reached now? Opens a connection and sends nothing.
/// Blocking, a few seconds at most once the name is found.
pub fn online() -> bool {
    let (host, port) = server(&std::env::var("ANTHROPIC_BASE_URL").unwrap_or_default());
    let Ok(addrs) = (host.as_str(), port).to_socket_addrs() else { return false };
    addrs.take(4).any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok())
}

// ---------- `mewo headless`: around a `claude -p` ----------

/// How often a run that waits says so: the daemon takes one that is silent
/// for longer as killed (sessions.rs), and may have been started meanwhile.
const REPORT_EVERY: Duration = Duration::from_secs(30);

/// The process that runs now, and the signal that asked for the end.
static CHILD: AtomicI32 = AtomicI32::new(0);
static STOPPED: AtomicI32 = AtomicI32::new(0);

/// Stopping the run (its pid is this process) stops Claude Code.
extern "C" fn pass_on(signal: libc::c_int) {
    STOPPED.store(signal, Ordering::SeqCst);
    let child = CHILD.load(Ordering::SeqCst);
    if child > 0 {
        // SAFETY: kill(2) may be called from a signal handler.
        unsafe { libc::kill(child, signal) };
    }
}

fn stopped() -> bool {
    STOPPED.load(Ordering::SeqCst) != 0
}

/// Waits, in short steps so a stop is heard. False when stopped.
fn pause(d: Duration) -> bool {
    let until = Instant::now() + d;
    while !stopped() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(250).min(d));
    }
    !stopped()
}

/// Told to the daemon, for the console and the phones. It may be away.
fn report(session: &str, phase: &str) {
    let _ = control::request(&json!({"cmd": "reconnect", "session_id": session, "phase": phase}), Duration::from_secs(2));
}

/// The arguments of the first run, or of one that goes on with it.
fn arguments(session: &str, prompt: &str, common: &[String], resume: bool) -> Vec<String> {
    let mut out = vec!["-p".to_string(), prompt.to_string()];
    out.extend_from_slice(common);
    out.push(if resume { "--resume" } else { "--session-id" }.to_string());
    out.push(session.to_string());
    out
}

/// A new session id (a version 4 UUID).
pub fn new_session_id() -> String {
    let mut h = config::random_hex(16);
    h.replace_range(12..13, "4");
    h.replace_range(16..17, "a");
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// `mewo headless <session id> <claude> <prompt> [arguments…]`. Ends with
/// the last run's exit code.
pub fn headless(args: &[String]) -> ! {
    let [session, bin, prompt, common @ ..] = args else {
        eprintln!("usage: mewo headless <session-id> <claude> <prompt> [arguments]");
        std::process::exit(2);
    };
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only touches atomics and calls kill(2).
        unsafe { libc::signal(signal, pass_on as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    // `resume`: it was cut, and the daemon was told that this run waits.
    let (mut tries, mut total, mut resume, mut last_cut) = (0u32, 0u32, false, 0u64);
    let text = message();
    loop {
        let words = if resume { &text } else { prompt };
        let mut child = match Command::new(bin).args(arguments(session, words, common, resume)).env("MEWO_HEADLESS", "1").spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("could not start claude: {e}");
                if resume {
                    report(session, "failed");
                }
                std::process::exit(1);
            }
        };
        CHILD.store(child.id() as i32, Ordering::SeqCst);
        if stopped() {
            // Asked for between the check and the start.
            let _ = child.kill();
        }
        let status = child.wait();
        CHILD.store(0, Ordering::SeqCst);
        let code = status.ok().and_then(|s| s.code()).unwrap_or(1);
        if stopped() {
            if resume {
                report(session, "stopped");
            }
            std::process::exit(128 + STOPPED.load(Ordering::SeqCst));
        }
        let read = history::find(session).map(|p| transcript::read(&p.path.to_string_lossy(), 0));
        let cut = read.and_then(|t| t.cut).filter(|c| c.offline);
        let Some(cut) = cut else { std::process::exit(code) };
        if cut.ts == last_cut {
            // It ended before it said a word: no hook tells the daemon.
            report(session, "failed");
            std::process::exit(code);
        }
        if !config::auto_continue() {
            if resume {
                report(session, "off");
            }
            std::process::exit(code);
        }
        last_cut = cut.ts;
        if cut.progressed {
            tries = 0;
        }
        if tries >= MAX_TRIES || total >= MAX_TOTAL {
            eprintln!("mewo: the connection keeps failing, giving up");
            report(session, "gave_up");
            std::process::exit(code);
        }
        report(session, "waiting");
        eprintln!("mewo: the connection dropped; waiting for the internet");
        // Reached twice, a moment apart: a network that comes and goes is not back.
        let (from, mut told) = (Instant::now(), Instant::now());
        let (mut go, mut reached) = (pause(Duration::from_secs(5)), 0);
        while go && reached < 2 {
            if told.elapsed() >= REPORT_EVERY {
                report(session, "waiting");
                told = Instant::now();
            }
            reached = if from.elapsed() >= wait_before(tries) && online() { reached + 1 } else { 0 };
            go = pause(Duration::from_secs(5));
            if !config::auto_continue() {
                report(session, "off");
                std::process::exit(code);
            }
        }
        if !go {
            report(session, "stopped");
            std::process::exit(128 + STOPPED.load(Ordering::SeqCst));
        }
        tries += 1;
        total += 1;
        resume = true;
        eprintln!("mewo: carrying on (try {tries} of {MAX_TRIES})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_lost_connection_is_tried_again() {
        for text in [
            "API Error: Connection lost mid-response. The response above may be incomplete.",
            "API Error: Connection refused — a firewall or proxy may be blocking it (ECONNREFUSED)",
            "API Error: Can't reach the API server",
            "API Error: Unable to connect to API. Check your internet connection",
            "API Error: Request timed out. Check your internet connection and proxy settings",
        ] {
            assert!(is_connection_error("", text), "{text}");
        }
        assert!(is_connection_error("connection_failed", "API Error: something new"));
        for text in [
            "API Error: Rate limit reached",
            "You've hit your session limit · resets 3pm",
            "Please run /login · API Error: 401 authentication_error",
            "API Error: 529 overloaded_error",
            "API Error: 400 prompt is too long",
            "Unable to connect to API: SSL certificate verification failed",
            "Unable to connect to API: sign in to network or proxy.",
        ] {
            assert!(!is_connection_error("", text), "{text}");
        }
        assert!(!is_connection_error("connection_failed", "Unable to connect to API: Self-signed certificate detected"));
    }

    #[test]
    fn the_server_is_claude_codes_own() {
        let at = |u: &str| server(u);
        assert_eq!(at(""), ("api.anthropic.com".to_string(), 443));
        assert_eq!(at("nonsense"), ("api.anthropic.com".to_string(), 443));
        assert_eq!(at("https://gateway.example.com/v1"), ("gateway.example.com".to_string(), 443));
        assert_eq!(at("http://127.0.0.1:18917"), ("127.0.0.1".to_string(), 18917));
    }

    #[test]
    fn a_run_goes_on_in_the_same_conversation() {
        let common = ["--model".to_string(), "opus".to_string()];
        assert_eq!(arguments("id", "build it", &common, false), ["-p", "build it", "--model", "opus", "--session-id", "id"]);
        assert_eq!(arguments("id", "go on", &common, true), ["-p", "go on", "--model", "opus", "--resume", "id"]);
        let id = new_session_id();
        assert_eq!((id.len(), id.split('-').map(str::len).collect::<Vec<_>>()), (36, vec![8, 4, 4, 4, 12]));
        assert_ne!(id, new_session_id());
    }

    #[test]
    fn the_message_does_not_pass_for_the_users() {
        let m = message();
        assert!(m.starts_with(MARK) && m.contains("the user did not write it"));
        assert!(!m.contains(transcript::PHONE_MARK.trim()));
    }
}
