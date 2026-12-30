//! v4.4: which sessions still have a Claude Code behind them. Claude Code
//! keeps `~/.claude/sessions/<pid>.json` while it runs and removes it when
//! it ends in order. One that crashed or was killed runs no SessionEnd hook
//! and leaves its file behind, so a session whose process is gone is told
//! from here, and so is one Mewo holds as closed that is still running.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::Value;

/// A session as the process that holds it tells it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Held {
    /// `idle`, `busy` or `waiting`; empty from an older Claude Code.
    pub status: String,
    /// Since when, unix ms; 0 when it does not say.
    pub since: u64,
}

/// What Claude Code says of its running processes.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Presence {
    /// By session id.
    pub sessions: HashMap<String, Held>,
    /// A running process whose file could not be read just now: which
    /// session it holds is unknown, so no session is called gone.
    pub unsure: bool,
}

/// v4.11: a running Claude Code that holds a session.
#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub pid: u32,
    /// `cli`, `claude-vscode`, `claude-desktop`, `sdk-cli`…
    pub entrypoint: String,
    /// Unix ms; 0 when it does not say.
    pub started: u64,
}

fn records_dir() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".claude")).join("sessions")
}

/// Blocking (spawn_blocking). None when it cannot tell: no such folder (an
/// older Claude Code), or `ps` did not answer.
pub fn read() -> Option<Presence> {
    Some(presence(&records()?, &running()?))
}

/// v4.11: the processes by the session they hold, the newest last. Blocking.
/// None as for `read`.
pub fn processes() -> Option<HashMap<String, Vec<Process>>> {
    Some(by_session(&records()?, &running()?))
}

fn by_session(records: &[(u32, Option<Value>)], running: &HashMap<u32, String>) -> HashMap<String, Vec<Process>> {
    let mut out: HashMap<String, Vec<Process>> = HashMap::new();
    for (pid, record) in records {
        let (Some(began), Some(record)) = (running.get(pid), record) else { continue };
        let s = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("");
        if s("sessionId").is_empty() || !same_start(s("procStart"), began) {
            continue;
        }
        let started = record.get("startedAt").and_then(Value::as_u64).unwrap_or(0);
        out.entry(s("sessionId").to_string()).or_default().push(Process { pid: *pid, entrypoint: s("entrypoint").to_string(), started });
    }
    for list in out.values_mut() {
        list.sort_by_key(|p| p.started);
    }
    out
}

/// Another program got the pid of one that was killed: the start times
/// differ. (Linux writes the start time another way: there the pid alone
/// counts.)
fn same_start(recorded: &str, began: &str) -> bool {
    !cfg!(target_os = "macos") || recorded.is_empty() || recorded.split_whitespace().eq(began.split_whitespace())
}

fn records() -> Option<Vec<(u32, Option<Value>)>> {
    let mut records: Vec<(u32, Option<Value>)> = Vec::new();
    for entry in std::fs::read_dir(records_dir()).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_suffix(".json").and_then(|n| n.parse::<u32>().ok()) else { continue };
        records.push((pid, std::fs::read(entry.path()).ok().and_then(|b| serde_json::from_slice(&b).ok())));
    }
    Some(records)
}

/// Every process that runs, with its start time as `ps` shows it (UTC).
/// All of them, not only the ones asked for: `ps` answers nothing when one
/// pid of a list is out of its range. One that ended and that its parent
/// has not taken note of yet (a zombie) does not run. Without this process in the answer,
/// `ps` failed and nothing is known.
fn running() -> Option<HashMap<u32, String>> {
    let me = std::process::id();
    let out = Command::new("/bin/ps").args(["-A", "-o", "pid=,stat=,lstart="]).env("TZ", "UTC").env("LC_ALL", "C").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let found: HashMap<u32, String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            if words.next()?.starts_with('Z') {
                return None;
            }
            Some((pid, words.collect::<Vec<_>>().join(" ")))
        })
        .collect();
    found.contains_key(&me).then_some(found)
}

fn presence(records: &[(u32, Option<Value>)], running: &HashMap<u32, String>) -> Presence {
    let mut out = Presence::default();
    let mut seen: HashSet<u32> = HashSet::new();
    for (pid, record) in records {
        let Some(began) = running.get(pid) else { continue };
        if !seen.insert(*pid) {
            continue;
        }
        let Some(record) = record else {
            out.unsure = true;
            continue;
        };
        let s = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("");
        if !same_start(s("procStart"), began) {
            continue;
        }
        if !s("sessionId").is_empty() {
            let since = record.get("statusUpdatedAt").and_then(Value::as_u64).unwrap_or(0);
            out.sessions.insert(s("sessionId").to_string(), Held { status: s("status").to_string(), since });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(id: &str, start: &str) -> Option<Value> {
        Some(json!({"sessionId": id, "status": "idle", "procStart": start}))
    }

    #[test]
    fn only_running_processes_hold_their_session() {
        let began = "Tue Dec 29 22:18:31 2026";
        let running: HashMap<u32, String> = [(10, began.to_string()), (30, began.to_string())].into();
        let p = presence(&[(10, record("open", began)), (20, record("killed", began))], &running);
        assert_eq!(p.sessions.keys().collect::<Vec<_>>(), ["open"]);
        assert!(!p.unsure);
        // A file being written: nothing is called gone this time.
        assert!(presence(&[(10, None)], &running).unsure);
        // The same, of a process that is gone, says nothing.
        assert!(!presence(&[(20, None)], &running).unsure);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_pid_used_again_is_not_the_session() {
        let running: HashMap<u32, String> = [(10, "Wed Dec 30 08:00:00 2026".to_string())].into();
        assert!(presence(&[(10, record("killed", "Tue Dec 29 22:18:31 2026"))], &running).sessions.is_empty());
        // Padding of the day does not matter, and an older record has no time.
        let running: HashMap<u32, String> = [(10, "Fri Jan 1 08:00:00 2027".to_string())].into();
        assert_eq!(presence(&[(10, record("open", "Fri Jan  1 08:00:00 2027"))], &running).sessions.len(), 1);
        assert_eq!(presence(&[(10, Some(json!({"sessionId": "old"})))], &running).sessions.len(), 1);
    }

    #[test]
    fn the_processes_of_a_session_the_newest_last() {
        let began = "Tue Dec 29 22:18:31 2026";
        let running: HashMap<u32, String> = [(10, began.to_string()), (30, began.to_string())].into();
        let rec = |id: &str, entry: &str, at: u64| Some(json!({"sessionId": id, "entrypoint": entry, "startedAt": at, "procStart": began}));
        let found = by_session(&[(30, rec("a", "cli", 9)), (10, rec("a", "claude-vscode", 5)), (20, rec("gone", "cli", 1)), (10, None)], &running);
        assert_eq!(found.len(), 1);
        assert_eq!(found["a"].iter().map(|p| (p.pid, p.entrypoint.as_str())).collect::<Vec<_>>(), [(10, "claude-vscode"), (30, "cli")]);
    }

    #[test]
    fn ps_knows_this_process_and_not_a_missing_one() {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let ended = |found: &HashMap<u32, String>| !found.contains_key(&child.id());
        // It has ended, and nobody has waited for it: a zombie.
        let gone = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            ended(&running().expect("ps answers"))
        });
        assert!(gone);
        let _ = child.wait();
        let found = running().expect("ps answers");
        assert!(found.contains_key(&std::process::id()) && !found.contains_key(&4_000_000));
        // As the record has it: "Tue Dec 29 22:18:31 2026".
        assert_eq!(found[&std::process::id()].split(' ').count(), 5);
    }
}
