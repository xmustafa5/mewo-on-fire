//! "Close finished windows": the Terminal window of a build session goes
//! once its own pull request is merged and nothing has happened in the
//! window for a while. macOS only: on Linux the sessions are tabs of one
//! window.
//!
//! What a session is doing comes from Claude Code's own record of the
//! process (`~/.claude/sessions/<pid>.json`), not from the hooks' session
//! list, which loses track in a restart of the daemon. Anything not plainly
//! idle keeps its window, and so does the window the user is in. So does a
//! session that is blocked, merged or not, until it says it is not, one whose
//! last reply asks something, and one whose report still waits for the user
//! (`holds`).
//! The conversation stays on disk; the note says which one it was.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::now_ms;
use crate::flow::{self, FlowState};
use crate::policy::{says_blocked, Feature, PlanSession};
use crate::reports::{Stand, Word};
use crate::runner;

/// Quiet for this long, counted from the merge at the earliest: time to
/// read the last reply, or to answer it.
const QUIET_MS: u64 = 10 * 60 * 1000;

/// The window whose only tab is on this tty, by id; "tabs" when the tty is
/// one of several tabs; "front" when it is the window the user is in (what
/// they type goes there). Windows are named by id, never by position.
const FIND: &str = r#"on run argv
  if application "Terminal" is not running then return "none"
  set found to "none"
  tell application "Terminal"
    repeat with wid in (get id of every window)
      set wid to contents of wid
      try
        repeat with t in (get tty of every tab of window id wid)
          if (contents of t) is (item 1 of argv) then
            if (count of tabs of window id wid) is not 1 then
              set found to "tabs"
            else if frontmost and (id of front window) is wid then
              return "front"
            else
              return wid as text
            end if
          end if
        end repeat
      end try
    end repeat
  end tell
  return found
end run"#;

/// Closes the window once its shell is done. It must still be the same one:
/// one tab, on the session's tty. A window with something running stays.
const CLOSE: &str = r#"on run argv
  tell application "Terminal"
    set wid to (item 1 of argv) as integer
    repeat 20 times
      if not (exists window id wid) then return "closed"
      if (count of tabs of window id wid) is not 1 then return "changed"
      if (tty of tab 1 of window id wid) is not (item 2 of argv) then return "changed"
      if not (busy of tab 1 of window id wid) then
        close window id wid saving no
        return "closed"
      end if
      delay 0.5
    end repeat
  end tell
  return "busy"
end run"#;

pub fn supported() -> bool {
    cfg!(target_os = "macos")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A session that was ended, with its window still to close.
struct Pending {
    feature: String,
    n: u32,
    window: String,
    tty: String,
    since: u64,
}

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
/// `(pid, started)` → when its session was first seen merged.
static SEEN: Mutex<Vec<(u32, u64, u64)>> = Mutex::new(Vec::new());
/// Notes said once, not every half minute.
static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Conversations whose window Mewo closes itself: their SessionEnd hook says
/// only "other", as for a window closed by hand.
static CLOSED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Features with a pass queued or at work.
static RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// One pass at a time on this Mac.
static WORK: Mutex<()> = Mutex::new(());

fn once(what: String) -> bool {
    let mut said = lock(&SAID);
    if said.contains(&what) {
        return false;
    }
    said.push(what);
    true
}

/// v4.17: whether this session ends because Mewo closes its window. Asked
/// once, by its SessionEnd: opened again, it is the user's to close.
pub fn closed_by_mewo(session_id: &str) -> bool {
    let mut closed = lock(&CLOSED);
    let known = closed.len();
    closed.retain(|x| x != session_id);
    closed.len() != known
}

/// Whether Claude Code's record of the process says: this run's session,
/// idle, and quiet long enough. `started` is when Mewo opened it, so a pid
/// that another session got since does not count. `since` is when its merge
/// was first seen: the quiet time does not start before that.
fn quiet(record: &Value, pid: u32, started: u64, since: u64, now: u64) -> bool {
    let n = |k: &str| record.get(k).and_then(Value::as_u64).unwrap_or(0);
    let (began, updated) = (n("startedAt"), n("updatedAt"));
    n("pid") == pid as u64
        && record.get("status").and_then(Value::as_str) == Some("idle")
        && began + 2 * 60_000 >= started
        && began <= started + 2 * 60_000
        && updated != 0
        && now.saturating_sub(updated.max(since)) >= QUIET_MS
}

fn record_file(pid: u32) -> PathBuf {
    let dir = std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".claude"));
    dir.join("sessions").join(format!("{pid}.json"))
}

fn record(pid: u32) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(record_file(pid)).ok()?).ok()
}

/// Whether the run's process is at work: alive, and not known to be idle. A
/// session in a window stays alive after its last turn.
pub fn at_work(pid: u32) -> bool {
    pid != 0 && crate::runner::alive(pid) && !record(pid).is_some_and(|r| r.get("status").and_then(Value::as_str) == Some("idle") && same_process(&r, pid))
}

/// The record is this very process's: it carries the start time `ps` shows
/// (in UTC). A record without one (an older Claude Code) passes.
fn same_process(record: &Value, pid: u32) -> bool {
    let Some(want) = record.get("procStart").and_then(Value::as_str) else { return true };
    let Ok(out) = Command::new("/bin/ps").args(["-o", "lstart=", "-p", &pid.to_string()]).env("TZ", "UTC").env("LC_ALL", "C").output() else { return false };
    String::from_utf8_lossy(&out.stdout).split_whitespace().eq(want.split_whitespace())
}

/// Both at once: idle and quiet since the merge, and the same process.
/// (The terminal's own "last input" time is no help: it moves in windows
/// nobody touches. The window the user is in is left out by `FIND`.)
fn ready(pid: u32, started: u64, since: u64) -> bool {
    record(pid).is_some_and(|rec| quiet(&rec, pid, started, since, now_ms()) && same_process(&rec, pid))
}

/// Whether the pull request's branch is this session's: the feature branch
/// plus "s7", "s07", "-s07-one-save-path".
fn names_session(pr_branch: &str, feature_branch: &str, n: u32) -> bool {
    let Some(rest) = pr_branch.strip_prefix(feature_branch) else { return false };
    let rest = rest.to_ascii_lowercase();
    [format!("s{n}"), format!("s0{n}")].iter().any(|m| {
        rest.match_indices(m.as_str()).any(|(i, _)| {
            let before = rest[..i].chars().last();
            let after = rest[i + m.len()..].chars().next();
            !before.is_some_and(|c| c.is_ascii_alphanumeric()) && !after.is_some_and(|c| c.is_ascii_digit())
        })
    })
}

/// Proof that this run's own work is merged: a merged pull request that the
/// plan names or whose branch is the session's, merged after the run began
/// (a session started again is at work on a new one), and no hook saying
/// the session is working. The plan's Status word alone is not proof.
/// A hook's "waiting" does not count against it: every session gets that a
/// minute after its last turn ("Claude is waiting for your input"). One with
/// a question on its screen is "waiting", not "idle", in Claude Code's own
/// record; for one that asks in its reply see `holds`.
fn merged_for_run(feature_branch: &str, s: &PlanSession, started: u64) -> bool {
    s.pr_state == "merged" && !s.live.iter().any(|x| x.get("state").and_then(Value::as_str) == Some("working")) && (s.pr_in_plan || names_session(&s.pr_branch, feature_branch, s.n)) && crate::transcript::parse_ts(&s.pr_merged_at).is_some_and(|at| at > started)
}

/// `(plan session, pid, started, merge first seen)` of the runs whose
/// window can go.
fn finished(f: &Feature, st: &FlowState) -> Vec<(u32, u32, u64, u64)> {
    let Some(plan) = &f.plan else { return Vec::new() };
    let now = now_ms();
    let mut seen = lock(&SEEN);
    // Runs that are gone need no memory. (Those of another feature do.)
    seen.retain(|(pid, _, _)| runner::alive(*pid));
    let mut out = Vec::new();
    for r in st.runs.iter().filter(|r| r.step == 9 && r.pid != 0) {
        let Ok(n) = r.note.parse::<u32>() else { continue };
        let Some(s) = plan.sessions.iter().find(|s| s.n == n) else { continue };
        if !merged_for_run(&f.branch, s, r.started) {
            continue;
        }
        let since = match seen.iter().find(|(pid, started, _)| *pid == r.pid && *started == r.started) {
            Some((_, _, at)) => *at,
            None => {
                seen.push((r.pid, r.started, now));
                now
            }
        };
        out.push((n, r.pid, r.started, since));
    }
    drop(seen);
    // The record is one small file, and gone once Claude Code has ended.
    out.retain(|(_, pid, started, since)| ready(*pid, *started, *since) && runner::alive(*pid));
    out
}

/// Writes down when the plan's Status of a session turned to Blocked, with
/// its latest run (for `holds`, and for merge on pass).
pub fn see_blocked(ws: &Path, f: &Feature, st: &FlowState) {
    /// (feature, run) → whether it was Blocked at the last look.
    static WAS: Mutex<Vec<(String, u64, bool)>> = Mutex::new(Vec::new());
    let Some(plan) = &f.plan else { return };
    let id = format!("{}|{}", ws.display(), f.key);
    let mut new: Vec<u64> = Vec::new();
    {
        let mut was = lock(&WAS);
        was.retain(|(x, started, _)| *x != id || st.runs.iter().any(|r| r.started == *started));
        for s in &plan.sessions {
            let Some(r) = st.runs.iter().rev().find(|r| r.step == 9 && r.note == s.n.to_string()) else { continue };
            // For want of a pull request is over once there is one.
            let now = says_blocked(&s.status) && !s.status.contains(crate::policy::NO_PULL_REQUEST);
            let turned = match was.iter_mut().find(|x| x.0 == id && x.1 == r.started) {
                Some(x) => !std::mem::replace(&mut x.2, now) && now,
                // The first look since Mewo started: it may be known.
                None => {
                    was.push((id.clone(), r.started, now));
                    now && r.blocked_at == 0
                }
            };
            if turned {
                new.push(r.started);
            }
        }
    }
    if !new.is_empty() {
        flow::update(ws, &f.key, |x| x.runs.iter_mut().filter(|r| r.step == 9 && new.contains(&r.started)).for_each(|r| r.blocked_at = now_ms()));
    }
}

/// Why a merged, quiet session keeps its window, if it does. In doubt it
/// does: a window too many is closed by hand, a lost one is lost.
/// `plan`: the plan says Blocked. `at`: when it last turned to that during
/// this run, or 0; Mewo may have written "Merged" over it since. `settled`:
/// when the user said that what its report left for them is settled, or 0.
fn holds(plan: bool, at: u64, settled: u64, stand: Option<Stand>) -> Option<&'static str> {
    let Some(s) = stand else { return Some("its conversation could not be read") };
    if !s.own {
        return Some("another conversation was opened in it");
    }
    if plan {
        return Some("the plan says it is Blocked");
    }
    if s.word == Word::Blocked || at != 0 && (s.word != Word::Free || s.at < at) {
        return Some("it was blocked. When nothing blocks it any more, tell it to reply UNBLOCKED, or close the window yourself");
    }
    if s.open {
        return Some("its last turn did not finish");
    }
    if s.asks {
        return Some("its last reply asks you something");
    }
    (s.waits > settled).then_some("its report waits for you. Answer in its window, or press Settled at its report in the Reports tab")
}

/// Whether a pass has anything to look at: an ended session whose window is
/// still open, or a build session that is still there.
pub fn wanted(st: &FlowState) -> bool {
    supported() && st.build_close_done && (!lock(&PENDING).is_empty() || st.runs.iter().any(|r| r.step == 9 && r.pid != 0 && record_file(r.pid).exists()))
}

const DENIED: &str = "macOS does not let Mewo control Terminal. Allow it in System Settings > Privacy & Security > Automation > mewo > Terminal, then tick it again (macOS may ask again after an update of Mewo)";

/// The same, for "open its window".
pub(crate) const DENIED_SHOW: &str = "macOS does not let Mewo control Terminal. Allow it in System Settings > Privacy & Security > Automation > mewo > Terminal";

pub(crate) enum Fail {
    /// The user said no to "mewo wants to control Terminal".
    Denied,
    /// No answer yet (the question may still be on the screen), or Terminal is busy: tried again later.
    Later(String),
}

pub(crate) const NO_ANSWER: &str = "Terminal did not answer";

/// Runs an AppleScript. The first time, macOS asks the user whether Mewo may
/// control Terminal; the script waits for the answer, but not forever.
fn script(text: &str, args: &[&str]) -> Result<String, Fail> {
    script_within(text, args, Duration::from_secs(120))
}

pub(crate) fn script_within(text: &str, args: &[&str], wait: Duration) -> Result<String, Fail> {
    let later = |e: std::io::Error| Fail::Later(e.to_string());
    let mut child = Command::new("/usr/bin/osascript").args(["-e", text]).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(later)?;
    let until = Instant::now() + wait;
    while child.try_wait().map_err(later)?.is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Fail::Later(NO_ANSWER.to_string()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output().map_err(later)?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if err.contains("-1743") { Fail::Denied } else { Fail::Later(err) })
}

/// The process's terminal, when it is still Claude Code: `/dev/ttys004`.
fn tty_of(pid: u32) -> Option<String> {
    let out = Command::new("/bin/ps").args(["-o", "tty=,command=", "-p", &pid.to_string()]).output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (tty, command) = line.split_once(char::is_whitespace)?;
    // Its own binary, a path that ends in its version after an update
    // (.../claude/versions/2.1.358), or node running it.
    let program: String = command.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    (tty.starts_with("ttys") && program.contains("claude")).then(|| format!("/dev/{tty}"))
}

enum Outcome {
    /// The session is ended and its window closed.
    Closed,
    /// The session is ended; the window was not free yet.
    Ended { window: String, tty: String },
    /// One of several tabs: not touched.
    Tabs,
    /// The user is in it: not touched.
    Front,
    /// Not touched.
    Kept,
}

/// Ends the session and closes its window, when `still` says so once more
/// right before.
fn close(pid: u32, still: impl Fn() -> bool) -> Result<Outcome, Fail> {
    let Some(tty) = tty_of(pid) else { return Ok(Outcome::Kept) };
    // The window first: without leave to close it, the session is not touched.
    let window = script(FIND, &[&tty])?;
    if window == "tabs" {
        return Ok(Outcome::Tabs);
    }
    if window == "front" {
        return Ok(Outcome::Front);
    }
    if window.parse::<u64>().is_err() {
        return Ok(Outcome::Kept); // another terminal app
    }
    // macOS may have kept us waiting for an answer: look again.
    if tty_of(pid).as_deref() != Some(tty.as_str()) || !still() {
        return Ok(Outcome::Kept);
    }
    let _ = Command::new("/bin/kill").arg(pid.to_string()).status();
    for _ in 0..60 {
        if !runner::alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    match script(CLOSE, &[&window, &tty]) {
        Ok(a) if a == "closed" => Ok(Outcome::Closed),
        Ok(a) if a == "changed" => Ok(Outcome::Kept),
        // Tried again in the next passes.
        _ => Ok(Outcome::Ended { window, tty }),
    }
}

/// One pass for a feature, off the caller's thread. A feature whose earlier
/// pass is still queued or at work is skipped; passes run one after another.
pub fn tick(ws: &Path, f: &Feature, st: &FlowState) {
    if !supported() || !st.build_close_done {
        return;
    }
    let id = format!("{}|{}", ws.display(), f.key);
    {
        let mut running = lock(&RUNNING);
        if running.contains(&id) {
            return;
        }
        running.push(id.clone());
    }
    let (ws, f, st) = (ws.to_path_buf(), f.clone(), st.clone());
    std::thread::spawn(move || {
        struct Free(String);
        impl Drop for Free {
            fn drop(&mut self) {
                lock(&RUNNING).retain(|x| x != &self.0);
            }
        }
        let _free = Free(id.clone());
        let _one = lock(&WORK);
        pass(&ws, &f, &st, &id);
    });
}

fn pass(ws: &Path, f: &Feature, st: &FlowState, id: &str) {
    let mut closed: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut denied = false;
    // Sessions ended earlier whose window was not free yet.
    let waiting: Vec<Pending> = {
        let mut p = lock(&PENDING);
        let (mine, rest): (Vec<Pending>, Vec<Pending>) = p.drain(..).partition(|x| x.feature == id);
        *p = rest;
        mine
    };
    for w in waiting {
        // Not for ever: a window id can come round again.
        if now_ms().saturating_sub(w.since) > QUIET_MS {
            notes.push(format!("Session {} is ended, but its Terminal window did not become free: close it by hand", w.n));
            continue;
        }
        match script(CLOSE, &[&w.window, &w.tty]) {
            Ok(a) if a == "closed" => closed.push(w.n.to_string()),
            Ok(a) if a == "changed" => {}
            _ => lock(&PENDING).push(w),
        }
    }
    for (n, pid, started, since) in finished(f, st) {
        // Turned off meanwhile: stop.
        let st = flow::get(ws, &f.key);
        if !st.build_close_done {
            break;
        }
        let talk = record(pid).and_then(|r| r.get("sessionId").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
        let plan = f.plan.iter().flat_map(|p| &p.sessions).any(|s| s.n == n && says_blocked(&s.status));
        let at = st.runs.iter().find(|r| r.pid == pid && r.started == started).map_or(0, |r| r.blocked_at);
        if let Some(why) = holds(plan, at, crate::reports::settled(ws, &f.key, n, started), crate::reports::stands(&talk, &f.key, n, started)) {
            if once(format!("holds:{pid}:{started}:{why}")) {
                notes.push(format!("Session {n} is merged, but its window stays open: {why}"));
            }
            continue;
        }
        let named = if talk.is_empty() { n.to_string() } else { format!("{n} (conversation {talk})") };
        match close(pid, || {
            let go = ready(pid, started, since);
            if go && !talk.is_empty() {
                lock(&CLOSED).push(talk.clone()); // right before it is ended
            }
            go
        }) {
            Ok(Outcome::Closed) => {
                lock(&SAID).retain(|x| x != &format!("wait:{id}"));
                closed.push(named);
            }
            Ok(Outcome::Ended { window, tty }) => lock(&PENDING).push(Pending { feature: id.to_string(), n, window, tty, since: now_ms() }),
            Ok(Outcome::Tabs) => {
                if once(format!("tabs:{pid}:{started}")) {
                    notes.push(format!("Session {n} is finished, but it is a tab among others in its Terminal window: not closed"));
                }
            }
            // Ten quiet minutes again from here: what is typed and not sent
            // yet shows nowhere else.
            Ok(Outcome::Front) => lock(&SEEN).iter_mut().filter(|x| (x.0, x.1) == (pid, started)).for_each(|x| x.2 = now_ms()),
            Ok(Outcome::Kept) => {}
            Err(Fail::Denied) => {
                denied = true;
                break;
            }
            Err(Fail::Later(e)) => {
                eprintln!("mewo: close finished windows: {e}");
                if e == NO_ANSWER && once(format!("wait:{id}")) {
                    notes.push("Close finished windows is waiting: when macOS asks whether mewo may control Terminal, allow it".to_string());
                }
                break;
            }
        }
    }
    if !closed.is_empty() {
        let s = if closed.len() == 1 { "" } else { "s" };
        notes.push(format!("Closed the window{s} of finished session{s} {}", closed.join(", ")));
    }
    if !notes.is_empty() {
        flow::update(ws, &f.key, |x| {
            for n in notes {
                x.note(n);
            }
        });
    }
    if denied {
        turn_off(ws, &f.key);
    }
}

/// Said once, not every half minute.
fn turn_off(ws: &Path, key: &str) {
    flow::update(ws, key, |x| {
        x.build_close_done = false;
        x.note(format!("Close finished windows turned off: {DENIED}"));
    });
}

/// The option, from the console: `build_set {close_done}`.
pub fn set(ws: &Path, f: &Feature, on: bool) -> Value {
    if on && !supported() {
        return json!({"ok": false, "error": "Closing finished windows works on a Mac only"});
    }
    let st = flow::update(ws, &f.key, |x| {
        x.build_close_done = on;
        x.note(if on { "Close finished windows on: a merged session's window closes after 10 quiet minutes" } else { "Close finished windows off" });
    });
    if on {
        // macOS asks its question now, while the person who ticked it is there.
        let (ws, key) = (ws.to_path_buf(), f.key.clone());
        std::thread::spawn(move || {
            if matches!(script(FIND, &["/dev/null"]), Err(Fail::Denied)) {
                turn_off(&ws, &key);
            }
        });
    }
    json!({"ok": true, "close_done": st.build_close_done})
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 1_800_000_000_000;

    fn rec(status: &str, began: u64, updated: u64) -> Value {
        json!({"pid": 42, "status": status, "startedAt": began, "updatedAt": updated})
    }

    #[test]
    fn only_an_idle_and_quiet_session_of_this_run_goes() {
        let now = T + 3_600_000;
        let old = now - QUIET_MS;
        assert!(quiet(&rec("idle", T, old), 42, T, 0, now));
        assert!(quiet(&rec("idle", T - 5_000, old), 42, T, old, now));
        assert!(quiet(&rec("idle", T + 45_000, old), 42, T, 0, now));
        // At work, asking, or a state this version does not know.
        for s in ["busy", "waiting", "shell", ""] {
            assert!(!quiet(&rec(s, T, old), 42, T, 0, now), "{s}");
        }
        // It just finished.
        assert!(!quiet(&rec("idle", T, old + 1_000), 42, T, 0, now));
        // Idle for an hour, but its pull request was merged a minute ago.
        assert!(!quiet(&rec("idle", T, T + 60_000), 42, T, now - 60_000, now));
        // The pid is someone else's now, or the record says nothing.
        assert!(!quiet(&rec("idle", T + 1_800_000, old), 42, T, 0, now));
        assert!(!quiet(&rec("idle", T - 1_800_000, old), 42, T, 0, now));
        assert!(!quiet(&rec("idle", T, old), 43, T, 0, now));
        assert!(!quiet(&json!({"pid": 42, "status": "idle", "startedAt": T}), 42, T, 0, now));
        assert!(!quiet(&json!({}), 42, T, 0, now));
    }

    #[test]
    fn a_window_goes_only_for_this_runs_own_merged_pull_request() {
        let fb = "feature/contact-center-contacts-and-setup";
        for (branch, n) in [("-s23", 23), ("--s12-contact-type-record", 12), ("--s02-country-pack", 2), ("-s7b", 7), ("-S6", 6)] {
            assert!(names_session(&format!("{fb}{branch}"), fb, n), "{branch}");
        }
        for (branch, n) in [("-s23", 2), ("-s23", 3), ("-setup-languages", 1), ("--s12-contact", 1), ("-s1", 12), ("", 1)] {
            assert!(!names_session(&format!("{fb}{branch}"), fb, n), "{branch} is not session {n}");
        }
        assert!(!names_session("fix/s7", fb, 7));

        let started = crate::transcript::parse_ts("2026-12-29T21:00:00Z").unwrap();
        let s = |state: &str, branch: &str, at: &str, working: bool, in_plan: bool| PlanSession { live: vec![json!({"state": if working { "working" } else { "idle" }})], n: 7, pr_state: state.to_string(), pr_branch: format!("{fb}{branch}"), pr_merged_at: at.to_string(), running: working, pr_in_plan: in_plan, effective: "merged".to_string(), ..Default::default() };
        assert!(merged_for_run(fb, &s("merged", "-s7", "2026-12-29T21:09:34Z", false, false), started));
        assert!(merged_for_run(fb, &s("merged", "-anything", "2026-12-29T21:09:34Z", false, true), started));
        // The plan says Merged, the pull request is still open.
        assert!(!merged_for_run(fb, &s("open", "-s7", "", false, true), started));
        // Merged before this run began: the session was started again.
        assert!(!merged_for_run(fb, &s("merged", "-s7", "2026-12-29T20:35:07Z", false, true), started));
        // Another session's pull request that only mentions this one.
        assert!(!merged_for_run(fb, &s("merged", "-s2", "2026-12-29T21:09:34Z", false, false), started));
        // The hooks say it is working.
        assert!(!merged_for_run(fb, &s("merged", "-s7", "2026-12-29T21:09:34Z", true, true), started));
        // "Claude is waiting for your input", a minute after its last turn.
        let mut waiting = s("merged", "-s7", "2026-12-29T21:09:34Z", false, true);
        waiting.live = vec![json!({"state": "waiting"})];
        waiting.running = true;
        assert!(merged_for_run(fb, &waiting, started));
    }

    #[test]
    fn a_session_that_is_not_done_with_keeps_its_window() {
        let over = Stand { word: Word::Nothing, at: 0, asks: false, waits: 0, open: false, own: true };
        let (free, blocked) = (Stand { word: Word::Free, at: 50, ..over }, Stand { word: Word::Blocked, at: 50, ..over });
        assert_eq!(holds(false, 0, 0, Some(over)), None);
        assert_eq!(holds(false, 0, 0, Some(free)), None);
        // Blocked by its own word, or by the plan's: the one now, and the one
        // Mewo wrote over. Its own later word lifts that.
        assert!(holds(false, 0, 0, Some(blocked)).is_some());
        assert!(holds(true, 40, 0, Some(free)).is_some());
        assert!(holds(false, 40, 0, Some(over)).is_some());
        assert!(holds(false, 60, 0, Some(free)).is_some());
        assert_eq!(holds(false, 40, 0, Some(free)), None);
        assert!(holds(false, 0, 0, Some(Stand { asks: true, ..free })).is_some());
        assert!(holds(false, 0, 0, Some(Stand { open: true, ..free })).is_some());
        assert!(holds(false, 0, 0, Some(Stand { own: false, ..free })).is_some());
        // v4.17: its report left the user something, until that is settled; what a later report leaves waits again.
        let waits = Stand { waits: 50, ..free };
        assert!(holds(false, 0, 0, Some(waits)).is_some());
        assert!(holds(false, 0, 40, Some(waits)).is_some());
        assert_eq!(holds(false, 0, 60, Some(waits)), None);
        assert!(holds(false, 0, 0, None).is_some());
        for (cell, is) in [("Blocked", true), ("Blocked: no key", true), ("**Blocked** (question 4)", true), ("blocked ([#5](https://x))", true), ("Merged: was Blocked", false), ("In review", false), ("Block", false), ("", false), ("\u{645}\u{62d}\u{638}\u{648}\u{631}", false)] {
            assert_eq!(says_blocked(cell), is, "{cell}");
        }
    }

    #[test]
    fn a_window_mewo_closed_is_told_once() {
        assert!(!closed_by_mewo("told-once"));
        lock(&CLOSED).push("told-once".to_string());
        assert!(!closed_by_mewo("another"));
        assert!(closed_by_mewo("told-once"));
        assert!(!closed_by_mewo("told-once"));
    }

    /// Opens a Terminal window of its own with Claude Code in it, as a build
    /// session's is, and closes it. By hand, on a Mac: cargo test live -- --ignored
    #[test]
    #[ignore]
    fn live_a_window_of_its_own_is_closed() {
        let dir = std::env::temp_dir().join(format!("mewo-tidy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (sh, pidf) = (dir.join("s.sh"), dir.join("pid"));
        let claude = runner::claude_bin().expect("claude");
        std::fs::write(&sh, format!("#!/bin/sh\necho $$ > '{}'\ncd '{}'\nexec '{}'\n", pidf.display(), dir.display(), claude.display())).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // In the background: the window the user is in is never closed.
        assert!(Command::new("open").args(["-g", "-a", "Terminal"]).arg(&sh).status().unwrap().success());
        let mut pid = 0u32;
        for _ in 0..80 {
            std::thread::sleep(Duration::from_millis(250));
            if let Some(p) = std::fs::read_to_string(&pidf).ok().and_then(|t| t.trim().parse().ok()) {
                pid = p;
                break;
            }
        }
        assert!(pid != 0, "the window did not open");
        std::thread::sleep(Duration::from_secs(5));
        let tty = tty_of(pid).expect("its terminal");
        let window = script(FIND, &[&tty]).ok().expect("Terminal answers");
        assert!(window.parse::<u64>().is_ok(), "window: {window}");
        // The record, once Claude Code has written one (not while it still asks
        // whether to trust the folder), is this process's.
        if let Some(rec) = record(pid) {
            assert!(same_process(&rec, pid));
        }
        assert!(!ready(pid, now_ms(), 0));
        // Not when the last look says no.
        assert!(matches!(close(pid, || false), Ok(Outcome::Kept)));
        assert!(runner::alive(pid));
        assert!(matches!(close(pid, || true), Ok(Outcome::Closed)));
        assert!(!runner::alive(pid));
        assert!(matches!(script(FIND, &[&tty]), Ok(w) if w == "none"), "the window is still there");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
