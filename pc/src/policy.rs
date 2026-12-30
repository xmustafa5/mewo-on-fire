//! TORCH Agentic Development Policy support (v1.7; policy V1.5 since
//! v3.8): the workspace a session works in, its features and their
//! records (`SESSION_PLAN.md`, `HANDOFF_CHECKLIST.md`, `RELEASE.md`,
//! `LIGHT_PATH.md`), the app's Brief and the part's PRD and spec under
//! `torch-product/`, read from the files the policy keeps them in and
//! written back for a signature or a session's status. A workspace is any folder with `app-notebooks/` and
//! the record templates under `context/templates/`; nothing here knows
//! Business OS itself.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

use crate::artifacts;
use crate::paths;
use crate::sessions::Session;

/// The twelve steps of the full flow (policy V1.5 section 4), by index 1..=12.
pub const STEPS: [&str; 12] = [
    "PRD draft",
    "Estimates",
    "Alignment review",
    "Design process",
    "Prototype, test and sign-off",
    "Handoff session",
    "Handoff intake",
    "Session planning",
    "Build sessions",
    "Staging",
    "UAT",
    "Production",
];

/// The whole flow of policy V1.5, in order: step 0 (the app's Brief, once
/// for each app), step 1, step 1b (the part spec's decided version, inside
/// the twelve), then steps 2 to 12. `(code, label, the policy's number)`;
/// a feature's `step_index` is its place here.
pub const FLOW: [(&str, &str, u8); 14] = [
    ("0", "App Brief", 0),
    ("1", "PRD draft", 1),
    ("1b", "Spec draft", 1),
    ("2", "Estimates", 2),
    ("3", "Alignment review", 3),
    ("4", "Design process", 4),
    ("5", "Prototype, test and sign-off", 5),
    ("6", "Handoff session", 6),
    ("7", "Handoff intake", 7),
    ("8", "Session planning", 8),
    ("9", "Build sessions", 9),
    ("10", "Staging", 10),
    ("11", "UAT", 11),
    ("12", "Production", 12),
];

/// The roles the policy (V1.5 section 2) names, in the order the console and
/// the phones list them. The app owner, the builder and the reviewer are
/// people of one app or one release; the PRD names them.
pub const ROLES: [&str; 9] = ["CEO", "Product lead", "App owner", "Builder", "Reviewer", "Design lead", "Tech lead", "FE lead", "BE lead"];

/// Who signs a gate under policy V1.5 (the sign-off map, section 2).
pub fn signers(gate: &str) -> &'static [&'static str] {
    match gate {
        "brief" => &["Product lead"],
        "prd" | "spec" | "production" => &["App owner"],
        "handoff1" | "handoff2" => &["Builder", "Reviewer"],
        "intake" => &["FE lead", "BE lead"],
        "staging" | "uat" => &["Reviewer"],
        "light" => &["App owner", "Tech lead"],
        _ => &[],
    }
}

/// Checklist F (session self-check), as policy V1.5 lists it.
pub const SELF_CHECK: [&str; 9] = [
    "I read the whole diff, and I can explain every line.",
    "The session's \"done when\" checks pass.",
    "Tests exist for the new behaviour and they test behaviour, not just that the code runs.",
    "The change stays inside the session's goal.",
    "The feature's design system's components and variables are used (Glare, or the one in DESIGN_SYSTEM.md). No hardcoded design values.",
    "The rule files listed in the session plan were followed.",
    "No secrets, keys or personal data in the code or the commit.",
    "Lint, type check and the full test suite pass locally.",
    "I merge this pull request myself; nobody else reads it.",
];

/// The builder's own check before merging: the pull request template's
/// "Before merging" list, once Checklists G and H. Policy V1.2 removed the
/// second reader: the builder reads his own diff, and the signs of slop of
/// section 8.5 are his checklist.
pub const REVIEW_CHECK: [&str; 11] = [
    "Does what the session goal says; the PRD items it touches are met.",
    "Follows the architecture and patterns already in the repository.",
    "Reuses the design system, platform services and existing modules instead of copying them.",
    "Errors are handled properly and not hidden.",
    "Permissions and data access are checked on the server where they need to be.",
    "The tests would fail if the feature broke. No tests edited only so they pass.",
    "Matches the handoff HTML on screen.",
    "No duplicated code, unexplained dependencies, leftover TODOs, debug logs or placeholder text.",
    "No comments that just restate the code; nothing much larger than the task needed.",
    "Names match the domain language in the PRD and the existing code.",
    "I would have accepted this code if a person had written it.",
];

// ---------------------------------------------------------------------------
// workspace
// ---------------------------------------------------------------------------

fn is_workspace(dir: &Path) -> bool {
    (dir.join("app-notebooks").is_dir() && dir.join("context").join("templates").join("SESSION_PLAN.md").is_file()) || standalone(dir)
}

/// v3.9: a project that is one app, with no notebooks: `features/` at its
/// root and the templates in `docs/templates/` (its PRDs in `docs/product/`).
/// The app is named after the folder.
pub fn standalone(dir: &Path) -> bool {
    !dir.join("app-notebooks").is_dir() && dir.join("features").is_dir() && dir.join("docs").join("templates").join("SESSION_PLAN.md").is_file()
}

/// The app's notebook: `app-notebooks/<app>/`, or the project itself.
pub fn notebook(ws: &Path, app: &str) -> PathBuf {
    if standalone(ws) { ws.to_path_buf() } else { ws.join("app-notebooks").join(app) }
}

/// The notebook's path from the workspace root, with its slash: `app-notebooks/<app>/`, or nothing.
pub fn notebook_rel(ws: &Path, app: &str) -> String {
    if standalone(ws) { String::new() } else { format!("app-notebooks/{app}/") }
}

/// Where the PRDs and Briefs are: `torch-product/`, or `docs/product/`.
pub fn product_dir(ws: &Path) -> PathBuf {
    if standalone(ws) { ws.join("docs").join("product") } else { ws.join("torch-product") }
}

/// The workspace `cwd` is inside (itself, a notebook, a code repository…).
pub fn workspace_for(cwd: &str) -> Option<PathBuf> {
    if cwd.is_empty() || crate::access::waiting() {
        return None;
    }
    let mut dir = Path::new(cwd);
    loop {
        if is_workspace(dir) {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// `code/<repo>` when `cwd` is inside one of the workspace's code repositories.
pub fn repo_of(ws: &Path, cwd: &str) -> Option<String> {
    let rel = Path::new(cwd).strip_prefix(ws.join("code")).ok()?;
    let first = rel.components().next()?;
    Some(format!("code/{}", first.as_os_str().to_string_lossy()))
}

fn workspaces_file() -> PathBuf {
    paths::state_dir().join("workspaces.json")
}

/// Workspaces seen so far (sessions ran inside them), existing ones only.
pub fn workspaces() -> Vec<PathBuf> {
    // v4.18: a look inside would hang until the user answers macOS.
    if crate::access::waiting() {
        return Vec::new();
    }
    workspaces_noted().into_iter().map(PathBuf::from).filter(|p| is_workspace(p)).collect()
}

/// v4.18: the same as they are written down, without a look at the disk.
pub fn workspaces_noted() -> Vec<String> {
    fs::read_to_string(workspaces_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Keeps a workspace for later `features` queries. True when it was new.
pub fn remember_workspace(ws: &Path) -> bool {
    if crate::access::waiting() {
        return false; // the list reads as empty now: writing it would lose the others
    }
    let mut list = workspaces();
    if list.iter().any(|p| p == ws) {
        return false;
    }
    list.push(ws.to_path_buf());
    let strings: Vec<String> = list.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    let _ = fs::create_dir_all(paths::state_dir());
    let _ = fs::write(workspaces_file(), serde_json::to_string_pretty(&strings).unwrap_or_default());
    true
}

// ---------------------------------------------------------------------------
// git
// ---------------------------------------------------------------------------

/// A git binary reached directly: `/usr/bin/git` on macOS is the xcrun
/// shim, which can take long on a cold cache from a background daemon.
pub fn git_bin() -> PathBuf {
    static FOUND: Mutex<Option<PathBuf>> = Mutex::new(None);
    if let Some(p) = FOUND.lock().unwrap_or_else(|p| p.into_inner()).clone() {
        return p;
    }
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from("/Library/Developer/CommandLineTools/usr/bin/git"),
        PathBuf::from("/opt/homebrew/bin/git"),
        PathBuf::from("/usr/local/bin/git"),
    ];
    if let Ok(dev) = fs::read_to_string("/var/db/xcode_select_link").map(|s| s.trim().to_string()) {
        candidates.push(Path::new(&dev).join("usr").join("bin").join("git"));
    }
    if let Ok(link) = fs::read_link("/var/db/xcode_select_link") {
        candidates.push(link.join("usr").join("bin").join("git"));
    }
    candidates.push(PathBuf::from("/Applications/Xcode.app/Contents/Developer/usr/bin/git"));
    candidates.push(PathBuf::from("/usr/bin/git"));
    let found = candidates.into_iter().find(|p| p.is_file()).unwrap_or_else(|| PathBuf::from("git"));
    *FOUND.lock().unwrap_or_else(|p| p.into_inner()) = Some(found.clone());
    found
}

/// How long a git command may take before it counts as blocked (macOS
/// holds a process that enters a protected folder until the user answers
/// its privacy prompt).
const GIT_TIMEOUT: Duration = Duration::from_secs(8);
static GIT_BLOCKED_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// Remembers that the daemon is being held out of a folder, for a minute:
/// callers answer with the hint instead of piling up stuck threads.
pub fn mark_blocked() {
    *GIT_BLOCKED_UNTIL.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now() + Duration::from_secs(60));
}

/// True while git is known to hang for the daemon (no folder access).
pub fn git_blocked() -> bool {
    crate::access::waiting() || GIT_BLOCKED_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some_and(|until| until > Instant::now())
}

/// stdout of `git <args>` in `dir`, trimmed; None when it fails or hangs.
pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    if git_blocked() {
        return None;
    }
    let mut child = Command::new(git_bin())
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(crate::github::envs())
        .spawn()
        .ok()?;
    let started = Instant::now();
    // Most git calls end within 2 ms and one read of a workspace makes
    // hundreds: look again soon, then less and less often. A fixed 25 ms
    // made that read longer than its 12 s limit, which looks like a hang.
    let mut nap = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < GIT_TIMEOUT => {
                std::thread::sleep(nap);
                nap = (nap * 2).min(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                *GIT_BLOCKED_UNTIL.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now() + Duration::from_secs(60));
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What to tell people when git hangs for the daemon.
pub const FOLDER_ACCESS_HINT: &str = "The PC's Mewo daemon cannot read the workspace folder: macOS is waiting for you to allow it (or has denied it). Allow mewo under System Settings > Privacy & Security > Files and Folders, then try again.";

static BRANCHES: Mutex<Vec<(PathBuf, Instant, String)>> = Mutex::new(Vec::new());

/// The branch checked out in `dir` (`""` when unknown or detached), cached
/// for a few seconds since the hooks ask often.
pub fn branch_of(dir: &str) -> String {
    if dir.is_empty() {
        return String::new();
    }
    let path = PathBuf::from(dir);
    {
        let cache = BRANCHES.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, at, b)) = cache.iter().find(|(p, _, _)| *p == path) {
            if at.elapsed() < Duration::from_secs(15) {
                return b.clone();
            }
        }
    }
    let branch = git(&path, &["branch", "--show-current"]).unwrap_or_default();
    let mut cache = BRANCHES.lock().unwrap_or_else(|p| p.into_inner());
    cache.retain(|(p, at, _)| *p != path && at.elapsed() < Duration::from_secs(60));
    cache.push((path, Instant::now(), branch.clone()));
    branch
}

fn is_repo(dir: &Path) -> bool {
    // A submodule checkout has a `.git` file, a clone a `.git` folder.
    dir.join(".git").exists()
}

// ---------------------------------------------------------------------------
// apps, branches
// ---------------------------------------------------------------------------

/// The notebooks: `app-notebooks/<app>/`.
pub fn apps(ws: &Path) -> Vec<String> {
    if standalone(ws) {
        return ws.file_name().map(|n| vec![n.to_string_lossy().to_ascii_lowercase()]).unwrap_or_default();
    }
    let mut out: Vec<String> = fs::read_dir(ws.join("app-notebooks"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// `context/scripts/app-repos.conf`: app → its code repositories (`code/x`).
pub fn app_repos(ws: &Path) -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(ws.join("context").join("scripts").join("app-repos.conf")) else {
        return map;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(app) = parts.next() else { continue };
        map.insert(app.to_string(), parts.map(|r| format!("code/{r}")).collect());
    }
    map
}

/// `(app, slug, light)` of a `feature/{app}-{slug}` or `fix/{app}-{slug}`
/// branch, the app being one of the workspace's notebooks.
pub fn parse_branch(ws: &Path, branch: &str) -> Option<(String, String, bool)> {
    let (light, rest) = if let Some(r) = branch.strip_prefix("feature/") {
        (false, r)
    } else if let Some(r) = branch.strip_prefix("fix/") {
        (true, r)
    } else {
        return None;
    };
    let mut apps = apps(ws);
    apps.sort_by_key(|a| std::cmp::Reverse(a.len()));
    // One app, no notebooks: the branch is `feature/<slug>`.
    if standalone(ws) {
        let app = apps.first()?.clone();
        let slug = rest.strip_prefix(&format!("{app}-")).unwrap_or(rest);
        return (!slug.is_empty()).then(|| (app, slug.to_string(), light));
    }
    for app in apps {
        if let Some(slug) = rest.strip_prefix(&format!("{app}-")) {
            if !slug.is_empty() {
                return Some((app, slug.to_string(), light));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
pub struct GateItem {
    pub text: String,
    pub checked: bool,
}

/// A sign-off point: a checklist and the signature table under it.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Gate {
    /// `handoff1`, `handoff2`, `intake`, `staging`, `uat`, `production`,
    /// `light` (the console adds `brief`, `prd` and `spec`).
    pub id: String,
    /// The policy's letter: D, E, I, J, K, L (M, A and N for those three).
    pub checklist: String,
    pub title: String,
    /// Which step of the flow it closes (1..=12).
    pub step: u8,
    /// File, relative to the workspace.
    pub file: String,
    pub items: Vec<GateItem>,
    /// Who signs it under policy V1.5 (`signers`): the roles the flow asks.
    pub roles: Vec<String>,
    /// `{role, name, date}` for every signature the record holds, in any
    /// of its tables (an older record may name the signers of an older
    /// policy version).
    pub signatures: Vec<Value>,
    pub date: String,
    /// One of its signature tables is complete (or, with no table, every
    /// item is ticked).
    pub signed: bool,
    /// The record file exists.
    pub present: bool,
    /// v3.5: the gate was waived, not signed (a line of its section that
    /// starts with "Waived", or a signature cell that says so, e.g. "UAT
    /// waived by the CEO"): the flow passes it as it passes a signed one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub waived: bool,
    /// What the record says about the waiver, for the console and phones.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub waived_note: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PlanSession {
    pub n: u32,
    pub goal: String,
    pub level: String,
    pub tier: u8,
    pub depends_on: Vec<u32>,
    pub owner: String,
    /// The order table's status.
    pub status: String,
    pub load_first: Vec<String>,
    pub prompt: String,
    pub done_when: Vec<String>,
    pub pr: String,
    pub stopped_early: String,
    /// `code/x`, from the prompt or the plan's first repository.
    pub repo: String,
    /// Where to start the session: the repository when it is fetched, else
    /// the workspace.
    pub folder: String,
    // Live (filled by `enrich`):
    pub effective: String,
    pub note: String,
    pub running: bool,
    pub attempts: u32,
    pub live: Vec<Value>,
    pub pr_state: String,
    pub pr_url: String,
    pub pr_number: u64,
    /// The matched pull request's branch and merge time, and whether the
    /// plan itself names it (not only its title or text).
    pub pr_branch: String,
    pub pr_merged_at: String,
    pub pr_in_plan: bool,
    pub pr_draft: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Plan {
    pub file: String,
    pub prd: String,
    /// v3.8: the plan's Spec row (policy V1.5): the signed spec, or "none"
    /// with the reason.
    pub spec: String,
    pub branch: String,
    /// v4.20: the plan's "Made from" row: the branch that `branch` starts
    /// from in a code repository that does not have it yet. Empty: main.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub made_from: String,
    pub repos: Vec<String>,
    pub planned_by: String,
    pub reviewed_by: String,
    pub revised: Vec<String>,
    pub sessions: Vec<PlanSession>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Feature {
    /// `app/slug`.
    pub key: String,
    pub app: String,
    pub slug: String,
    pub branch: String,
    pub light: bool,
    pub workspace: String,
    /// `app-notebooks/app/features/slug`.
    pub dir: String,
    /// The policy's step number, 0..=12 (the spec draft, 1b, is 1).
    pub step: u8,
    pub step_label: String,
    /// v3.8 (policy V1.5): the step as the policy writes it ("0", "1",
    /// "1b", "2" … "12") and its place in `FLOW` (0..=13).
    pub step_code: String,
    pub step_index: u8,
    pub released: bool,
    pub gates: Vec<Gate>,
    pub plan: Option<Plan>,
    pub handoff_files: Vec<String>,
    /// Artifact id the console and phones read the handoff through.
    pub handoff_id: String,
    pub open_questions: u32,
    pub repos: Vec<String>,
    pub fetched_repos: Vec<String>,
    pub prd: String,
    pub prd_signed: bool,
    /// Where the PRD came from: `plan` (named in SESSION_PLAN.md),
    /// `feature` (named after the feature), `app` (the app's own PRD),
    /// `picked` (chosen for the feature, v2.2).
    pub prd_source: String,
    /// v3.8 (policy V1.5): the app owner the PRD's header names.
    pub app_owner: String,
    /// The app's App Brief, its newest version, signed from V1.0 on (step 0).
    pub brief: String,
    pub brief_signed: bool,
    /// The part spec beside the PRD, its newest version: signed from V1.0
    /// on; decided when its changelog names the decided version (or it is
    /// marked so). Step 1b ends at the decided version.
    pub spec: String,
    pub spec_signed: bool,
    pub spec_decided: bool,
    /// The part has no spec, and why: `no page` (it adds or changes no
    /// page: its PRD V1.0 is signed at the alignment review, and there is
    /// no design to prove) or `before V1.5` (its PRD V1.0 was signed
    /// earlier: it keeps its flow).
    pub spec_none: String,
    /// What the flow knows (flow.json): estimates in the PRD (step 2), the
    /// alignment review held (step 3) and the design track it recorded.
    pub estimates_done: bool,
    pub aligned: bool,
    pub design_track: String,
    /// v2.3: the design system the feature follows, from DESIGN_SYSTEM.md
    /// in its folder: `{name, repo, dir, reference, present, checked_out,
    /// glare}`. Glare, the policy's default, when there is no record.
    pub design: Value,
    pub warnings: Vec<String>,
    pub diff_files: u64,
    pub diff_additions: u64,
    pub too_big: bool,
    pub sessions_merged: u32,
    pub sessions_total: u32,
    pub updated: u64,
    /// v2.0: `{remote, ahead, behind, local}` of the feature branch in torch-main.
    pub sync: Value,
    /// v2.0: which fetched code repositories have the feature branch.
    pub branches: Vec<String>,
}

fn placeholder(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || (t.starts_with('{') && t.ends_with('}')) || t == "—"
}

fn clean(s: &str) -> String {
    let t = s.trim().trim_matches('`').trim();
    if placeholder(t) {
        String::new()
    } else {
        t.to_string()
    }
}

fn cells(line: &str) -> Vec<String> {
    let t = line.trim();
    if !t.starts_with('|') {
        return Vec::new();
    }
    t.trim_matches('|').split('|').map(|c| c.trim().to_string()).collect()
}

fn is_separator(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// Level-2 sections: `(heading, first line index, end line index)`.
fn sections(lines: &[&str]) -> Vec<(String, usize, usize)> {
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if let Some(h) = l.strip_prefix("## ") {
            if let Some(last) = out.last_mut() {
                last.2 = i;
            }
            out.push((h.trim().to_string(), i + 1, lines.len()));
        }
    }
    out
}

fn checkboxes(lines: &[&str]) -> Vec<(usize, String, bool)> {
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim_start();
        if let Some(rest) = t.strip_prefix("- [ ] ") {
            out.push((i, rest.trim().to_string(), false));
        } else if let Some(rest) = t.strip_prefix("- [x] ").or_else(|| t.strip_prefix("- [X] ")) {
            out.push((i, rest.trim().to_string(), true));
        }
    }
    out
}

/// A role as a signature table names it: "Reviewer (Mustafa.M)" is the
/// reviewer, "Role (policy V1.2 sign-off map)" the role column.
fn role_base(h: &str) -> String {
    let t = h.trim().trim_matches('*').trim();
    t.split('(').next().unwrap_or(t).trim().to_string()
}

/// A column header a signature table may have: a role of the policy, or
/// a "… by" column ("Checked by").
fn signer_header(h: &str) -> bool {
    let b = role_base(h).to_ascii_lowercase();
    ROLES.iter().any(|r| r.eq_ignore_ascii_case(&b)) || b.ends_with(" by") || b == "session owner"
}

/// One signature table of a record. Two shapes: one column per signer and
/// one row of names (`| Reviewer | Builder | Date |`), or one row per
/// signer (`| Role | Name | Date |`).
#[derive(Debug, Clone, Default)]
struct SigTable {
    /// Line of the header, of the last row.
    head_i: usize,
    end_i: usize,
    head: Vec<String>,
    vertical: bool,
    /// One column per signer: the row of names, its line, and whether
    /// that line exists (an empty template may have none).
    row: Vec<String>,
    row_i: usize,
    row_present: bool,
    /// One row per signer: `(line, cells)`.
    rows: Vec<(usize, Vec<String>)>,
}

impl SigTable {
    fn col(&self, name: &str) -> Option<usize> {
        self.head.iter().position(|h| h.eq_ignore_ascii_case(name))
    }

    /// `(role, name, date)` for each signer the table asks for.
    fn entries(&self) -> Vec<(String, String, String)> {
        let dc = self.col("date");
        if self.vertical {
            let nc = self.col("name").unwrap_or(1);
            return self
                .rows
                .iter()
                .map(|(_, c)| (role_base(c.first().map(String::as_str).unwrap_or("")), clean(c.get(nc).map(String::as_str).unwrap_or("")), dc.and_then(|d| c.get(d)).map(|d| clean(d)).unwrap_or_default()))
                .filter(|(r, _, _)| !r.is_empty())
                .collect();
        }
        let date = dc.map(|d| clean(&self.row[d])).unwrap_or_default();
        self.head.iter().enumerate().filter(|(i, _)| Some(*i) != dc).map(|(i, h)| (role_base(h), clean(&self.row[i]), date.clone())).collect()
    }

    /// Every signer named, and dated where the checklist needs it.
    fn complete(&self, dated: bool) -> bool {
        let e = self.entries();
        !e.is_empty()
            && e.iter().all(|(_, n, d)| {
                let l = n.to_ascii_lowercase();
                !n.is_empty() && !is_placeholder(&l) && !l.contains("waived") && (!dated || !d.is_empty())
            })
    }

    /// Nobody has signed it yet.
    fn blank(&self) -> bool {
        self.entries().iter().all(|(_, n, _)| n.is_empty() || is_placeholder(&n.to_ascii_lowercase()))
    }
}

/// Every signature table in `lines`: a table with a `Date` column whose
/// header names signers, or a `Role | Name | Date` table.
fn signature_tables(lines: &[&str]) -> Vec<SigTable> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let head = cells(lines[i]);
        let has_date = head.iter().any(|c| c.eq_ignore_ascii_case("date"));
        if head.is_empty() || !has_date || !is_separator(lines.get(i + 1).copied().unwrap_or("")) {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        let mut body: Vec<(usize, Vec<String>)> = Vec::new();
        while j < lines.len() && lines[j].trim_start().starts_with('|') {
            body.push((j, cells(lines[j])));
            j += 1;
        }
        let end_i = j.saturating_sub(1).max(i + 1);
        let vertical = head[0].trim().to_ascii_lowercase().starts_with("role") && head.iter().any(|h| h.eq_ignore_ascii_case("name"));
        if vertical {
            out.push(SigTable { head_i: i, end_i, head, vertical, rows: body, ..SigTable::default() });
        } else if head.iter().filter(|h| !h.eq_ignore_ascii_case("date")).all(|h| signer_header(h)) {
            let first = body.first().filter(|(_, c)| !c.is_empty() && c.len() <= head.len());
            let mut row = first.map(|(_, c)| c.clone()).unwrap_or_default();
            while row.len() < head.len() {
                row.push(String::new());
            }
            out.push(SigTable { head_i: i, end_i, row_i: i + 2, row_present: first.is_some(), head, row, ..SigTable::default() });
        }
        i = j.max(i + 2);
    }
    out
}

fn gate_from(lines: &[&str], id: &str, checklist: &str, title: &str, step: u8, file: &str, present: bool) -> Gate {
    let items: Vec<GateItem> = checkboxes(lines)
        .into_iter()
        .map(|(_, text, checked)| GateItem { text, checked })
        .collect();
    let mut gate = Gate {
        id: id.to_string(),
        checklist: checklist.to_string(),
        title: title.to_string(),
        step,
        file: file.to_string(),
        items,
        present,
        ..Gate::default()
    };
    // v3.5: a waiver written into the section ("**Waived by the CEO on …**").
    for l in lines {
        let t = l.trim().trim_start_matches(['>', '*', '_', ' ']).trim();
        if t.to_ascii_lowercase().starts_with("waived") && !t.starts_with('|') {
            gate.waived = true;
            gate.waived_note = clean(&t.replace("**", "").replace("__", ""));
            break;
        }
    }
    // Who signs it is the policy's (V1.5); the record's tables say who did.
    gate.roles = signers(id).iter().map(|r| r.to_string()).collect();
    let tables = signature_tables(lines);
    if tables.is_empty() {
        gate.signed = present && !gate.items.is_empty() && gate.items.iter().all(|i| i.checked);
        return gate;
    }
    for t in &tables {
        for (role, name, date) in t.entries() {
            let lower = name.to_ascii_lowercase();
            if lower.contains("waived") {
                // "Not signed: UAT waived by the CEO": a waiver, not a signature.
                gate.waived = true;
                if gate.waived_note.is_empty() {
                    gate.waived_note = name.clone();
                }
            } else if !name.is_empty() && !is_placeholder(&lower) {
                if gate.date.is_empty() {
                    gate.date = date.clone();
                }
                if !gate.signatures.iter().any(|s| s.get("role").and_then(Value::as_str).map(|r| r.eq_ignore_ascii_case(&role)).unwrap_or(false)) {
                    gate.signatures.push(json!({"role": role, "name": name, "date": date}));
                }
            }
        }
    }
    // A sign-off of staging, UAT or production (Checklists I, J, K) is dated.
    let dated = matches!(checklist, "I" | "J" | "K");
    gate.signed = tables.iter().any(|t| t.complete(dated));
    gate
}

/// v3.5: a signature cell that only says when or whether someone will sign
/// ("After the post-staging check", "Pending", "Not signed"), not who did.
fn is_placeholder(lower: &str) -> bool {
    ["not signed", "after ", "pending", "to be signed", "tbd", "{"].iter().any(|p| lower.starts_with(p))
}

fn read_lines(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// `RELEASE.md`: staging (I), UAT (J), production (K).
fn release_gates(dir: &Path, rel: &str) -> Vec<Gate> {
    let path = dir.join("RELEASE.md");
    let text = read_lines(&path).unwrap_or_default();
    let present = !text.is_empty();
    let lines: Vec<&str> = text.lines().collect();
    let secs = sections(&lines);
    let find = |needle: &str| -> Vec<&str> {
        secs.iter()
            .find(|(h, _, _)| h.to_ascii_lowercase().starts_with(needle))
            .map(|(_, a, b)| lines[*a..*b].to_vec())
            .unwrap_or_default()
    };
    let file = format!("{rel}/RELEASE.md");
    vec![
        gate_from(&find("staging"), "staging", "I", "Staging sign-off", 10, &file, present),
        gate_from(&find("uat"), "uat", "J", "UAT sign-off", 11, &file, present),
        gate_from(&find("production"), "production", "K", "Production release", 12, &file, present),
    ]
}

/// `HANDOFF_CHECKLIST.md`: part 1, part 2 (D) and intake (E).
fn handoff_gates(dir: &Path, rel: &str) -> Vec<Gate> {
    let path = dir.join("HANDOFF_CHECKLIST.md");
    let text = read_lines(&path).unwrap_or_default();
    let present = !text.is_empty();
    let lines: Vec<&str> = text.lines().collect();
    let secs = sections(&lines);
    let find = |needle: &str| -> Vec<&str> {
        secs.iter()
            .find(|(h, _, _)| h.to_ascii_lowercase().starts_with(needle))
            .map(|(_, a, b)| lines[*a..*b].to_vec())
            .unwrap_or_default()
    };
    let file = format!("{rel}/HANDOFF_CHECKLIST.md");
    // Part 1 has no table of its own in the template: it counts as signed
    // once its items are ticked (gate_from, with no table).
    let part1 = gate_from(&find("part 1"), "handoff1", "D", "Design proven", 5, &file, present);
    vec![
        part1,
        gate_from(&find("part 2"), "handoff2", "D", "Handoff session", 6, &file, present),
        gate_from(&find("intake"), "intake", "E", "Handoff intake", 7, &file, present),
    ]
}

/// `LIGHT_PATH.md`: Checklist L.
fn light_gate(dir: &Path, rel: &str) -> Gate {
    let path = dir.join("LIGHT_PATH.md");
    let text = read_lines(&path).unwrap_or_default();
    let present = !text.is_empty();
    let lines: Vec<&str> = text.lines().collect();
    gate_from(&lines, "light", "L", "Light-path record", 12, &format!("{rel}/LIGHT_PATH.md"), present)
}

fn field_value(lines: &[&str], i: usize, key: &str) -> Option<String> {
    let l = lines[i].trim();
    let rest = l.strip_prefix(&format!("**{key}:**"))?;
    Some(rest.trim().to_string())
}

/// Bulleted lines right after line `i` (`- …`), until a blank line or the
/// next field.
fn list_after(lines: &[&str], i: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut j = i + 1;
    while j < lines.len() {
        let t = lines[j].trim();
        if t.starts_with("- ") {
            let v = clean(&t[2..]);
            if !v.is_empty() {
                out.push(v);
            }
        } else if t.is_empty() && out.is_empty() {
            // allow one blank line before the list
        } else if t.is_empty() || t.starts_with("**") || t.starts_with("## ") {
            break;
        }
        j += 1;
    }
    out
}

/// The fenced block after line `i`.
fn fence_after(lines: &[&str], i: usize) -> String {
    let mut j = i + 1;
    while j < lines.len() && !lines[j].trim_start().starts_with("```") {
        if lines[j].trim().starts_with("**") || lines[j].starts_with("## ") {
            return String::new();
        }
        j += 1;
    }
    let mut out = Vec::new();
    j += 1;
    while j < lines.len() && !lines[j].trim_start().starts_with("```") {
        out.push(lines[j]);
        j += 1;
    }
    let text = out.join("\n").trim().to_string();
    if placeholder(&text) {
        String::new()
    } else {
        text
    }
}

/// Session numbers in a "Depends on" cell: `1, 2`, `11 to 17` (a range,
/// also `11-17` and `11–17`), `none`. A note after `;` or after the first
/// sentence (`none. Reads: R7, R8`), references to open questions
/// (`OQ 28`) and numbers glued to a letter (`R7`, a DEPENDENCIES row) are
/// not sessions; `S7` is.
fn parse_depends(s: &str) -> Vec<u32> {
    let s = s.split(';').next().unwrap_or("");
    let s = s.split(". ").next().unwrap_or("");
    let lower = s.to_ascii_lowercase();
    let mut out: Vec<u32> = Vec::new();
    let mut i = 0;
    let b = lower.as_bytes();
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            // `OQ 28`, `question 28`, `#28` in prose: an open question, not a session.
            let before = lower[..start].trim_end();
            if before.ends_with("oq") || before.ends_with("question") || before.ends_with("questions") {
                continue;
            }
            // `R7`, `P5`, `L118`: a row, a decision or a PRD line, not a session.
            if lower[..start].chars().last().is_some_and(|p| p.is_alphabetic() && p != 's') {
                continue;
            }
            let Ok(n) = lower[start..i].parse::<u32>() else { continue };
            // A range: `11 to 17`, `11-17`, `11–17`.
            let rest = lower[i..].trim_start();
            let range = ["to ", "-", "–", "—"].iter().find_map(|sep| rest.strip_prefix(sep)).map(|r| r.trim_start());
            if let Some(r) = range {
                let digits: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(m) = digits.parse::<u32>() {
                    if m >= n && m - n <= 40 {
                        out.extend(n..=m);
                        // Skip past the range's end.
                        let consumed = lower[i..].len() - rest.len() + (rest.len() - r.len()) + digits.len();
                        i += consumed;
                        continue;
                    }
                }
            }
            out.push(n);
        } else {
            i += 1;
        }
    }
    out.dedup();
    out
}

fn repo_in(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(i) = rest.find("code/") {
        let tail = &rest[i + 5..];
        let name: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        // "Work in code/x." ends a sentence: the full stop is not the name's.
        let name = name.trim_end_matches('.');
        if !name.is_empty() && name != "README.md" {
            return Some(format!("code/{name}"));
        }
        rest = &rest[i + 5..];
    }
    None
}

/// What tells one content of a file from another without reading it: when it
/// was written, its size, and which file it is (one moved over it is new).
pub type Stamp = (SystemTime, u64, u64);

pub fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len(), m.ino()))
}

/// The plans as last parsed, by workspace and feature folder.
type Plans = HashMap<(PathBuf, PathBuf, String), (Stamp, Plan)>;
static PLANS: Mutex<Option<Plans>> = Mutex::new(None);

/// `SESSION_PLAN.md`, parsed again when the file changed.
pub fn parse_plan(ws: &Path, dir: &Path, rel: &str) -> Option<Plan> {
    let path = dir.join("SESSION_PLAN.md");
    let key = (ws.to_path_buf(), dir.to_path_buf(), rel.to_string());
    // Looked at before the read: a change in between is seen the next time.
    let Some(stamp) = stamp(&path) else {
        PLANS.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).remove(&key);
        return None;
    };
    let kept = PLANS.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(&key)).filter(|(s, _)| *s == stamp).map(|(_, p)| p.clone());
    let mut plan = match kept {
        Some(plan) => plan,
        None => {
            let plan = read_plan(&path, rel)?;
            PLANS.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(key, (stamp, plan.clone()));
            plan
        }
    };
    // Not of the plan's text: a repository may be checked out, or go, at any time.
    for s in &mut plan.sessions {
        let repo_dir = ws.join(&s.repo);
        s.folder = if !s.repo.is_empty() && is_repo(&repo_dir) {
            repo_dir.to_string_lossy().into_owned()
        } else {
            ws.to_string_lossy().into_owned()
        };
    }
    Some(plan)
}

/// The branch a row of the plan begins with: "`feature/x`, the same name in…".
fn branch_in(val: &str) -> String {
    val.split_whitespace().next().unwrap_or("").trim_end_matches([';', ',', '.', ':']).trim_matches('`').to_string()
}

/// The plan as its file says it; `parse_plan` adds each session's folder.
fn read_plan(path: &Path, rel: &str) -> Option<Plan> {
    let text = read_lines(path)?;
    let lines: Vec<&str> = text.lines().collect();
    let mut plan = Plan { file: format!("{rel}/SESSION_PLAN.md"), ..Plan::default() };
    let secs = sections(&lines);
    let head_end = secs.first().map(|(_, a, _)| a.saturating_sub(1)).unwrap_or(lines.len());
    for l in &lines[..head_end] {
        let t = l.trim();
        if let Some(r) = t.strip_prefix("Revised ") {
            plan.revised.push(r.trim().to_string());
        }
        let c = cells(l);
        if c.len() >= 2 {
            let key = c[0].to_ascii_lowercase();
            let val = clean(&c[1]);
            match key.as_str() {
                "prd" => plan.prd = val.split_whitespace().next().unwrap_or("").trim_matches('`').to_string(),
                "spec" => plan.spec = val.clone(),
                "branch" => plan.branch = branch_in(&val),
                "made from" => plan.made_from = branch_in(&val),
                "code repositories" => {
                    let mut seen = HashSet::new();
                    let mut rest = c[1].as_str();
                    while let Some(r) = repo_in(rest) {
                        let i = rest.find(&r).unwrap_or(0) + r.len();
                        if seen.insert(r.clone()) {
                            plan.repos.push(r);
                        }
                        rest = &rest[i..];
                    }
                }
                "planned by" => plan.planned_by = val,
                "reviewed by tech lead" => plan.reviewed_by = val,
                _ => {}
            }
        }
    }
    // The order table, by its header. The template's columns are
    // `# | Session | Level | Tier | Depends on | Owner | Status`; a plan may
    // add one (Repository) or reorder them, so the header decides.
    let mut order: HashMap<u32, (String, String, u8, Vec<u32>, String, String, String)> = HashMap::new();
    if let Some((_, a, b)) = secs.iter().find(|(h, _, _)| h.eq_ignore_ascii_case("order")) {
        let mut col: HashMap<&str, usize> = HashMap::new();
        // Only a table headed `#` lists sessions. Another table in the
        // section (a plan's "Running sessions in parallel", numbered by
        // wave) would otherwise overwrite sessions 1, 2, 3… with its rows.
        let mut session_table = true;
        for l in &lines[*a..*b] {
            let c = cells(l);
            if c.len() < 4 || is_separator(l) {
                continue;
            }
            if c[0].parse::<u32>().is_err() {
                session_table = c.iter().any(|h| h.trim() == "#");
                if session_table {
                    col.clear();
                    for (i, h) in c.iter().enumerate() {
                        let h = h.trim().to_ascii_lowercase();
                        let key = if h == "session" || h == "goal" {
                            "goal"
                        } else if h == "level" {
                            "level"
                        } else if h.starts_with("repo") {
                            "repo"
                        } else if h == "tier" {
                            "tier"
                        } else if h.starts_with("depend") || h == "after" || h == "needs" {
                            "depends"
                        } else if h == "owner" || h == "dev" || h == "developer" {
                            "owner"
                        } else if h == "status" {
                            "status"
                        } else {
                            continue;
                        };
                        col.entry(key).or_insert(i);
                    }
                }
                continue;
            }
            if !session_table {
                continue;
            }
            let Ok(n) = c[0].parse::<u32>() else { continue };
            let pick = |key: &str, default: usize| -> String {
                let i = if col.is_empty() { Some(default) } else { col.get(key).copied() };
                i.and_then(|i| c.get(i)).map(|s| s.to_string()).unwrap_or_default()
            };
            let tier = pick("tier", 3).trim().chars().find(|ch| ch.is_ascii_digit()).and_then(|ch| ch.to_digit(10)).unwrap_or(0) as u8;
            let deps: Vec<u32> = parse_depends(&pick("depends", 4)).into_iter().filter(|d| *d != n).collect();
            order.insert(n, (clean(&pick("goal", 1)), clean(&pick("level", 2)), tier, deps, clean(&pick("owner", 5)), clean(&pick("status", 6)), clean(&pick("repo", usize::MAX))));
        }
    }
    let mut sessions = Vec::new();
    for (h, a, b) in &secs {
        let Some(rest) = h.strip_prefix("Session ") else { continue };
        let (num, goal) = rest.split_once(':').unwrap_or((rest, ""));
        let Ok(n) = num.trim().parse::<u32>() else { continue };
        let body = &lines[*a..*b];
        let mut s = PlanSession { n, goal: clean(goal), ..PlanSession::default() };
        if let Some((g, level, tier, dep, owner, status, _)) = order.get(&n) {
            if s.goal.is_empty() {
                s.goal = g.clone();
            }
            s.level = level.clone();
            s.tier = *tier;
            s.depends_on = dep.clone();
            s.owner = owner.clone();
            s.status = status.clone();
        }
        for (i, _) in body.iter().enumerate() {
            if let Some(v) = field_value(body, i, "Level and tier") {
                let v = clean(&v);
                if !v.is_empty() {
                    let (level, tier) = v.split_once(',').unwrap_or((&v, ""));
                    if s.level.is_empty() {
                        s.level = level.trim().to_string();
                    }
                    if s.tier == 0 {
                        s.tier = tier.chars().find(|c| c.is_ascii_digit()).and_then(|c| c.to_digit(10)).unwrap_or(0) as u8;
                    }
                }
            } else if field_value(body, i, "Load first").is_some() {
                s.load_first = list_after(body, i);
            } else if field_value(body, i, "Prompt").is_some() {
                s.prompt = fence_after(body, i);
            } else if field_value(body, i, "Done when").is_some() {
                s.done_when = list_after(body, i);
            } else if let Some(v) = field_value(body, i, "Depends on") {
                if s.depends_on.is_empty() && !placeholder(&v) {
                    s.depends_on = parse_depends(&v).into_iter().filter(|d| *d != n).collect();
                }
            } else if let Some(v) = field_value(body, i, "Pull request") {
                s.pr = clean(&v);
            } else if let Some(v) = field_value(body, i, "Stopped early") {
                let v = clean(&v);
                if !v.starts_with("(Remove") {
                    s.stopped_early = v;
                }
            }
        }
        // The order table's Repository column wins, then the repositories the
        // prompt names, then the plan's first.
        let listed = order.get(&n).map(|t| t.6.clone()).filter(|r| !r.is_empty()).map(|r| if r.starts_with("code/") { r } else { format!("code/{r}") });
        let mentioned = s.load_first.iter().chain(std::iter::once(&s.prompt)).find_map(|t| repo_in(t));
        s.repo = listed.or(mentioned).or_else(|| plan.repos.first().cloned()).unwrap_or_default();
        if s.status.is_empty() {
            s.status = "Not started".to_string();
        }
        sessions.push(s);
    }
    sessions.sort_by_key(|s| s.n);
    plan.sessions = sessions;
    Some(plan)
}

fn mtime(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The app's display name: its notebook's first heading (`# Contact
/// Center`), else the slug.
pub fn app_display(ws: &Path, app: &str) -> String {
    let text = fs::read_to_string(notebook(ws, app).join("CLAUDE.md")).unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| app.to_string())
}

/// The feature's PRD: `(path, major, minor, source)`. The one the plan
/// names, else the newest named after the feature
/// (`{App}_{Feature}_PRD_V…`), else the app's own (`{App}_App_PRD_V…`),
/// since a full-app PRD covers its features (policy 5.2).
pub fn prd_file(ws: &Path, app: &str, slug: &str, named: &str, pick: &str) -> Option<(PathBuf, u32, u32, &'static str)> {
    prd_among(&all_prds(&product_docs(ws)), ws, app, slug, named, pick)
}

/// `prd_file` for what is shown, among the documents seen in the last seconds:
/// a list of features asks for each of them. What signs or records reads anew.
pub fn prd_file_seen(ws: &Path, app: &str, slug: &str, named: &str, pick: &str) -> Option<PathBuf> {
    let seen = DOCS.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|(p, at, _)| p == ws && at.elapsed() < SEEN).map(|(_, _, prds)| prds.clone());
    let among = |prds: &[Prd]| prd_among(prds, ws, app, slug, named, pick).map(|(p, _, _, _)| p);
    match seen.map(|prds| among(&prds)) {
        // One that is gone since: look again.
        Some(found) if found.as_ref().is_none_or(|p| p.is_file()) => found,
        _ => among(&see_docs(ws, &product_docs(ws))),
    }
}

const SEEN: Duration = Duration::from_secs(3);
type SeenPrds = std::sync::Arc<Vec<Prd>>;
static DOCS: Mutex<Vec<(PathBuf, Instant, SeenPrds)>> = Mutex::new(Vec::new());

/// The PRDs among documents just read, kept for `prd_file_seen`.
fn see_docs(ws: &Path, docs: &[PathBuf]) -> SeenPrds {
    let prds = SeenPrds::new(all_prds(docs));
    let mut seen = DOCS.lock().unwrap_or_else(|p| p.into_inner());
    seen.retain(|(p, _, _)| p != ws);
    seen.push((ws.to_path_buf(), Instant::now(), prds.clone()));
    prds
}

/// `prd_file` among PRDs already read (`all_prds`).
fn prd_among(all: &[Prd], ws: &Path, app: &str, slug: &str, named: &str, pick: &str) -> Option<(PathBuf, u32, u32, &'static str)> {
    // v2.2: the family the feature was pointed at, its newest version.
    let pick_l = pick.trim().to_ascii_lowercase();
    if !pick_l.is_empty() {
        let needle = format!("{pick_l}_prd_v");
        if let Some((p, _, a, b, _)) = all.iter().find(|(_, n, _, _, _)| n.starts_with(&needle)) {
            return Some((p.clone(), *a, *b, "picked"));
        }
    }
    let named_l = named.trim().trim_matches('`').to_ascii_lowercase();
    if !named_l.is_empty() {
        if let Some((p, _, a, b, _)) = all.iter().find(|(_, n, _, _, _)| *n == named_l) {
            return Some((p.clone(), *a, *b, "plan"));
        }
    }
    let feature_needle = format!("_{}_prd_v", slug.to_ascii_lowercase().replace('-', "_"));
    if let Some((p, _, a, b, _)) = all.iter().find(|(_, n, _, _, _)| n.contains(&feature_needle)) {
        return Some((p.clone(), *a, *b, "feature"));
    }
    let app_needle = format!("{}_app_prd_v", app_display(ws, app).to_ascii_lowercase().replace(' ', "_").replace('&', "and"));
    if let Some((p, _, a, b, _)) = all.iter().find(|(_, n, _, _, _)| n.contains(&app_needle)) {
        return Some((p.clone(), *a, *b, "app"));
    }
    None
}

/// A PRD (or a spec, or a Brief) is signed from V1.0 on, or at any version
/// when its header says so (`| Status | Signed |`, Approved or Released).
pub fn prd_signed(path: &Path, major: u32) -> bool {
    if major >= 1 {
        return true;
    }
    let text = read_lines(path).unwrap_or_default();
    text.lines().take(40).any(|l| {
        let c = cells(l);
        c.len() >= 2 && c[0].trim().eq_ignore_ascii_case("status") && {
            let v = c[1].trim().trim_matches('*').to_ascii_lowercase();
            v.starts_with("signed") || v.starts_with("approved") || v.starts_with("released")
        }
    })
}

/// `(major, minor, patch rank)` of a versioned file name after `marker`
/// (`_prd_v`, `_spec_v`, `_brief_v`), lowercased; None when it has none.
pub(crate) fn doc_version(name: &str, marker: &str) -> Option<(u32, u32, u32)> {
    let ver = name.rsplit(marker).next()?.trim_end_matches(".md");
    if !name.contains(marker) || !ver.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let mut it = ver.split('.');
    let major: u32 = it.next().and_then(|s| s.parse().ok())?;
    let minor: u32 = it.next().and_then(|s| s.split('_').next()).and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch: u32 = it.next().and_then(|s| s.split('_').next()).and_then(|s| s.parse().ok()).map(|p: u32| if ver.contains('_') { p * 2 } else { p * 2 + 1 }).unwrap_or(1);
    // A working copy (`…_V1.0_draft.md`) ranks below the file itself.
    let patch = if ver.contains('_') { patch.saturating_sub(1) } else { patch };
    Some((major, minor, patch))
}

/// The newest `…{marker}{version}.md` in `dir` (not below it) whose
/// lowercased name starts with `prefix`: `(path, major)`.
fn newest_in(dir: &Path, prefix: &str, marker: &str) -> Option<(PathBuf, u32)> {
    let rd = fs::read_dir(dir).ok()?;
    let mut best: Option<((u32, u32, u32), PathBuf)> = None;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.ends_with(".md") || !name.starts_with(prefix) || name.contains("_draft") {
            continue;
        }
        let Some(v) = doc_version(&name, marker) else { continue };
        if best.as_ref().map(|(b, _)| v > *b).unwrap_or(true) {
            best = Some((v, e.path()));
        }
    }
    best.map(|((major, _, _), p)| (p, major))
}

/// v3.8: the app's App Brief (policy V1.5 section 5.0): the newest
/// `{App}_Brief_V….md` in the `Brief/` folder beside the PRD's `PRD/`
/// folder, else one named after the app anywhere under torch-product.
pub fn brief_file(ws: &Path, app: &str, prd: Option<&Path>) -> Option<(PathBuf, u32)> {
    brief_among(&product_docs(ws), ws, app, prd)
}

/// `brief_file` among documents already read (`product_docs`).
fn brief_among(docs: &[PathBuf], ws: &Path, app: &str, prd: Option<&Path>) -> Option<(PathBuf, u32)> {
    if let Some(dir) = prd.and_then(|p| p.parent()).and_then(|d| d.parent()).map(|d| d.join("Brief")) {
        if let Some(found) = newest_in(&dir, "", "_brief_v") {
            return Some(found);
        }
    }
    let app_l = app_display(ws, app).to_ascii_lowercase().replace(' ', "_").replace('&', "and");
    let needle = format!("{app_l}_brief_v");
    let mut best: Option<((u32, u32, u32), PathBuf)> = None;
    for path in docs {
        let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if !name.starts_with(&needle) || name.contains("_draft") || path.components().any(|c| c.as_os_str() == "Working") {
            continue;
        }
        if let Some(v) = doc_version(&name, "_brief_v") {
            if best.as_ref().map(|(b, _)| v > *b).unwrap_or(true) {
                best = Some((v, path.clone()));
            }
        }
    }
    best.map(|((major, _, _), p)| (p, major))
}

/// v3.8: the part spec beside a PRD (policy V1.5 section 5.6): the newest
/// `{App}_{Part}_SPEC_V….md` in the PRD's own folder, the same family as
/// the PRD (the file name before `_PRD_V`).
pub fn spec_file(prd: &Path) -> Option<(PathBuf, u32)> {
    let name = prd.file_name()?.to_string_lossy().to_ascii_lowercase();
    let stem = &name[..name.find("_prd_v")?];
    newest_in(prd.parent()?, &format!("{stem}_spec_v"), "_spec_v")
}

/// The spec's changelog names its decided version (policy V1.5 5.6: the
/// one estimates, the alignment review and design start from).
fn spec_says_decided(path: &Path) -> bool {
    read_lines(path).map(|t| t.lines().any(|l| l.trim_start().starts_with('|') && l.to_ascii_lowercase().contains("decided version"))).unwrap_or(false)
}

/// What a PRD says that the flow reads: its app owner (header), that its
/// part adds or changes no page (so it has no spec), and the design track
/// the alignment review recorded.
fn prd_facts(path: &Path) -> (String, bool, String) {
    let text = read_lines(path).unwrap_or_default();
    let mut owner = String::new();
    for l in text.lines().take(40) {
        let c = cells(l);
        if c.len() >= 2 && c[0].trim().trim_matches('*').eq_ignore_ascii_case("app owner") {
            owner = clean(&c[1]);
            break;
        }
    }
    let lower = text.to_ascii_lowercase();
    let no_page = ["adds or changes no page", "adds no page and changes no page", "has no part spec", "no spec (policy v1.5"].iter().any(|p| lower.contains(p));
    let mut track = String::new();
    for l in text.lines() {
        let ll = l.to_ascii_lowercase();
        if !ll.contains("design track") {
            continue;
        }
        if ll.contains("with figma") {
            track = "Claude Design with Figma".to_string();
            break;
        }
        if ll.contains("claude design only") {
            track = "Claude Design only".to_string();
            break;
        }
    }
    (owner, no_page, track)
}

/// Every `.md` under torch-product. Walking that folder is thousands of
/// file reads: a caller with many features reads it once for all of them.
fn product_docs(ws: &Path) -> Vec<PathBuf> {
    let mut docs = Vec::new();
    walk_prds(&product_dir(ws), 0, &mut |path| docs.push(path.to_path_buf()));
    docs
}

/// A PRD: `(path, lowercased name, major, minor, patch rank)`.
type Prd = (PathBuf, String, u32, u32, u32);

/// Every `…_PRD_V….md` among the documents, newest first.
fn all_prds(docs: &[PathBuf]) -> Vec<Prd> {
    let mut all: Vec<Prd> = Vec::new();
    for path in docs {
        let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if !name.contains("_prd_v") {
            continue;
        }
        let ver = name.rsplit("_prd_v").next().unwrap_or("").trim_end_matches(".md");
        let mut it = ver.split('.');
        let major: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        // A third number when there is one; a suffix like `_delta` ranks below the plain file.
        let patch: u32 = it.next().and_then(|s| s.split('_').next()).and_then(|s| s.parse().ok()).map(|p: u32| if ver.contains('_') { p * 2 } else { p * 2 + 1 }).unwrap_or(1);
        all.push((path.clone(), name, major, minor, patch));
    }
    all.sort_by_key(|(_, _, a, b, c)| std::cmp::Reverse((*a, *b, *c)));
    all
}

/// v2.2: the PRD families of the workspace (the part of the file name
/// before `_PRD_V`), the newest version of each, the app's own first.
pub fn prd_choices(ws: &Path, app: &str, pick: &str) -> Vec<Value> {
    let app_l = app_display(ws, app).to_ascii_lowercase().replace(' ', "_").replace('&', "and");
    let pick_l = pick.trim().to_ascii_lowercase();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for (p, n, a, _, _) in all_prds(&product_docs(ws)) {
        let Some(i) = n.find("_prd_v") else { continue };
        if !seen.insert(n[..i].to_string()) {
            continue;
        }
        let file = p.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
        let stem = file.get(..i).unwrap_or(&file).to_string();
        let version = n[i + "_prd_v".len()..].trim_end_matches(".md").to_ascii_uppercase();
        let folder = p.parent().and_then(|d| d.strip_prefix(ws).ok()).map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
        out.push(json!({
            "stem": stem,
            "display": stem.replace('_', " "),
            "file": file,
            "folder": folder,
            "version": format!("V{version}"),
            "signed": prd_signed(&p, a),
            "app": n[..i].starts_with(&app_l),
            "current": !pick_l.is_empty() && n[..i] == pick_l,
        }));
    }
    out.sort_by_key(|v| !v["app"].as_bool().unwrap_or(false));
    out
}

/// v4.20: the first folder of the workspace, when `ws` is a second one that
/// `git worktree add` made (release 2 beside release 1). There git leaves the
/// folders of the code repositories empty.
pub fn main_checkout(ws: &Path) -> Option<PathBuf> {
    // A clone has a `.git` folder; only a worktree's git folder has `commondir`.
    let link = fs::read_to_string(ws.join(".git")).ok()?;
    let dir = ws.join(link.trim().strip_prefix("gitdir:")?.trim());
    let common = dir.join(fs::read_to_string(dir.join("commondir")).ok()?.trim()).canonicalize().ok()?;
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
}

/// The code repository `repo_rel` ready for a session that works on `branch`.
/// `from`: the plan's "Made from" row. Returns what it did.
pub fn ready_repo(ws: &Path, repo_rel: &str, branch: &str, from: &str) -> Result<String, String> {
    match main_checkout(ws) {
        Some(first) => link_repo(ws, &first, repo_rel, branch, from),
        None => prepare_repo(&ws.join(repo_rel), branch, from),
    }
}

pub const READY: &str = "already on the branch";

/// What a feature branch that does not exist yet starts from: the branch the
/// plan names, else main (policy 7.2). Never main in silence for a branch that
/// looks like the next release of another one ("…-2" beside "…").
fn start_point(has: &dyn Fn(&str) -> bool, repo: &str, branch: &str, from: &str) -> Result<String, String> {
    if !from.is_empty() {
        return [format!("origin/{from}"), from.to_string()].into_iter().find(|b| has(b)).ok_or_else(|| format!("the plan says that {branch} is made from {from}, and {repo} has no such branch"));
    }
    if let Some((stem, _)) = branch.rsplit_once('-').filter(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())) {
        if has(&format!("origin/{stem}")) || has(&format!("refs/heads/{stem}")) {
            return Err(format!("{repo} does not have {branch} yet, and it has {stem}. Say in SESSION_PLAN.md which branch it starts from, in a row under Branch: | Made from | `{stem}` | (or `main`)"));
        }
    }
    ["origin/main", "main", "origin/master", "master"].into_iter().find(|b| has(b)).map(str::to_string).ok_or_else(|| format!("{repo} has no main branch to branch from"))
}

/// The repository in a second folder of the workspace: a worktree of the one
/// in the first folder, whose files and branch stay as they are. It stands on
/// no branch, so a session's own worktree can switch to the feature branch.
fn link_repo(ws: &Path, first: &Path, repo_rel: &str, branch: &str, from: &str) -> Result<String, String> {
    let repo = ws.join(repo_rel);
    let linked = is_repo(&repo);
    let source = if linked { repo.clone() } else { first.join(repo_rel) };
    if !is_repo(&source) {
        return Err(format!("{repo_rel} is not fetched in {}", first.display()));
    }
    let g = |args: &[&str], secs: u64| git_now(&source, args, secs);
    let has = |b: &str| g(&["rev-parse", "--verify", "--quiet", &format!("{b}^{{commit}}")], 20).is_some();
    let (local, remote) = (format!("refs/heads/{branch}"), format!("refs/remotes/origin/{branch}"));
    let origin = g(&["remote", "get-url", "origin"], 20).is_some();
    let fetched = !origin || g(&["fetch", "--quiet", "origin"], 60).is_some();
    let mut did = Vec::new();
    if !has(&local) {
        let start = if has(&remote) {
            remote.clone()
        } else if !fetched {
            // It may be there: a second one of the same name must not be made.
            return Err(format!("could not reach GitHub to see whether {repo_rel} has {branch}"));
        } else {
            let start = start_point(&has, repo_rel, branch, from)?;
            did.push(format!("created {branch} from {start}"));
            start
        };
        g(&["branch", "--no-track", branch, &start], 20).ok_or_else(|| format!("could not create {branch} in {repo_rel}"))?;
    }
    if origin && !has(&remote) && g(&["push", "--quiet", "-u", "origin", branch], 90).is_none() {
        did.push("the push failed, so the pull request will need it pushed".to_string());
    }
    if !linked {
        // Finder's own file would make the empty folder a full one.
        let _ = fs::remove_file(repo.join(".DS_Store"));
        let at = if has(&remote) { &remote } else { &local };
        g(&["worktree", "add", "--quiet", "--detach", &repo.to_string_lossy(), at], 120).ok_or_else(|| format!("could not make {} from {}", repo.display(), source.display()))?;
        did.push(format!("a folder of its own beside {}", source.display()));
        invalidate();
    }
    forget_refs(Some(&repo));
    Ok(if did.is_empty() { READY.to_string() } else { did.join("; ") })
}

/// v2.6: a code repository ready for a session of the feature: on the
/// feature branch, made from `from` or main and pushed when it did not exist
/// (policy 7.2, as new-feature.sh does). Refuses a dirty working tree
/// that is not on the branch. Returns what it did.
pub fn prepare_repo(repo: &Path, branch: &str, from: &str) -> Result<String, String> {
    if !is_repo(repo) {
        return Err(format!("{} is not a git repository", repo.display()));
    }
    // These run on their own clock: the daemon's "git is blocked" marker
    // (set when some other call hung) must not read as a dirty tree.
    let g = |args: &[&str], secs: u64| git_now(repo, args, secs);
    let on = g(&["branch", "--show-current"], 20).ok_or_else(|| format!("git did not answer in {}", repo.display()))?;
    if on == branch {
        return Ok(READY.to_string());
    }
    let status = g(&["status", "--porcelain", "--untracked-files=no"], 40).ok_or_else(|| format!("git status did not answer in {}", repo.display()))?;
    if !status.trim().is_empty() {
        return Err(format!("{} has uncommitted changes on '{}'; commit or stash them so the session can switch to {branch}", repo.display(), if on.is_empty() { "a detached HEAD" } else { &on }));
    }
    let _ = g(&["fetch", "--quiet", "origin"], 60);
    let local = g(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")], 20).is_some();
    let remote = g(&["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")], 20).is_some();
    if local {
        g(&["switch", "--quiet", branch], 40).ok_or_else(|| format!("could not switch {} to {branch}", repo.display()))?;
        if remote {
            let _ = g(&["pull", "--quiet", "--ff-only"], 60);
        }
        return Ok("switched to the branch".to_string());
    }
    if remote {
        g(&["switch", "--quiet", "--track", "-c", branch, &format!("origin/{branch}")], 40).ok_or_else(|| format!("could not check out origin/{branch} in {}", repo.display()))?;
        return Ok("checked out the branch from origin".to_string());
    }
    let base = start_point(&|b| g(&["rev-parse", "--verify", "--quiet", &format!("{b}^{{commit}}")], 20).is_some(), &repo.display().to_string(), branch, from)?;
    g(&["switch", "--quiet", "--no-track", "-c", branch, &base], 40).ok_or_else(|| format!("could not create {branch} in {}", repo.display()))?;
    if g(&["remote", "get-url", "origin"], 20).is_some() {
        if g(&["push", "--quiet", "-u", "origin", branch], 90).is_none() {
            return Ok(format!("created the branch from {base}; the push failed, so the pull request will need it pushed"));
        }
        return Ok(format!("created the branch from {base} and pushed it"));
    }
    Ok(format!("created the branch from {base}"))
}

/// Where `worktree_for` puts it.
pub fn worktree_path(ws: &Path, repo_rel: &str, tag: &str) -> PathBuf {
    ws.join("code").join(".worktrees").join(format!("{}-{tag}", repo_rel.rsplit('/').next().unwrap_or(repo_rel)))
}

/// v2.8: a worktree of the repository `repo_rel` (under the workspace)
/// for one session or review: `code/.worktrees/<repo>-<tag>` on `branch`,
/// made from `base` (origin's copy when it has one) unless the branch
/// already exists. Sessions in one repository then run side by side.
pub fn worktree_for(ws: &Path, repo_rel: &str, tag: &str, branch: &str, base: &str) -> Result<PathBuf, String> {
    let repo = ws.join(repo_rel);
    if !is_repo(&repo) {
        return Err(format!("{repo_rel} is not a git repository"));
    }
    let wt = worktree_path(ws, repo_rel, tag);
    // Kept out of torch-main's status (a local exclude, never committed).
    // A second folder of the workspace shares the first one's.
    let exclude = main_checkout(ws).unwrap_or_else(|| ws.to_path_buf()).join(".git").join("info").join("exclude");
    if let Ok(text) = fs::read_to_string(&exclude) {
        if !text.lines().any(|l| l.trim() == "code/.worktrees/") {
            let _ = fs::write(&exclude, format!("{}\ncode/.worktrees/\n", text.trim_end()));
        }
    } else {
        let _ = fs::create_dir_all(exclude.parent().unwrap_or(ws));
        let _ = fs::write(&exclude, "code/.worktrees/\n");
    }
    if wt.join(".git").exists() {
        // Already there: the branch it is on stays; a fast-forward from origin when possible.
        let _ = git_now(&wt, &["pull", "--quiet", "--ff-only"], 60);
        return Ok(wt);
    }
    let _ = git_now(&repo, &["worktree", "prune"], 20);
    let _ = git_now(&repo, &["fetch", "--quiet", "origin"], 60);
    let _ = fs::create_dir_all(wt.parent().unwrap_or(ws));
    let wt_s = wt.to_string_lossy().into_owned();
    let have_branch = git_now(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")], 20).is_some();
    let have_remote = git_now(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")], 20).is_some();
    let start = if git_now(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{base}")], 20).is_some() { format!("origin/{base}") } else { base.to_string() };
    let ok = if have_branch {
        git_now(&repo, &["worktree", "add", "--quiet", &wt_s, branch], 60).is_some()
    } else if have_remote {
        git_now(&repo, &["worktree", "add", "--quiet", "--track", "-b", branch, &wt_s, &format!("origin/{branch}")], 60).is_some()
    } else {
        git_now(&repo, &["worktree", "add", "--quiet", "-b", branch, &wt_s, &start], 60).is_some()
    };
    if !ok {
        return Err(format!("could not make a worktree of {repo_rel} for {branch}"));
    }
    Ok(wt)
}

/// v2.8: a worktree that is no longer needed (its session merged).
pub fn remove_worktree(ws: &Path, repo_rel: &str, tag: &str) {
    let repo = ws.join(repo_rel);
    let wt = worktree_path(ws, repo_rel, tag);
    if wt.exists() {
        let _ = git_now(&repo, &["worktree", "remove", "--force", &wt.to_string_lossy()], 60);
        let _ = fs::remove_dir_all(&wt);
        let _ = git_now(&repo, &["worktree", "prune"], 20);
    }
}

/// `git <args>` in `dir` with its own timeout, ignoring the blocked
/// marker and never setting it: for work that must not be mistaken
/// for a hang elsewhere.
fn git_now(dir: &Path, args: &[&str], secs: u64) -> Option<String> {
    let mut child = Command::new(git_bin())
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(crate::github::envs())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                if let Some(mut so) = child.stdout.take() {
                    use std::io::Read;
                    let _ = so.read_to_string(&mut out);
                }
                return if status.success() { Some(out.trim().to_string()) } else { None };
            }
            Ok(None) if started.elapsed() < Duration::from_secs(secs) => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// v2.3: the design system a feature follows, read from
/// `DESIGN_SYSTEM.md` in its folder (a `| Field | Value |` table with
/// System, Repository, Checkout and Reference). Glare, the policy's
/// default, when there is no record.
pub fn design_system(ws: &Path, feature_dir: &Path) -> Value {
    let mut name = String::new();
    let mut repo = String::new();
    let mut dir = String::new();
    let mut reference = String::new();
    let present = match read_lines(&feature_dir.join("DESIGN_SYSTEM.md")) {
        Some(text) => {
            for l in text.lines() {
                let c = cells(l);
                if c.len() < 2 {
                    continue;
                }
                let v = c[1].trim().trim_matches('`').to_string();
                match c[0].trim().to_ascii_lowercase().as_str() {
                    "system" => name = v,
                    "repository" => repo = v,
                    "checkout" => dir = v.trim_matches('/').to_string(),
                    "reference" => reference = v,
                    _ => {}
                }
            }
            true
        }
        None => false,
    };
    let glare = !present || name.is_empty() || name.eq_ignore_ascii_case("glare");
    if glare {
        name = "Glare".to_string();
        if reference.is_empty() {
            reference = "context/rules/".to_string();
        }
    }
    let checked_out = dir.is_empty() || ws.join(&dir).is_dir();
    json!({"name": name, "repo": repo, "dir": dir, "reference": reference, "present": present, "checked_out": checked_out, "glare": glare})
}

fn walk_prds(dir: &Path, depth: u8, f: &mut dyn FnMut(&Path)) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        // The listing already says what an entry is; only a link needs a look.
        let is_dir = match e.file_type() {
            Ok(t) if !t.is_symlink() => t.is_dir(),
            _ => p.is_dir(),
        };
        if is_dir {
            if !name.starts_with('.') && name != "Archived" && name != "node_modules" {
                walk_prds(&p, depth + 1, f);
            }
        } else if name.ends_with(".md") {
            f(&p);
        }
    }
}

static DIFFS: Mutex<Vec<(String, Instant, (u64, u64, u64))>> = Mutex::new(Vec::new());

/// `(files, additions, deletions)` of the branch against main, when the
/// repository has it checked out; cached a minute.
fn branch_diff(repo: &Path, branch: &str) -> Option<(u64, u64, u64)> {
    let key = format!("{}#{branch}", repo.display());
    {
        let cache = DIFFS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, at, v)) = cache.iter().find(|(k, _, _)| *k == key) {
            if at.elapsed() < Duration::from_secs(60) {
                return Some(*v);
            }
        }
    }
    if branch_of(&repo.to_string_lossy()) != branch {
        return None;
    }
    let base = ["origin/main", "main", "origin/master", "master"]
        .into_iter()
        .find(|b| git(repo, &["rev-parse", "--verify", "--quiet", b]).is_some())?;
    let mb = git(repo, &["merge-base", base, "HEAD"])?;
    let stat = git(repo, &["diff", "--shortstat", &mb])?;
    let mut files = 0;
    let mut add = 0;
    let mut del = 0;
    for part in stat.split(',') {
        let n: u64 = part.trim().split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        if part.contains("file") {
            files = n;
        } else if part.contains("insertion") {
            add = n;
        } else if part.contains("deletion") {
            del = n;
        }
    }
    let v = (files, add, del);
    let mut cache = DIFFS.lock().unwrap_or_else(|p| p.into_inner());
    cache.retain(|(k, _, _)| *k != key);
    cache.push((key, Instant::now(), v));
    Some(v)
}

/// Six hex digits of FNV-1a, to tell workspaces apart in an id.
fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:06x}", h & 0xff_ffff)
}

/// The handoff folder as an artifact the console and phones can read.
fn link_handoff(id: &str, handoff: &Path) {
    let link = artifacts::dir(id);
    if !handoff.is_dir() {
        return;
    }
    if fs::read_link(&link).ok().as_deref() == Some(handoff) {
        return;
    }
    let _ = fs::remove_file(&link);
    let _ = fs::create_dir_all(artifacts::root());
    #[cfg(unix)]
    let _ = std::os::unix::fs::symlink(handoff, &link);
}

static FEATURES: Mutex<Vec<(PathBuf, Instant, Vec<Feature>)>> = Mutex::new(Vec::new());
/// The last successful read per workspace, for when the folder is out of
/// reach.
static LAST_KNOWN: Mutex<Vec<(PathBuf, Vec<Feature>)>> = Mutex::new(Vec::new());

pub fn last_known(ws: &Path) -> Vec<Feature> {
    LAST_KNOWN
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(p, _)| p == ws)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// Forgets cached records (after a write).
pub fn invalidate() {
    FEATURES.lock().unwrap_or_else(|p| p.into_inner()).clear();
    DOCS.lock().unwrap_or_else(|p| p.into_inner()).clear();
    forget_refs(None);
}

/// Every feature of the workspace with its records, cached a few seconds.
pub fn features(ws: &Path) -> Vec<Feature> {
    {
        let cache = FEATURES.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, at, v)) = cache.iter().find(|(p, _, _)| p == ws) {
            if at.elapsed() < Duration::from_secs(3) {
                return v.clone();
            }
        }
    }
    let out = read_features(ws);
    {
        let mut last = LAST_KNOWN.lock().unwrap_or_else(|p| p.into_inner());
        last.retain(|(p, _)| p != ws);
        last.push((ws.to_path_buf(), out.clone()));
    }
    let mut cache = FEATURES.lock().unwrap_or_else(|p| p.into_inner());
    cache.retain(|(p, _, _)| p != ws);
    cache.push((ws.to_path_buf(), Instant::now(), out.clone()));
    out
}

fn read_features(ws: &Path) -> Vec<Feature> {
    let repos_by_app = app_repos(ws);
    // Once for every feature: a walk per feature kept a core busy.
    let docs = product_docs(ws);
    let prds = see_docs(ws, &docs);
    let ws_refs = branch_refs(ws);
    let mut repo_refs: HashMap<String, HashSet<String>> = HashMap::new();
    let mut out = Vec::new();
    for app in apps(ws) {
        let features_dir = notebook(ws, &app).join("features");
        let Ok(rd) = fs::read_dir(&features_dir) else { continue };
        let mut slugs: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        slugs.sort();
        for slug in slugs {
            let dir = features_dir.join(&slug);
            let rel = format!("{}features/{slug}", notebook_rel(ws, &app));
            let light = dir.join("LIGHT_PATH.md").is_file() && !dir.join("SESSION_PLAN.md").is_file();
            let plan = parse_plan(ws, &dir, &rel);
            let branch = plan
                .as_ref()
                .map(|p| p.branch.clone())
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| format!("{}/{app}-{slug}", if light { "fix" } else { "feature" }));
            let mut repos: Vec<String> = plan.as_ref().map(|p| p.repos.clone()).unwrap_or_default();
            if repos.is_empty() {
                repos = repos_by_app.get(&app).cloned().unwrap_or_default();
            }
            let fetched: Vec<String> = repos.iter().filter(|r| is_repo(&ws.join(r))).cloned().collect();
            let handoff_dir = dir.join("handoff");
            let mut handoff_files: Vec<String> = fs::read_dir(&handoff_dir)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().is_file())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| !n.starts_with('.'))
                        .collect()
                })
                .unwrap_or_default();
            handoff_files.sort();
            let handoff_id = format!("handoff-{app}-{slug}-{}", short_hash(&ws.to_string_lossy()))
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect::<String>();
            if !handoff_files.is_empty() {
                link_handoff(&handoff_id, &handoff_dir);
            }
            let open_questions = read_lines(&dir.join("OPEN_QUESTIONS.md"))
                .map(|t| {
                    t.lines()
                        .filter(|l| {
                            let c = cells(l);
                            c.len() >= 6 && c[0].parse::<u32>().is_ok() && !clean(&c[1]).is_empty() && clean(&c[5]).is_empty()
                        })
                        .count() as u32
                })
                .unwrap_or(0);
            let named = plan.as_ref().map(|p| p.prd.clone()).unwrap_or_default();
            let pick = crate::flow::picked_prd(ws, &format!("{app}/{slug}"));
            let prd_path = prd_among(&prds, ws, &app, &slug, &named, &pick);
            let (prd, prd_signed, prd_source) = match &prd_path {
                Some((path, major, _, source)) => (path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), prd_signed(path, *major), source.to_string()),
                None => (String::new(), false, String::new()),
            };
            // v3.8 (policy V1.5): the app's Brief, the part's spec, what the PRD says.
            fn fname(p: &Path) -> String {
                p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            }
            let (brief, brief_signed) = match brief_among(&docs, ws, &app, prd_path.as_ref().map(|(p, _, _, _)| p.as_path())) {
                Some((p, major)) => (fname(&p), self::prd_signed(&p, major)),
                None => (String::new(), false),
            };
            let spec_path = prd_path.as_ref().and_then(|(p, _, _, _)| spec_file(p));
            let (spec, spec_signed) = match &spec_path {
                Some((p, major)) => (fname(p), self::prd_signed(p, *major)),
                None => (String::new(), false),
            };
            let (app_owner, prd_no_page, prd_track) = prd_path.as_ref().map(|(p, _, _, _)| prd_facts(p)).unwrap_or_default();
            let st = crate::flow::get(ws, &format!("{app}/{slug}"));
            let spec_decided = spec_signed || st.spec_decided || spec_path.as_ref().map(|(p, _)| spec_says_decided(p)).unwrap_or(false);
            let plan_no_spec = plan.as_ref().map(|p| p.spec.to_ascii_lowercase().starts_with("none")).unwrap_or(false);
            let spec_none = if spec_path.is_some() {
                String::new()
            } else if prd_no_page || st.no_page {
                "no page".to_string()
            } else if prd_signed || plan_no_spec {
                // Signed before V1.5 without a spec: it keeps its flow.
                "before V1.5".to_string()
            } else {
                String::new()
            };
            let design_track = if st.design_track.is_empty() { prd_track } else { st.design_track.clone() };
            let mut gates = Vec::new();
            if light {
                gates.push(light_gate(&dir, &rel));
            } else {
                // Policy V1.2 took the tech lead's review of the plan away: a
                // committed SESSION_PLAN.md ends step 8.
                gates.extend(handoff_gates(&dir, &rel));
                gates.extend(release_gates(&dir, &rel));
            }
            let mut diff = (0, 0, 0);
            for r in &fetched {
                if let Some(d) = branch_diff(&ws.join(r), &branch) {
                    diff.0 += d.0;
                    diff.1 += d.1;
                    diff.2 += d.2;
                }
            }
            let too_big = light && (diff.0 > 15 || diff.1 > 400);
            let mut warnings = Vec::new();
            let design = design_system(ws, &dir);
            if design["present"].as_bool() == Some(true) && design["checked_out"].as_bool() == Some(false) {
                warnings.push(format!(
                    "The design system checkout {} is missing. Clone {} there.",
                    design["dir"].as_str().unwrap_or(""),
                    design["repo"].as_str().filter(|r| !r.is_empty()).unwrap_or("its repository")
                ));
            }
            if too_big {
                warnings.push(format!(
                    "Bigger than a light path: {} files, {} lines added. Policy 11: stop and move to the full flow.",
                    diff.0, diff.1
                ));
            }
            if !light && plan.is_some() && !prd_signed {
                warnings.push("A session plan exists but no signed PRD (V1.0 or later) was found.".to_string());
            }
            let updated = [
                "SESSION_PLAN.md",
                "RELEASE.md",
                "HANDOFF_CHECKLIST.md",
                "LIGHT_PATH.md",
                "OPEN_QUESTIONS.md",
                "DESIGN_SYSTEM.md",
            ]
            .iter()
            .map(|f| mtime(&dir.join(f)))
            .max()
            .unwrap_or(0);
            let sync = sync_state(&ws_refs, ws, &branch);
            let head = format!("refs/heads/{branch}");
            let branches: Vec<String> = fetched.iter().filter(|r| repo_refs.entry(r.to_string()).or_insert_with(|| branch_refs(&ws.join(r))).contains(&head)).cloned().collect();
            let mut f = Feature {
                sync,
                branches,
                key: format!("{app}/{slug}"),
                app: app.clone(),
                slug: slug.clone(),
                branch,
                light,
                workspace: ws.to_string_lossy().into_owned(),
                dir: rel,
                gates,
                plan,
                handoff_files,
                handoff_id,
                open_questions,
                repos,
                fetched_repos: fetched,
                prd,
                prd_signed,
                prd_source,
                app_owner,
                brief,
                brief_signed,
                spec,
                spec_signed,
                spec_decided,
                spec_none,
                estimates_done: st.estimates_done,
                aligned: st.aligned_at > 0 || !design_track.is_empty(),
                design_track,
                design,
                warnings,
                diff_files: diff.0,
                diff_additions: diff.1,
                too_big,
                updated,
                ..Feature::default()
            };
            compute_step(&mut f);
            out.push(f);
        }
    }
    out
}

/// Where the feature stands: the first step of policy V1.5 not passed
/// (section 4), with step 0 (the Brief) and step 1b (the spec) in the order.
fn compute_step(f: &mut Feature) {
    // v3.5: a waived gate is passed as a signed one is (UAT waived by the CEO).
    let gate = |id: &str| f.gates.iter().find(|g| g.id == id).map(|g| g.signed || g.waived).unwrap_or(false);
    if f.light {
        let items: Vec<bool> = f.gates.first().map(|g| g.items.iter().map(|i| i.checked).collect()).unwrap_or_default();
        let labels = ["Describe the change", "Agree it is small", "Self-check and review", "Staging", "Release"];
        let first_open = items.iter().position(|c| !c).unwrap_or(items.len());
        let signed = gate("light");
        f.released = signed && first_open >= items.len();
        f.step = (first_open.min(labels.len() - 1) + 1) as u8;
        f.step_label = if f.released { "Released".to_string() } else { labels[first_open.min(labels.len() - 1)].to_string() };
        f.step_code = f.step.to_string();
        f.step_index = f.step;
        if let Some(p) = &f.plan {
            f.sessions_total = p.sessions.len() as u32;
        }
        return;
    }
    let (total, merged) = f
        .plan
        .as_ref()
        .map(|p| (p.sessions.len() as u32, p.sessions.iter().filter(|s| status_word(&s.status) == "merged").count() as u32))
        .unwrap_or((0, 0));
    f.sessions_total = total;
    f.sessions_merged = merged;
    // A feature with a session plan is at the build: the plan is what the
    // steps before it lead to, so none of them holds a feature that has one.
    let planned = total > 0;
    // A part with no page has no spec and no design to prove: its PRD V1.0
    // is signed at the alignment review (policy V1.5 5.6).
    let pageless = f.spec_none == "no page";
    // PRD V1.0 and spec V1.0, signed in the same session (step 5).
    let signed_v1 = f.prd_signed && (f.spec_signed || !f.spec_none.is_empty());
    // (place in FLOW, passed)
    let checks: [(usize, bool); 14] = [
        (0, planned || f.prd_signed || f.brief_signed),
        (1, planned || !f.prd.is_empty()),
        (2, planned || !f.spec_none.is_empty() || f.spec_decided),
        (3, planned || f.prd_signed || f.estimates_done),
        (4, planned || f.prd_signed || (f.aligned && !pageless)),
        (5, planned || pageless || !f.handoff_files.is_empty()),
        (6, planned || (pageless && f.prd_signed) || (gate("handoff1") && signed_v1)),
        (7, planned || gate("handoff2")),
        (8, planned || gate("intake")),
        (9, planned),
        (10, total > 0 && merged == total),
        (11, gate("staging")),
        (12, gate("uat")),
        (13, gate("production")),
    ];
    let open = checks.iter().find(|(_, ok)| !ok).map(|(i, _)| *i);
    f.released = open.is_none();
    let i = open.unwrap_or(FLOW.len() - 1);
    f.step_index = i as u8;
    f.step_code = FLOW[i].0.to_string();
    f.step = FLOW[i].2;
    f.step_label = if f.released { "Released".to_string() } else { FLOW[i].1.to_string() };
}

// ---------------------------------------------------------------------------
// live data: sessions and pull requests
// ---------------------------------------------------------------------------

/// Policy tier of a model name: 1 for the strongest, 3 for the lightest,
/// 0 when unknown.
pub fn tier_of(model: &str) -> u8 {
    let m = model.to_ascii_lowercase();
    if m.contains("haiku") {
        3
    } else if m.contains("sonnet") {
        2
    } else if m.contains("opus") || m.contains("fable") || m.contains("mythos") {
        1
    } else {
        0
    }
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

/// Which plan session a live session runs, from its first prompt.
fn match_prompt(plan: &Plan, first_prompt: &str) -> Option<u32> {
    let fp = norm(first_prompt);
    if fp.len() < 20 {
        return None;
    }
    for s in &plan.sessions {
        let p = norm(&s.prompt);
        if p.len() < 20 {
            continue;
        }
        let head: String = p.chars().take(80).collect();
        if fp.starts_with(&head) || fp.contains(&head) {
            return Some(s.n);
        }
    }
    None
}

/// v4.12: how the first message of a session begins that explains to the user
/// what another one asks (desk.rs). It works in that one's folder.
pub const EXPLAINS: &str = "Explain to me what another Claude Code session wrote.";

pub fn explains(first_prompt: &str) -> bool {
    first_prompt.trim_start().starts_with(EXPLAINS)
}

/// `(feature key, plan session)` for a live session, from its folder,
/// branch and first prompt.
pub fn match_session(cwd: &str, branch: &str, first_prompt: &str) -> (String, u32) {
    let Some(ws) = workspace_for(cwd) else { return (String::new(), 0) };
    remember_workspace(&ws);
    let Some((app, mut slug, _)) = parse_branch(&ws, branch) else { return (String::new(), 0) };
    let features = notebook(&ws, &app).join("features");
    // v2.8: a build session works in its own worktree on `<feature branch>-s<n>`,
    // and its review on that same branch in `…-S<n>-review`.
    let mut from_branch = 0u32;
    if !features.join(&slug).is_dir() {
        let Some((base, n)) = slug.rsplit_once("-s").and_then(|(b, n)| n.parse::<u32>().ok().filter(|n| *n > 0).map(|n| (b.to_string(), n))) else { return (String::new(), 0) };
        if !features.join(&base).is_dir() {
            return (String::new(), 0);
        }
        slug = base;
        from_branch = n;
    }
    let dir = features.join(&slug);
    let key = format!("{app}/{slug}");
    // A review belongs to the feature, not to the plan session's attempts.
    // Nor does one that explains it: the autopilot would take it for the
    // session itself, and tell it to go on with the work.
    let n = if cwd.trim_end_matches('/').ends_with("-review") || explains(first_prompt) {
        0
    } else if from_branch != 0 {
        from_branch
    } else {
        parse_plan(&ws, &dir, "").and_then(|p| match_prompt(&p, first_prompt)).unwrap_or(0)
    };
    (key, n)
}

/// Fills the live part of a feature's plan from the sessions the daemon
/// knows and the pull requests into the feature branch.
pub fn enrich(f: &mut Feature, sessions: &[Session], prs: &[Value]) {
    let Some(plan) = f.plan.as_mut() else { return };
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut merged = 0u32;
    for ps in &mut plan.sessions {
        // The pull request: named in the plan, or titled "Session N".
        let needle_a = format!("session {}:", ps.n);
        let needle_b = format!("session {} ", ps.n);
        let needle_c = format!("session {}\n", ps.n);
        let pr = prs.iter().find(|p| !ps.pr.is_empty() && s(p, "url") == ps.pr.trim_matches(|c| c == '<' || c == '>')).or_else(|| {
            prs.iter().find(|p| {
                let t = format!("{}\n{}", s(p, "title").to_ascii_lowercase(), s(p, "body").to_ascii_lowercase());
                t.starts_with(&needle_a) || t.starts_with(&needle_b) || t.contains(&needle_c) || t.contains(&format!("\n{needle_b}")) || t.contains(&format!("\n{needle_a}"))
            })
        });
        if let Some(pr) = pr {
            ps.pr_in_plan = !ps.pr.is_empty() && s(pr, "url") == ps.pr.trim_matches(|c| c == '<' || c == '>');
            ps.pr_branch = s(pr, "branch");
            ps.pr_draft = pr.get("draft").and_then(Value::as_bool).unwrap_or(false);
            ps.pr_merged_at = s(pr, "merged_at");
            ps.pr_state = s(pr, "state").to_ascii_lowercase();
            ps.pr_url = s(pr, "url");
            ps.pr_number = pr.get("number").and_then(Value::as_u64).unwrap_or(0);
            if ps.pr.is_empty() {
                ps.pr = ps.pr_url.clone();
            }
        }
        let live: Vec<&Session> = sessions.iter().filter(|x| x.feature == f.key && x.plan_session == ps.n).collect();
        ps.attempts = live.len() as u32;
        ps.running = live.iter().any(|x| matches!(x.state.as_str(), "working" | "waiting"));
        ps.live = live
            .iter()
            .map(|x| json!({"id": x.id, "short": x.short, "state": x.state, "outcome": x.outcome, "model": x.model, "tier": x.tier, "title": x.title, "desktop": x.desktop}))
            .collect();
        for x in &live {
            if x.tier != 0 && ps.tier != 0 && x.tier > ps.tier {
                ps.warnings.push(format!("Running at Tier {} while the plan says Tier {} (a session may only move up).", x.tier, ps.tier));
                break;
            }
        }
        let unfinished = ps.pr_state != "merged" && ps.pr_state != "open";
        if ps.attempts >= 3 && unfinished {
            ps.warnings.push("Third attempt. Policy 9.1: after two failures at a tier, repeat one tier up; never the same prompt a third time.".to_string());
        } else if ps.attempts == 2 && unfinished && !ps.running {
            ps.warnings.push("Failed twice? The next attempt goes one tier up (policy 9.1).".to_string());
        }
        // What the daemon committed and the working copy does not show yet.
        {
            let mut g = PLAN_OVERLAY.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(map) = g.as_mut() {
                let k = (f.key.clone(), ps.n);
                if let Some((cell, file)) = map.get(&k) {
                    // The working copy was pulled since: what it says is newer.
                    if status_word(cell) == status_word(&ps.status) || *file != ps.status {
                        map.remove(&k);
                    } else {
                        ps.status = cell.clone();
                    }
                }
            }
        }
        let status = status_word(&ps.status);
        ps.effective = if ps.pr_state == "merged" || status == "merged" {
            "merged".to_string()
        } else if ps.pr_state == "open" || status == "in review" {
            "review".to_string()
        } else if says_blocked(&ps.status) {
            "blocked".to_string()
        } else if ps.running || status == "in progress" {
            "progress".to_string()
        } else {
            "ready".to_string()
        };
        if ps.effective == "blocked" && on_hold(&ps.status) {
            ps.note = "On hold in the plan".to_string();
        }
        if ps.effective == "merged" {
            merged += 1;
        }
    }
    // Dependencies not merged yet hold a session back.
    let merged_set: HashSet<u32> = plan.sessions.iter().filter(|p| p.effective == "merged").map(|p| p.n).collect();
    for ps in &mut plan.sessions {
        if ps.effective == "ready" {
            let waiting: Vec<String> = ps.depends_on.iter().filter(|d| !merged_set.contains(d)).map(|d| d.to_string()).collect();
            if !waiting.is_empty() {
                ps.effective = "waiting".to_string();
                ps.note = format!("Waits for session {}", waiting.join(", "));
            }
        }
    }
    f.sessions_merged = merged;
    f.sessions_total = plan.sessions.len() as u32;
    if f.sessions_total > 0 && merged == f.sessions_total && f.step == 9 {
        // All merged by their pull requests even if the plan's table lags.
        let mut copy = f.clone();
        if let Some(p) = copy.plan.as_mut() {
            for s in &mut p.sessions {
                s.status = "Merged".to_string();
            }
        }
        compute_step(&mut copy);
        f.step = copy.step;
        f.step_label = copy.step_label;
        f.step_code = copy.step_code;
        f.step_index = copy.step_index;
        f.released = copy.released;
    }
}

// ---------------------------------------------------------------------------
// writing records
// ---------------------------------------------------------------------------

pub fn today() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn find_feature(ws: &Path, key: &str) -> Option<Feature> {
    features(ws).into_iter().find(|f| f.key == key)
}

/// The section's line range for a gate inside its file.
fn gate_range(lines: &[&str], gate_id: &str) -> (usize, usize) {
    let secs = sections(lines);
    let needle = match gate_id {
        "staging" => "staging",
        "uat" => "uat",
        "production" => "production",
        "handoff1" => "part 1",
        "handoff2" => "part 2",
        "intake" => "intake",
        _ => "",
    };
    if needle.is_empty() {
        return (0, lines.len());
    }
    secs.iter()
        .find(|(h, _, _)| h.to_ascii_lowercase().starts_with(needle))
        .map(|(_, a, b)| (*a, *b))
        .unwrap_or((0, lines.len()))
}

/// Commits one file of the workspace when it is on the feature's branch.
/// `git <args>` that may take a while (fetch, pull, push): 40 s.
pub fn git_long(dir: &Path, args: &[&str]) -> Option<String> {
    if git_blocked() {
        return None;
    }
    let mut child = Command::new(git_bin())
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(crate::github::envs())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < Duration::from_secs(40) => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git fetch origin`, quietly (v2.0).
pub fn fetch(ws: &Path) {
    if git(ws, &["remote", "get-url", "origin"]).is_some() {
        let _ = git_long(ws, &["fetch", "-q", "origin"]);
        forget_refs(Some(ws));
    }
}

/// Before a record is written on a shared branch: the remote's commits
/// come in first (rebase, local changes stashed around it). Quiet when
/// there is no remote or nothing to do; the reason when it failed.
pub fn sync_pull(ws: &Path, branch: &str) -> Result<(), String> {
    if branch_of(&ws.to_string_lossy()) != branch {
        return Ok(());
    }
    if git(ws, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")]).is_none() {
        return Ok(());
    }
    match git_long(ws, &["pull", "-q", "--rebase", "--autostash", "origin", branch]) {
        Some(_) => Ok(()),
        None => {
            let _ = git(ws, &["rebase", "--abort"]);
            Err(format!("Could not pull origin/{branch} (a conflict, or no network). The record was written locally."))
        }
    }
}

/// Ahead / behind the remote for a branch, after the last fetch.
fn sync_state(refs: &HashSet<String>, ws: &Path, branch: &str) -> Value {
    if !refs.contains(&format!("refs/heads/{branch}")) {
        return json!({"remote": false, "ahead": 0, "behind": 0, "local": false});
    }
    if !refs.contains(&format!("refs/remotes/origin/{branch}")) {
        return json!({"remote": false, "ahead": 0, "behind": 0, "local": true});
    }
    let counts = git(ws, &["rev-list", "--left-right", "--count", &format!("origin/{branch}...{branch}")]).unwrap_or_default();
    let mut it = counts.split_whitespace();
    let behind: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let ahead: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    json!({"remote": true, "ahead": ahead, "behind": behind, "local": true})
}

/// Every branch of a repository, its own and origin's, as full ref names:
/// one git call, where asking for each branch in turn is one call each.
/// Kept a few seconds; a call that failed is not.
fn branch_refs(repo: &Path) -> HashSet<String> {
    let kept = REFS.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|(p, at, _)| p == repo && at.elapsed() < REFS_TTL).map(|(_, _, r)| r.clone());
    if let Some(refs) = kept {
        return refs;
    }
    let before = REFS_READ.load(Ordering::SeqCst);
    let Some(text) = git(repo, &["for-each-ref", "--format=%(refname)", "refs/heads", "refs/remotes/origin"]) else { return HashSet::new() };
    let refs: HashSet<String> = text.lines().map(str::to_string).collect();
    let mut all = REFS.lock().unwrap_or_else(|p| p.into_inner());
    all.retain(|(p, at, _)| p != repo && at.elapsed() < REFS_TTL);
    // Forgotten while git ran: what it read may be from before.
    if REFS_READ.load(Ordering::SeqCst) == before {
        all.push((repo.to_path_buf(), Instant::now(), refs.clone()));
    }
    refs
}

/// Forgets the branches of the repositories in a workspace, or all.
fn forget_refs(ws: Option<&Path>) {
    let mut all = REFS.lock().unwrap_or_else(|p| p.into_inner());
    REFS_READ.fetch_add(1, Ordering::SeqCst);
    all.retain(|(p, _, _)| ws.is_some_and(|ws| !p.starts_with(ws)));
}

/// How late a branch that a session made by itself may show.
const REFS_TTL: Duration = Duration::from_secs(20);
static REFS: Mutex<Vec<(PathBuf, Instant, HashSet<String>)>> = Mutex::new(Vec::new());
/// Counts how often REFS was forgotten.
static REFS_READ: AtomicU64 = AtomicU64::new(0);

/// Commits the files on the feature branch and pushes them: the commit's
/// hash, or why not. The push is best effort (the ahead count shows it).
pub fn commit_files(ws: &Path, branch: &str, files: &[String], message: &str) -> Result<String, String> {
    let on = branch_of(&ws.to_string_lossy());
    if on != branch {
        return Err(format!("torch-main is on '{}', not {branch}", if on.is_empty() { "?" } else { &on }));
    }
    let _ = sync_pull(ws, branch);
    let mut args: Vec<&str> = vec!["add", "--"];
    args.extend(files.iter().map(String::as_str));
    if git(ws, &args).is_none() {
        return Err(if git_blocked() { FOLDER_ACCESS_HINT.to_string() } else { "git add failed".to_string() });
    }
    let mut args: Vec<&str> = vec!["commit", "-q", "-m", message, "--"];
    args.extend(files.iter().map(String::as_str));
    if git(ws, &args).is_none() {
        return Err(if git_blocked() { FOLDER_ACCESS_HINT.to_string() } else { "git commit failed (nothing to commit, or no git identity)".to_string() });
    }
    let hash = git(ws, &["rev-parse", "HEAD"]).unwrap_or_default();
    if git(ws, &["remote", "get-url", "origin"]).is_some() {
        let _ = git_long(ws, &["push", "-q", "-u", "origin", branch]);
    }
    Ok(hash)
}

/// Writes `name` for `role` into the signature tables of `lines[a..b]`:
/// into the table that names the role; else an unsigned table of an older
/// policy version becomes the V1.5 one (`signers`); else a `Role | Name |
/// Date` table with the V1.5 signers goes under the others, carrying over
/// who already signed there.
fn put_signature(lines: &mut Vec<String>, a: usize, b: usize, gate_id: &str, role: &str, name: &str, date: &str) -> Result<(), String> {
    let base = role_base(role);
    if base.is_empty() {
        return Err("Which role signs? The policy's signers here: ".to_string() + &signers(gate_id).join(", "));
    }
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let tables = signature_tables(&refs[a..b]);
    for t in &tables {
        if t.vertical {
            let nc = t.col("name").unwrap_or(1);
            if let Some((li, c)) = t.rows.iter().find(|(_, c)| role_base(c.first().map(String::as_str).unwrap_or("")).eq_ignore_ascii_case(&base)) {
                let mut c = c.clone();
                while c.len() < t.head.len() {
                    c.push(String::new());
                }
                c[nc] = name.to_string();
                if let Some(d) = t.col("date") {
                    if clean(&c[d]).is_empty() {
                        c[d] = date.to_string();
                    }
                }
                lines[a + li] = format!("| {} |", c.join(" | "));
                return Ok(());
            }
        } else if let Some(col) = t.head.iter().position(|h| role_base(h).eq_ignore_ascii_case(&base)) {
            let mut row = t.row.clone();
            row[col] = name.to_string();
            if let Some(d) = t.col("date") {
                if clean(&row[d]).is_empty() {
                    row[d] = date.to_string();
                }
            }
            let line = format!("| {} |", row.join(" | "));
            if t.row_present {
                lines[a + t.row_i] = line;
            } else {
                lines.insert(a + t.row_i, line);
            }
            return Ok(());
        }
    }
    let mut who: Vec<String> = signers(gate_id).iter().map(|r| r.to_string()).collect();
    if !who.iter().any(|r| r.eq_ignore_ascii_case(&base)) {
        who.push(base.clone());
    }
    if let Some(t) = tables.iter().find(|t| !t.vertical && t.blank()) {
        let mut row: Vec<String> = who.iter().map(|r| if r.eq_ignore_ascii_case(&base) { name.to_string() } else { String::new() }).collect();
        row.push(date.to_string());
        let row_line = format!("| {} |", row.join(" | "));
        lines[a + t.head_i] = format!("| {} | Date |", who.join(" | "));
        lines[a + t.head_i + 1] = format!("|{}", "---|".repeat(who.len() + 1));
        if t.row_present {
            lines[a + t.row_i] = row_line;
        } else {
            lines.insert(a + t.row_i, row_line);
        }
        return Ok(());
    }
    let signed: Vec<(String, String, String)> = tables.iter().flat_map(|t| t.entries()).filter(|(_, n, _)| !n.is_empty() && !is_placeholder(&n.to_ascii_lowercase())).collect();
    let mut block = vec![String::new(), "| Role | Name | Date |".to_string(), "|---|---|---|".to_string()];
    for r in &who {
        let (n, d) = if r.eq_ignore_ascii_case(&base) {
            (name.to_string(), date.to_string())
        } else {
            signed.iter().find(|(x, _, _)| x.eq_ignore_ascii_case(r)).map(|(_, n, d)| (n.clone(), d.clone())).unwrap_or_default()
        };
        block.push(format!("| {r} | {n} | {d} |"));
    }
    let at = match tables.last() {
        Some(t) => a + t.end_i + 1,
        None => {
            let mut e = b.min(lines.len());
            while e > a && lines[e - 1].trim().is_empty() {
                e -= 1;
            }
            e
        }
    };
    if at < lines.len() && !lines[at].trim().is_empty() {
        block.push(String::new());
    }
    for (k, l) in block.into_iter().enumerate() {
        lines.insert(at + k, l);
    }
    Ok(())
}

/// Signs a gate: ticks the items the signer confirmed (`checks`, by index)
/// and writes the name and today's date into the signature table. The
/// file is committed when the workspace is on the feature branch.
pub fn sign(ws: &Path, key: &str, gate_id: &str, role: &str, name: &str, checks: &[bool]) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("A name is needed for the signature".to_string());
    }
    let f = find_feature(ws, key).ok_or_else(|| format!("No feature {key} in this workspace"))?;
    let gate = f.gates.iter().find(|g| g.id == gate_id).ok_or_else(|| format!("No gate {gate_id}"))?;
    let path = ws.join(&gate.file);
    let text = fs::read_to_string(&path).map_err(|_| format!("{} is missing. Create it from context/templates first.", gate.file))?;
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (a, b) = gate_range(&refs, gate_id);
    let date = today();
    let mut ticked: Vec<usize> = Vec::new();
    // Tick the confirmed items (never untick), remembering which.
    let boxes = checkboxes(&refs[a..b]);
    for (i, (line, _, checked)) in boxes.iter().enumerate() {
        if checks.get(i).copied().unwrap_or(false) && !checked {
            let l = &mut lines[a + line];
            if let Some(pos) = l.find("- [ ]") {
                l.replace_range(pos..pos + 5, "- [x]");
                ticked.push(i);
            }
        }
    }
    // Design proven (D part 1) and the intake (E) may have no table: their ticks are the record.
    let has_table = {
        let refs2: Vec<&str> = lines.iter().map(String::as_str).collect();
        !signature_tables(&refs2[a..b]).is_empty()
    };
    if has_table || !matches!(gate_id, "intake" | "handoff1") {
        put_signature(&mut lines, a, b, gate_id, role, name, &date)?;
    }
    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&path, out).map_err(|e| format!("Could not write {}: {e}", gate.file))?;
    invalidate();
    let commit = commit_files(ws, &f.branch, &[gate.file.clone()], &format!("{}: signed by {name} ({role})", gate.title));
    let committed = commit.is_ok();
    crate::flow::journal(ws, key, "sign", &format!("{} signed by {name} ({role})", gate.title), vec![gate.file.clone()], commit.as_deref().unwrap_or(""), true, json!({"gate": gate_id, "role": role, "ticked": ticked}));
    let blocked = git_blocked();
    let fresh = find_feature(ws, key).and_then(|f| f.gates.into_iter().find(|g| g.id == gate_id));
    Ok(json!({
        "ok": true,
        "file": gate.file,
        "committed": committed,
        "signed": fresh.as_ref().map(|g| g.signed).unwrap_or(false),
        "note": if committed { String::new() } else if blocked { format!("Written to {}, not committed: {}", gate.file, FOLDER_ACCESS_HINT) } else { format!("Written to {}. torch-main is not on {}, so it is not committed.", gate.file, f.branch) },
    }))
}

/// Removes a signature: the role's name out of the table (and the date
/// when nobody is left), the items in `untick` back to open. With no
/// table and no `untick`, every item of the gate goes back to open.
pub fn unsign(ws: &Path, key: &str, gate_id: &str, role: &str, untick: &[usize]) -> Result<Value, String> {
    let f = find_feature(ws, key).ok_or_else(|| format!("No feature {key} in this workspace"))?;
    let gate = f.gates.iter().find(|g| g.id == gate_id).ok_or_else(|| format!("No gate {gate_id}"))?;
    let path = ws.join(&gate.file);
    let text = fs::read_to_string(&path).map_err(|_| format!("{} is missing", gate.file))?;
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (a, b) = gate_range(&refs, gate_id);
    let mut changed = false;
    let boxes = checkboxes(&refs[a..b]);
    let tables = signature_tables(&refs[a..b]);
    let all_items = untick.is_empty() && tables.is_empty();
    for (i, (line, _, checked)) in boxes.iter().enumerate() {
        if *checked && (all_items || untick.contains(&i)) {
            let l = &mut lines[a + line];
            if let Some(pos) = l.find("- [x]").or_else(|| l.find("- [X]")) {
                l.replace_range(pos..pos + 5, "- [ ]");
                changed = true;
            }
        }
    }
    if !role.is_empty() && !tables.is_empty() {
        let base = role_base(role);
        let mut found = false;
        for t in &tables {
            if t.vertical {
                let nc = t.col("name").unwrap_or(1);
                for (li, c) in t.rows.iter().filter(|(_, c)| role_base(c.first().map(String::as_str).unwrap_or("")).eq_ignore_ascii_case(&base)) {
                    found = true;
                    let mut c = c.clone();
                    while c.len() < t.head.len() {
                        c.push(String::new());
                    }
                    if !clean(&c[nc]).is_empty() {
                        c[nc] = String::new();
                        if let Some(d) = t.col("date") {
                            c[d] = String::new();
                        }
                        lines[a + li] = format!("| {} |", c.join(" | "));
                        changed = true;
                    }
                }
            } else if let Some(col) = t.head.iter().position(|h| role_base(h).eq_ignore_ascii_case(&base)) {
                found = true;
                let mut row = t.row.clone();
                if !clean(&row[col]).is_empty() {
                    row[col] = String::new();
                    changed = true;
                }
                let anyone = t.head.iter().zip(row.iter()).any(|(h, v)| !h.eq_ignore_ascii_case("date") && !clean(v).is_empty());
                if !anyone {
                    if let Some(d) = t.col("date") {
                        row[d] = String::new();
                    }
                }
                if t.row_present {
                    lines[a + t.row_i] = format!("| {} |", row.join(" | "));
                }
            }
        }
        if !found {
            return Err(format!("This record has no '{role}' signature"));
        }
    }
    if !changed {
        return Err("Nothing to remove: that signature is not in the record".to_string());
    }
    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&path, out).map_err(|e| format!("Could not write {}: {e}", gate.file))?;
    invalidate();
    let commit = commit_files(ws, &f.branch, &[gate.file.clone()], &format!("{}: signature of {} removed", gate.title, if role.is_empty() { "the items" } else { role }));
    Ok(json!({"ok": true, "file": gate.file, "committed": commit.is_ok(), "note": commit.err().unwrap_or_default()}))
}

/// v3.3: the status word of a plan's Status cell: the text before the first
/// ":", trimmed, in lower case. "Merged: https://…" is "merged", "In review:
/// https://…" is "in review", "Blocked: <reason>" is "blocked".
pub fn status_word(cell: &str) -> String {
    cell.split(':').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// What the daemon writes after a session's third attempt.
pub const NO_PULL_REQUEST: &str = "three attempts without a pull request";

/// The Status cell says Blocked: "Blocked: no key", "**Blocked** (question 4)".
/// So does "On hold" (v4.20): nothing starts, merges or closes it either.
pub fn says_blocked(cell: &str) -> bool {
    cell_begins(cell, "blocked") || on_hold(cell)
}

/// v4.20: the Status cell says that the owner holds the session back:
/// "**On hold** (question 103)".
pub fn on_hold(cell: &str) -> bool {
    cell_begins(cell, "on hold")
}

fn cell_begins(cell: &str, word: &str) -> bool {
    let cell = cell.trim_start_matches(|c: char| !c.is_alphanumeric());
    cell.get(..word.len()).is_some_and(|w| w.eq_ignore_ascii_case(word)) && !cell[word.len()..].starts_with(|c: char| c.is_alphanumeric())
}

/// v3.3: what the plan's Status cell should be changed to so it follows
/// GitHub (`effective`), by the status word only; None when it already does.
pub fn status_to_write(cell: &str, effective: &str) -> Option<&'static str> {
    let word = status_word(cell);
    // An open pull request does not unblock a session. Only what the daemon
    // itself wrote for want of one is over with it.
    if effective == "review" && says_blocked(cell) && !cell.contains(NO_PULL_REQUEST) {
        return None;
    }
    match effective {
        "merged" if word != "merged" => Some("Merged"),
        "review" if word != "in review" && word != "merged" => Some("In review"),
        _ => None,
    }
}

/// Statuses the daemon committed that the working copy may not show yet (it
/// is pulled by people and sessions, never by the daemon): feature key and
/// session number → the cell committed, and the working copy's cell then.
/// `enrich` reads them until the working copy's cell changes: kept longer,
/// they would hide a Blocked that the session wrote after them.
type Overlay = HashMap<(String, u32), (String, String)>;
static PLAN_OVERLAY: Mutex<Option<Overlay>> = Mutex::new(None);

fn overlay_set(key: &str, n: u32, cell: &str, file: &str) {
    let mut g = PLAN_OVERLAY.lock().unwrap_or_else(|p| p.into_inner());
    g.get_or_insert_with(HashMap::new).insert((key.to_string(), n), (cell.to_string(), file.to_string()));
}

/// The plan's text with session `n`'s Status cell set to `cell`, and its
/// "**Pull request:**" line set to `pr` when that line holds no link yet;
/// every other byte as it was. None when nothing would change. The second
/// value is the cell it had.
pub fn plan_with_status(text: &str, n: u32, cell: &str, pr: &str) -> Option<(String, String)> {
    let mut out = String::with_capacity(text.len() + 64);
    let mut in_order = false;
    let mut in_session = false;
    let mut changed = false;
    let mut found = false;
    let mut prev = String::new();
    let mut status_col = 6usize;
    for piece in text.split_inclusive('\n') {
        let body = piece.trim_end_matches(['\n', '\r']);
        let ending = &piece[body.len()..];
        let mut line = body.to_string();
        if let Some(h) = body.strip_prefix("## ") {
            in_order = h.trim().eq_ignore_ascii_case("order");
            in_session = h.trim().to_ascii_lowercase().starts_with(&format!("session {n}:")) || h.trim().eq_ignore_ascii_case(&format!("session {n}"));
        } else if in_order {
            let mut c = cells(body);
            // The Status column by the table's header (a plan may add a Repository column).
            if c.len() >= 4 && c[0].parse::<u32>().is_err() && c.iter().any(|h| h.trim() == "#") {
                status_col = c.iter().position(|h| h.trim().eq_ignore_ascii_case("status")).unwrap_or(6);
            } else if c.len() > status_col && c[0].parse::<u32>().ok() == Some(n) {
                found = true;
                prev = c[status_col].clone();
                if prev.trim() != cell.trim() {
                    c[status_col] = cell.to_string();
                    line = format!("| {} |", c.join(" | "));
                    changed = true;
                }
            }
        } else if in_session && !pr.is_empty() && body.trim().starts_with("**Pull request:**") && !body.contains("://") {
            // A line that already holds a link (or two) is the session's own record: left alone.
            line = format!("**Pull request:** {pr}");
            changed = true;
        }
        out.push_str(&line);
        out.push_str(ending);
    }
    (found && changed).then_some((out, prev))
}

/// Runs git in `dir` with bytes on stdin and extra environment; its stdout.
fn git_raw(dir: &Path, args: &[&str], input: Option<&[u8]>, env: &[(&str, &Path)]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut cmd = Command::new(git_bin());
    cmd.args(args).current_dir(dir).stdout(Stdio::piped()).stderr(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0").envs(crate::github::envs());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn().ok()?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(data).ok()?;
    }
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// v3.3: changes one file of the workspace's feature branch as a commit
/// pushed to origin, made from origin's version of the file with git's
/// plumbing: the working copy, its index and its branch are never touched
/// (people and sessions pull it). `edit` gets the file as origin has it and
/// gives the new text, or None when there is nothing to change. Tried again
/// on a fresh fetch when another push got there first. The commit, or None
/// when origin needed no change.
pub fn commit_on_branch(ws: &Path, branch: &str, file: &str, message: &str, edit: impl Fn(&str) -> Option<String>) -> Result<Option<String>, String> {
    let remote = format!("refs/remotes/origin/{branch}");
    let index = std::env::temp_dir().join(format!("mewo-plan-index-{}-{}", std::process::id(), crate::config::now_ms()));
    let mut last = String::new();
    for _ in 0..3 {
        git_long(ws, &["fetch", "-q", "origin", &format!("+refs/heads/{branch}:{remote}")]);
        let base = git(ws, &["rev-parse", "--verify", "--quiet", &remote]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).ok_or_else(|| format!("No origin/{branch} to commit on"))?;
        let entry = git(ws, &["ls-tree", &base, "--", file]).unwrap_or_default();
        let (mode, blob) = entry.split_whitespace().next().zip(entry.split_whitespace().nth(2)).map(|(m, b)| (m.to_string(), b.to_string())).ok_or_else(|| format!("{file} is not on origin/{branch}"))?;
        let old = git_raw(ws, &["cat-file", "blob", &blob], None, &[]).ok_or_else(|| format!("Could not read {file} from origin/{branch}"))?;
        let Some(new) = edit(&String::from_utf8_lossy(&old)) else { return Ok(None) };
        let step = || -> Option<String> {
            let blob = String::from_utf8(git_raw(ws, &["hash-object", "-w", "--stdin"], Some(new.as_bytes()), &[])?).ok()?;
            let env = [("GIT_INDEX_FILE", index.as_path())];
            git_raw(ws, &["read-tree", &base], None, &env)?;
            git_raw(ws, &["update-index", "--cacheinfo", &format!("{mode},{},{file}", blob.trim())], None, &env)?;
            let tree = String::from_utf8(git_raw(ws, &["write-tree"], None, &env)?).ok()?;
            let commit = String::from_utf8(git_raw(ws, &["commit-tree", tree.trim(), "-p", &base, "-m", message], None, &[])?).ok()?;
            Some(commit.trim().to_string())
        };
        let made = step();
        let _ = fs::remove_file(&index);
        let commit = made.ok_or_else(|| "Could not make the commit (no git identity in the workspace?)".to_string())?;
        if git_long(ws, &["push", "-q", "origin", &format!("{commit}:refs/heads/{branch}")]).is_some() {
            let _ = git(ws, &["update-ref", &remote, &commit]);
            return Ok(Some(commit));
        }
        last = format!("Could not push to origin/{branch}");
    }
    Err(last)
}

/// Sets a session's status (and optional pull request link) in the plan's
/// order table and section, as the owner records it (policy 8.4). "Merged"
/// and "In review" are written with their link ("Merged: <link>"); a
/// "**Pull request:**" line that already holds a link stays as it is. Since
/// v3.3 it is a commit on the feature branch (`commit_on_branch`), never an
/// edit of the workspace's working copy.
pub fn set_plan_status(ws: &Path, key: &str, n: u32, status: &str, pr: &str) -> Result<Value, String> {
    write_plan_status(ws, key, n, status, pr, false)
}

/// The daemon's own correction (`status_to_write`): the branch may already
/// say Blocked while the working copy does not yet. "In review" never
/// replaces that; it is taken over instead.
pub fn follow_plan_status(ws: &Path, key: &str, n: u32, status: &str, pr: &str) -> Result<Value, String> {
    write_plan_status(ws, key, n, status, pr, true)
}

fn write_plan_status(ws: &Path, key: &str, n: u32, status: &str, pr: &str, follow: bool) -> Result<Value, String> {
    let f = find_feature(ws, key).ok_or_else(|| format!("No feature {key}"))?;
    let plan = f.plan.as_ref().ok_or_else(|| "This feature has no session plan".to_string())?;
    let word = status_word(status);
    let cell = if !pr.is_empty() && !status.contains(':') && (word == "merged" || word == "in review") { format!("{}: {pr}", status.trim()) } else { status.trim().to_string() };
    let prev = std::cell::RefCell::new(String::new());
    let commit = commit_on_branch(ws, &f.branch, &plan.file, &format!("records({}): Session {n} {}", f.app, status.trim()), |text| {
        let (out, was) = plan_with_status(text, n, &cell, pr)?;
        let keep = follow && word == "in review" && status_to_write(&was, "review").is_none();
        *prev.borrow_mut() = was;
        (!keep).then_some(out)
    })?;
    let file = plan.sessions.iter().find(|s| s.n == n).map(|s| s.status.clone()).unwrap_or_default();
    if commit.is_none() && says_blocked(&prev.borrow()) {
        overlay_set(key, n, &prev.borrow(), &file);
        invalidate();
        return Ok(json!({"ok": true, "file": plan.file, "committed": false, "note": "the branch says Blocked"}));
    }
    // Shown at once, whatever the working copy says until it is pulled.
    overlay_set(key, n, &cell, &file);
    invalidate();
    let Some(hash) = commit else {
        return Ok(json!({"ok": true, "file": plan.file, "committed": false, "note": "origin already had it"}));
    };
    crate::flow::journal(ws, key, "plan_status", &format!("Session {n}: {cell}"), vec![plan.file.clone()], &hash, true, json!({"n": n, "status": cell, "prev": prev.into_inner()}));
    Ok(json!({"ok": true, "file": plan.file, "committed": true, "commit": hash}))
}

// ---------------------------------------------------------------------------
// the self-check scan (Checklists F and H, policy 8.5)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub rule: String,
    pub file: String,
    pub line: u32,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Scan {
    pub ok: bool,
    pub error: String,
    pub base: String,
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
    pub findings: Vec<Finding>,
    pub counts: Vec<Value>,
}

const MAX_FINDINGS: usize = 120;

fn is_test_file(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.contains("/test/") || p.contains("/tests/") || p.contains("__tests__") || p.contains(".test.") || p.contains(".spec.") || p.ends_with("_test.dart") || p.ends_with("_test.rs") || p.ends_with("_test.go") || p.contains("/testdata/")
}

fn is_manifest(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, "package.json" | "Cargo.toml" | "pubspec.yaml" | "requirements.txt" | "go.mod" | "pyproject.toml" | "Gemfile" | "Package.swift")
}

fn looks_like_code(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 6 {
        return false;
    }
    let ends = t.ends_with(';') || t.ends_with('{') || t.ends_with("});") || t.ends_with(") {");
    let starts = ["const ", "let ", "var ", "return ", "if (", "for (", "while (", "import ", "export ", "function ", "await ", "this.", "fn ", "pub ", "def ", "class "];
    (ends && t.contains('(')) || starts.iter().any(|p| t.starts_with(p)) || (t.contains('(') && t.contains(')') && t.contains('='))
}

fn check_added(path: &str, n: u32, line: &str, findings: &mut Vec<Finding>) {
    let t = line.trim();
    let push = |findings: &mut Vec<Finding>, rule: &str| {
        if findings.len() < MAX_FINDINGS {
            findings.push(Finding { rule: rule.to_string(), file: path.to_string(), line: n, text: t.chars().take(160).collect() });
        }
    };
    let upper = t.to_ascii_uppercase();
    if ["TODO", "FIXME", "XXX", "HACK"].iter().any(|w| upper.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| tok == *w)) {
        push(findings, "todo");
    }
    let lower = t.to_ascii_lowercase();
    if !is_test_file(path) {
        let ext = path.rsplit('.').next().unwrap_or("");
        let debug = match ext {
            "ts" | "tsx" | "js" | "jsx" | "mjs" => lower.contains("console.log(") || lower.contains("console.debug(") || lower.starts_with("debugger"),
            "rs" => t.contains("dbg!(") || (t.contains("println!(") && !path.contains("main.rs") && !path.contains("cli")),
            "dart" => t.starts_with("print(") || t.contains(" print("),
            "py" => t.starts_with("print(") || t.contains("breakpoint()") || t.contains("pdb.set_trace"),
            _ => false,
        };
        if debug {
            push(findings, "debug");
        }
        let comment = t.strip_prefix("//").or_else(|| if matches!(ext, "py" | "rb" | "sh" | "yaml" | "yml") { t.strip_prefix('#') } else { None });
        if let Some(c) = comment {
            if !c.starts_with('/') && !c.starts_with('!') && looks_like_code(c) {
                push(findings, "commented_code");
            }
        }
        if matches!(ext, "ts" | "tsx" | "js" | "jsx" | "css" | "scss" | "html" | "dart" | "swift")
            && !lower.contains("token")
            && !lower.contains("glare")
            && !SCAN_OK_WORDS.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|w| lower.contains(w.as_str()))
            && !lower.contains("--")
            && (has_hex_colour(t) || lower.contains("rgb(") || lower.contains("rgba(") || lower.contains("hsl("))
        {
            push(findings, "hardcoded_colour");
        }
        if (lower.contains("catch") && (t.ends_with("{}") || t.ends_with("{ }"))) || lower.contains("catch (_) {}") || lower.contains("except: pass") || lower.contains("except exception: pass") {
            push(findings, "swallowed_error");
        }
    }
    if lower.contains("lorem ipsum") || lower.contains("placeholder text") || upper.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| tok == "TBD") {
        push(findings, "placeholder");
    }
    if is_manifest(path) && t.len() > 3 && !t.starts_with('#') && !t.starts_with("//") && (t.contains(": \"") || t.contains(" = \"") || t.contains(": ^") || t.contains(" = {") || t.contains("==") || t.starts_with("gem ") || t.starts_with("require ")) {
        let name_ok = !lower.starts_with("\"name\"") && !lower.starts_with("\"version\"") && !lower.starts_with("name =") && !lower.starts_with("version =") && !lower.starts_with("version:") && !lower.starts_with("description");
        if name_ok {
            push(findings, "dependency");
        }
    }
}

fn has_hex_colour(t: &str) -> bool {
    let b = t.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' {
            let run = b[i + 1..].iter().take_while(|c| c.is_ascii_hexdigit()).count();
            if (run == 6 || run == 8 || run == 3) && b.get(i + 1 + run).map(|c| !c.is_ascii_alphanumeric()).unwrap_or(true) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Scans the session's changes against the branch they will be reviewed
/// into: the feature branch when the session has its own branch, else
/// main. Working tree included, so the owner sees it before committing.
/// v2.3: words of the feature's design system (its name, its checkout
/// folder) that make a line with a colour acceptable, like "glare" does.
static SCAN_OK_WORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn scan(dir: &str, feature_branch: &str, ok_words: &[String]) -> Scan {
    *SCAN_OK_WORDS.lock().unwrap_or_else(|p| p.into_inner()) = ok_words.iter().map(|w| w.trim().to_ascii_lowercase()).filter(|w| w.len() >= 3).collect();
    let repo = Path::new(dir);
    if dir.is_empty() || !repo.is_dir() {
        return Scan { error: "The session's folder is not on this PC".to_string(), ..Scan::default() };
    }
    let Some(top) = git(repo, &["rev-parse", "--show-toplevel"]) else {
        return Scan { error: if git_blocked() { FOLDER_ACCESS_HINT.to_string() } else { "Not a git repository".to_string() }, ..Scan::default() };
    };
    let repo = Path::new(&top);
    let current = branch_of(&top);
    let mut candidates: Vec<String> = Vec::new();
    if !feature_branch.is_empty() && feature_branch != current {
        candidates.push(feature_branch.to_string());
        candidates.push(format!("origin/{feature_branch}"));
    }
    for b in ["origin/main", "main", "origin/master", "master"] {
        if b != current {
            candidates.push(b.to_string());
        }
    }
    let Some(base) = candidates.into_iter().find(|b| git(repo, &["rev-parse", "--verify", "--quiet", &format!("{b}^{{commit}}")]).is_some()) else {
        return Scan { error: "No base branch to compare with (main or the feature branch)".to_string(), ..Scan::default() };
    };
    let Some(mb) = git(repo, &["merge-base", &base, "HEAD"]) else {
        return Scan { error: format!("No common history with {base}"), ..Scan::default() };
    };
    let mut scan = Scan { ok: true, base: base.clone(), ..Scan::default() };
    if let Some(stat) = git(repo, &["diff", "--shortstat", &mb]) {
        for part in stat.split(',') {
            let n: u64 = part.trim().split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
            if part.contains("file") {
                scan.files = n;
            } else if part.contains("insertion") {
                scan.additions = n;
            } else if part.contains("deletion") {
                scan.deletions = n;
            }
        }
    }
    let diff = git(repo, &["diff", "--unified=0", "--no-color", "--no-ext-diff", &mb]).unwrap_or_default();
    let mut findings = Vec::new();
    let mut file = String::new();
    let mut line_no = 0u32;
    let mut added_in_file: HashMap<String, u32> = HashMap::new();
    let mut removed_asserts: HashMap<String, u32> = HashMap::new();
    let mut added_asserts: HashMap<String, u32> = HashMap::new();
    for l in diff.lines().take(60_000) {
        if let Some(rest) = l.strip_prefix("+++ ") {
            file = rest.strip_prefix("b/").unwrap_or(rest).to_string();
            continue;
        }
        if l.starts_with("--- ") || l.starts_with("diff --git") || l.starts_with("index ") {
            continue;
        }
        if let Some(rest) = l.strip_prefix("@@ ") {
            // @@ -a,b +c,d @@
            if let Some(plus) = rest.split_whitespace().nth(1) {
                line_no = plus.trim_start_matches('+').split(',').next().and_then(|s| s.parse().ok()).unwrap_or(0);
            }
            continue;
        }
        if file == "/dev/null" || file.is_empty() {
            continue;
        }
        if let Some(added) = l.strip_prefix('+') {
            *added_in_file.entry(file.clone()).or_default() += 1;
            if is_test_file(&file) && (added.contains("expect(") || added.contains("assert") || added.contains(".should")) {
                *added_asserts.entry(file.clone()).or_default() += 1;
            }
            check_added(&file, line_no, added, &mut findings);
            line_no += 1;
        } else if let Some(removed) = l.strip_prefix('-') {
            if is_test_file(&file) && (removed.contains("expect(") || removed.contains("assert") || removed.contains(".should")) {
                *removed_asserts.entry(file.clone()).or_default() += 1;
            }
        }
    }
    // Untracked files count as added in full.
    if let Some(list) = git(repo, &["ls-files", "--others", "--exclude-standard"]) {
        for f in list.lines().take(200) {
            let path = repo.join(f);
            if fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(true) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else { continue };
            let mut n = 0u32;
            for l in text.lines().take(4000) {
                n += 1;
                check_added(f, n, l, &mut findings);
            }
            added_in_file.insert(f.to_string(), n);
        }
    }
    for (f, n) in &added_in_file {
        if *n > 400 && findings.len() < MAX_FINDINGS {
            findings.push(Finding { rule: "large_file".to_string(), file: f.clone(), line: 0, text: format!("{n} lines added in one file") });
        }
    }
    for (f, removed) in &removed_asserts {
        let added = added_asserts.get(f).copied().unwrap_or(0);
        if *removed > added && findings.len() < MAX_FINDINGS {
            findings.push(Finding { rule: "test_weakened".to_string(), file: f.clone(), line: 0, text: format!("{removed} assertions removed, {added} added") });
        }
    }
    findings.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    let mut counts: HashMap<String, u32> = HashMap::new();
    for f in &findings {
        *counts.entry(f.rule.clone()).or_default() += 1;
    }
    let mut counts: Vec<(String, u32)> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    scan.counts = counts.into_iter().map(|(rule, n)| json!({"rule": rule, "n": n, "label": rule_label(&rule)})).collect();
    scan.findings = findings;
    scan
}

pub fn rule_label(rule: &str) -> &'static str {
    match rule {
        "todo" => "Leftover TODO",
        "debug" => "Debug output",
        "commented_code" => "Commented-out code",
        "placeholder" => "Placeholder text",
        "dependency" => "New dependency",
        "hardcoded_colour" => "Hardcoded colour",
        "swallowed_error" => "Error swallowed",
        "large_file" => "Large change in one file",
        "test_weakened" => "Tests weakened",
        _ => "Finding",
    }
}

// ---------------------------------------------------------------------------
// guard rails (hooks)
// ---------------------------------------------------------------------------

/// Why a Bash command in `cwd` must not run (policy 8.4: nothing is
/// committed to main of a code repository from a session), or None.
pub fn guard_command(cwd: &str, command: &str) -> Option<String> {
    let ws = workspace_for(cwd)?;
    let repo = repo_of(&ws, cwd)?;
    let c = command.to_ascii_lowercase();
    if !c.contains("git ") {
        return None;
    }
    let commits = c.contains("git commit") || c.contains("git merge") || c.contains("git push") || c.contains("git cherry-pick") || c.contains("git revert");
    if !commits || c.contains("--dry-run") {
        return None;
    }
    let branch = branch_of(cwd);
    let on_main = matches!(branch.as_str(), "main" | "master");
    let switches_to_main = ["checkout main", "switch main", "checkout master", "switch master"].iter().any(|s| c.contains(s));
    let pushes_main = ["push origin main", "push -u origin main", "push --set-upstream origin main", ":main", "push origin master", ":master"].iter().any(|s| c.contains(s))
        || (c.contains("git push") && on_main && !c.contains("push origin feature/") && !c.contains("push origin fix/") && !c.contains("push -u origin feature/") && !c.contains("push -u origin fix/"));
    if (on_main && (c.contains("git commit") || c.contains("git merge") || c.contains("git cherry-pick") || c.contains("git revert"))) || switches_to_main || pushes_main {
        return Some(format!(
            "TORCH policy 8.4: nothing is committed to main of a code repository from a session ({repo} is on '{}'). Work on the feature branch (feature/{{app}}-{{feature}}) and open a pull request into it.",
            if branch.is_empty() { "?" } else { branch.as_str() }
        ));
    }
    None
}

/// What is wrong with starting a session in `cwd`, for a warning on the
/// phone; None when the session is on a proper branch.
pub fn session_warning(cwd: &str) -> Option<String> {
    let ws = workspace_for(cwd)?;
    remember_workspace(&ws);
    let repo = repo_of(&ws, cwd)?;
    let branch = branch_of(cwd);
    if branch.is_empty() {
        return Some(format!("{repo} has no branch checked out (detached HEAD). Run `git switch main` there, then `context/scripts/new-feature.sh`."));
    }
    if matches!(branch.as_str(), "main" | "master") {
        return Some(format!("This session runs on '{branch}' of {repo}. Policy 8.3: sessions run on the feature branch. Start one with context/scripts/new-feature.sh."));
    }
    if parse_branch(&ws, &branch).is_none() {
        return Some(format!("Branch '{branch}' in {repo} does not follow feature/{{app}}-{{feature}} or fix/{{app}}-{{slug}} (policy 7.2)."));
    }
    None
}

#[cfg(test)]
mod plan_status_tests {
    use super::*;

    #[test]
    fn a_blocked_that_the_working_copy_shows_later_is_not_hidden() {
        let key = "test/overlay-blocked";
        let shown = |file: &str| {
            let mut f = Feature { key: key.to_string(), plan: Some(Plan { sessions: vec![PlanSession { n: 19, status: file.to_string(), ..Default::default() }], ..Default::default() }), ..Default::default() };
            enrich(&mut f, &[], &[]);
            f.plan.unwrap().sessions[0].status.clone()
        };
        overlay_set(key, 19, "In progress", "Not started");
        assert_eq!(shown("Not started"), "In progress");
        assert_eq!(shown("Blocked: waits for #525"), "Blocked: waits for #525");
        assert_eq!(shown("Not started"), "Not started");
    }

    const PLAN: &str = "# Plan\n\n## Order\n\n| # | Session | Level | Tier | Depends on | Owner | Status |\n|---|---|---|---|---|---|---|\n| 16 | FE · Wallpaper | Build | 2 | 8 | Mustafa.M | Merged: https://github.com/o/r/pull/26 |\n| 17 | FE · Domains | Build | 2 | 8 | Mustafa.M | Merged: https://github.com/o/r/pull/31, review follow-up https://github.com/o/r/pull/35 |\n| 18 | FE · DNS | Build | 2 | 8 | Mustafa.M | In review: https://github.com/o/r/pull/30 |\n| 26 | FE · Notifications | Build | 2 | 8 | Mustafa.M | Not started |\n\n## Session 17: FE · Domains\n\n**Pull request:** https://github.com/o/r/pull/31; review follow-up https://github.com/o/r/pull/35\n\n## Session 26: FE · Notifications\n\n**Pull request:**\r\n\r\nDone when: tests pass.\n";

    #[test]
    fn the_status_word_is_the_text_before_the_colon() {
        assert_eq!(status_word("Merged: https://github.com/o/r/pull/26"), "merged");
        assert_eq!(status_word(" In review: https://x "), "in review");
        assert_eq!(status_word("Blocked: pnpm test fails"), "blocked");
        assert_eq!(status_word("MERGED"), "merged");
        assert_eq!(status_word("Not started"), "not started");
    }

    #[test]
    fn rows_that_match_github_cause_no_write() {
        assert_eq!(status_to_write("Merged: https://github.com/o/r/pull/26", "merged"), None);
        assert_eq!(status_to_write("Merged: https://github.com/o/r/pull/31, review follow-up https://github.com/o/r/pull/35", "merged"), None);
        assert_eq!(status_to_write("In review: https://github.com/o/r/pull/30", "review"), None);
        assert_eq!(status_to_write("Merged", "merged"), None);
        assert_eq!(status_to_write("In progress", "merged"), Some("Merged"));
        assert_eq!(status_to_write("In progress", "review"), Some("In review"));
        assert_eq!(status_to_write("Not started", "ready"), None);
        // Blocked stays while the pull request is open, unless it was for want of one.
        for cell in ["Blocked", "Blocked: waits for #525", "**Blocked** (question 4)"] {
            assert_eq!(status_to_write(cell, "review"), None, "{cell}");
            assert_eq!(status_to_write(cell, "merged"), Some("Merged"), "{cell}");
        }
        assert_eq!(status_to_write(&format!("Blocked: {NO_PULL_REQUEST}"), "review"), Some("In review"));
        // Every row of the plan above, as GitHub sees it: nothing to write.
        for (cell, effective) in [("Merged: https://github.com/o/r/pull/26", "merged"), ("In review: https://github.com/o/r/pull/30", "review"), ("Not started", "ready")] {
            assert_eq!(status_to_write(cell, effective), None, "{cell}");
        }
    }

    #[test]
    fn writing_the_same_cell_changes_nothing() {
        assert!(plan_with_status(PLAN, 16, "Merged: https://github.com/o/r/pull/26", "https://github.com/o/r/pull/26").is_none());
    }

    #[test]
    fn a_write_changes_only_its_row_and_an_empty_pull_request_line() {
        let (out, prev) = plan_with_status(PLAN, 26, "Merged: https://github.com/o/r/pull/45", "https://github.com/o/r/pull/45").unwrap();
        assert_eq!(prev, "Not started");
        let changed: Vec<(&str, &str)> = PLAN.split_inclusive('\n').zip(out.split_inclusive('\n')).filter(|(a, b)| a != b).collect();
        assert_eq!(changed.len(), 2, "{changed:?}");
        assert!(out.contains("| 26 | FE · Notifications | Build | 2 | 8 | Mustafa.M | Merged: https://github.com/o/r/pull/45 |\n"));
        // Its line ending is kept, and the rest of the file is byte for byte.
        assert!(out.contains("**Pull request:** https://github.com/o/r/pull/45\r\n"));
        assert_eq!(out.len() - PLAN.len(), changed.iter().map(|(a, b)| b.len() as isize - a.len() as isize).sum::<isize>() as usize);
    }

    #[test]
    fn a_pull_request_line_with_links_is_left_alone() {
        let (out, _) = plan_with_status(PLAN, 17, "In review: https://github.com/o/r/pull/35", "https://github.com/o/r/pull/35").unwrap();
        assert!(out.contains("**Pull request:** https://github.com/o/r/pull/31; review follow-up https://github.com/o/r/pull/35\n"));
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(dir).output().expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_commit_on_the_branch_leaves_the_working_copy_alone() {
        let root = std::env::temp_dir().join(format!("mewo-plan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (origin, ws) = (root.join("origin.git"), root.join("ws"));
        fs::create_dir_all(&ws).unwrap();
        sh(&root, &["init", "-q", "--bare", "-b", "feature/x", origin.to_str().unwrap()]);
        sh(&ws, &["init", "-q", "-b", "feature/x"]);
        sh(&ws, &["config", "user.name", "Test"]);
        sh(&ws, &["config", "user.email", "test@example.com"]);
        sh(&ws, &["remote", "add", "origin", origin.to_str().unwrap()]);
        fs::create_dir_all(ws.join("plan")).unwrap();
        fs::write(ws.join("plan/SESSION_PLAN.md"), PLAN).unwrap();
        fs::write(ws.join("other.md"), "other\n").unwrap();
        sh(&ws, &["add", "-A"]);
        sh(&ws, &["commit", "-q", "-m", "plan"]);
        sh(&ws, &["push", "-q", "origin", "feature/x"]);
        // A working copy with someone's uncommitted change, and something staged.
        fs::write(ws.join("other.md"), "other, being edited\n").unwrap();
        fs::write(ws.join("staged.md"), "staged\n").unwrap();
        sh(&ws, &["add", "staged.md"]);
        let head = sh(&ws, &["rev-parse", "HEAD"]);
        let status = sh(&ws, &["status", "--porcelain"]);

        // Rows that already say so: no commit at all.
        let none = commit_on_branch(&ws, "feature/x", "plan/SESSION_PLAN.md", "records: none", |t| plan_with_status(t, 16, "Merged: https://github.com/o/r/pull/26", "").map(|(o, _)| o)).unwrap();
        assert!(none.is_none());
        assert_eq!(sh(&ws, &["rev-parse", "refs/remotes/origin/feature/x"]), head);

        let made = commit_on_branch(&ws, "feature/x", "plan/SESSION_PLAN.md", "records: Session 26 Merged", |t| plan_with_status(t, 26, "Merged: https://github.com/o/r/pull/45", "https://github.com/o/r/pull/45").map(|(o, _)| o)).unwrap().unwrap();
        // On origin: one commit, on top of the old head, changing that one file.
        assert_eq!(sh(&origin, &["rev-parse", "feature/x"]), made);
        assert_eq!(sh(&origin, &["rev-parse", &format!("{made}^")]), head);
        assert_eq!(sh(&origin, &["diff", "--name-only", &head, &made]), "plan/SESSION_PLAN.md");
        assert!(sh(&origin, &["show", &format!("{made}:plan/SESSION_PLAN.md")]).contains("| Mustafa.M | Merged: https://github.com/o/r/pull/45 |"));
        // The working copy: same HEAD, same changes, the plan file as it was.
        assert_eq!(sh(&ws, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(&ws, &["status", "--porcelain"]), status);
        assert_eq!(fs::read_to_string(ws.join("plan/SESSION_PLAN.md")).unwrap(), PLAN);
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod git_tests {
    use super::*;

    /// One read of a workspace runs hundreds of git calls inside a 12 s
    /// limit, so a call may not cost a fixed 25 ms wait.
    #[test]
    fn a_quick_git_call_returns_quickly() {
        let fastest = (0..20)
            .map(|_| {
                let t = Instant::now();
                assert!(git(&std::env::temp_dir(), &["--version"]).is_some());
                t.elapsed()
            })
            .min()
            .unwrap();
        assert!(fastest < Duration::from_millis(20), "{fastest:?}");
    }
}

#[cfg(test)]
mod repo_in_tests {
    use super::repo_in;

    #[test]
    fn leaves_the_full_stop_out() {
        assert_eq!(repo_in("Work in code/torch-core-backend. If git").as_deref(), Some("code/torch-core-backend"));
        assert_eq!(repo_in("code/Contact-Center/CLAUDE.md").as_deref(), Some("code/Contact-Center"));
        assert_eq!(repo_in("see code/my.repo, then").as_deref(), Some("code/my.repo"));
        assert_eq!(repo_in("code/... and code/x.").as_deref(), Some("code/x"));
    }
}

#[cfg(test)]
mod kept_tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mewo-kept-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_plan_is_read_again_when_it_changes_and_its_folders_every_time() {
        let ws = folder("plan");
        let dir = ws.join("f");
        fs::create_dir_all(&dir).unwrap();
        let write = |goal: &str| fs::write(dir.join("SESSION_PLAN.md"), format!("# Plan\n\n## Session 1: {goal}\n\n**Prompt:**\n\n```\nWork in code/app\n```\n")).unwrap();
        let read = || parse_plan(&ws, &dir, "f").map(|p| (p.file, p.sessions[0].goal.clone(), p.sessions[0].folder.clone()));
        assert!(read().is_none());
        write("one");
        let at = |p: PathBuf| p.to_string_lossy().into_owned();
        assert_eq!(read().unwrap(), ("f/SESSION_PLAN.md".into(), "one".into(), at(ws.clone())));
        // The same length, written right after: still another plan.
        write("two");
        assert_eq!(read().unwrap().1, "two");
        // The repository is checked out, the plan untouched.
        fs::create_dir_all(ws.join("code/app/.git")).unwrap();
        assert_eq!(read().unwrap().2, at(ws.join("code/app")));
        fs::remove_file(dir.join("SESSION_PLAN.md")).unwrap();
        assert!(read().is_none());
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn a_session_on_hold_does_not_start() {
        for cell in ["On hold", "**On hold** (question 103)", "**On hold** (question 103) and **Blocked** (question 102)", "on hold: waits for an answer"] {
            assert!(on_hold(cell) && says_blocked(cell), "{cell}");
        }
        for cell in ["Not started. **May change** (question 103)", "Not started", "Blocked: on hold", "On holding", "On", "", "\u{645}\u{639}\u{644}\u{642}"] {
            assert!(!on_hold(cell), "{cell}");
        }
        assert!(!says_blocked("Blockedness") && !says_blocked("Not started"));
        // An open pull request does not lift the hold in the plan.
        assert_eq!(status_to_write("**On hold** (question 103)", "review"), None);

        let ws = folder("hold");
        let dir = ws.join("f");
        fs::create_dir_all(&dir).unwrap();
        // The columns and cells of the release 2 plan this was written for.
        let row = |n: u32, dep: &str, status: &str| format!("| {n} | Goal | back end | Architecture | 1 | 2,100 | {dep} | {status} |\n");
        let mut text = "# Plan\n\n| | |\n|---|---|\n| Branch | `feature/a-x-2`, the same name everywhere |\n| Made from | `feature/a-x` |\n\n## Order\n\n| # | Session | Where | Level | Tier | Lines | Depends on | Status |\n|---|---|---|---|---|---|---|---|\n".to_string();
        text += &(row(25, "none", "Not started") + &row(34, "none", "Not started. **May change** (question 103)") + &row(27, "25", "**On hold** (question 103)") + &row(31, "none", "**On hold** (question 103)") + &row(32, "31", "Not started") + &row(36, "none", "**On hold** (question 103) and **Blocked** (question 102)"));
        for n in [25, 34, 27, 31, 32, 36] {
            text += &format!("\n## Session {n}: Goal\n\n**Prompt:**\n\n```text\nBuild it\n```\n");
        }
        fs::write(dir.join("SESSION_PLAN.md"), text).unwrap();
        let plan = parse_plan(&ws, &dir, "f").unwrap();
        assert_eq!((plan.branch.as_str(), plan.made_from.as_str()), ("feature/a-x-2", "feature/a-x"));
        let mut f = Feature { key: "a/x-2".into(), plan: Some(plan), ..Feature::default() };
        enrich(&mut f, &[], &[]);
        let stand: Vec<(u32, &str)> = f.plan.as_ref().unwrap().sessions.iter().map(|s| (s.n, s.effective.as_str())).collect();
        assert_eq!(stand, [(25, "ready"), (27, "blocked"), (31, "blocked"), (32, "waiting"), (34, "ready"), (36, "blocked")]);
        assert_eq!(f.plan.unwrap().sessions[2].note, "On hold in the plan");
        let _ = fs::remove_dir_all(&ws);
    }

    /// Release 2 beside release 1: `first/code/app` is a repository on release
    /// 1's branch, with work in it; `second` is a worktree of the workspace.
    #[test]
    fn a_second_folder_of_the_workspace_gets_its_own_code() {
        let root = folder("second").canonicalize().unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let all = [&["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"][..], args].concat();
            git_now(dir, &all, 20).unwrap_or_else(|| panic!("git {args:?} in {}", dir.display()))
        };
        let (first, origin) = (root.join("first"), root.join("origin.git"));
        let app = first.join("code/app");
        fs::create_dir_all(&app).unwrap();
        run(&root, &["init", "-q", "--bare", "-b", "main", &origin.to_string_lossy()]);
        run(&app, &["init", "-q", "-b", "main"]);
        run(&app, &["remote", "add", "origin", &origin.to_string_lossy()]);
        run(&app, &["commit", "-q", "--allow-empty", "-m", "main"]);
        run(&app, &["switch", "-q", "-c", "feature/x"]);
        fs::write(app.join("one.txt"), "release 1\n").unwrap();
        run(&app, &["add", "-A"]);
        run(&app, &["commit", "-q", "-m", "release 1"]);
        run(&app, &["push", "-q", "origin", "main", "feature/x"]);
        // Someone is at work in it.
        fs::write(app.join("one.txt"), "release 1, being edited\n").unwrap();
        fs::write(app.join("new.txt"), "new\n").unwrap();
        run(&first, &["init", "-q", "-b", "feature/x"]);
        run(&first, &["commit", "-q", "--allow-empty", "-m", "records"]);
        let ws = first.join("code/.worktrees/second");
        run(&first, &["worktree", "add", "-q", "-b", "feature/x-2", &ws.to_string_lossy()]);
        fs::create_dir_all(ws.join("code/app")).unwrap();
        fs::write(ws.join("code/app/.DS_Store"), "").unwrap();
        let of_release_1 = || (run(&app, &["branch", "--show-current"]), run(&app, &["rev-parse", "HEAD"]), run(&app, &["status", "--porcelain"]), fs::read_to_string(app.join("one.txt")).unwrap());
        let before = of_release_1();

        assert_eq!(main_checkout(&ws), Some(first.clone()));
        assert!(main_checkout(&first).is_none() && main_checkout(&app).is_none() && main_checkout(&root).is_none());
        // Not from main in silence, nor from a branch that is not there.
        let why = ready_repo(&ws, "code/app", "feature/x-2", "").unwrap_err();
        assert!(why.contains("| Made from | `feature/x` |"), "{why}");
        assert!(ready_repo(&ws, "code/app", "feature/x-2", "feature/y").unwrap_err().contains("no such branch"));
        assert!(ready_repo(&ws, "code/none", "feature/x-2", "feature/x").unwrap_err().contains("not fetched"));
        assert!(!is_repo(&ws.join("code/app")));

        let did = ready_repo(&ws, "code/app", "feature/x-2", "feature/x").unwrap();
        assert!(did.contains("created feature/x-2 from origin/feature/x"), "{did}");
        assert_eq!(run(&origin, &["rev-parse", "feature/x-2"]), before.1);
        assert_eq!(fs::read_to_string(ws.join("code/app/one.txt")).unwrap(), "release 1\n");
        // On no branch: a session can switch to the feature branch in its own.
        assert_eq!(run(&ws.join("code/app"), &["branch", "--show-current"]), "");
        assert_eq!(ready_repo(&ws, "code/app", "feature/x-2", "feature/x").unwrap(), READY);

        let wt = worktree_for(&ws, "code/app", "S25", "feature/x-2-s25", "feature/x-2").unwrap();
        assert_eq!(wt, ws.join("code/.worktrees/app-S25"));
        assert_eq!((run(&wt, &["branch", "--show-current"]), run(&wt, &["rev-parse", "HEAD"])), ("feature/x-2-s25".to_string(), before.1.clone()));
        run(&wt, &["switch", "-q", "feature/x-2"]);
        // Release 1's folder is as it was: branch, commit, and what is not committed.
        assert_eq!(of_release_1(), before);
        assert_eq!(run(&origin, &["rev-parse", "feature/x"]), before.1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_next_release_in_the_same_folder_is_not_made_from_main() {
        let repo = folder("next");
        let run = |args: &[&str]| assert!(git_now(&repo, args, 20).is_some(), "git {args:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "x"]);
        run(&["branch", "feature/x"]);
        assert!(prepare_repo(&repo, "feature/x-2", "").unwrap_err().contains("Made from"));
        assert_eq!(prepare_repo(&repo, "feature/x-2", "feature/x").unwrap(), "created the branch from feature/x");
        // Another feature that happens to end in a number is made from main, as before.
        assert_eq!(prepare_repo(&repo, "feature/y-2", "").unwrap(), "created the branch from main");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn branches_are_kept_until_forgotten() {
        let repo = folder("refs");
        let run = |args: &[&str]| assert!(git(&repo, args).is_some(), "git {args:?}");
        run(&["init", "-q"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"]);
        run(&["branch", "one"]);
        let has = |b: &str| branch_refs(&repo).contains(&format!("refs/heads/{b}"));
        assert!(has("one"));
        run(&["branch", "two"]);
        forget_refs(Some(&repo));
        assert!(has("two"));
        // A call that fails is not kept as "no branches".
        assert!(branch_refs(&repo.join("nothing")).is_empty());
        assert!(!REFS.lock().unwrap().iter().any(|(p, _, _)| p.ends_with("nothing")));
        let _ = fs::remove_dir_all(&repo);
    }
}
