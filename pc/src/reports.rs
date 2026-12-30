//! The Reports tab of the console: how each build session ended, in its own
//! words. The report is the last reply of the turn that merged the session's
//! pull request (or said it could not); what was said after it is listed
//! below it, and so is the report of the session's review.
//!
//! Read from Claude Code's transcripts and the review logs, and kept in
//! `reports.json`: a report outlives its Terminal window, the process and
//! the transcript. Works without the daemon (`mewo reports`), so the console
//! can show it whichever daemon runs.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{flow, paths, runner, transcript};

/// The store keeps at most this many sessions, the newest.
const MAX_ENTRIES: usize = 1000;
/// Replies kept after (and before) a report, the newest.
const MAX_MORE: usize = 20;
const MAX_TEXT_CHARS: usize = 40_000;
/// Clocks and start-up: how far a session may begin before the time of its
/// run, which is written down once the process is there.
const NEAR_MS: u64 = 2 * 60_000;

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Reply {
    pub ts: u64,
    pub text: String,
}

/// What a transcript says about how its session ended.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Ending {
    pub report: Option<Reply>,
    /// Earlier reports of the same session, oldest first.
    pub before: Vec<Reply>,
    /// What it said after the report, oldest first.
    pub after: Vec<Reply>,
    /// The last turn broke off on an API error: its text.
    pub error: String,
    pub last_ts: u64,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Entry {
    /// `session`, or `review` for the check of its pull request.
    pub kind: String,
    pub workspace: String,
    pub feature: String,
    pub n: u32,
    pub started: u64,
    pub path: String,
    /// The file as it was when it was read last.
    pub size: u64,
    pub modified: u64,
    /// Which reading it was: a newer Mewo reads it again.
    pub reader: u32,
    pub ending: Ending,
    /// When the user said that what its report left for them is settled
    /// (v4.17), or 0. A later report that leaves something waits again.
    pub settled: u64,
}

/// Raised when `ending` changes its mind about what a report is.
const READER: u32 = 2;

type Store = BTreeMap<String, Entry>;

fn file() -> PathBuf {
    paths::state_dir().join("reports.json")
}

/// None when the file is there and cannot be read now: nothing is saved over
/// it then. One that is no longer JSON is put aside.
fn load() -> Option<Store> {
    match std::fs::read_to_string(file()) {
        Ok(s) => Some(serde_json::from_str(&s).unwrap_or_else(|_| {
            let _ = std::fs::rename(file(), paths::state_dir().join("reports.json.bad"));
            Store::new()
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Store::new()),
        Err(_) => None,
    }
}

/// Beside the file, then moved over it: a reader never sees half of it.
fn save(store: &Store) {
    let Ok(text) = serde_json::to_string(store) else { return };
    let tmp = paths::state_dir().join(format!("reports.json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, file()).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------------------
// reading a transcript
// ---------------------------------------------------------------------------

/// A reply as shown: without the phone's echo and the hidden lines.
fn clean(text: &str) -> String {
    let (text, _) = crate::suggest::split(&transcript::strip_echo(text));
    let text: String = text.lines().filter(|l| !l.trim_start().starts_with("[send]: #")).collect::<Vec<_>>().join("\n");
    text.trim().chars().take(MAX_TEXT_CHARS).collect()
}

/// The first line is a report's: "Session 7 merged: …", "Session 7 is done
/// and merged …", "Session 13, Contact Fields, is merged …".
fn opens_as_report(text: &str, n: u32) -> bool {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").trim_start_matches(['#', '*', ' ']);
    let Some(rest) = first.get(..8).filter(|s| s.eq_ignore_ascii_case("session ")).map(|_| &first[8..]) else { return false };
    rest.strip_prefix(&n.to_string()).is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric()))
}

/// The closing report build sessions are asked for (`daemon::build_report`).
fn is_closing_report(text: &str, n: u32) -> bool {
    opens_as_report(text, n) && text.contains("**Waiting for you") && text.contains("**Recap")
}

/// Whether a reply leaves the user something to decide or do: its part
/// "Waiting for you" (`daemon::build_report`) says anything but "Nothing".
/// None without such a part. In doubt it does: a window too many is closed
/// by hand.
fn waits_in(text: &str) -> Option<bool> {
    const LABEL: &str = "waiting for you";
    let mark = |c: char| matches!(c, '#' | '*' | '_' | ' ');
    let lines = prose(text);
    let (at, rest) = lines.iter().enumerate().find_map(|(i, l)| {
        let l = l.trim_start_matches(mark);
        let rest = l.get(..LABEL.len()).filter(|s| s.eq_ignore_ascii_case(LABEL)).map(|_| &l[LABEL.len()..])?;
        // The label, not a sentence that begins with these words.
        (rest.is_empty() || rest.starts_with(['*', '_', ':'])).then(|| (i, rest.trim_matches(|c| mark(c) || c == ':')))
    })?;
    let said: Vec<&str> = Some(rest).filter(|r| !r.is_empty()).into_iter().chain(lines[at + 1..].iter().copied().take_while(|l| !l.starts_with("**") && !l.starts_with('#'))).collect();
    let nothing = |l: &str| {
        let l = l.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        matches!(l.as_str(), "nothing" | "none" | "n/a" | "\u{644}\u{627} \u{634}\u{64a}\u{621}")
    };
    Some(!matches!(said[..], [one] if nothing(one)))
}

/// When the session left the user something that it has not taken back: the
/// time of its last reply with a part "Waiting for you", or 0 when that says
/// "Nothing". An answer to a question in between settles nothing.
fn waits_since<'a>(newest_first: impl Iterator<Item = &'a Reply>) -> u64 {
    newest_first.filter_map(|r| Some((waits_in(&r.text)?, r.ts))).next().map_or(0, |(waits, ts)| if waits { ts } else { 0 })
}

/// A finished turn: its last text, and whether the pull request had been
/// merged by a command of the session when it was said.
struct Turn {
    reply: Reply,
    merged: bool,
}

/// Which of the turns is the report, and what lies around it.
fn pick(turns: Vec<Turn>, n: u32) -> (Vec<Reply>, Option<Reply>, Vec<Reply>) {
    let opens = |t: &Turn| opens_as_report(&t.reply.text, n);
    let at = turns
        .iter()
        .rposition(|t| is_closing_report(&t.reply.text, n))
        // It could not, and later it could: what it said then.
        .map(|i| if is_blocked(&turns[i]) { turns.iter().skip(i + 1).position(|t| t.merged && opens(t)).map_or(i, |k| i + 1 + k) } else { i })
        // A refused merge can end a turn with a question first.
        .or_else(|| turns.iter().position(|t| t.merged && opens(t)))
        .or_else(|| turns.iter().position(|t| t.merged))
        .or_else(|| turns.iter().rposition(opens));
    let Some(at) = at else { return (Vec::new(), None, Vec::new()) };
    let first = turns.iter().position(|t| t.merged || opens(t)).unwrap_or(at);
    let last = |v: Vec<Reply>| v.into_iter().rev().take(MAX_MORE).rev().collect::<Vec<_>>();
    let (mut before, mut report, mut after) = (Vec::new(), None, Vec::new());
    for (i, t) in turns.into_iter().enumerate() {
        match i.cmp(&at) {
            // What it said while it was still building stays in the transcript.
            std::cmp::Ordering::Less if i >= first => before.push(t.reply),
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Equal => report = Some(t.reply),
            std::cmp::Ordering::Greater => after.push(t.reply),
        }
    }
    (last(before), report, last(after))
}

/// A closing report that says BLOCKED, from a session that had not merged.
fn is_blocked(t: &Turn) -> bool {
    !t.merged && t.reply.text.lines().find(|l| !l.trim().is_empty()).is_some_and(|l| l.contains("BLOCKED"))
}

fn ending(lines: impl Iterator<Item = std::io::Result<Vec<u8>>>, n: u32) -> std::io::Result<Ending> {
    let (turns, out, _) = turns(lines)?;
    let (before, report, after) = pick(turns, n);
    Ok(Ending { before, report, after, ..out })
}

/// Reads a whole transcript, line by line. Tool results, most of its size,
/// are not parsed. Also whether its last turn did not end by itself.
fn turns(lines: impl Iterator<Item = std::io::Result<Vec<u8>>>) -> std::io::Result<(Vec<Turn>, Ending, bool)> {
    let has = |l: &[u8], w: &str| l.windows(w.len()).any(|x| x == w.as_bytes());
    let mut out = Ending::default();
    let mut turns: Vec<Turn> = Vec::new();
    let mut merged = false;
    let mut open = false;
    // The line the last turn was taken from.
    let mut ended_by = String::new();
    for line in lines {
        let line = line?;
        // The type of a line stands outside its message; these words can also
        // stand inside one, so a match is only a reason to parse.
        if !has(&line, "\"type\":\"assistant\"") {
            // Someone wrote: an error before it is over.
            if !out.error.is_empty() && has(&line, "\"type\":\"user\"") && !has(&line, "\"isMeta\":true") {
                out.error.clear();
            }
            open |= is_prompt(&line);
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
        if v["type"] != "assistant" || v["isSidechain"] == true {
            continue;
        }
        let ts = v["timestamp"].as_str().and_then(transcript::parse_ts).unwrap_or(0);
        out.last_ts = out.last_ts.max(ts);
        let blocks = v["message"]["content"].as_array().cloned().unwrap_or_default();
        let text = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
        if v["isApiErrorMessage"] == true {
            // The connection dropped inside that very reply: Claude Code wrote
            // the half it had as a finished one, and the error under it.
            if !ended_by.is_empty() && v["parentUuid"] == ended_by.as_str() {
                turns.pop();
                ended_by.clear();
            }
            out.error = text.trim().chars().take(300).collect();
            open = true;
            continue;
        }
        out.error.clear();
        merged |= blocks.iter().any(|b| b["type"] == "tool_use" && b["input"]["command"].as_str().is_some_and(|c| c.contains("gh pr merge ")));
        // Only a turn that ended by itself says something final.
        if v["message"]["stop_reason"] == "end_turn" {
            open = false;
            let text = clean(&text);
            if !text.is_empty() {
                turns.push(Turn { reply: Reply { ts, text }, merged });
                ended_by = v["uuid"].as_str().unwrap_or("").to_string();
            }
        }
    }
    Ok((turns, out, open))
}

/// None when it could not be read to its end.
fn read(path: &Path, n: u32) -> Option<Ending> {
    let f = std::fs::File::open(path).ok()?;
    ending(BufReader::with_capacity(1 << 20, f).split(b'\n'), n).ok()
}

// ---------------------------------------------------------------------------
// where a session stands (for "Close finished windows", tidy.rs)
// ---------------------------------------------------------------------------

/// What a session said about being blocked, last.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Word {
    Nothing,
    Blocked,
    Free,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Stand {
    pub word: Word,
    /// When it said so.
    pub at: u64,
    /// Its last reply asks something.
    pub asks: bool,
    /// Since when its report waits for the user (`waits_since`), or 0.
    pub waits: u64,
    /// Its last turn did not end by itself: an error, or stopped by hand.
    pub open: bool,
    /// The conversation is the one Mewo started the session with, not
    /// another one opened in its window since.
    pub own: bool,
}

/// The lines of a reply outside its code blocks, without the empty ones.
fn prose(text: &str) -> Vec<&str> {
    let mut code = false;
    text.lines()
        .map(str::trim)
        .filter(|l| {
            let fence = l.starts_with("```");
            code ^= fence;
            !fence && !code && !l.is_empty()
        })
        .collect()
}

/// What one reply of session `n` says about being blocked. Ordinary words
/// do not free a session ("not blocked, just waiting for you"): only a reply
/// that starts with UNBLOCKED, which its brief asks for (`daemon::own_merge`),
/// or a whole closing report that says merged. That the pull request is
/// merged proves nothing: that can happen while the session waits for
/// something else.
fn word_of(text: &str, n: u32) -> Word {
    let lines = prose(text);
    let words = |l: &str| l.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '_').filter(|w| !w.is_empty()).map(str::to_string).collect::<Vec<_>>();
    let first = lines.first().map(|l| words(l)).unwrap_or_default();
    let number = n.to_string();
    let about_it = first.first().is_some_and(|w| w.eq_ignore_ascii_case("session")) && first.get(1) == Some(&number);
    if first.get(if about_it { 2 } else { 0 }).is_some_and(|w| w == "UNBLOCKED") {
        return Word::Free;
    }
    let blocked = lines.iter().any(|l| {
        let line = words(&l.replace('\u{2019}', "'"));
        let low: Vec<String> = line.iter().map(|w| w.to_ascii_lowercase()).collect();
        let low: Vec<&str> = low.iter().map(String::as_str).collect();
        let who: [&[&str]; 8] = [&["session", &number], &["this", "session"], &["the", "session"], &["i'm"], &["i", "am"], &["we're"], &["we", "are"], &["yes"]];
        line.iter().any(|w| w == "BLOCKED")
            || (0..low.len()).any(|i| who.iter().filter_map(|w| low[i..].strip_prefix(*w)).any(|rest| rest.iter().find(|w| !matches!(**w, "is" | "still" | "now" | "again" | "remains")) == Some(&"blocked")))
    });
    if blocked {
        return Word::Blocked;
    }
    let merged = about_it && first.get(2).is_some_and(|w| w.eq_ignore_ascii_case("merged"));
    if merged && is_closing_report(text, n) {
        Word::Free
    } else {
        Word::Nothing
    }
}

/// The reply asks something: a question in its last lines, where advice or
/// a reason can follow it. Not a closing report, which has its own place for
/// that (`waits_in`), nor a message quoted for someone else.
fn asks(text: &str, n: u32) -> bool {
    let ends = |l: &str| {
        let c: Vec<char> = l.chars().collect();
        c.iter().enumerate().any(|(i, x)| matches!(x, '?' | '\u{61f}') && c.get(i + 1).is_none_or(|y| y.is_whitespace() || "*_`)\"'\u{201d}\u{2019}".contains(*y)))
    };
    !is_closing_report(text, n) && prose(text).iter().rev().take(3).any(|l| !l.starts_with('>') && ends(l))
}

fn stand(turns: &[Turn], open: bool, n: u32, own: bool) -> Stand {
    let (word, at) = turns.iter().rev().map(|t| (word_of(&t.reply.text, n), t.reply.ts)).find(|(w, _)| *w != Word::Nothing).unwrap_or((Word::Nothing, 0));
    Stand { word, at, asks: turns.last().is_some_and(|t| asks(&t.reply.text, n)), waits: waits_since(turns.iter().rev().map(|t| &t.reply)), open, own }
}

/// A line of the transcript in which someone asked the session for a turn.
/// Not the result of a tool, a command of Claude Code itself ("/model",
/// "!ls"), or the summary it writes when it compacts.
fn is_prompt(line: &[u8]) -> bool {
    let has = |w: &str| line.windows(w.len()).any(|x| x == w.as_bytes());
    if !has("\"type\":\"user\"") || has("\"tool_use_id\"") {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return false };
    if v["type"] != "user" || v["isSidechain"] == true || v["isMeta"] == true || v["isCompactSummary"] == true {
        return false;
    }
    let c = &v["message"]["content"];
    let text = c.as_str().or_else(|| c.as_array()?.iter().find_map(|b| b["text"].as_str())).unwrap_or("").trim_start();
    !["<command-", "<local-command", "<bash-"].iter().any(|w| text.starts_with(w))
}

/// Where plan session `n`, started by Mewo at `started`, stands in the
/// conversation its window holds now. None when that cannot be read.
pub fn stands(session_id: &str, feature: &str, n: u32, started: u64) -> Option<Stand> {
    stands_in(by_session_id(session_id)?, feature, n, started)
}

/// What the session of this run said about being blocked, last, and when.
/// None when neither its conversation nor its log can be read.
pub fn word_of_run(feature: &str, r: &flow::Run) -> Option<(Word, u64)> {
    let n = r.note.parse::<u32>().ok()?;
    let slug = feature.rsplit('/').next().unwrap_or(feature);
    if let Some(s) = by_folder(&r.folder, slug, n, r.started).and_then(|p| stands_in(p, feature, n, r.started)) {
        return Some((s.word, s.at));
    }
    // Without a window: its log is its last reply.
    let (head, dir) = (format!("{slug}-S{n}-"), paths::state_dir().join("runs"));
    let at = |name: &str| name.strip_prefix(&head)?.strip_suffix(".log")?.parse::<u64>().ok();
    let (_, path) = std::fs::read_dir(dir).ok()?.flatten().filter_map(|e| Some((at(&e.file_name().to_string_lossy())?, e.path()))).filter(|(t, _)| t.abs_diff(r.started) <= NEAR_MS).min_by_key(|(t, _)| t.abs_diff(r.started))?;
    let text = std::fs::read_to_string(&path).ok().filter(|t| !t.trim().is_empty())?;
    Some((word_of(&clean(&text), n), stamp(&path)?.1))
}

/// Whether the review of session `n` lets its pull request be merged: its
/// last line is PASS, and its report does not say that the merge waits for
/// something (`daemon::review_report`). A review without that report does
/// not: PASS alone only means that the code holds.
pub fn review_lets_merge(log: &str, n: u32) -> bool {
    let text = clean(log);
    let lines: Vec<&str> = prose(&text).into_iter().filter(|l| !l.starts_with("[next]:")).collect();
    let head = format!("session {n} review ");
    let plain = |l: &str| l.trim_start_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase();
    let Some(first) = lines.iter().rev().map(|l| plain(l)).find(|l| l.starts_with(&head)) else { return false };
    let said = &first[head.len()..];
    lines.last().is_some_and(|l| *l == "PASS") && (said.starts_with("pass:") || said.starts_with("pass, ready to merge:")) && !["not merged", "wait", "blocked"].iter().any(|w| said.contains(w))
}

fn stands_in(path: PathBuf, feature: &str, n: u32, started: u64) -> Option<Stand> {
    /// Conversation and run → its size and time when it was read, and the
    /// answer: it is tens of megabytes, and asked for every half minute.
    type Known = BTreeMap<(PathBuf, u64), (u64, u64, Stand)>;
    static KNOWN: Mutex<Known> = Mutex::new(BTreeMap::new());
    let (size, modified) = stamp(&path)?;
    let key = (path, started);
    if let Some((s, m, stand)) = KNOWN.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        if (*s, *m) == (size, modified) {
            return Some(*stand);
        }
    }
    let own = opening(&key.0)?.1 == prompt_of(feature.rsplit('/').next().unwrap_or(feature), n, started)?;
    let f = std::fs::File::open(&key.0).ok()?;
    let (turns, _, open) = turns(BufReader::with_capacity(1 << 20, f).split(b'\n')).ok()?;
    let answer = stand(&turns, open, n, own);
    KNOWN.lock().unwrap_or_else(|p| p.into_inner()).insert(key, (size, modified, answer));
    Some(answer)
}

// ---------------------------------------------------------------------------
// finding the transcript of a run
// ---------------------------------------------------------------------------

fn claude_dir() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| paths::home().join(".claude"))
}

/// "Tue Dec 29 18:01:23 2026" (UTC, as `ps -o lstart=` writes it) → unix ms.
fn parse_start(s: &str) -> Option<u64> {
    let p: Vec<&str> = s.split_whitespace().collect();
    let [_, month, day, time, year] = p[..] else { return None };
    let m = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|x| *x == month)? + 1;
    transcript::parse_ts(&format!("{year}-{m:02}-{:02}T{time}Z", day.parse::<u8>().ok()?))
}

/// Claude Code's record of a process that is still there, when it is this
/// run's: by when the process began. (`startedAt` is when Claude Code was
/// ready, which a question at start-up can hold up.)
fn record(pid: u32, started: u64) -> Option<Value> {
    if pid == 0 {
        return None;
    }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(claude_dir().join("sessions").join(format!("{pid}.json"))).ok()?).ok()?;
    let began = v["procStart"].as_str().and_then(parse_start).or_else(|| v["startedAt"].as_u64())?;
    (v["pid"].as_u64() == Some(pid as u64) && began.abs_diff(started) <= NEAR_MS).then_some(v)
}

fn by_session_id(id: &str) -> Option<PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    std::fs::read_dir(claude_dir().join("projects")).ok()?.flatten().map(|d| d.path().join(format!("{id}.jsonl"))).find(|p| p.is_file())
}

/// When a transcript begins, and the first thing it was told.
fn opening(path: &Path) -> Option<(u64, String)> {
    let f = std::fs::File::open(path).ok()?;
    let mut began = None;
    for line in BufReader::new(f).split(b'\n').map_while(Result::ok).take(60) {
        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
        began = began.or_else(|| v["timestamp"].as_str().and_then(transcript::parse_ts));
        if v["type"] != "user" || v["isMeta"] == true {
            continue;
        }
        let c = &v["message"]["content"];
        let text = c.as_str().map(str::to_string).or_else(|| Some(c.as_array()?.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"))).unwrap_or_default();
        if !text.trim().is_empty() {
            return Some((began?, text.trim().to_string()));
        }
    }
    None
}

/// What Mewo told the session of this run: the last prompt it wrote for the
/// plan session before the run was on record.
fn prompt_of(slug: &str, n: u32, started: u64) -> Option<String> {
    let head = format!("{slug}-S{n}-");
    let at = |name: &str| name.strip_prefix(&head)?.strip_suffix(".prompt")?.parse::<u64>().ok();
    let (_, path) = std::fs::read_dir(paths::state_dir().join("runs")).ok()?.flatten().filter_map(|e| Some((at(&e.file_name().to_string_lossy())?, e.path()))).filter(|(t, _)| *t <= started).max()?;
    Some(std::fs::read_to_string(path).ok()?.trim().to_string()).filter(|p| !p.is_empty())
}

/// The process is gone: the transcript of the run's folder that was told
/// what this run was told, the one that began nearest to it. Another chat in
/// that folder never is.
fn by_folder(folder: &str, slug: &str, n: u32, started: u64) -> Option<PathBuf> {
    if folder.is_empty() {
        return None;
    }
    let prompt = prompt_of(slug, n, started)?;
    let name: String = folder.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    std::fs::read_dir(claude_dir().join("projects").join(name))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl") && stamp(p).is_some_and(|(_, at)| at + NEAR_MS >= started))
        .filter_map(|p| {
            let (began, told) = opening(&p)?;
            (began + NEAR_MS >= started && told == prompt).then_some((began.abs_diff(started), p))
        })
        .min()
        .map(|(_, p)| p)
}

// ---------------------------------------------------------------------------
// the list
// ---------------------------------------------------------------------------

/// (size, modified ms)
fn stamp(path: &Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64))
}

/// `contacts-and-setup-S12-review-1798583504243.log` → (slug, 12, time).
fn review_name(name: &str) -> Option<(&str, u32, u64)> {
    let (head, at) = name.strip_suffix(".log")?.rsplit_once("-review-")?;
    let (slug, n) = head.rsplit_once("-S")?;
    Some((slug, n.parse().ok()?, at.parse().ok()?))
}

/// The console and a browser can ask at once.
static LISTING: Mutex<()> = Mutex::new(());

/// `report_settled`: the user has dealt with what the report left for them,
/// or, with `on` false, has not after all. `id`: as `list` gives it.
pub fn settle(id: &str, on: bool) -> Value {
    let _one = LISTING.lock().unwrap_or_else(|p| p.into_inner());
    let Some(mut store) = load() else { return json!({"ok": false, "error": "The reports cannot be read just now. Try again"}) };
    let Some(e) = store.get_mut(id) else { return json!({"ok": false, "error": "Mewo does not know this report"}) };
    e.settled = if on { crate::config::now_ms() } else { 0 };
    save(&store);
    json!({"ok": true})
}

/// When the user settled what the report of this run left, or 0.
pub fn settled(ws: &Path, feature: &str, n: u32, started: u64) -> u64 {
    load().and_then(|s| s.get(&format!("{}|{feature}|{n}|{started}", ws.display())).map(|e| e.settled)).unwrap_or(0)
}

/// Brings the store up to date and hands out what the console shows, the
/// newest first.
pub fn list() -> Value {
    let _one = LISTING.lock().unwrap_or_else(|p| p.into_inner());
    let states = flow::all();
    let loaded = load();
    let readable = loaded.is_some();
    let mut store = loaded.unwrap_or_default();
    let old = store.clone();
    let mut live: BTreeMap<String, String> = BTreeMap::new();
    for (ws, feature, st) in &states {
        for r in st.runs.iter().filter(|r| r.step == 9) {
            let Ok(n) = r.note.parse::<u32>() else { continue };
            let key = format!("{ws}|{feature}|{n}|{}", r.started);
            let rec = record(r.pid, r.started).filter(|_| runner::alive(r.pid));
            let known = store.get(&key).map(|e| PathBuf::from(&e.path)).filter(|p| p.is_file());
            // The one it has: its window may hold another conversation by now.
            let slug = feature.rsplit('/').next().unwrap_or(feature);
            let path = known.or_else(|| by_session_id(rec.as_ref()?["sessionId"].as_str()?)).or_else(|| by_folder(&r.folder, slug, n, r.started));
            let status = rec.as_ref().map(|v| v["status"].as_str().unwrap_or("").to_string()).unwrap_or_else(|| "ended".to_string());
            live.insert(key.clone(), status);
            let e = store.entry(key).or_insert_with(|| Entry { kind: "session".to_string(), workspace: ws.clone(), feature: feature.clone(), n, started: r.started, ..Default::default() });
            let Some(path) = path else { continue };
            let Some((size, modified)) = stamp(&path) else { continue };
            if (e.size, e.modified, e.reader) != (size, modified, READER) || Path::new(&e.path) != path {
                let Some(mut new) = read(&path, n) else { continue };
                // A report that was there is not lost to a shorter file.
                if new.report.is_none() && e.ending.report.is_some() {
                    new = Ending { error: new.error, last_ts: new.last_ts, ..e.ending.clone() };
                }
                *e = Entry { path: path.to_string_lossy().into_owned(), size, modified, reader: READER, ending: new, ..e.clone() };
            }
        }
    }
    for f in std::fs::read_dir(paths::state_dir().join("runs")).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        let Some((slug, n, at)) = review_name(&name) else { continue };
        // The log names the feature's slug only: taken when one feature has it.
        let mut of = states.iter().filter(|(_, k, _)| k.rsplit('/').next() == Some(slug));
        let (Some((ws, feature, _)), None) = (of.next(), of.next()) else { continue };
        let Some((size, modified)) = stamp(&f.path()) else { continue };
        let text = clean(&std::fs::read_to_string(f.path()).unwrap_or_default());
        if text.is_empty() {
            continue; // still at work: the log is written when it ends
        }
        let ending = Ending { report: Some(Reply { ts: modified, text }), last_ts: modified, ..Default::default() };
        store.insert(format!("{ws}|{feature}|{n}|{at}|review"), Entry { kind: "review".to_string(), workspace: ws.clone(), feature: feature.clone(), n, started: at, path: f.path().to_string_lossy().into_owned(), size, modified, reader: READER, ending, settled: 0 });
    }
    while store.len() > MAX_ENTRIES {
        let Some(k) = store.iter().min_by_key(|(_, e)| e.started).map(|(k, _)| k.clone()) else { break };
        store.remove(&k);
    }
    if readable && store != old {
        save(&store);
    }
    let mut items: Vec<Value> = store
        .iter()
        .map(|(k, e)| {
            let status = live.get(k).cloned().unwrap_or_else(|| "ended".to_string());
            let x = &e.ending;
            // Not of a review: what can be settled is the session's own.
            let left = if e.kind == "session" { waits_since(x.after.iter().rev().chain(&x.report)) } else { 0 };
            json!({"id": k, "kind": e.kind, "workspace": e.workspace, "feature": e.feature, "n": e.n, "started": e.started, "status": status, "report": x.report, "before": x.before, "after": x.after, "error": x.error, "last_ts": x.last_ts, "session_id": Path::new(&e.path).file_stem().filter(|_| e.kind == "session").map(|x| x.to_string_lossy().into_owned()).unwrap_or_default(), "waits": left > e.settled, "settled": left != 0 && left <= e.settled})
        })
        .collect();
    items.sort_by_key(|v| std::cmp::Reverse(v["report"]["ts"].as_u64().unwrap_or(0).max(v["last_ts"].as_u64().unwrap_or(0))));
    json!({"ok": true, "reports": items})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(at: &str, stop: &str, text: &str) -> Vec<u8> {
        json!({"type": "assistant", "timestamp": format!("2026-12-29T{at}:00.000Z"), "message": {"stop_reason": stop, "content": [{"type": "text", "text": text}]}}).to_string().into_bytes()
    }
    fn ran(at: &str, command: &str) -> Vec<u8> {
        json!({"type": "assistant", "timestamp": format!("2026-12-29T{at}:00.000Z"), "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "name": "Bash", "input": {"command": command}}]}}).to_string().into_bytes()
    }
    fn typed(text: &str) -> Vec<u8> {
        json!({"type": "user", "message": {"content": text}}).to_string().into_bytes()
    }
    fn of(lines: Vec<Vec<u8>>, n: u32) -> Ending {
        ending(lines.into_iter().map(Ok), n).unwrap()
    }
    fn text(r: &Option<Reply>) -> &str {
        r.as_ref().map(|r| r.text.as_str()).unwrap_or("")
    }

    #[test]
    fn the_reply_that_ends_the_merging_turn_is_the_report() {
        let e = of(vec![typed("Build it; then `gh pr merge 5 --squash`"), said("20:00", "tool_use", "Reading first."), said("20:10", "end_turn", "Which one, A or B?"), typed("A"), ran("20:20", "gh pr merge 511 --squash"), said("20:21", "tool_use", "Merged; now the plan."), said("20:22", "end_turn", "Session 2 is done and merged."), typed("Done?"), said("20:30", "end_turn", "Yes.")], 2);
        assert_eq!(text(&e.report), "Session 2 is done and merged.");
        assert!(e.before.is_empty());
        assert_eq!(e.after.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(), ["Yes."]);
        assert!(e.error.is_empty());
    }

    #[test]
    fn someone_else_merged_it() {
        let e = of(vec![said("21:03", "end_turn", "Session 9 is finished and pushed, but I haven't merged it."), typed("one"), said("23:54", "end_turn", "Session 9 is finished: #50 was already merged."), said("23:59", "end_turn", "Nothing is wrong on your side.")], 9);
        assert_eq!(text(&e.report), "Session 9 is finished: #50 was already merged.");
        assert_eq!((e.before.len(), e.after.len()), (1, 1));
        // Another session's number is not this one's.
        assert!(of(vec![said("21:03", "end_turn", "Session 90 is finished.")], 9).report.is_none());
    }

    #[test]
    fn the_closing_report_wins_wherever_it_stands() {
        let full = "Session 7 BLOCKED: pull request #9: no key.\n\n**Waiting for you**\nThe key.\n\n**Recap**\nHalf.";
        let e = of(vec![said("20:00", "end_turn", "Session 7 is nearly there."), said("20:10", "end_turn", full), typed("ok"), said("20:20", "end_turn", "Fine.")], 7);
        assert_eq!(text(&e.report), full);
        assert_eq!((e.before.len(), e.after.len()), (1, 1));
    }

    #[test]
    fn a_session_that_broke_off_has_no_report() {
        let mut err = serde_json::from_slice::<Value>(&said("21:21", "stop_sequence", "API Error: Connection lost mid-response.")).unwrap();
        err["isApiErrorMessage"] = json!(true);
        let err = err.to_string().into_bytes();
        let e = of(vec![said("21:20", "tool_use", "Still reading."), err.clone()], 17);
        assert!(e.report.is_none());
        assert_eq!(e.error, "API Error: Connection lost mid-response.");
        assert!(of(vec![err, typed("continue")], 17).error.is_empty());
    }

    #[test]
    fn a_reply_the_connection_cut_is_not_the_report() {
        let with = |line: Vec<u8>, k: &str, v: Value| {
            let mut x = serde_json::from_slice::<Value>(&line).unwrap();
            x[k] = v;
            x.to_string().into_bytes()
        };
        let half = with(said("20:22", "end_turn", "Session 3 merged: pull req"), "uuid", json!("a1"));
        let err = |parent: &str| with(with(said("20:22", "stop_sequence", "API Error: Connection lost."), "isApiErrorMessage", json!(true)), "parentUuid", json!(parent));
        let e = of(vec![ran("20:20", "gh pr merge 5"), half.clone(), err("a1")], 3);
        assert!(e.report.is_none() && !e.error.is_empty());
        let e = of(vec![ran("20:20", "gh pr merge 5"), half.clone(), err("a1"), typed("continue"), said("20:30", "end_turn", "Session 3 is merged.")], 3);
        assert_eq!(text(&e.report), "Session 3 is merged.");
        // An error of a later turn takes nothing away.
        assert!(of(vec![ran("20:20", "gh pr merge 5"), half, typed("ok"), err("b2")], 3).report.is_some());
    }

    #[test]
    fn a_question_after_a_refused_merge_is_not_the_report() {
        let e = of(vec![ran("20:20", "gh pr merge 5"), said("20:21", "end_turn", "GitHub refused: conflicts. Shall I rebase?"), typed("yes"), ran("20:25", "gh pr merge 5"), said("20:26", "end_turn", "Session 4 is merged: everything works.")], 4);
        assert_eq!(text(&e.report), "Session 4 is merged: everything works.");
        assert_eq!(e.before.len(), 1);
    }

    #[test]
    fn blocked_until_it_was_merged() {
        let blocked = "Session 3 BLOCKED: pull request #5: no key.\n\n**Waiting for you:**\nThe key.\n\n**Recap:** half.";
        let merged = "Session 3 merged: pull request #5.\n\n**Waiting for you**\nNothing\n\n**Recap**\nAll.";
        let e = of(vec![said("20:00", "end_turn", blocked), typed("here"), said("20:05", "end_turn", "Thanks, going on."), ran("20:10", "gh pr merge 5"), said("20:11", "end_turn", "Session 3 is merged now.")], 3);
        assert_eq!(text(&e.report), "Session 3 is merged now.");
        assert_eq!(e.before.len(), 2);
        // Refused, blocked, then asked something: still blocked.
        let e = of(vec![ran("19:59", "gh pr merge 5"), said("20:00", "end_turn", blocked), typed("why?"), said("20:05", "end_turn", "Session 3 needs the key.")], 3);
        assert_eq!(text(&e.report), blocked);
        // Two full reports: the last counts, and nothing between them is lost.
        let e = of(vec![said("20:00", "end_turn", merged), typed("bank?"), said("20:05", "end_turn", "Not built yet."), said("20:30", "end_turn", merged)], 3);
        assert_eq!((e.before.len(), e.after.len()), (2, 0));
    }

    #[test]
    fn what_a_reply_says_about_being_blocked() {
        const REST: &str = "\n\n**Waiting for you**\nNothing\n\n**Recap**\nhttps://github.com/x/y/pull/61";
        for t in [
            "Session 19 BLOCKED: pull request #61: the service refuses the rule.\n\n**Waiting for you**\nThe fix.\n\n**Recap**\nHalf.",
            "Session 19 (Segments) is built, but I haven't merged it.\n\n**What blocks it:** the service.\n\nBLOCKED",
            "I could not finish it.\n\nBLOCKED: the back end needs #525.",
            "Closing report below.\n\n**Session 19 BLOCKED**: pull request #61.",
            "It waits for #525, so this session is BLOCKED\n\nhttps://github.com/x/y/pull/61",
            "Session 19 BLOCKED: pull request #61: merge it when #525 is UNBLOCKED.",
            "Session 19 is blocked: #61 waits.",
            "Session 19 is blocked again: #528 broke the rule.",
            "Yes, still blocked: #525 is open.",
            "Tried it. I\u{2019}m blocked: the test server has no key.",
            "#525 is in, but this session is still blocked: no key.",
            "The setting is ready.\n\nI'm still blocked on the live check.",
            "Session 19 merged, BLOCKED on the live check: no key.",
            "Session 19 merged: pull request #61 into the feature branch, not main.\n\n**Waiting for you**\nBLOCKED: the live check has no key.\n\n**Recap**\nAll.",
        ] {
            assert_eq!(word_of(t, 19), Word::Blocked, "{t}");
        }
        // Neither blocks a session nor frees one that is blocked.
        for t in [
            "Because of one missing piece in the back end, and your instruction not to merge until it is in.\n\n**To unblock it:**\n1. Merge that.",
            "I'm not blocked, just waiting for your answer to question 27.",
            "No, I'm not blocked any more. You did merge #64.",
            "Once #525 is merged, session 19 is UNBLOCKED.",
            "Not UNBLOCKED yet.",
            "Session 18 UNBLOCKED: #525 is in.",
            "Session 19 is merged, but the segment rule stays off: the service still refuses it (#525).",
            "Session 19 merged: pull request #61, but it only works once #525 is in.",
            "Session 18 is still blocked.",
            "The service answers 409 with `CONTACT_BLOCKED`.",
            "It shows a red label when a contact is blocked.",
            "GitHub refused the merge: one check is red.",
            "```\nBLOCKED\n```",
            "",
        ] {
            assert_eq!(word_of(t, 19), Word::Nothing, "{t}");
        }
        for t in [
            "UNBLOCKED",
            "**Session 19 UNBLOCKED**: #525 is in.\n\nThe old report said BLOCKED.",
            "Session 19 UNBLOCKED: pull request #61 is merged, and I'm not blocked by anything else.",
        ] {
            assert_eq!(word_of(t, 19), Word::Free, "{t}");
        }
        for t in ["Session 19 merged: pull request #61 into the feature branch, not main.", "**Session 19 merged: pull request #61 into `feature/x`, not main.**"] {
            assert_eq!(word_of(&format!("{t}{REST}\n\nSession 20 is still blocked."), 19), Word::Free, "{t}");
        }
        // The briefs ask for these very words.
        assert!(crate::daemon::own_merge("b", 19).contains("\"Session 19 UNBLOCKED\"") && crate::daemon::own_merge("b", 19).contains("\"Session 19 BLOCKED\""));
    }

    #[test]
    fn a_review_that_lets_its_pull_request_be_merged() {
        for (first, lets) in [
            ("Session 19 review PASS: pull request #61 merged into the feature branch, not main.", true),
            ("**Session 19 review PASS, ready to merge: pull request #61.**", true),
            ("Session 19 review PASS, not merged: pull request #61 waits for torch-core-backend pull request #525.", false),
            ("Session 19 review PASS, ready to merge: pull request #61, but it waits for #525.", false),
            ("Session 19 review BLOCKED: pull request #61: no key.", false),
            ("Session 18 review PASS: pull request #61 merged.", false),
            ("The code in #50 holds, but I have not merged it: its size needs your yes first.", false),
            ("I fixed one problem and it holds.", false),
        ] {
            let log = |last: &str| format!("{first}\n\n**Waiting for you**\nNothing\n\n**Recap**\nAll.\n\n{last}");
            assert_eq!(review_lets_merge(&log("PASS"), 19), lets, "{first}");
            assert!(!review_lets_merge(&log("BLOCKED"), 19) && !review_lets_merge(&log(""), 19), "{first}");
        }
        // Its brief asks for these words.
        let brief = crate::daemon::review_report(19, true);
        assert!(brief.contains("Session 19 review PASS, ready to merge: pull request #") && brief.contains("Session 19 review PASS, not merged: pull request #"));
    }

    /// By hand, on this Mac's own review logs: MEWO_REVIEWS="<file>:<n> …"
    #[test]
    #[ignore]
    fn real_reviews() {
        for x in std::env::var("MEWO_REVIEWS").unwrap_or_default().split_whitespace() {
            let (file, n) = x.rsplit_once(':').unwrap();
            println!("review {n}: lets merge = {}", review_lets_merge(&std::fs::read_to_string(file).unwrap(), n.parse().unwrap()));
        }
    }

    #[test]
    fn a_reply_that_asks() {
        for t in [
            "I can do either.\n\n**Which one do you want?**",
            "2. May it leave out Branch, since a branch can't change once it is set? I recommend yes.",
            "**Shall I build the change now?** It's small: one table.\n\nIf you'd rather wait, it has to be in before Finance.",
            "\u{647}\u{644} \u{623}\u{643}\u{645}\u{644}\u{61f}",
        ] {
            assert!(asks(t, 19), "{t}");
        }
        for t in ["Done.", "Which one? I took A.\n\nIt works.\n\nIt is merged.\n\nNothing is left.", "See https://x/y?z=1 for it.", "Send this:\n> Can you check it?", "Session 19 merged: pull request #61 into the feature branch, not main.\n\n**Waiting for you**\nNothing\n\n**Recap**\nShall we go on?", ""] {
            assert!(!asks(t, 19), "{t}");
        }
    }

    /// v4.17
    #[test]
    fn a_report_that_waits_for_the_user() {
        let report = |part: &str| format!("Session 33 merged: pull request #67 into the feature branch, not main.\n\n{part}\n\n**One thing to pass on**\n\nNothing\n\n**Recap**\nAll.");
        for t in [
            "**Waiting for you**\n\n- Look at the form once.\n- Decide what the empty list says.",
            "**Waiting for you**\n- Merge two test contacts once, before release.",
            "**Waiting for you:** the key.",
            "## Waiting for you\n1. The key.",
            "**Waiting for you**\n**Decide this.** I advise yes.",
            // Said more than that it is nothing, or not said at all.
            "**Waiting for you**\nNothing urgent, but decide question 34.",
            "**Waiting for you**\n- Nothing\n- But look at the form.",
            "**Waiting for you**",
        ] {
            assert_eq!(waits_in(&report(t)), Some(true), "{t}");
        }
        for t in ["**Waiting for you**\nNothing", "**Waiting for you**\n\n- Nothing.", "**Waiting for you:** Nothing", "### Waiting for you\n*None*", "**Waiting for you**\n\u{644}\u{627} \u{634}\u{64a}\u{621}"] {
            assert_eq!(waits_in(&report(t)), Some(false), "{t}");
        }
        for t in ["Done.", "Two decisions are waiting for you, but neither blocks session 8.", "Waiting for your key.", "```\n**Waiting for you**\nX\n```"] {
            assert_eq!(waits_in(t), None, "{t}");
        }

        let of = |lines: Vec<Vec<u8>>| {
            let (turns, _, open) = turns(lines.into_iter().map(Ok)).unwrap();
            stand(&turns, open, 33, true)
        };
        let at = |t: &str| transcript::parse_ts(&format!("2026-12-29T{t}:00Z")).unwrap();
        let (left, none) = (report("**Waiting for you**\n- The key."), report("**Waiting for you**\nNothing"));
        assert_eq!(of(vec![said("20:00", "end_turn", &left)]).waits, at("20:00"));
        // It answered something else since: still waiting.
        assert_eq!(of(vec![said("20:00", "end_turn", &left), typed("What is RBAC?"), said("20:10", "end_turn", "Permissions.")]).waits, at("20:00"));
        // The report again, with nothing left.
        assert_eq!(of(vec![said("20:00", "end_turn", &left), typed("Done, all of it"), said("20:10", "end_turn", &none)]).waits, 0);
        assert_eq!(of(vec![said("20:00", "end_turn", &none)]).waits, 0);
        // Its brief asks for these words.
        let brief = crate::daemon::build_report(33);
        assert!(brief.contains("**Waiting for you**") && brief.contains("write \"Nothing\""));
    }

    #[test]
    fn where_a_session_stands() {
        let of = |lines: Vec<Vec<u8>>| {
            let (turns, _, open) = turns(lines.into_iter().map(Ok)).unwrap();
            stand(&turns, open, 19, true)
        };
        let user = |v: Value| {
            let mut x = json!({"type": "user"});
            x.as_object_mut().unwrap().extend(v.as_object().unwrap().clone());
            x.to_string().into_bytes()
        };
        let blocked = || said("20:00", "end_turn", "Session 19 BLOCKED: pull request #61: no key.");
        let free = || said("21:00", "end_turn", "Session 19 UNBLOCKED: the key is in.");
        assert_eq!(of(vec![]), Stand { word: Word::Nothing, at: 0, asks: false, waits: 0, open: false, own: true });
        assert_eq!(of(vec![blocked()]).word, Word::Blocked);
        // Asked why, or refused by GitHub: still blocked. The last word counts.
        assert_eq!(of(vec![blocked(), typed("why?"), said("20:30", "end_turn", "No key."), ran("20:40", "gh pr merge 61"), said("20:41", "end_turn", "GitHub refused it.")]).word, Word::Blocked);
        let s = of(vec![blocked(), free(), said("21:30", "end_turn", "Anything else is done.")]);
        assert_eq!((s.word, Some(s.at)), (Word::Free, transcript::parse_ts("2026-12-29T21:00:00Z")));
        assert_eq!(of(vec![blocked(), free(), blocked()]).word, Word::Blocked);
        // Only its last reply asks now.
        assert!(!of(vec![said("20:00", "end_turn", "Which one?"), typed("A"), said("20:10", "end_turn", "Done.")]).asks);
        // A turn that broke off, was stopped, or never began.
        let mut err = serde_json::from_slice::<Value>(&said("21:01", "stop_sequence", "API Error: Connection lost.")).unwrap();
        err["isApiErrorMessage"] = json!(true);
        let err = err.to_string().into_bytes();
        let summary = || user(json!({"isCompactSummary": true, "message": {"content": "This session is being continued"}}));
        let command = || user(json!({"message": {"content": "<command-name>/model</command-name>"}}));
        assert!(of(vec![free(), typed("go on"), err.clone()]).open);
        assert!(of(vec![free(), typed("go on"), err.clone(), summary(), command()]).open);
        assert!(of(vec![free(), typed("go on"), said("21:02", "tool_use", "Looking."), user(json!({"message": {"content": [{"type": "text", "text": "[Request interrupted by user]"}]}}))]).open);
        assert!(!of(vec![free(), typed("go on"), err, typed("continue"), said("21:10", "end_turn", "Done.")]).open);
        // What Claude Code writes by itself after the last reply opens nothing.
        let result = user(json!({"message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}}));
        assert!(!of(vec![free(), summary(), command(), result, user(json!({"isMeta": true, "message": {"content": "caveat"}}))]).open);
    }

    /// By hand, on this Mac's own runs: MEWO_RUNS="<feature> <n:started:folder> …"
    #[test]
    #[ignore]
    fn real_words() {
        let all = std::env::var("MEWO_RUNS").unwrap_or_default();
        let mut all = all.split_whitespace();
        let feature = all.next().unwrap();
        for x in all {
            let p: Vec<&str> = x.splitn(3, ':').collect();
            let r = flow::Run { step: 9, note: p[0].to_string(), started: p[1].parse().unwrap(), folder: p[2].to_string(), ..Default::default() };
            println!("run {}: {:?}", p[0], word_of_run(feature, &r));
        }
    }

    /// By hand, with HOME set to a folder that holds a copy of the state: it
    /// settles a report that waits, and takes that back.
    #[test]
    #[ignore]
    fn real_settle() {
        let of = |id: &str| list()["reports"].as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();
        let id = list()["reports"].as_array().unwrap().iter().find(|r| r["waits"] == true).expect("one that waits")["id"].as_str().unwrap().to_string();
        assert_eq!(settle(&id, true)["ok"], true);
        assert!(of(&id)["waits"] == false && of(&id)["settled"] == true);
        let p: Vec<&str> = id.split('|').collect();
        assert!(settled(Path::new(p[0]), p[1], p[2].parse().unwrap(), p[3].parse().unwrap()) > 0);
        assert_eq!(settle(&id, false)["ok"], true);
        assert!(of(&id)["waits"] == true && of(&id)["settled"] == false);
        assert_eq!(settle("no such report", true)["ok"], false);
    }

    /// By hand, on this Mac's own transcripts, "conversation:session:started":
    /// MEWO_STANDS="<feature> <c:n:t> …" cargo test real_stands -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_stands() {
        let all = std::env::var("MEWO_STANDS").unwrap_or_default();
        let mut all = all.split_whitespace();
        let feature = all.next().unwrap();
        for x in all {
            let p: Vec<&str> = x.split(':').collect();
            let ask = || stands(p[0], feature, p[1].parse().unwrap(), p[2].parse().unwrap());
            let at = std::time::Instant::now();
            let s = ask();
            let took = at.elapsed();
            assert_eq!(ask(), s);
            println!("session {}: {s:?} in {took:?}, again in {:?}", p[1], at.elapsed() - took);
        }
    }

    #[test]
    fn process_start() {
        assert_eq!(parse_start("Tue Dec 29 18:01:23 2026"), transcript::parse_ts("2026-12-29T18:01:23Z"));
        assert_eq!(parse_start("Fri Jan  1 08:00:00 2027"), transcript::parse_ts("2027-01-01T08:00:00Z"));
        assert_eq!(parse_start("soon"), None);
    }

    #[test]
    fn hidden_lines_are_left_out() {
        assert_eq!(clean("Done.\n\n[send]: # \"Ali | WhatsApp\"\n```\nHello\n```"), "Done.\n\n```\nHello\n```");
        assert_eq!(review_name("contacts-and-setup-S12-review-1798583504243.log"), Some(("contacts-and-setup", 12, 1798583504243)));
        assert_eq!(review_name("contacts-and-setup-S12-1798583504243.log"), None);
    }
}
