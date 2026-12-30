//! Pull requests of a session's repository (PROTOCOL.md v1.6), read on the
//! PC with the GitHub CLI (`gh`, logged in by the user) and kept for a
//! short while so phones asking again do not hit GitHub every time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const TTL: Duration = Duration::from_secs(45);
/// A feature branch's pull requests change slowly; read them every three
/// minutes, not every 45 seconds, so the account's GitHub API limit
/// (5,000 an hour) lasts.
const BASE_TTL: Duration = Duration::from_secs(180);
/// After GitHub says the limit is used up, no call until this has passed.
const LIMIT_BACKOFF: Duration = Duration::from_secs(600);

/// When GitHub last refused for the API limit: nothing is asked of it until
/// [LIMIT_BACKOFF] has passed, so Mewo does not keep the limit at zero.
static LIMITED_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn limited() -> bool {
    LIMITED_AT.lock().unwrap_or_else(|p| p.into_inner()).map(|at| at.elapsed() < LIMIT_BACKOFF).unwrap_or(false)
}

/// Notes a refusal for the API limit; true when [err] is one.
fn note_limit(err: &str) -> bool {
    let hit = err.to_ascii_lowercase().contains("rate limit");
    if hit {
        *LIMITED_AT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    }
    hit
}

const LIMIT_TEXT: &str = "GitHub's API limit for the PC's gh account is used up (5,000 an hour); Mewo asks again in 10 minutes and shows the last pull requests it read";
const GH_TIMEOUT: Duration = Duration::from_secs(25);
/// The base-branch lists that are read again at the same time: all of them go
/// stale together, and a `gh` for each at once took 400 MB for a second.
const AT_ONCE: usize = 3;
const LIMIT: &str = "20";
const FIELDS: &str =
    "number,title,headRefName,additions,deletions,url,isDraft,reviewDecision,statusCheckRollup,updatedAt,author";

pub struct PrCache {
    entries: Mutex<HashMap<String, (Instant, Value)>>,
    /// The base-branch lists, shared with their background refreshes.
    shared: std::sync::Arc<Mutex<HashMap<String, (Instant, Value)>>>,
    turns: std::sync::Arc<tokio::sync::Semaphore>,
}

impl Default for PrCache {
    fn default() -> Self {
        PrCache { entries: Mutex::new(HashMap::new()), shared: std::sync::Arc::new(Mutex::new(HashMap::new())), turns: std::sync::Arc::new(tokio::sync::Semaphore::new(AT_ONCE)) }
    }
}

impl PrCache {
    /// `{"repo", "branch", "prs": [...], "error"}` for the repository at [cwd].
    pub async fn list(&self, cwd: &str) -> Value {
        if let Some((at, v)) = self.entries.lock().unwrap_or_else(|p| p.into_inner()).get(cwd) {
            if at.elapsed() < TTL {
                return v.clone();
            }
        }
        let dir = cwd.to_string();
        let fetched = tokio::time::timeout(GH_TIMEOUT, tokio::task::spawn_blocking(move || fetch(&dir)))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| empty("GitHub took too long to answer"));
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(cwd.to_string(), (Instant::now(), fetched.clone()));
        fetched
    }
}

impl PrCache {
    /// Pull requests (open, merged, closed) into `base` in the repository at
    /// `dir`: what is cached, refreshed in the background when stale. The
    /// first call answers with nothing and starts the fetch.
    /// v4.20: whether what `list_base` answered is what GitHub has. Not before
    /// the first answer since Mewo started, nor when there was none: then "no
    /// pull request" means nothing.
    pub fn knows_base(&self, dir: &str, base: &str) -> bool {
        self.shared.lock().unwrap_or_else(|p| p.into_inner()).get(&format!("{dir}#{base}")).is_some_and(|(_, v)| read_well(v))
    }

    pub async fn list_base(&self, dir: &str, base: &str) -> Vec<Value> {
        let key = format!("{dir}#{base}");
        let cached = self.shared.lock().unwrap_or_else(|p| p.into_inner()).get(&key).map(|(at, v)| (at.elapsed(), v.clone()));
        let (stale, value) = match cached {
            Some((age, v)) => (age >= BASE_TTL, v),
            None => (true, json!({"prs": [], "loading": true})),
        };
        if stale {
            // Mark it fresh now so one fetch runs at a time.
            self.shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.clone(), (Instant::now(), value.clone()));
            let dir = dir.to_string();
            let base = base.to_string();
            let entries = self.entries_arc();
            // A list never read yet does not wait: the build autopilot takes
            // "none" for an answer.
            let first = value.get("loading").is_some();
            let turns = self.turns.clone();
            tokio::spawn(async move {
                let _turn = if first { None } else { turns.acquire_owned().await.ok() };
                let fetched = tokio::time::timeout(GH_TIMEOUT, tokio::task::spawn_blocking(move || fetch_base(&dir, &base)))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_else(|| json!({"prs": [], "error": "GitHub took too long to answer"}));
                // A failed read (the API limit, no network) keeps the pull
                // requests read last time: without them a merged session
                // would fall back to its plan's text ("In review").
                let mut map = entries.lock().unwrap_or_else(|p| p.into_inner());
                let failed = fetched.get("error").and_then(Value::as_str).map(|e| !e.is_empty()).unwrap_or(false);
                let mut fetched = fetched;
                if let Some((_, old)) = map.get(&key) {
                    keep_merged(&mut fetched, old);
                }
                let value = match map.get(&key) {
                    Some((_, old)) if failed && old.get("prs").and_then(Value::as_array).map(|a| !a.is_empty()).unwrap_or(false) => {
                        let mut v = old.clone();
                        v["error"] = fetched["error"].clone();
                        v
                    }
                    _ => fetched,
                };
                map.insert(key, (Instant::now(), value));
            });
        }
        value.get("prs").and_then(Value::as_array).cloned().unwrap_or_default()
    }

    /// What is cached for `base` in `dir`, without a refresh.
    pub fn cached_base(&self, dir: &str, base: &str) -> Vec<Value> {
        let key = format!("{dir}#{base}");
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .and_then(|(_, v)| v.get("prs").and_then(Value::as_array).cloned())
            .unwrap_or_default()
    }

    /// A pull request was just merged: said at once, and read again from
    /// GitHub the next time the lists are asked for.
    pub fn merged(&self, url: &str) {
        for (at, list) in self.shared.lock().unwrap_or_else(|p| p.into_inner()).values_mut() {
            let Some(pr) = list.get_mut("prs").and_then(Value::as_array_mut).and_then(|a| a.iter_mut().find(|p| s(p, "url") == url)) else { continue };
            pr["state"] = json!("MERGED");
            pr["draft"] = json!(false);
            *at = Instant::now().checked_sub(BASE_TTL).unwrap_or(*at);
        }
    }

    fn entries_arc(&self) -> std::sync::Arc<Mutex<HashMap<String, (Instant, Value)>>> {
        self.shared.clone()
    }
}

/// A pull request once merged stays so: a list read just before the merge
/// may arrive after it.
fn keep_merged(new: &mut Value, old: &Value) {
    let merged: Vec<&str> = old["prs"].as_array().into_iter().flatten().filter(|p| s(p, "state") == "MERGED").map(|p| s(p, "url")).collect();
    for pr in new.get_mut("prs").and_then(Value::as_array_mut).into_iter().flatten() {
        if s(pr, "state") == "OPEN" && merged.contains(&s(pr, "url")) {
            pr["state"] = json!("MERGED");
        }
    }
}

const BASE_FIELDS: &str = "number,title,state,url,mergedAt,headRefName,isDraft,reviewDecision,author,body,updatedAt";

/// A failed read keeps the list read before it, and that one still counts.
fn read_well(v: &Value) -> bool {
    let has = |k: &str| v[k].as_array().is_some_and(|a| !a.is_empty());
    v.get("loading").is_none() && (has("prs") || v["error"].as_str().unwrap_or("").is_empty())
}

/// `gh pr list --base <base> --state all`, trimmed to what the plan needs.
fn fetch_base(dir: &str, base: &str) -> Value {
    if dir.is_empty() || !Path::new(dir).is_dir() {
        return json!({"prs": [], "error": "not on this PC"});
    }
    let Some(gh) = gh_path() else {
        return json!({"prs": [], "error": "GitHub CLI (gh) is not installed on the PC"});
    };
    if limited() {
        return json!({"prs": [], "error": LIMIT_TEXT});
    }
    let raw = match run(dir, &gh, &["pr", "list", "--base", base, "--state", "all", "--limit", "60", "--json", BASE_FIELDS]) {
        Ok(r) => r,
        Err(e) => return json!({"prs": [], "error": if note_limit(&e) { LIMIT_TEXT.to_string() } else { friendly(&e) }}),
    };
    let list: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
    let prs: Vec<Value> = list
        .iter()
        .map(|pr| {
            let body: String = s(pr, "body").chars().take(400).collect();
            json!({
                "number": pr.get("number").and_then(Value::as_u64).unwrap_or(0),
                "title": s(pr, "title"),
                "state": s(pr, "state"),
                "url": s(pr, "url"),
                "merged_at": s(pr, "mergedAt"),
                "branch": s(pr, "headRefName"),
                "draft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
                "review": s(pr, "reviewDecision"),
                "author": pr.get("author").map(|a| s(a, "login")).unwrap_or_default(),
                "body": body,
            })
        })
        .collect();
    json!({"prs": prs, "error": ""})
}

fn empty(error: &str) -> Value {
    json!({"repo": "", "branch": "", "prs": [], "error": error})
}

/// launchd and systemd give the daemon a short PATH; `gh` usually lives
/// where Homebrew or the user put it.
pub fn gh_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [
        "/opt/homebrew/bin/gh".to_string(),
        "/usr/local/bin/gh".to_string(),
        format!("{home}/.local/bin/gh"),
        "/usr/bin/gh".to_string(),
        "/snap/bin/gh".to_string(),
    ];
    for c in candidates {
        if Path::new(&c).is_file() {
            return Some(PathBuf::from(c));
        }
    }
    // Last try: whatever PATH has.
    let out = Command::new("sh")
        .args(["-c", "command -v gh"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && !p.is_empty() {
        Some(PathBuf::from(p))
    } else {
        None
    }
}

/// v2.9: merges a pull request (squash) into its base. A draft is not made
/// ready first: it is one because something blocks it, and GitHub refuses it.
pub fn merge_pr(cwd: &str, url: &str) -> Result<String, String> {
    let gh = gh_path().ok_or_else(|| "gh is not installed".to_string())?;
    not_into_main(&pr_base(cwd, "", url).unwrap_or_default())?;
    run(cwd, &gh, &["pr", "merge", url, "--squash"])
}

/// main is the owner's: refused too when the branch could not be read ("").
fn not_into_main(base: &str) -> Result<(), String> {
    if crate::main_lock::allowed() || (!base.is_empty() && !crate::main_lock::is_main(base)) {
        return Ok(());
    }
    if base.is_empty() {
        return Err("could not see which branch it goes into, so it was not merged".to_string());
    }
    Err(format!("it goes into {base}, which is locked. To allow it, run `mewo allow-main` in a terminal and merge it yourself"))
}

/// A pull request as GitHub has it now, for the Merge button: `state`
/// (OPEN, MERGED, CLOSED), `isDraft`, `baseRefName`, `headRefOid`,
/// `mergeable`, `mergeStateStatus`, and `failed` and `pending`: how many of
/// its checks did.
pub fn pr_now(cwd: &str, url: &str) -> Result<Value, String> {
    let gh = gh_path().ok_or_else(|| "gh is not installed".to_string())?;
    let mut tries = 0;
    loop {
        let raw = run(cwd, &gh, &["pr", "view", url, "--json", "state,isDraft,baseRefName,headRefOid,mergeable,mergeStateStatus,statusCheckRollup"]).map_err(|e| friendly(&e))?;
        let mut v: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        // GitHub works that out only when asked: a moment later it knows.
        tries += 1;
        if s(&v, "state") == "OPEN" && s(&v, "mergeable") == "UNKNOWN" && tries < 3 {
            std::thread::sleep(Duration::from_millis(1500));
            continue;
        }
        let checks: Vec<Value> = v["statusCheckRollup"].as_array().map(|a| a.iter().map(check).collect()).unwrap_or_default();
        for (key, state) in [("failed", "fail"), ("pending", "pending")] {
            v[key] = json!(checks.iter().filter(|c| c["state"] == state).count());
        }
        return Ok(v);
    }
}

/// The Merge button: merges (squash) the pull request the person was shown
/// (`now`, from `pr_now`), at the commit they were shown. Their yes covers a
/// draft too: it is made ready first, and a draft again when the merge fails.
pub fn merge_by_hand(cwd: &str, url: &str, now: &Value) -> Result<(), String> {
    let gh = gh_path().ok_or_else(|| "gh is not installed".to_string())?;
    not_into_main(s(now, "baseRefName"))?;
    let head = s(now, "headRefOid");
    if head.is_empty() {
        return Err("could not see its last commit, so it was not merged".to_string());
    }
    let draft = now.get("isDraft").and_then(Value::as_bool).unwrap_or(false);
    if draft {
        run(cwd, &gh, &["pr", "ready", url])?;
    }
    let Err(e) = run(cwd, &gh, &["pr", "merge", url, "--squash", "--match-head-commit", head]) else { return Ok(()) };
    if draft && run(cwd, &gh, &["pr", "ready", url, "--undo"]).is_err() {
        return Err(format!("{e}. It was a draft and is marked as ready now: make it a draft again on GitHub"));
    }
    Err(e)
}

/// The branch a pull request goes into: by url, number or branch name (""
/// for the current branch's), in `repo` ("" for the folder's).
pub fn pr_base(cwd: &str, repo: &str, pr: &str) -> Option<String> {
    let gh = gh_path()?;
    let mut args = vec!["pr", "view"];
    if !pr.is_empty() {
        args.push(pr);
    }
    if !repo.is_empty() {
        args.extend(["-R", repo]);
    }
    args.extend(["--json", "baseRefName", "-q", ".baseRefName"]);
    run(cwd, &gh, &args).ok().filter(|s| !s.is_empty())
}

/// v2.8: the head branch of a pull request, by its url.
pub fn pr_head(cwd: &str, url: &str) -> Option<String> {
    let gh = gh_path()?;
    run(cwd, &gh, &["pr", "view", url, "--json", "headRefName", "-q", ".headRefName"]).ok().filter(|s| !s.is_empty())
}

/// Runs a command in [cwd]: stdout trimmed, or the first line of stderr.
fn run(cwd: &str, program: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1")
        .envs(crate::github::envs())
        .output()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim().to_string())
    }
}

fn fetch(cwd: &str) -> Value {
    if cwd.is_empty() || !Path::new(cwd).is_dir() {
        return empty("The session's folder is not on this PC");
    }
    let git = crate::policy::git_bin();
    let branch = match run(cwd, &git, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(b) => b,
        Err(_) => return empty("Not a git repository"),
    };
    let Some(gh) = gh_path() else {
        return empty("GitHub CLI (gh) is not installed on the PC");
    };
    if limited() {
        return empty(LIMIT_TEXT);
    }
    let repo = match run(cwd, &gh, &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"]) {
        Ok(r) => r,
        Err(e) => return empty(&if note_limit(&e) { LIMIT_TEXT.to_string() } else { friendly(&e) }),
    };
    let raw = match run(cwd, &gh, &["pr", "list", "--state", "open", "--limit", LIMIT, "--json", FIELDS]) {
        Ok(r) => r,
        Err(e) => return empty(&if note_limit(&e) { LIMIT_TEXT.to_string() } else { friendly(&e) }),
    };
    let list: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
    let mut prs: Vec<Value> = list.iter().map(|pr| summarize(pr, &branch)).collect();
    // The session's own branch first; gh already has the newest first.
    prs.sort_by_key(|p| !p.get("current").and_then(Value::as_bool).unwrap_or(false));
    json!({"repo": repo, "branch": branch, "prs": prs, "error": ""})
}

fn friendly(err: &str) -> String {
    let e = err.to_lowercase();
    if e.contains("auth") && (e.contains("login") || e.contains("token") || e.contains("not logged")) {
        return "gh is not logged in on the PC (run `gh auth login` there)".to_string();
    }
    if e.contains("could not resolve to a repository") || e.contains("not found") {
        return "GitHub does not show this repository to the PC's gh account".to_string();
    }
    if e.contains("no git remotes") || e.contains("none of the git remotes") {
        return "This repository has no GitHub remote".to_string();
    }
    if e.contains("dial tcp") || e.contains("no such host") || e.contains("network") {
        return "The PC could not reach GitHub".to_string();
    }
    err.to_string()
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// One check of `statusCheckRollup` → `{"name", "state": pass|fail|pending}`.
fn check(v: &Value) -> Value {
    let name = if s(v, "name").is_empty() { s(v, "context") } else { s(v, "name") };
    let state = match s(v, "__typename") {
        "StatusContext" => match s(v, "state") {
            "SUCCESS" => "pass",
            "PENDING" | "EXPECTED" => "pending",
            _ => "fail",
        },
        _ => {
            if s(v, "status") != "COMPLETED" {
                "pending"
            } else {
                match s(v, "conclusion") {
                    "SUCCESS" | "NEUTRAL" | "SKIPPED" => "pass",
                    _ => "fail",
                }
            }
        }
    };
    json!({"name": name, "state": state})
}

fn summarize(pr: &Value, branch: &str) -> Value {
    let checks: Vec<Value> = pr
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(check).collect())
        .unwrap_or_default();
    let ci = if checks.is_empty() {
        "none"
    } else if checks.iter().any(|c| s(c, "state") == "fail") {
        "fail"
    } else if checks.iter().any(|c| s(c, "state") == "pending") {
        "pending"
    } else {
        "pass"
    };
    let review = match s(pr, "reviewDecision") {
        "APPROVED" => "approved",
        "CHANGES_REQUESTED" => "changes",
        "REVIEW_REQUIRED" => "required",
        _ => "",
    };
    let head = s(pr, "headRefName");
    json!({
        "number": pr.get("number").and_then(Value::as_u64).unwrap_or(0),
        "title": s(pr, "title"),
        "branch": head,
        "url": s(pr, "url"),
        "additions": pr.get("additions").and_then(Value::as_u64).unwrap_or(0),
        "deletions": pr.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        "draft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "review": review,
        "ci": ci,
        "checks": checks,
        "author": pr.get("author").map(|a| s(a, "login")).unwrap_or(""),
        "updated": s(pr, "updatedAt"),
        "current": !head.is_empty() && head == branch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A first read goes at once; the ones read again wait for a turn.
    #[tokio::test]
    async fn lists_read_again_take_turns() {
        let c = PrCache::default();
        let all = c.turns.clone().acquire_many_owned(AT_ONCE as u32).await.unwrap();
        let old = Instant::now().checked_sub(BASE_TTL).expect("the computer runs longer than that");
        c.shared.lock().unwrap().insert("/nowhere#b".to_string(), (old, json!({"prs": [{"url": "u1"}]})));
        let error = |key: &str| c.shared.lock().unwrap()[key].1.get("error").is_some();
        assert_eq!(c.list_base("/nowhere", "b").await.len(), 1);
        assert!(c.list_base("/nowhere", "new").await.is_empty());
        let until = Instant::now() + Duration::from_secs(5);
        while !error("/nowhere#new") && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(error("/nowhere#new") && !error("/nowhere#b"));
        drop(all);
        while !error("/nowhere#b") && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(error("/nowhere#b"));
        // It failed, so what was read last time stays.
        assert_eq!(c.cached_base("/nowhere", "b").len(), 1);
    }

    #[test]
    fn a_merged_pull_request_shows_at_once_and_is_read_again() {
        let c = PrCache::default();
        c.shared.lock().unwrap().insert("/w#feature/a-b".to_string(), (Instant::now(), json!({"prs": [{"url": "u1", "state": "OPEN", "draft": true}, {"url": "u2", "state": "OPEN"}]})));
        c.merged("u1");
        let prs = c.cached_base("/w", "feature/a-b");
        assert_eq!((s(&prs[0], "state"), s(&prs[1], "state")), ("MERGED", "OPEN"));
        assert!(c.shared.lock().unwrap()["/w#feature/a-b"].0.elapsed() >= BASE_TTL);
        // A list read before the merge arrives after it.
        let mut late = json!({"prs": [{"url": "u1", "state": "OPEN"}, {"url": "u2", "state": "OPEN"}]});
        keep_merged(&mut late, &json!({"prs": prs}));
        assert_eq!((s(&late["prs"][0], "state"), s(&late["prs"][1], "state")), ("MERGED", "OPEN"));
    }

    #[test]
    fn a_pull_request_whose_branch_is_unknown_is_not_merged() {
        if !crate::main_lock::allowed() {
            assert!(not_into_main("").is_err() && not_into_main("main").is_err());
        }
        assert!(not_into_main("feature/contact-center-contacts").is_ok());
    }

    #[test]
    fn no_pull_requests_is_an_answer_only_once_github_gave_one() {
        let one = json!([{"number": 1}]);
        assert!(!read_well(&json!({"prs": [], "loading": true})));
        assert!(!read_well(&json!({"prs": [], "error": "GitHub took too long to answer"})));
        assert!(read_well(&json!({"prs": [], "error": ""})) && read_well(&json!({"prs": []})));
        // The list read before the internet went.
        assert!(read_well(&json!({"prs": one, "error": "no network"})));
        assert!(!PrCache::default().knows_base("/r", "feature/x"));
    }

    #[test]
    fn ci_rolls_up() {
        let pr = json!({
            "number": 7, "title": "t", "headRefName": "feat", "url": "u",
            "additions": 3, "deletions": 1, "isDraft": false, "reviewDecision": "APPROVED",
            "statusCheckRollup": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS"},
                {"__typename": "CheckRun", "name": "test", "status": "IN_PROGRESS", "conclusion": null},
                {"__typename": "StatusContext", "context": "lint", "state": "FAILURE"}
            ],
            "updatedAt": "2026-10-07T10:00:00Z", "author": {"login": "me"}
        });
        let v = summarize(&pr, "feat");
        assert_eq!(v["ci"], "fail");
        assert_eq!(v["current"], true);
        assert_eq!(v["review"], "approved");
        assert_eq!(v["checks"].as_array().unwrap().len(), 3);
        assert_eq!(v["checks"][1]["state"], "pending");
        let v = summarize(&json!({"number": 1, "statusCheckRollup": []}), "x");
        assert_eq!(v["ci"], "none");
        assert_eq!(v["current"], false);
    }
}
