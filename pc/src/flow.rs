//! The flow runner (v1.8; policy V1.5 since v3.8): drives a feature
//! through the policy's steps, from the app's Brief (step 0) and the part
//! spec (step 1b) to production. Claude's work runs as Mewo Session windows that Mewo starts
//! with the right prompt and skill; people's decisions come back as
//! signatures from their phones. Per feature, `<state>/flow.json` keeps
//! the autopilot switch, what was started or asked and when, the
//! estimates, and a short log.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::artifacts;
use crate::config::now_ms;
use crate::paths;
use crate::policy::{self, Feature};
use crate::sessions::Session;

/// The roles the policy names, in the order the phone lists them.
pub const ROLES: [&str; 9] = policy::ROLES;
/// Who gives an estimate (policy Checklist B).
pub const ESTIMATE_ROLES: [&str; 3] = ["Design lead", "FE lead", "BE lead"];

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct Run {
    pub step: u8,
    pub started: u64,
    /// What the step produced when it started, to see it change.
    pub note: String,
    /// v2.6: the headless process, when the build autopilot started it.
    pub pid: u32,
    /// v2.8: the folder it runs in (its own worktree).
    pub folder: String,
    /// When the plan's Status turned to Blocked during this run (tidy.rs):
    /// the daemon itself writes "In review" or "Merged" over that word.
    pub blocked_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct Estimate {
    pub role: String,
    pub name: String,
    pub days: f64,
    pub assumptions: String,
    pub ts: u64,
}

/// One write the flow made (v1.9), so it can be rolled back: the files,
/// the commit when there was one, and what else to undo.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct Journal {
    pub id: u64,
    pub ts: u64,
    /// `sign`, `prd`, `release`, `export`, `uat`, `estimate`,
    /// `estimates_done`, `plan_status`, `run`, `start`, `ask`,
    /// `new_feature`, `close`.
    pub kind: String,
    pub title: String,
    /// Workspace-relative.
    pub files: Vec<String>,
    pub commit: String,
    pub undoable: bool,
    pub undone: bool,
    pub data: Value,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct FlowState {
    pub autopilot: bool,
    pub runs: Vec<Run>,
    pub history: Vec<Journal>,
    /// `gate|role` → when it was asked for.
    pub asked: HashMap<String, u64>,
    pub estimates: Vec<Estimate>,
    pub estimates_done: bool,
    pub log: Vec<Value>,
    pub released_at: u64,
    pub closed_at: u64,
    /// v2.2: the PRD family the feature follows (`{App}_{Name}`, the file
    /// name before `_PRD_V`); empty when the name match decides.
    pub prd: String,
    /// v2.4: the design was restarted at this time (ms); boards made
    /// before it no longer count.
    pub design_since: u64,
    /// v2.6: the build autopilot. Every ready session starts by itself,
    /// `build_parallel` at a time across the network; a pull request gets
    /// a reviewer session that merges it when `build_review`; a session
    /// that stops without a pull request is reminded, run again, then
    /// handed to a person.
    pub build_auto: bool,
    pub build_parallel: u8,
    /// Reviews are Claude's unless this is set.
    pub build_no_review: bool,
    /// Session number → when its review session started.
    pub reviews: HashMap<u32, u64>,
    /// Session number → when it was reminded to open its pull request.
    pub nudged: HashMap<u32, u64>,
    /// v2.7: paused until this time (ms); the loop turns the build back on then.
    pub build_resume_at: u64,
    /// v2.9: the daemon merges a pull request itself when its review ended
    /// with PASS (your choice: no second GitHub account, no approval on
    /// GitHub, the review comment is the record).
    pub build_merge_on_pass: bool,
    /// v3.0: "Build with me": each session opens in a terminal window you
    /// watch, and asks you where the plan says to ask, instead of running
    /// headless and deciding by itself.
    pub build_attended: bool,
    /// The window of a merged session closes by itself (`tidy`).
    pub build_close_done: bool,
    /// The model a person picked for the sessions of the plan
    /// (`runner::MODELS`); empty: each session's tier decides.
    pub build_model: String,
    /// v3.3: what every session the build starts is told after its plan
    /// prompt: the instructions of this run of the plan.
    pub build_note: String,
    /// v3.8 (policy V1.5): the alignment review was held (step 3), with
    /// the design track the design lead picked.
    pub aligned_at: u64,
    pub design_track: String,
    /// The spec's decided version is saved (step 1b), when its changelog
    /// does not say so; or the part adds or changes no page (no spec).
    pub spec_decided: bool,
    pub no_page: bool,
    /// v3.3: sessions the build never starts.
    pub build_hold: Vec<u32>,
    /// v3.3: the order sessions start in when more are ready than "at a
    /// time" allows; the rest follow in the plan's order.
    pub build_order: Vec<u32>,
    /// v3.3: attempts that no longer count, by session: a session resumed
    /// on purpose counts its attempts again from there.
    pub attempts_base: HashMap<u32, u32>,
    /// Sessions whose count starts again at the next tick, which knows
    /// their attempts.
    pub attempts_reset: Vec<u32>,
    /// v4.18: the sessions the user was told have no prompt.
    pub prompt_told: Vec<u32>,
}

/// v4.18: the sessions of a plan that could start now but have no prompt.
pub fn without_prompt(plan: &crate::policy::Plan, hold: &[u32]) -> Vec<u32> {
    plan.sessions.iter().filter(|s| s.effective == "ready" && s.prompt.trim().is_empty() && !hold.contains(&s.n)).map(|s| s.n).collect()
}

/// "Session 25 has no prompt yet…" (the page says the same: `noPrompt` in index.html).
pub fn no_prompt_text(missing: &[u32]) -> String {
    match missing {
        [] => String::new(),
        [n] => format!("Session {n} has no prompt yet, so the build cannot start it. Write its prompt in SESSION_PLAN.md."),
        [first @ .., last] => format!("Sessions {} and {last} have no prompt yet, so the build cannot start them. Write their prompts in SESSION_PLAN.md.", first.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")),
    }
}

impl FlowState {
    pub fn last_run(&self, step: u8) -> Option<&Run> {
        self.runs.iter().rev().find(|r| r.step == step)
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.log.push(json!({"ts": now_ms(), "text": text.into()}));
        while self.log.len() > 40 {
            self.log.remove(0);
        }
    }
}

fn file() -> PathBuf {
    paths::state_dir().join("flow.json")
}

fn load_all() -> HashMap<String, FlowState> {
    fs::read_to_string(file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

type States = std::sync::Arc<HashMap<String, FlowState>>;
static KEPT: std::sync::Mutex<Option<(PathBuf, policy::Stamp, States)>> = std::sync::Mutex::new(None);

/// The same, for reading only: parsed again when the file changed. One list
/// of features asks for it hundreds of times. `update` reads the file itself.
fn states() -> States {
    let file = file();
    // Looked at before the read: a change in between is seen the next time.
    let Some(stamp) = policy::stamp(&file) else { return States::default() };
    let mut kept = KEPT.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((f, s, map)) = kept.as_ref() {
        if *f == file && *s == stamp {
            return map.clone();
        }
    }
    let map = States::new(load_all());
    *kept = Some((file, stamp, map.clone()));
    map
}

/// Written beside the file and moved over it, so a reader never sees half
/// of it (which would read as "no state at all").
fn save_all(map: &HashMap<String, FlowState>) {
    let _ = fs::create_dir_all(paths::state_dir());
    let Ok(text) = serde_json::to_string_pretty(map) else { return };
    let tmp = paths::state_dir().join(format!("flow.json.{}.tmp", std::process::id()));
    if fs::write(&tmp, text).is_err() || fs::rename(&tmp, file()).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// One change at a time: the daemon's loops and its threads all write here.
static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
thread_local! {
    /// Set while this thread is inside `update`, so a change made from
    /// within a change does not wait for itself.
    static IN_UPDATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn flow_key(ws: &Path, key: &str) -> String {
    format!("{}|{key}", ws.display())
}

pub fn get(ws: &Path, key: &str) -> FlowState {
    states().get(&flow_key(ws, key)).cloned().unwrap_or_default()
}

/// Every feature's state, with its workspace and key.
pub fn all() -> Vec<(String, String, FlowState)> {
    load_all().into_iter().filter_map(|(k, st)| k.rsplit_once('|').map(|(ws, key)| (ws.to_string(), key.to_string(), st))).collect()
}

pub fn update(ws: &Path, key: &str, f: impl FnOnce(&mut FlowState)) -> FlowState {
    let nested = IN_UPDATE.with(|c| c.replace(true));
    let _one = (!nested).then(|| WRITING.lock().unwrap_or_else(|p| p.into_inner()));
    struct Out(bool);
    impl Drop for Out {
        fn drop(&mut self) {
            IN_UPDATE.with(|c| c.set(self.0));
        }
    }
    let _out = Out(nested);
    let mut all = load_all();
    let entry = all.entry(flow_key(ws, key)).or_default();
    f(entry);
    let out = entry.clone();
    save_all(&all);
    out
}

// ---------------------------------------------------------------------------
// roles: context/roles.md
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone, Default, Debug)]
pub struct Role {
    pub role: String,
    pub name: String,
    pub phone: String,
    /// The PC (its Mewo name) this person's sessions run on (v2.0).
    pub pc: String,
    /// The Plane user id (v2.1).
    pub plane: String,
}

fn roles_file(ws: &Path) -> PathBuf {
    ws.join("context").join("roles.md")
}

/// `| Role | Name | Phone |` rows of `context/roles.md`.
pub fn roles(ws: &Path) -> Vec<Role> {
    let Ok(text) = fs::read_to_string(roles_file(ws)) else { return Vec::new() };
    let mut out = Vec::new();
    for l in text.lines() {
        let t = l.trim();
        if !t.starts_with('|') || t.contains("---") {
            continue;
        }
        let c: Vec<String> = t.trim_matches('|').split('|').map(|x| x.trim().to_string()).collect();
        if c.len() < 2 || c[0].eq_ignore_ascii_case("role") {
            continue;
        }
        out.push(Role { role: c[0].clone(), name: c[1].clone(), phone: c.get(2).cloned().unwrap_or_default(), pc: c.get(3).cloned().unwrap_or_default(), plane: c.get(4).cloned().unwrap_or_default() });
    }
    out
}

pub fn role_named(ws: &Path, role: &str) -> Option<Role> {
    roles(ws).into_iter().find(|r| r.role.eq_ignore_ascii_case(role))
}

/// Writes or replaces a role's row. An empty name removes the row.
pub fn set_role(ws: &Path, role: &str, name: &str, phone: &str, pc: &str, plane: &str) -> Result<Vec<Role>, String> {
    let role = ROLES.iter().find(|r| r.eq_ignore_ascii_case(role)).ok_or_else(|| format!("Unknown role {role}. The policy's roles: {}", ROLES.join(", ")))?;
    let mut list = roles(ws);
    list.retain(|r| !r.role.eq_ignore_ascii_case(role));
    if !name.trim().is_empty() {
        list.push(Role { role: role.to_string(), name: name.trim().to_string(), phone: phone.trim().to_string(), pc: pc.trim().to_string(), plane: plane.trim().to_string() });
    }
    list.sort_by_key(|r| ROLES.iter().position(|x| x.eq_ignore_ascii_case(&r.role)).unwrap_or(99));
    let mut out = String::from("# Roles\n\nWho holds each role of the TORCH Agentic Development Policy, the phone (Mewo on Fire) that reaches them, the PC their sessions run on, and their Plane user. Written from the phones and the console; edit by hand if you like.\n\n| Role | Name | Phone | PC | Plane |\n|---|---|---|---|---|\n");
    for r in &list {
        out.push_str(&format!("| {} | {} | {} | {} | {} |\n", r.role, r.name, r.phone, r.pc, r.plane));
    }
    let path = roles_file(ws);
    let _ = fs::create_dir_all(path.parent().unwrap_or(ws));
    fs::write(&path, out).map_err(|e| e.to_string())?;
    Ok(list)
}

// ---------------------------------------------------------------------------
// the next action
// ---------------------------------------------------------------------------

/// What the flow does next for a feature. `kind`: `run` (a Claude session),
/// `ask` (signatures), `estimates`, `export` (designs to the handoff
/// folder), `start` (a planned session), `release`, `close`, `wait`,
/// `done`, `mark` (v3.8: a fact a person records, `gate` says which:
/// `spec_decided` or `aligned`).
#[derive(Serialize, Clone, Default, Debug)]
pub struct Action {
    pub kind: String,
    /// The policy's step number (0..=12); `code` as the policy writes it
    /// ("1b" for the spec draft, whose number is 1).
    pub step: u8,
    pub code: String,
    pub title: String,
    pub detail: String,
    pub gate: String,
    pub roles: Vec<String>,
    pub session: u32,
    pub prompt: String,
    pub folder: String,
    /// Autopilot may do it by itself.
    pub auto: bool,
}

fn action(kind: &str, step: u8, title: impl Into<String>, detail: impl Into<String>) -> Action {
    Action { kind: kind.to_string(), step, code: step.to_string(), title: title.into(), detail: detail.into(), auto: matches!(kind, "run" | "ask" | "export" | "start" | "release"), ..Action::default() }
}

/// The policy's number of a step code ("1b" is 1).
pub fn step_of(code: &str) -> u8 {
    code.trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse().unwrap_or(0)
}

/// The app's display name: the notebook's first heading.
pub fn app_name(ws: &Path, app: &str) -> String {
    policy::app_display(ws, app)
}

fn feature_words(slug: &str) -> String {
    slug.split('-')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A session is working on this feature right now.
fn busy(f: &Feature, sessions: &[Session]) -> Option<String> {
    sessions
        .iter()
        .find(|s| s.feature == f.key && !s.explains && matches!(s.state.as_str(), "working" | "waiting"))
        .map(|s| s.short.clone())
}

/// A session of this feature that started after `since` has finished.
fn finished_since(f: &Feature, sessions: &[Session], since: u64) -> bool {
    sessions.iter().any(|s| s.feature == f.key && !s.explains && s.last_ts > since && matches!(s.state.as_str(), "idle" | "ended"))
}

/// The run of `step` is still fresh: started under 15 minutes ago, so its
/// session may not have reported yet.
fn fresh_run(flow: &FlowState, step: u8) -> bool {
    flow.last_run(step).map(|r| now_ms().saturating_sub(r.started) < 15 * 60 * 1000).unwrap_or(false)
}

/// The spec's session (step 1b, run as step 1 with the note `spec`) is fresh.
fn fresh_spec_run(flow: &FlowState) -> bool {
    flow.runs.iter().rev().find(|r| r.step == 1 && r.note.starts_with("spec")).map(|r| now_ms().saturating_sub(r.started) < 15 * 60 * 1000).unwrap_or(false)
}


fn design_artifacts(f: &Feature, sessions: &[Session], since: u64) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for s in sessions.iter().filter(|s| s.feature == f.key) {
        for a in &s.artifacts {
            // Boards from before a restart of the design (v2.4) are out.
            let ts = if a.ts < 10_000_000_000 { a.ts * 1000 } else { a.ts };
            if since > 0 && ts < since {
                continue;
            }
            if a.kind == "design" && a.local && !a.id.is_empty() {
                out.push((a.id.clone(), a.title.clone()));
            }
        }
    }
    out
}

/// The prompt of a step's Claude session (policy V1.5): "0" the App Brief,
/// "1" the PRD draft, "1b" the part spec, "2" the estimates into the PRD,
/// "4" the design, "7" the handoff intake, "8" the session plan.
pub fn prompt_for(code: &str, ws: &Path, f: &Feature, flow: &FlowState) -> String {
    let app = app_name(ws, &f.app);
    let feature = feature_words(&f.slug);
    let dir = &f.dir;
    // The folder the PRD really is in; the app's usual one when none is found.
    let prd_folder = prd_seen(ws, f)
        .and_then(|p| p.parent().and_then(|d| d.strip_prefix(ws).ok()).map(|d| format!("{}/", d.display())))
        .unwrap_or_else(|| format!("torch-product/Business OS/Business OS - apps/{app}/PRD/"));
    // v2.3: the design system the feature follows.
    let ds_glare = f.design["glare"].as_bool().unwrap_or(true);
    let ds_name = f.design["name"].as_str().unwrap_or("Glare").to_string();
    let ds_dir = f.design["dir"].as_str().unwrap_or("").to_string();
    let ds_ref = f.design["reference"].as_str().unwrap_or("").to_string();
    let design_rule = if ds_glare {
        "following the Glare design system (the rules in context/rules/) and the app's design principles".to_string()
    } else {
        format!(
            "following the {ds_name} design system, not Glare: its checkout is {} in the workspace (see {dir}/DESIGN_SYSTEM.md); read {} first, and draw every screen on its app shell and its components, with its tokens, and the app's design principles",
            if ds_dir.is_empty() { "not in the workspace yet".to_string() } else { ds_dir.clone() },
            if ds_ref.is_empty() { format!("{dir}/DESIGN_SYSTEM.md") } else if ds_dir.is_empty() { ds_ref.clone() } else { format!("{ds_ref} (paths under {ds_dir})") }
        )
    };
    let design_note = if ds_glare {
        String::new()
    } else {
        format!(" The feature's design system is {ds_name}{} (see {dir}/DESIGN_SYSTEM.md), so the skill's token and component checks are against it, not Glare: its theme files are the variables and its component folders the component set; map every value to them and say so at the top of the README.", if ds_dir.is_empty() { String::new() } else { format!(" at {ds_dir}") })
    };
    let design_plan = if ds_glare {
        String::new()
    } else {
        format!(" Design system: {ds_name}{} (see {dir}/DESIGN_SYSTEM.md); the build sessions start from it, copying the structure of its example module, not from Glare alone.", if ds_dir.is_empty() { String::new() } else { format!(" at {ds_dir}") })
    };
    let brief_folder = prd_folder.strip_suffix("PRD/").map(|p| format!("{p}Brief/")).unwrap_or_else(|| format!("torch-product/Business OS/Business OS - apps/{app}/Brief/"));
    let brief = if f.brief.is_empty() { "(none found yet: look in the app's Brief/ folder)".to_string() } else { f.brief.clone() };
    let stem = f.prd.find("_PRD_V").map(|i| f.prd[..i].to_string()).unwrap_or_else(|| format!("{}_{}", app.replace(' ', "_"), feature.replace(' ', "_")));
    let and_spec = if f.spec.is_empty() { String::new() } else { format!(" and the spec {}", f.spec) };
    let track = if f.design_track.is_empty() { String::new() } else { format!(" The design track is {}.", f.design_track) };
    match code {
        "0" => format!(
            "We are about to plan the {app} app (notebook app-notebooks/{}/). It has no signed App Brief, and policy V1.5 drafts no PRD without one. Use the app-brief skill with grill-me to write the app's Brief: the app (what it does, who uses it, what it owns and what it reads); its parts, each with one line on what it owns and the modules it fills; its navigation tree, App, Module, (Sub-module,) Page, with page names only, each page marked with the part that builds it or as planned, and the pinned page; and the Apps Catalog lines it confirms or changes. No routes, page detail, permissions, dates or estimates. Read the root CLAUDE.md, the app's CLAUDE.md, the Apps Catalog and any PRDs in \"{prd_folder}\" first. Ask me in rounds, offer your recommendation first with its source, and let me decide every question; offer two or three candidate trees before one is chosen. Save it as {}_Brief_V0.1.md in \"{brief_folder}\" and report Checklist M line by line. The product lead signs it and edits the Apps Catalog in the same session.",
            f.app, app.replace(' ', "_")
        ),
        "1" => format!(
            "We are starting the feature \"{feature}\" of the {app} app (notebook app-notebooks/{}/, branch {}). Use the prd-writer skill to draft its PRD from the app's signed Brief {brief} (\"{brief_folder}\"): the PRD covers one part of the Brief, names the part and the Brief version in its header, and keeps its In-Scope inside that part's \"what it owns\" line. Read the root CLAUDE.md, the app's CLAUDE.md, the Brief, the Apps Catalog and the app's existing PRDs in \"{prd_folder}\" first. Run grill-me: ask me your questions in rounds, offer your recommendation first with its source, and do not fill gaps yourself. Save the result as {{App}}_{{Part}}_PRD_V0.1.md in \"{prd_folder}\" (the part's name from the Brief), status Draft, with the changelog, and report the readiness checklist (policy Checklist A) line by line: In-Scope, Out-of-Scope and the permission names written, so the spec can start. When the part adds or changes no page, say so in Constraints and Assumptions: it then has no spec.",
            f.app, f.branch
        ),
        "1b" => format!(
            "Use the spec-writer skill to write the part spec of the PRD draft {} (\"{prd_folder}\") for the {app} app, feature \"{feature}\", following the Brief {brief}. The navigation step comes first (V0.1): this part's pages only, each with its route and tab title, the pinned page, and every route other apps open marked as a contract. Then the page sections, the shared conventions, entities and ownership, and what is open or waiting. Run grill-me with your recommendation first, and its source, on every question; the app owner decides each one. Keep the working files (the handoff, the decisions log, the open questions, the changes list, the check reports) in one copy in \"{prd_folder}Working/\" under the part's Part{{N}}_Spec folder. Mark every line that goes beyond the PRD \"(PRD V{{next}})\". Before each version from V0.2 on is saved, the independent check reads it against its sources. Save each version as {stem}_SPEC_V0.x.md beside the PRD, and stop at the decided version: every question that blocks build or the pilot is decided or waits on a named person with a due date, and the check found nothing left to fix. Write \"The decided version\" in that version's changelog row. Report Checklist N line by line.",
            f.prd
        ),
        "2" => {
            let rows: Vec<String> = flow.estimates.iter().map(|e| format!("| {} | {} | {} days | {} |", e.role, e.name, e.days, if e.assumptions.is_empty() { "-" } else { &e.assumptions })).collect();
            format!(
                "Use the prd-writer skill to make the next draft version of the PRD {} in \"{prd_folder}\" for the {app} app, feature \"{feature}\". The teams returned their estimates (policy step 2), made from the PRD draft{and_spec}:\n\n| Team | By | Effort | Assumptions |\n|---|---|---|---|\n{}\n\nAdd them to Release Plan and Milestones as a table, add a changelog row saying so, keep everything else as it is, and save it as a new file with the next draft version number. Never overwrite the earlier file.",
                f.prd, rows.join("\n")
            )
        }
        "4" => format!(
            "The PRD draft {}{and_spec} of the {app} app, feature \"{feature}\" (\"{prd_folder}\"), were agreed at the alignment review as the basis for design.{track} Design every page of the decided spec, with each view it offers, and every In-Scope item, with Claude Design: start a Design artifact (one for the whole feature) and add one board per screen and per state the policy asks for: empty, loading, error, filled and permission-denied, {design_rule}. The spec names each area of a page and what it holds; you decide how the areas are arranged. Record every change you make to the spec's content in a DESIGN_CHANGES.md in the part's working folder under \"{prd_folder}Working/\", tagged look only, spec V1.0, PRD V1.0 or decision; a change to what the system does, not how it looks, is the app owner's decision before it is designed. Name each board after its flow and screen. Ask me when a decision is the product team's. When every page and every In-Scope item has its boards, say that the design is ready to be proven.",
            f.prd
        ),
        "7" => format!(
            "Use the handoff-intake skill on the handoff in {dir}/handoff/ for the {app} app, feature \"{feature}\", against the signed PRD {}{} in \"{prd_folder}\". Validate first and report the gaps: every In-Scope item has a screen, every screen all its states, every value a variable of the design system, and every page, drawer and route of the signed spec a design file whose columns, states and messages match the spec. Anything missing goes back to design and is not guessed. Then clean, write the handoff README from context/templates/HANDOFF_README.md mapping each file to its PRD section and its spec page, add open questions to {dir}/OPEN_QUESTIONS.md, and fill in the intake section of {dir}/HANDOFF_CHECKLIST.md for the FE and BE leads to confirm.{design_note}",
            f.prd, if f.spec.is_empty() { String::new() } else { format!(" and the signed spec {}", f.spec) }
        ),
        "8" => format!(
            "Use the session-plan skill for the {app} app, feature \"{feature}\": the signed Brief {brief}, the signed PRD {}{} in \"{prd_folder}\", the handoff in {dir}/handoff/ with its README, {dir}/HANDOFF_CHECKLIST.md and {dir}/OPEN_QUESTIONS.md. Run grill-me first and ask me in rounds, with your recommendation first. Write {dir}/SESSION_PLAN.md from context/templates/SESSION_PLAN.md with the header (its Spec row: the signed spec, or none with the reason), the order table and one section per session: its one code repository, its level and tier, what to load first (the spec's page sections included), its paste-ready prompt, done-when checks and dependencies. Map each \"Write actions need\" line of the spec to permission leaves and flags. Branch: {}. Code repositories: {}.{design_plan}",
            f.prd,
            if f.spec.is_empty() { format!(", no spec ({})", if f.spec_none.is_empty() { "none found".to_string() } else { f.spec_none.clone() }) } else { format!(", the signed spec {}", f.spec) },
            f.branch,
            if f.repos.is_empty() { "see context/scripts/app-repos.conf".to_string() } else { f.repos.join(", ") }
        ),
        _ => String::new(),
    }
}

/// v3.3: the run's own instructions for the build: a note every session is
/// given, sessions held back, the order sessions start in, and sessions
/// whose attempts count again. Each is left as it is when not given.
pub fn set_build_run(ws: &Path, f: &Feature, note: Option<String>, hold: Option<Vec<u32>>, order: Option<Vec<u32>>, fresh: Option<Vec<u32>>) -> Value {
    let st = update(ws, &f.key, |st| {
        if let Some(n) = &note {
            st.build_note = n.trim().to_string();
            st.note(if n.trim().is_empty() { "Build note cleared".to_string() } else { format!("Build note set ({} characters): every session the build starts gets it after its prompt", n.trim().chars().count()) });
        }
        if let Some(h) = &hold {
            st.build_hold = h.clone();
            st.note(format!("Held back from the build: {}", if h.is_empty() { "none".to_string() } else { h.iter().map(u32::to_string).collect::<Vec<_>>().join(", ") }));
        }
        if let Some(o) = &order {
            st.build_order = o.clone();
            st.note(format!("Start order: {}", o.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")));
        }
        if let Some(r) = &fresh {
            for n in r {
                if !st.attempts_reset.contains(n) {
                    st.attempts_reset.push(*n);
                }
            }
            st.note(format!("Attempts count again from now for session {}", r.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")));
        }
    });
    json!({"ok": true, "note": st.build_note, "hold": st.build_hold, "order": st.build_order, "attempts_reset": st.attempts_reset, "attempts_base": st.attempts_base})
}

/// v2.6: the build autopilot on or off, with how many sessions run at a
/// time and whether Claude checks and merges the pull requests for the
/// builder (policy V1.5: no second reader; Checklist F).
pub fn set_build(ws: &Path, f: &Feature, on: bool, parallel: Option<u8>, review: Option<bool>, resume_at: u64, merge_on_pass: Option<bool>, attended: Option<bool>) -> Value {
    let prev = get(ws, &f.key).build_auto;
    // Only the merge switch: no journal, no change to the rest.
    if let (Some(m), true) = (merge_on_pass, on == prev && parallel.is_none() && review.is_none() && attended.is_none() && resume_at == 0) {
        let st = update(ws, &f.key, |st| {
            st.build_merge_on_pass = m;
            st.note(if m { "Merge on pass on: a pull request whose review ends with PASS is merged by the daemon" } else { "Merge on pass off: you merge. Sessions and reviews that run already keep what they were told" });
        });
        return json!({"ok": true, "on": st.build_auto, "parallel": st.build_parallel, "review": !st.build_no_review, "resume_at": st.build_resume_at, "merge_on_pass": st.build_merge_on_pass, "attended": st.build_attended});
    }
    let st = update(ws, &f.key, |st| {
        if let Some(m) = merge_on_pass {
            st.build_merge_on_pass = m;
        }
        st.build_auto = on;
        st.build_resume_at = if on { 0 } else { resume_at };
        if let Some(p) = parallel {
            st.build_parallel = p.clamp(1, 6);
        }
        if let Some(r) = review {
            st.build_no_review = !r;
        }
        if let Some(a) = attended {
            st.build_attended = a;
        }
        if st.build_parallel == 0 {
            st.build_parallel = 2;
        }
        if on {
            st.autopilot = true;
            if !prev {
                st.prompt_told.clear(); // turned on again: say it again
            }
        }
        st.note(if on { "Build autopilot on".to_string() } else if resume_at > 0 { "Build paused: what runs finishes, nothing new starts until it resumes".to_string() } else { "Build autopilot off".to_string() });
    });
    let title = if on {
        format!("Build autopilot on: {} at a time, {}, {}", st.build_parallel, if st.build_attended { "in windows you watch" } else { "headless" }, who_merges(!st.build_no_review, st.build_merge_on_pass))
    } else if resume_at > 0 {
        "Build paused".to_string()
    } else {
        "Build autopilot off".to_string()
    };
    journal(ws, &f.key, "build", &title, Vec::new(), "", true, json!({"prev": prev, "on": on}));
    json!({"ok": true, "on": st.build_auto, "parallel": st.build_parallel, "review": !st.build_no_review, "resume_at": st.build_resume_at, "merge_on_pass": st.build_merge_on_pass, "attended": st.build_attended})
}

/// What the two boxes of the build come to (the page says the same: `whoMerges`).
fn who_merges(review: bool, merge: bool) -> &'static str {
    match (review, merge) {
        (true, true) => "Claude checks and merges",
        (true, false) => "Claude checks, you merge",
        (false, true) => "each session merges its own",
        (false, false) => "you merge",
    }
}

/// The model of the feature's next build sessions, from the console:
/// `build_set {model}`. Empty: by tier. What runs keeps its model.
pub fn set_build_model(ws: &Path, f: &Feature, model: &str) -> Value {
    let model = model.trim().to_ascii_lowercase();
    if !model.is_empty() && !crate::runner::MODELS.contains(&model.as_str()) {
        return json!({"ok": false, "error": format!("model is one of {}, or empty for the tier's", crate::runner::MODELS.join(", "))});
    }
    let st = update(ws, &f.key, |st| {
        st.note(if model.is_empty() { "New build sessions run on their tier's model".to_string() } else { format!("New build sessions run on {model}") });
        st.build_model = model;
    });
    json!({"ok": true, "model": st.build_model})
}

/// v2.7: the headless runs and reviews of a feature that are alive.
pub fn alive_pids(st: &FlowState) -> Vec<u32> {
    let mut out: Vec<u32> = st.runs.iter().filter(|r| r.pid != 0 && crate::runner::alive(r.pid)).map(|r| r.pid).collect();
    for j in &st.history {
        if j.kind == "review" {
            if let Some(p) = j.data.get("pid").and_then(Value::as_u64) {
                let p = p as u32;
                if p != 0 && crate::runner::alive(p) && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// v2.4: a step's session again ("0" the Brief, "1" the PRD draft, "1b"
/// the spec, "2" the estimates into the PRD, "4" the design, "7" the
/// intake, "8" the session plan), whatever the flow offers now; the prompt
/// is the step's as it stands, so a changed design system or PRD reaches
/// it. For the design, the boards made earlier are superseded.
pub fn redo_action(ws: &Path, f: &Feature, flow: &FlowState, code: &str) -> Option<Action> {
    let prompt = prompt_for(code, ws, f, flow);
    if prompt.is_empty() {
        return None;
    }
    let title = match code {
        "0" => "Work on the App Brief again",
        "1" => "Draft the PRD again",
        "1b" => "Work on the spec again",
        "2" => "Put the estimates in the PRD again",
        "4" => "Design the screens again",
        "7" => "Run the handoff intake again",
        "8" => "Write the session plan again",
        _ => "Run the step again",
    };
    let mut a = action("run", step_of(code), title, "A new Claude session with the step's prompt as it stands now.");
    a.code = code.to_string();
    a.prompt = if code == "4" { format!("{prompt} Start a new Design artifact: the boards made earlier for this feature are superseded.") } else { prompt };
    a.folder = ws.to_string_lossy().into_owned();
    a.auto = false;
    Some(a)
}

/// Where the flow stands and what it does next (policy V1.5, section 4).
pub fn next_action(ws: &Path, f: &Feature, flow: &FlowState, sessions: &[Session]) -> Action {
    // Who of the gate's signers (policy V1.5) has not signed yet.
    let open_roles = |gate: &str| -> Vec<String> {
        let Some(g) = f.gates.iter().find(|g| g.id == gate) else { return policy::signers(gate).iter().map(|r| r.to_string()).collect() };
        let open: Vec<String> = g.roles.iter().filter(|r| !g.signatures.iter().any(|s| s.get("role").and_then(Value::as_str).map(|x| x.eq_ignore_ascii_case(r)).unwrap_or(false))).cloned().collect();
        if open.is_empty() { g.roles.clone() } else { open }
    };
    let passed = |gate: &str| f.gates.iter().find(|g| g.id == gate).map(|g| g.signed || g.waived).unwrap_or(false);
    let ws_folder = ws.to_string_lossy().into_owned();
    let run = |code: &str, title: &str, detail: &str| -> Action {
        let mut a = action("run", step_of(code), title, detail);
        a.code = code.to_string();
        a.prompt = prompt_for(code, ws, f, flow);
        a.folder = ws_folder.clone();
        a
    };
    let wait = |code: &str, title: &str, detail: &str| -> Action {
        let mut a = action("wait", step_of(code), title, detail);
        a.code = code.to_string();
        a.auto = false;
        a
    };
    if let Some(short) = busy(f, sessions) {
        let mut a = wait(&f.step_code, "Claude is at work", &format!("Session {short} is running for this feature. The flow waits for it."));
        a.step = f.step;
        return a;
    }
    if f.light {
        if f.released {
            return action("done", 12, "Released", "The light-path record is complete.");
        }
        let mut a = action("ask", f.step, "Light-path record", "The app owner and the tech lead agree it is small and sign Checklist L (policy V1.5 section 11).");
        a.gate = "light".to_string();
        a.roles = open_roles("light");
        return a;
    }
    if f.released {
        if flow.released_at == 0 {
            let mut a = action("release", 12, "Record the release", "The PRD's status becomes Released, with a changelog row; RELEASE.md is the release record.");
            if let Some(why) = release_hold(ws, f, flow) {
                a.auto = false;
                a.detail = why;
            }
            return a;
        }
        if flow.closed_at == 0 {
            let mut a = action("close", 12, "Merge and close the branches", format!("Merge {} into main in torch-main and every code repository it touches, then delete it.", f.branch));
            a.auto = false;
            return a;
        }
        return action("done", 12, "Released", "Everything is signed, recorded and merged.");
    }
    let has_spec = !f.spec.is_empty();
    match f.step_code.as_str() {
        "0" => {
            if !f.brief.is_empty() {
                let mut a = action("ask", 0, "App Brief signature", format!("The product lead signs {} (Checklist M) and edits the Apps Catalog in the same session. No PRD is drafted for an app with no signed Brief.", f.brief));
                a.gate = "brief".to_string();
                a.roles = vec!["Product lead".to_string()];
                return a;
            }
            if fresh_run(flow, 0) {
                return wait("0", "Writing the App Brief", "A session was started for the Brief. The file appears in the app's Brief folder when it is done.");
            }
            run("0", "Write the App Brief", "Step 0, once for each app: a Claude session runs the app-brief skill with grill-me for the product lead. The app, its parts and its navigation tree down to page names.")
        }
        "1" => {
            if fresh_run(flow, 1) {
                return wait("1", "Drafting the PRD", "A session was started for the PRD draft. The file appears in the PRD folder when it is done.");
            }
            run("1", "Draft the PRD", "A Claude session runs the prd-writer skill with grill-me, for one part of the Brief. Answer its questions as they come.")
        }
        "1b" => {
            if has_spec {
                let mut a = action("mark", 1, "The spec's decided version", format!("{} is still a draft. When the app owner has saved the decided version (every question that blocks build or the pilot decided, or waiting on a named person with a due date, and the independent check clean), mark it here. Estimates, the alignment review and design start from it.", f.spec));
                a.code = "1b".to_string();
                a.gate = "spec_decided".to_string();
                return a;
            }
            if fresh_spec_run(flow) {
                return wait("1b", "Writing the spec", "A session runs the spec-writer skill: the navigation step first, then the page sections. The spec appears beside the PRD.");
            }
            let mut a = run("1b", "Write the part spec", "Step 1b: a Claude session runs the spec-writer skill with grill-me, up to the decided version. A part that adds or changes no page has no spec: mark it so instead.");
            a.gate = "spec_decided".to_string();
            a
        }
        "2" => {
            let missing: Vec<String> = ESTIMATE_ROLES.iter().filter(|r| !flow.estimates.iter().any(|e| e.role.eq_ignore_ascii_case(r))).map(|s| s.to_string()).collect();
            if !missing.is_empty() {
                let mut a = action("estimates", 2, "Estimates", format!("Waiting for {} (person-days, duration and assumptions, Checklist B), from the PRD draft{}.", missing.join(", "), if has_spec { " and the decided spec" } else { "" }));
                a.roles = missing;
                a.auto = false;
                return a;
            }
            if let Some(r) = flow.last_run(2) {
                if r.note != f.prd {
                    // A new draft came out of the estimates run: step 2 is done.
                    return wait("2", "Estimates recorded", "The PRD has a new draft with the estimates. Mark estimates done to move on.");
                }
                if fresh_run(flow, 2) {
                    return wait("2", "Adding the estimates", "A session is adding the estimates to the PRD.");
                }
            }
            run("2", "Put the estimates in the PRD", "A Claude session runs prd-writer to add the three estimates as a new draft version.")
        }
        "3" => {
            if f.spec_none == "no page" {
                let mut a = action("ask", 3, "PRD V1.0", format!("A part with no page has no spec and no design to prove: the app owner signs {} as V1.0 at the alignment review, with the builder and the reviewer named in its Release Plan.", f.prd));
                a.gate = "prd".to_string();
                a.roles = vec!["App owner".to_string()];
                return a;
            }
            let mut a = action("mark", 3, "Alignment review", format!("The app owner holds it with design, FE and BE: the estimates go through, open questions are closed or given an owner, and the PRD draft{} are agreed as the basis for design. The design lead picks the design track. Nothing is signed at this step.", if has_spec { " and the decided spec" } else { "" }));
            a.gate = "aligned".to_string();
            a
        }
        "4" => {
            let designs = design_artifacts(f, sessions, flow.design_since);
            if !designs.is_empty() {
                return action("export", 4, "Export the design to the handoff folder", format!("{} design artifact(s) from this feature's sessions become the handoff HTML, one file per board.", designs.len()));
            }
            if fresh_run(flow, 4) {
                return wait("4", "Designing", "A design session was started. Its boards appear here as artifacts.");
            }
            run("4", "Design the screens", "A Claude session designs every page of the decided spec and every In-Scope item, with each state, in Claude Design.")
        }
        "5" => {
            if !passed("handoff1") {
                let mut a = action("ask", 5, "Design proven", "Checklist D part 1: every In-Scope item and every page of the decided spec designed, internal users completed the core flows on the prototype, the builder confirmed it can be built within the estimate. The builder and the reviewer sign.");
                a.gate = "handoff1".to_string();
                a.roles = open_roles("handoff1");
                return a;
            }
            let mut a = action(
                "ask",
                5,
                if has_spec { "PRD V1.0 and spec V1.0" } else { "PRD V1.0" },
                if has_spec {
                    format!("Design is proven. The app owner signs {} and {} as V1.0 in the same session, once Checklist N passes and every design change tagged for them is written in. The PRD names the builder and the reviewer.", f.prd, f.spec)
                } else {
                    format!("Design is proven. The app owner signs {} as V1.0; the PRD names the builder and the reviewer.", f.prd)
                },
            );
            a.gate = "prd".to_string();
            a.roles = vec!["App owner".to_string()];
            a
        }
        "6" => {
            let mut a = action("ask", 6, "Handoff session", "With product, design, the builder and the reviewer. Design brings the signed PRD and spec and the HTML of every screen and state; the reviewer checks the handoff against them. The builder and the reviewer sign Checklist D part 2.");
            a.gate = "handoff2".to_string();
            a.roles = open_roles("handoff2");
            a
        }
        "7" => {
            let ran = flow.last_run(7).map(|r| finished_since(f, sessions, r.started) || now_ms().saturating_sub(r.started) > 3 * 60 * 60 * 1000).unwrap_or(false);
            if ran {
                let mut a = action("ask", 7, "Intake confirmed", "The FE and BE leads tick Checklist E once the cleaned handoff is in place, every page, drawer and route of the spec mapped to a design file.");
                a.gate = "intake".to_string();
                a.roles = open_roles("intake");
                return a;
            }
            if fresh_run(flow, 7) {
                return wait("7", "Intake running", "A session runs the handoff-intake skill.");
            }
            run("7", "Validate and clean the handoff", "A Claude session runs the handoff-intake skill against the PRD and the spec: coverage, states, tokens, then the cleaned files and README.")
        }
        "8" => {
            if fresh_run(flow, 8) {
                return wait("8", "Planning", "A session runs the session-plan skill with grill-me. Answer its questions as they come.");
            }
            run("8", "Write the session plan", "A Claude session (Tier 1) runs the session-plan skill with grill-me and writes SESSION_PLAN.md from the signed Brief, PRD and spec. Committed to the feature branch, it ends the step.")
        }
        "9" => {
            let Some(plan) = &f.plan else { return action("wait", 9, "No plan", "") };
            if let Some(s) = plan.sessions.iter().find(|s| s.effective == "progress") {
                let mut a = action("wait", 9, format!("Session {} in progress", s.n), s.goal.clone());
                a.session = s.n;
                a.auto = false;
                return a;
            }
            if let Some(s) = plan.sessions.iter().find(|s| s.effective == "review") {
                let mut a = action("wait", 9, format!("Session {} in review", s.n), format!("The builder reads the whole diff of {}, runs Checklist F and merges it himself; the next session that depends on it starts once it is merged.", if s.pr_url.is_empty() { "the pull request".to_string() } else { s.pr_url.clone() }));
                a.session = s.n;
                a.auto = false;
                return a;
            }
            if let Some(s) = plan.sessions.iter().find(|s| s.effective == "ready") {
                if fresh_run(flow, 9) && flow.last_run(9).map(|r| r.note == s.n.to_string()).unwrap_or(false) {
                    let mut a = action("wait", 9, format!("Session {} starting", s.n), "Its Mewo session window is opening.");
                    a.auto = false;
                    return a;
                }
                let mut a = action("start", 9, format!("Start session {}", s.n), s.goal.clone());
                // Not the flow autopilot's to do: a build session starts from
                // "Build everything" / "Build with me" or a click.
                a.auto = false;
                a.session = s.n;
                a.prompt = s.prompt.clone();
                a.folder = s.folder.clone();
                if s.prompt.is_empty() {
                    a.kind = "wait".to_string();
                    a.auto = false;
                    a.detail = "The plan has no prompt for it yet.".to_string();
                }
                return a;
            }
            if let Some(s) = plan.sessions.iter().find(|s| s.effective == "blocked" || s.effective == "waiting") {
                let mut a = action("wait", 9, format!("Session {} {}", s.n, if policy::on_hold(&s.status) { "is on hold" } else if s.effective == "blocked" { "is blocked" } else { "waits" }), if s.note.is_empty() { "See OPEN_QUESTIONS.md".to_string() } else { s.note.clone() });
                a.auto = false;
                return a;
            }
            action("wait", 9, "Sessions", "")
        }
        "10" => {
            let mut a = action("ask", 10, "Staging sign-off", "Deploy the feature branch to staging. The reviewer checks every In-Scope item, and every page, drawer and route of the spec, then signs Checklist I.");
            a.gate = "staging".to_string();
            a.roles = open_roles("staging");
            a
        }
        "11" => {
            let mut a = action("ask", 11, "UAT sign-off", "The product lead selects 5 to 8 users who do the job; the reviewer runs the UAT, records each user, and signs Checklist J at 80 percent unaided.");
            a.gate = "uat".to_string();
            a.roles = open_roles("uat");
            a
        }
        _ => {
            let mut a = action("ask", 12, "Production release", "The tech lead prepares Checklist K; the app owner signs. The build that passed UAT goes to production.");
            a.gate = "production".to_string();
            a.roles = open_roles("production");
            a
        }
    }
}

// ---------------------------------------------------------------------------
// the records the flow writes itself
// ---------------------------------------------------------------------------

fn today() -> String {
    policy::today()
}

/// The feature's PRD file and its version (the plan's, the feature's own,
/// or the app's).
fn find_prd(ws: &Path, f: &Feature) -> Option<(PathBuf, u32, u32)> {
    let named = f.plan.as_ref().map(|p| p.prd.clone()).unwrap_or_default();
    policy::prd_file(ws, &f.app, &f.slug, &named, &picked_prd(ws, &f.key)).map(|(p, a, b, _)| (p, a, b))
}

/// The same for what is shown or suggested (`policy::prd_file_seen`).
fn prd_seen(ws: &Path, f: &Feature) -> Option<PathBuf> {
    let named = f.plan.as_ref().map(|p| p.prd.as_str()).unwrap_or_default();
    policy::prd_file_seen(ws, &f.app, &f.slug, named, &picked_prd(ws, &f.key))
}

/// v2.3: the design system the feature follows. An empty name, or
/// "Glare", removes the record (the policy's default); anything else is
/// written to DESIGN_SYSTEM.md in the feature folder and committed, so
/// every session and every PC reads the same. A missing checkout is
/// cloned when a repository is given. Journaled: it rolls back.
pub fn set_design(ws: &Path, f: &Feature, name: &str, repo: &str, dir: &str, reference: &str) -> Result<Value, String> {
    let name = name.trim();
    let repo = repo.trim();
    let reference = reference.trim();
    let dir = dir.trim().trim_matches('/').to_string();
    if dir.contains("..") || dir.starts_with('/') {
        return Err("The checkout folder must be inside the workspace, like code/tauri-templete".to_string());
    }
    let file = format!("{}/DESIGN_SYSTEM.md", f.dir);
    let path = ws.join(&file);
    let glare = name.is_empty() || name.eq_ignore_ascii_case("glare");
    let mut notes: Vec<String> = Vec::new();
    let mut extra_files: Vec<String> = Vec::new();
    let mut to_commit = true;
    if glare {
        if !path.exists() {
            return Ok(json!({"ok": true, "already": true}));
        }
        to_commit = policy::git(ws, &["ls-files", "--error-unmatch", "--", &file]).is_some();
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    } else {
        let mut dir_out = dir.clone();
        if dir_out.is_empty() && !repo.is_empty() {
            let base = repo.trim_end_matches('/').trim_end_matches(".git").rsplit('/').next().unwrap_or("").to_string();
            if !base.is_empty() {
                dir_out = format!("code/{base}");
            }
        }
        // The checkout: a submodule where the workspace keeps its code
        // repositories that way (torch-main does), else a plain clone.
        let submodules = ws.join(".gitmodules").is_file();
        if !dir_out.is_empty() && !repo.is_empty() {
            let registered = submodules && fs::read_to_string(ws.join(".gitmodules")).map(|t| t.contains(&format!("path = {dir_out}"))).unwrap_or(false);
            if submodules && !registered {
                let _ = policy::git_long(ws, &["submodule", "add", "-q", repo, &dir_out]);
                if ws.join(&dir_out).is_dir() {
                    extra_files.push(".gitmodules".to_string());
                    extra_files.push(dir_out.clone());
                    notes.push(format!("{dir_out} added as a submodule of the workspace"));
                } else {
                    notes.push(format!("Could not add it from the daemon; run `git submodule add {repo} {dir_out}` in the workspace"));
                }
            } else if !submodules && !ws.join(&dir_out).is_dir() {
                let _ = policy::git_long(ws, &["clone", "-q", repo, &dir_out]);
                if ws.join(&dir_out).is_dir() {
                    notes.push(format!("Cloned {repo} into {dir_out}"));
                } else {
                    notes.push(format!("Could not clone it from the daemon; run `git clone {repo} {dir_out}` in the workspace"));
                }
            }
        }
        let text = format!(
            "# Design system: {} / {}\n\n| Field | Value |\n|---|---|\n| System | {} |\n| Repository | {} |\n| Checkout | {} |\n| Reference | {} |\n| Instead of | Glare |\n\nThe designs and the build sessions of this feature follow this system: screens are drawn on its shell and its components, values map to its tokens, and the intake and the self-check accept its variables where the policy says Glare. Written from Mewo on Fire; edit by hand if you like.\n",
            f.app, f.slug, name, repo, dir_out, reference
        );
        // The same record, already committed: nothing to do.
        if extra_files.is_empty() && fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) && policy::git(ws, &["ls-files", "--error-unmatch", "--", &file]).is_some() && policy::git(ws, &["diff", "--quiet", "--", &file]).is_some() {
            return Ok(json!({"ok": true, "already": true, "notes": notes, "committed": true}));
        }
        let _ = fs::create_dir_all(path.parent().unwrap_or(ws));
        fs::write(&path, text).map_err(|e| e.to_string())?;
    }
    policy::invalidate();
    let title = if glare { "Design system back to Glare".to_string() } else { format!("Design system: {name}") };
    let commit = if to_commit {
        let mut files = vec![file.clone()];
        files.extend(extra_files.iter().cloned());
        match policy::commit_files(ws, &f.branch, &files, &format!("{}: {}", f.slug, title)) {
            Ok(h) => h,
            Err(e) => {
                notes.push(format!("Not committed: {e}"));
                String::new()
            }
        }
    } else {
        String::new()
    };
    journal(ws, &f.key, "design", &title, vec![file], &commit, true, json!({"name": name, "repo": repo, "dir": dir, "reference": reference}));
    Ok(json!({"ok": true, "notes": notes, "committed": !commit.is_empty()}))
}

/// v2.2: the PRD family a feature was pointed at; empty for the name match.
pub fn picked_prd(ws: &Path, key: &str) -> String {
    states().get(&flow_key(ws, key)).map(|s| s.prd.clone()).unwrap_or_default()
}

/// v2.2: points the feature at a PRD family (a stem like
/// `Contact_Center_Conversation`, or a file name, cut at `_PRD_V`); an
/// empty value goes back to the name match. Journaled, so it rolls back.
pub fn set_prd(ws: &Path, f: &Feature, stem: &str) -> Result<Value, String> {
    let stem = stem.trim().trim_end_matches(".md");
    let stem = match stem.to_ascii_lowercase().find("_prd_v") {
        Some(i) => &stem[..i],
        None => stem,
    };
    if !stem.is_empty() && !matches!(policy::prd_file(ws, &f.app, &f.slug, "", stem), Some((_, _, _, "picked"))) {
        return Err(format!("No {stem}_PRD_V….md was found under torch-product"));
    }
    let prev = picked_prd(ws, &f.key);
    if prev.eq_ignore_ascii_case(stem) {
        return Ok(json!({"ok": true, "already": true, "prd": stem}));
    }
    let title = if stem.is_empty() { "PRD back to the automatic match".to_string() } else { format!("PRD set to {}", stem.replace('_', " ")) };
    update(ws, &f.key, |st| {
        st.prd = stem.to_string();
        st.note(title.clone());
    });
    policy::invalidate();
    journal(ws, &f.key, "prd_pick", &title, Vec::new(), "", true, json!({"prev": prev, "prd": stem}));
    Ok(json!({"ok": true, "prd": stem}))
}

fn set_header(lines: &mut [String], key: &str, value: &str) -> bool {
    for l in lines.iter_mut() {
        let t = l.trim();
        if t.starts_with('|') {
            let c: Vec<&str> = t.trim_matches('|').split('|').map(str::trim).collect();
            if c.len() == 2 && c[0].eq_ignore_ascii_case(key) {
                *l = format!("| {key} | {value} |");
                return true;
            }
        }
    }
    false
}

/// Inserts a changelog row after the last existing one.
fn add_changelog_row(lines: &mut Vec<String>, row: &str) {
    let mut last: Option<usize> = None;
    let mut in_log = false;
    for (i, l) in lines.iter().enumerate() {
        if l.starts_with("## ") {
            in_log = l[3..].trim().eq_ignore_ascii_case("changelog");
            continue;
        }
        if in_log && l.trim().starts_with("| V") {
            last = Some(i);
        }
    }
    match last {
        Some(i) => lines.insert(i + 1, row.to_string()),
        None => lines.push(row.to_string()),
    }
}

fn commit(ws: &Path, branch: &str, files: &[String], message: &str) -> bool {
    commit_why(ws, branch, files, message).is_empty()
}

/// Commits the files on the feature branch; the reason when it did not.
fn commit_why(ws: &Path, branch: &str, files: &[String], message: &str) -> String {
    match policy::commit_files(ws, branch, files, message) {
        Ok(_) => String::new(),
        Err(e) => e,
    }
}

/// The commit just made, or "" (for the journal).
fn head(ws: &Path) -> String {
    policy::git(ws, &["rev-parse", "HEAD"]).unwrap_or_default()
}

/// Records a write in the feature's journal. Returns its id.
pub fn journal(ws: &Path, key: &str, kind: &str, title: &str, files: Vec<String>, commit: &str, undoable: bool, data: Value) -> u64 {
    let id = now_ms();
    // The board hears about it too (v2.1).
    let item = match kind {
        "sign" | "unsign" => format!("gate:{}", data.get("gate").and_then(Value::as_str).unwrap_or("")),
        "prd" | "prd_withdraw" | "prd_pick" => "prd".to_string(),
        "estimate" | "estimates_done" => "estimates".to_string(),
        "start" | "plan_status" => format!("session:{}", data.get("n").or_else(|| data.get("session")).and_then(Value::as_u64).unwrap_or(0)),
        "uat" => "gate:uat".to_string(),
        "release" | "close" => "gate:production".to_string(),
        "export" => "gate:handoff1".to_string(),
        _ => String::new(),
    };
    crate::plane::note(ws, key, &item, title);
    update(ws, key, |st| {
        st.history.push(Journal { id, ts: id, kind: kind.to_string(), title: title.to_string(), files, commit: commit.to_string(), undoable, undone: false, data });
        while st.history.len() > 60 {
            st.history.remove(0);
        }
    });
    id
}

/// Undoes one journal entry: reverts its commit (or restores the files
/// when it was never committed) and the flow state it changed.
pub fn rollback(ws: &Path, f: &Feature, id: u64) -> Result<Value, String> {
    let st = get(ws, &f.key);
    let entry = st.history.iter().find(|j| j.id == id).cloned().ok_or_else(|| "No such entry".to_string())?;
    if entry.undone {
        return Err("Already rolled back".to_string());
    }
    if !entry.undoable {
        return Err(format!("{} cannot be rolled back by Mewo", entry.title));
    }
    let mut notes: Vec<String> = Vec::new();
    match entry.kind.as_str() {
        // Signatures, UAT rows and plan statuses come out precisely, so a
        // later write on the same line does not stand in the way.
        "sign" => {
            let gate = entry.data.get("gate").and_then(Value::as_str).unwrap_or("");
            let role = entry.data.get("role").and_then(Value::as_str).unwrap_or("");
            let ticked: Vec<usize> = entry.data.get("ticked").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).map(|n| n as usize).collect()).unwrap_or_default();
            let r = policy::unsign(ws, &f.key, gate, role, &ticked)?;
            notes.push(format!("Signature of {role} removed{}", if r.get("committed").and_then(Value::as_bool).unwrap_or(false) { ", committed" } else { "" }));
        }
        "uat" => {
            let user = entry.data.get("user").and_then(Value::as_str).unwrap_or("");
            let r = uat_remove(ws, f, user)?;
            notes.push(format!("UAT row of {user} removed: {} / {} unaided", r.get("unaided").and_then(Value::as_u64).unwrap_or(0), r.get("total").and_then(Value::as_u64).unwrap_or(0)));
        }
        "plan_status" => {
            let n = entry.data.get("n").and_then(Value::as_u64).unwrap_or(0) as u32;
            let prev = entry.data.get("prev").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("Not started");
            policy::set_plan_status(ws, &f.key, n, prev, "")?;
            // That write journals itself; drop that entry so the history stays readable.
            update(ws, &f.key, |st| {
                if let Some(last) = st.history.last() {
                    if last.kind == "plan_status" && last.id != id {
                        st.history.pop();
                    }
                }
            });
            notes.push(format!("Session {n} back to {prev}"));
        }
        "new_feature" => {
            let branch = entry.data.get("branch").and_then(Value::as_str).unwrap_or("").to_string();
            let dir = entry.data.get("dir").and_then(Value::as_str).unwrap_or("").to_string();
            if branch.is_empty() || dir.is_empty() {
                return Err("The entry has no branch to remove".to_string());
            }
            let main = ["main", "master"].into_iter().find(|b| policy::git(ws, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")]).is_some()).ok_or_else(|| "No main branch".to_string())?;
            let base = entry.data.get("base").and_then(Value::as_str).filter(|b| !b.is_empty()).map(str::to_string).unwrap_or_else(|| main.to_string());
            let extra: u32 = policy::git(ws, &["rev-list", "--count", &format!("{base}..{branch}")]).and_then(|s| s.trim().parse().ok()).unwrap_or(99);
            if extra > 1 {
                return Err(format!("{branch} has {extra} commits since it started; only a branch with just its start commit is removed. Delete it by hand."));
            }
            // Back to where the branch started: the branch it came from, else main.
            let back = policy::git(ws, &["branch", "--format=%(refname:short)", "--contains", &base]).unwrap_or_default().lines().map(str::trim).find(|b| !b.is_empty() && *b != branch).map(str::to_string).unwrap_or_else(|| main.to_string());
            if policy::branch_of(&ws.to_string_lossy()) == branch {
                if policy::git(ws, &["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=all"]).map(|s| !s.is_empty()).unwrap_or(true) {
                    return Err("torch-main has uncommitted changes; commit or stash them first".to_string());
                }
                policy::git(ws, &["switch", &back]).ok_or_else(|| format!("Could not switch torch-main to {back}"))?;
            }
            if policy::git(ws, &["branch", "-D", &branch]).is_none() {
                return Err(format!("Could not delete {branch} in torch-main"));
            }
            let _ = fs::remove_dir_all(ws.join(&dir));
            notes.push(format!("Removed {branch} and {dir} from torch-main"));
            if let Some(repos) = entry.data.get("repos").and_then(Value::as_array) {
                for r in repos.iter().filter_map(Value::as_str) {
                    let repo = ws.join(r);
                    let rmain = ["main", "master"].into_iter().find(|b| policy::git(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")]).is_some());
                    let Some(rmain) = rmain else { continue };
                    let extra: u32 = policy::git(&repo, &["rev-list", "--count", &format!("{rmain}..{branch}")]).and_then(|s| s.trim().parse().ok()).unwrap_or(99);
                    if extra > 0 {
                        notes.push(format!("{r}: {branch} kept, it has commits"));
                        continue;
                    }
                    if policy::branch_of(&repo.to_string_lossy()) == branch {
                        let _ = policy::git(&repo, &["switch", rmain]);
                    }
                    if policy::git(&repo, &["branch", "-D", &branch]).is_some() {
                        notes.push(format!("{r}: {branch} removed"));
                    }
                }
            }
        }
        _ => {
            if !entry.commit.is_empty() {
                // Revert the commit on the feature branch.
                let on = policy::branch_of(&ws.to_string_lossy());
                if on != f.branch {
                    if policy::git(ws, &["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=all"]).map(|s| !s.is_empty()).unwrap_or(true) {
                        return Err(format!("torch-main is on '{on}' with uncommitted changes; the entry lives on {}", f.branch));
                    }
                    policy::git(ws, &["switch", &f.branch]).ok_or_else(|| format!("Could not switch torch-main to {}", f.branch))?;
                }
                if policy::git(ws, &["revert", "--no-edit", &entry.commit]).is_none() {
                    let _ = policy::git(ws, &["revert", "--abort"]);
                    return Err("The revert hit a conflict (the files changed since). Roll it back by hand.".to_string());
                }
                notes.push(format!("Reverted commit {}", &entry.commit[..entry.commit.len().min(8)]));
            } else {
                // Never committed: the files go back to their last commit, or away.
                for file in &entry.files {
                    let tracked = policy::git(ws, &["ls-files", "--error-unmatch", "--", file]).is_some();
                    if tracked {
                        let _ = policy::git(ws, &["checkout", "--", file]);
                        notes.push(format!("{file}: back to its last commit"));
                    } else {
                        let p = ws.join(file);
                        if p.is_dir() {
                            let _ = fs::remove_dir_all(&p);
                        } else {
                            let _ = fs::remove_file(&p);
                        }
                        notes.push(format!("{file}: removed"));
                    }
                }
            }
        }
    }
    // The flow state the entry changed.
    let kind = entry.kind.clone();
    let data = entry.data.clone();
    update(ws, &f.key, |st| {
        match kind.as_str() {
            "estimate" => {
                let role = data.get("role").and_then(Value::as_str).unwrap_or("");
                st.estimates.retain(|e| !e.role.eq_ignore_ascii_case(role));
            }
            "estimates_done" => st.estimates_done = false,
            // v3.8: the marks of policy V1.5 steps 1b and 3.
            "mark" => {
                // Back to what it was before the mark (a mark that cleared undoes to set).
                let was = !data.get("on").and_then(Value::as_bool).unwrap_or(true);
                match data.get("mark").and_then(Value::as_str).unwrap_or("") {
                    "spec_decided" => st.spec_decided = was,
                    "no_page" => st.no_page = was,
                    "aligned" => {
                        st.aligned_at = data.get("prev_aligned").and_then(Value::as_u64).unwrap_or(0);
                        st.design_track = data.get("prev_track").and_then(Value::as_str).unwrap_or("").to_string();
                    }
                    _ => {}
                }
            }
            "prd_pick" => st.prd = data.get("prev").and_then(Value::as_str).unwrap_or("").to_string(),
            "redo" => st.design_since = data.get("prev").and_then(Value::as_u64).unwrap_or(0),
            "build" => st.build_auto = data.get("prev").and_then(Value::as_bool).unwrap_or(false),
            "release" => st.released_at = 0,
            "run" | "start" => {
                let started = data.get("started").and_then(Value::as_u64).unwrap_or(0);
                st.runs.retain(|r| r.started != started);
            }
            _ => {}
        }
        if let Some(j) = st.history.iter_mut().find(|j| j.id == id) {
            j.undone = true;
        }
        st.note(format!("Rolled back: {}", entry.title));
    });
    policy::invalidate();
    Ok(json!({"ok": true, "notes": notes}))
}

fn register_path(ws: &Path) -> PathBuf {
    ws.join("torch-product").join("Business OS").join("Portfolio").join("Portfolio_Decision_Register.md")
}

/// A signed copy of a draft (policy V1.5): `{…}{marker}1.0.md` beside it,
/// with Version, Status and Date set and a changelog row whose approval
/// names the signer and the role. Returns the new file.
fn sign_doc(path: &Path, marker: &str, name: &str, role: &str, also: &str) -> Result<PathBuf, String> {
    let old_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = old_name.to_ascii_lowercase();
    let marker_l = marker.to_ascii_lowercase();
    let (major, minor, _) = policy::doc_version(&lower, &marker_l).unwrap_or((0, 1, 0));
    let i = lower.rfind(&marker_l).ok_or_else(|| format!("{old_name} does not follow the policy's file name ({marker}{{version}}.md)"))?;
    let new_name = format!("{}{}1.0.md", &old_name[..i], &old_name[i..i + marker.len()]);
    let new_path = path.with_file_name(&new_name);
    if new_path.exists() {
        return Err(format!("{new_name} already exists"));
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let date = today();
    set_header(&mut lines, "Version", "V1.0");
    set_header(&mut lines, "Status", "Signed");
    set_header(&mut lines, "Date", &date);
    add_changelog_row(&mut lines, &format!("| V1.0 | {date} | {name} | Signed version of V{major}.{minor}; no content change. | {name} ({role}), {date}{also} |"));
    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&new_path, out).map_err(|e| e.to_string())?;
    Ok(new_path)
}

fn file_name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The app owner's signature (policy V1.5 sections 5.2, 5.5, 5.6): the
/// newest PRD draft becomes V1.0, and the part's spec becomes spec V1.0
/// in the same session, each a new file with its changelog row. It comes
/// after design is proven (Checklist D part 1); a part with no page is
/// signed at the alignment review. Signatures are not written into the
/// Register: it holds decisions only (V1.3).
pub fn sign_prd(ws: &Path, f: &Feature, name: &str) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("A name is needed for the signature".to_string());
    }
    let (path, major, _) = find_prd(ws, f).ok_or_else(|| "No PRD file found for this feature".to_string())?;
    let prd_done = policy::prd_signed(&path, major);
    let spec = policy::spec_file(&path).filter(|(p, m)| !policy::prd_signed(p, *m));
    if prd_done && spec.is_none() {
        return Ok(json!({"ok": true, "already": true, "file": file_name_of(&path)}));
    }
    let pageless = f.spec_none == "no page";
    let proven = f.gates.iter().find(|g| g.id == "handoff1").map(|g| g.signed || g.waived).unwrap_or(false);
    if !pageless && !proven {
        return Err("Policy V1.5: the app owner signs PRD V1.0 and spec V1.0 after design is proven (Checklist D part 1). A part that adds or changes no page is signed at the alignment review.".to_string());
    }
    if !pageless && !prd_done && spec.is_none() && f.spec_none.is_empty() {
        return Err("This part has no spec yet. Policy V1.5 signs PRD V1.0 with spec V1.0; a part that adds or changes no page is marked so first.".to_string());
    }
    let rel = |p: &Path| p.strip_prefix(ws).map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
    let mut files: Vec<String> = Vec::new();
    let mut signed: Vec<String> = Vec::new();
    let both = !prd_done && spec.is_some();
    if !prd_done {
        let p = sign_doc(&path, "_PRD_V", name, "app owner", if both { ", in the same session as spec V1.0" } else { "" })?;
        files.push(rel(p.as_path()));
        signed.push(file_name_of(&p));
    }
    if let Some((sp, _)) = &spec {
        let p = sign_doc(sp, "_SPEC_V", name, "app owner", if prd_done { ", with the signed PRD" } else { ", in the same session as PRD V1.0" })?;
        files.push(rel(p.as_path()));
        signed.push(file_name_of(&p));
    }
    let what = signed.join(" and ");
    let committed = commit(ws, &f.branch, &files, &format!("{}: {what} signed by {name} (app owner)", f.key));
    journal(ws, &f.key, "prd", &format!("Signed by {name} (app owner): {what}"), files, &if committed { head(ws) } else { String::new() }, true, json!({"file": signed.first().cloned().unwrap_or_default(), "files": signed}));
    policy::invalidate();
    Ok(json!({"ok": true, "file": signed.first().cloned().unwrap_or_default(), "files": signed, "committed": committed}))
}

/// The product lead's signature of the app's Brief (policy V1.5 5.0,
/// Checklist M): the newest draft becomes V1.0. He edits the Apps Catalog
/// in the same session.
pub fn sign_brief(ws: &Path, f: &Feature, name: &str) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("A name is needed for the signature".to_string());
    }
    let prd = find_prd(ws, f).map(|(p, _, _)| p);
    let (path, major) = policy::brief_file(ws, &f.app, prd.as_deref()).ok_or_else(|| "No App Brief found for this app (torch-product/…/{App}/Brief/)".to_string())?;
    if policy::prd_signed(&path, major) {
        return Ok(json!({"ok": true, "already": true, "file": file_name_of(&path)}));
    }
    let p = sign_doc(&path, "_Brief_V", name, "product lead", "")?;
    let file = file_name_of(&p);
    let rel = p.strip_prefix(ws).map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
    let committed = commit(ws, &f.branch, &[rel.clone()], &format!("{}: App Brief V1.0 signed by {name} (product lead)", f.app));
    journal(ws, &f.key, "brief", &format!("App Brief signed by {name} (product lead): {file}"), vec![rel], &if committed { head(ws) } else { String::new() }, true, json!({"file": file}));
    policy::invalidate();
    Ok(json!({"ok": true, "file": file, "committed": committed, "note": "Edit the Apps Catalog in the same session (policy V1.5 5.0)."}))
}

/// Who signed Checklist K, as RELEASE.md says it.
struct Signature {
    role: String,
    name: String,
    date: String,
}

/// The signature of a signed Checklist K: the app owner's (who signs it
/// under policy V1.5), else the first one the record holds. None when the
/// gate is waived, or is only ticked.
fn production_signature(f: &Feature) -> Option<Signature> {
    let gate = f.gates.iter().find(|g| g.id == "production" && g.signed)?;
    let mut all = gate.signatures.iter().filter_map(|s| {
        let v = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let s = Signature { role: v("role"), name: v("name"), date: v("date") };
        (is_person(&s.name) && !s.date.is_empty()).then_some(s)
    });
    let first = all.next()?;
    if first.role.eq_ignore_ascii_case("app owner") {
        return Some(first);
    }
    Some(all.find(|s| s.role.eq_ignore_ascii_case("app owner")).unwrap_or(first))
}

/// Autopilot is not a person: it never signs.
fn is_person(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && !n.eq_ignore_ascii_case("autopilot")
}

/// The lines of a PRD that hold its header table, as `prd_signed` reads it:
/// a `Status` row further down belongs to a table of the text.
const PRD_HEADER: usize = 40;

/// The value of a `| key | value |` row of the PRD's header.
fn header_value(text: &str, key: &str) -> Option<String> {
    text.lines().take(PRD_HEADER).find_map(|l| {
        let c: Vec<&str> = l.trim().strip_prefix('|')?.trim_end_matches('|').split('|').map(str::trim).collect();
        (c.len() == 2 && c[0].eq_ignore_ascii_case(key)).then(|| c[1].to_string())
    })
}

/// The PRD's header says it is released ("Released", or "Released
/// 2026-12-23 (app 0.5.0)" written by hand).
fn says_released(text: &str) -> bool {
    header_value(text, "Status").map(|v| v.trim_matches('*').trim().to_ascii_lowercase().starts_with("released")).unwrap_or(false)
}

/// The release is on record: this PRD says so, or a newer version of it
/// does (the plan may still name the version it was built from).
fn release_on_record(path: &Path, text: &str) -> bool {
    if says_released(text) {
        return true;
    }
    const MARKER: &str = "_prd_v";
    let name = file_name_of(path).to_ascii_lowercase();
    let Some((family, _)) = name.rsplit_once(MARKER) else { return false };
    let Some(version) = policy::doc_version(&name, MARKER) else { return false };
    let Some(files) = path.parent().and_then(|d| fs::read_dir(d).ok()) else { return false };
    files.flatten().any(|e| {
        let n = e.file_name().to_string_lossy().to_ascii_lowercase();
        n.ends_with(".md")
            && n.rsplit_once(MARKER).map(|(x, _)| x == family).unwrap_or(false)
            && policy::doc_version(&n, MARKER).map(|v| v > version).unwrap_or(false)
            && fs::read_to_string(e.path()).map(|t| says_released(&t)).unwrap_or(false)
    })
}

/// Why autopilot does not record the release by itself; None when it may.
/// `release` finds the PRD anew before it writes.
fn release_hold(ws: &Path, f: &Feature, flow: &FlowState) -> Option<String> {
    let Some(path) = prd_seen(ws, f) else {
        return Some("No PRD file is found for this feature. Pick its PRD first.".to_string());
    };
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => return Some(format!("{} cannot be read: {e}", file_name_of(&path))),
    };
    if release_on_record(&path, &text) {
        return None;
    }
    if let Err(e) = released_text(&text, production_signature(f).as_ref(), "", &today()) {
        return Some(e);
    }
    if flow.history.iter().rev().find(|j| j.kind == "release").map(|j| j.undone).unwrap_or(false) {
        return Some("The release was recorded and then rolled back. Press it to record it again.".to_string());
    }
    let on = policy::branch_of(&ws.to_string_lossy());
    if on.is_empty() {
        return Some("torch-main's branch cannot be read right now. Autopilot records the release when it can.".to_string());
    }
    if on != f.branch {
        return Some(format!("torch-main is on '{on}'. Autopilot records the release in the PRD when it is on {}.", f.branch));
    }
    None
}

/// The PRD with its release recorded. A person who records it signs the
/// row. For autopilot, or when nobody is named, the row carries the
/// signature and the date of RELEASE.md.
fn released_text(text: &str, signed: Option<&Signature>, by: &str, today: &str) -> Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let version = header_value(text, "Version").unwrap_or_else(|| "V1.0".to_string());
    let by = by.trim();
    let row = if is_person(by) {
        format!("| {version} | {today} | {by} | Released to production (policy Checklist K). | {by} (app owner), {today} |")
    } else {
        let s = signed.ok_or_else(|| "RELEASE.md names nobody who signed Checklist K. A person records the release, with their name.".to_string())?;
        format!("| {version} | {} | Mewo, from RELEASE.md | Released to production (policy Checklist K). | {}: {}, {} |", s.date, s.role, s.name, s.date)
    };
    let header = lines.len().min(PRD_HEADER);
    if !set_header(&mut lines[..header], "Status", "Released") {
        return Err("The PRD has no Status row in its header. Record the release there by hand.".to_string());
    }
    add_changelog_row(&mut lines, &row);
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

/// After Checklist K: the PRD's status becomes Released, with a changelog
/// row (policy V1.5 10.4); RELEASE.md is the release record. The Register
/// holds decisions only (V1.3), so it gets no row. When the PRD, or a newer
/// version of it, already says Released, no file changes: the step is only
/// marked done.
pub fn release(ws: &Path, f: &Feature, name: &str) -> Result<Value, String> {
    let (path, _, _) = find_prd(ws, f).ok_or_else(|| "No PRD file found for this feature".to_string())?;
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    if release_on_record(&path, &text) {
        update(ws, &f.key, |s| {
            s.released_at = now_ms();
            s.note("The PRD already says Released: left as it is");
        });
        policy::invalidate();
        return Ok(json!({"ok": true, "already": true, "committed": false}));
    }
    let out = released_text(&text, production_signature(f).as_ref(), name, &today())?;
    fs::write(&path, out).map_err(|e| e.to_string())?;
    let rel_ws = path.strip_prefix(ws).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let files = vec![rel_ws];
    let committed = commit(ws, &f.branch, &files, &format!("{}: released", f.key));
    journal(ws, &f.key, "release", "Release recorded", files, &if committed { head(ws) } else { String::new() }, true, Value::Null);
    update(ws, &f.key, |s| {
        s.released_at = now_ms();
        s.note(format!("Released; PRD status Released{}", if committed { ", committed" } else { "" }));
    });
    policy::invalidate();
    Ok(json!({"ok": true, "committed": committed}))
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Copies the feature's design boards (the daemon's rendered copies) into
/// `handoff/`, one HTML file per board, and lists them in the README.
pub fn export_handoff(ws: &Path, f: &Feature, sessions: &[Session]) -> Result<Value, String> {
    let designs = design_artifacts(f, sessions, get(ws, &f.key).design_since);
    if designs.is_empty() {
        return Err("No design artifact from this feature's sessions yet".to_string());
    }
    let handoff = ws.join(&f.dir).join("handoff");
    fs::create_dir_all(&handoff).map_err(|e| e.to_string())?;
    let mut rows: Vec<(String, String)> = Vec::new();
    for (id, _title) in &designs {
        let dir = artifacts::dir(id);
        // Boards and their titles from canvas.json when there is one.
        let mut boards: Vec<(PathBuf, String)> = Vec::new();
        let mut canvases: Vec<PathBuf> = Vec::new();
        collect_files(&dir, &dir, &mut canvases, "canvas.json");
        for canvas in &canvases {
            let base = canvas.parent().unwrap_or(&dir).to_path_buf();
            if let Ok(v) = serde_json::from_str::<Value>(&fs::read_to_string(canvas).unwrap_or_default()) {
                let specs = v.get("boards").cloned().unwrap_or(Value::Null);
                let order: Vec<String> = v
                    .get("order")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_else(|| specs.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default());
                for file in order {
                    let title = specs.get(&file).and_then(|s| s.get("title")).and_then(Value::as_str).unwrap_or(file.trim_end_matches(".dc.html")).to_string();
                    boards.push((base.join(&file), title));
                }
            }
        }
        if boards.is_empty() {
            let mut found = Vec::new();
            collect_files(&dir, &dir, &mut found, ".dc.html");
            for p in found {
                let t = p.file_name().map(|n| n.to_string_lossy().trim_end_matches(".dc.html").to_string()).unwrap_or_default();
                boards.push((p, t));
            }
        }
        for (src, title) in boards {
            let Ok(html) = fs::read_to_string(&src) else { continue };
            let name = format!("{}.html", slugify(&title));
            fs::write(handoff.join(&name), html).map_err(|e| e.to_string())?;
            rows.push((name, title));
        }
    }
    if rows.is_empty() {
        return Err("The design artifacts have no boards to export".to_string());
    }
    let app = app_name(ws, &f.app);
    let mut readme = format!("# Handoff files: {app} / {}\n\nMaps every handoff file to the PRD section it serves. Exported by Mewo on Fire from the Claude Design artifact on {}; the FE and BE leads complete the states and PRD sections during intake.\n\n| File | Flow / screen | States covered | PRD section |\n|---|---|---|---|\n", feature_words(&f.slug), today());
    for (file, title) in &rows {
        readme.push_str(&format!("| `{file}` | {title} | | |\n"));
    }
    fs::write(handoff.join("README.md"), readme).map_err(|e| e.to_string())?;
    let rel = format!("{}/handoff", f.dir);
    let committed = commit(ws, &f.branch, &[rel.clone()], &format!("{}: handoff exported from the design ({} boards)", f.key, rows.len()));
    journal(ws, &f.key, "export", &format!("Handoff exported ({} boards)", rows.len()), vec![rel.clone()], &if committed { head(ws) } else { String::new() }, true, Value::Null);
    update(ws, &f.key, |s| s.note(format!("Exported {} boards to handoff/", rows.len())));
    policy::invalidate();
    Ok(json!({"ok": true, "files": rows.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>(), "committed": committed}))
}

fn collect_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>, suffix: &str) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(base, &p, out, suffix);
        } else if p.file_name().map(|n| n.to_string_lossy().ends_with(suffix)).unwrap_or(false) {
            out.push(p);
        }
    }
    out.sort();
}

/// A UAT user's result in RELEASE.md's table, and the pass-bar line.
pub fn uat_user(ws: &Path, f: &Feature, user: &str, role: &str, unaided: bool, notes: &str) -> Result<Value, String> {
    if user.trim().is_empty() {
        return Err("A user name is needed".to_string());
    }
    let path = ws.join(&f.dir).join("RELEASE.md");
    let text = fs::read_to_string(&path).map_err(|_| "No RELEASE.md for this feature".to_string())?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    // The UAT section.
    let mut a = None;
    let mut b = lines.len();
    for (i, l) in lines.iter().enumerate() {
        if l.starts_with("## ") {
            if a.is_some() {
                b = i;
                break;
            }
            if l[3..].trim().to_ascii_lowercase().starts_with("uat") {
                a = Some(i + 1);
            }
        }
    }
    let Some(a) = a else { return Err("RELEASE.md has no UAT section".to_string()) };
    let Some(h) = (a..b).find(|i| lines[*i].trim().starts_with("| #")) else { return Err("RELEASE.md has no UAT table".to_string()) };
    let mut rows_end = h + 2;
    while rows_end < b && lines[rows_end].trim().starts_with('|') {
        rows_end += 1;
    }
    // Existing users (the template's empty row dropped), then the new one.
    let mut users: Vec<(String, String, bool, String)> = Vec::new();
    for l in &lines[h + 2..rows_end] {
        let c: Vec<String> = l.trim().trim_matches('|').split('|').map(|x| x.trim().to_string()).collect();
        if c.len() >= 4 && !c[1].is_empty() {
            users.push((c[1].clone(), c[2].clone(), c[3].to_ascii_lowercase().starts_with('y'), c.get(4).cloned().unwrap_or_default()));
        }
    }
    users.retain(|u| !u.0.eq_ignore_ascii_case(user.trim()));
    users.push((user.trim().to_string(), role.trim().to_string(), unaided, notes.trim().to_string()));
    let total = users.len();
    let unaided_n = users.iter().filter(|u| u.2).count();
    let pct = unaided_n * 100 / total.max(1);
    let bar_line = format!("Completed unaided: {unaided_n} / {total} = {pct}%. Pass bar: 80%, with 5 to 8 users.");
    let mut out: Vec<String> = lines[..h + 2].to_vec();
    for (i, u) in users.iter().enumerate() {
        out.push(format!("| {} | {} | {} | {} | {} |", i + 1, u.0, u.1, if u.2 { "Yes" } else { "No" }, u.3));
    }
    let mut replaced = false;
    for l in &lines[rows_end..] {
        if !replaced && l.trim().starts_with("Completed unaided:") {
            out.push(bar_line.clone());
            replaced = true;
        } else {
            out.push(l.clone());
        }
    }
    if !replaced {
        out.insert(h + 2 + users.len(), format!("\n{bar_line}"));
    }
    let mut text = out.join("\n");
    text.push('\n');
    fs::write(&path, text).map_err(|e| e.to_string())?;
    let why = commit_why(ws, &f.branch, &[format!("{}/RELEASE.md", f.dir)], &format!("{}: UAT result for {}", f.key, user.trim()));
    journal(ws, &f.key, "uat", &format!("UAT result for {}", user.trim()), vec![format!("{}/RELEASE.md", f.dir)], &if why.is_empty() { head(ws) } else { String::new() }, true, json!({"user": user.trim()}));
    policy::invalidate();
    Ok(json!({"ok": true, "total": total, "unaided": unaided_n, "percent": pct, "pass": total >= 5 && pct >= 80, "committed": why.is_empty(), "note": why}))
}

/// Takes a user's row out of RELEASE.md's UAT table and recomputes the bar.
fn uat_remove(ws: &Path, f: &Feature, user: &str) -> Result<Value, String> {
    let path = ws.join(&f.dir).join("RELEASE.md");
    let text = fs::read_to_string(&path).map_err(|_| "No RELEASE.md for this feature".to_string())?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut a = None;
    let mut b = lines.len();
    for (i, l) in lines.iter().enumerate() {
        if l.starts_with("## ") {
            if a.is_some() {
                b = i;
                break;
            }
            if l[3..].trim().to_ascii_lowercase().starts_with("uat") {
                a = Some(i + 1);
            }
        }
    }
    let Some(a) = a else { return Err("RELEASE.md has no UAT section".to_string()) };
    let Some(h) = (a..b).find(|i| lines[*i].trim().starts_with("| #")) else { return Err("RELEASE.md has no UAT table".to_string()) };
    let mut rows_end = h + 2;
    while rows_end < b && lines[rows_end].trim().starts_with('|') {
        rows_end += 1;
    }
    let mut users: Vec<(String, String, bool, String)> = Vec::new();
    for l in &lines[h + 2..rows_end] {
        let c: Vec<String> = l.trim().trim_matches('|').split('|').map(|x| x.trim().to_string()).collect();
        if c.len() >= 4 && !c[1].is_empty() && !c[1].eq_ignore_ascii_case(user) {
            users.push((c[1].clone(), c[2].clone(), c[3].to_ascii_lowercase().starts_with('y'), c.get(4).cloned().unwrap_or_default()));
        }
    }
    let total = users.len();
    let unaided_n = users.iter().filter(|u| u.2).count();
    let pct = unaided_n * 100 / total.max(1);
    let mut out: Vec<String> = lines[..h + 2].to_vec();
    if users.is_empty() {
        out.push("| 1 | | | | |".to_string());
    }
    for (i, u) in users.iter().enumerate() {
        out.push(format!("| {} | {} | {} | {} | {} |", i + 1, u.0, u.1, if u.2 { "Yes" } else { "No" }, u.3));
    }
    for l in &lines[rows_end..] {
        if l.trim().starts_with("Completed unaided:") {
            out.push(if total == 0 { "Completed unaided: {n} / {total} = {%}. Pass bar: 80%, with 5 to 8 users.".to_string() } else { format!("Completed unaided: {unaided_n} / {total} = {pct}%. Pass bar: 80%, with 5 to 8 users.") });
        } else {
            out.push(l.clone());
        }
    }
    let mut text = out.join("\n");
    text.push('\n');
    fs::write(&path, text).map_err(|e| e.to_string())?;
    let _ = commit_why(ws, &f.branch, &[format!("{}/RELEASE.md", f.dir)], &format!("{}: UAT row of {user} removed", f.key));
    policy::invalidate();
    Ok(json!({"ok": true, "total": total, "unaided": unaided_n}))
}

/// Removes a signature from a gate: through its journal entry when there
/// is one, else straight from the record (a signature older than the
/// journal, or made by hand).
pub fn unsign(ws: &Path, f: &Feature, gate: &str, role: &str) -> Result<Value, String> {
    let st = get(ws, &f.key);
    let entry = st.history.iter().rev().find(|j| {
        !j.undone
            && ((j.kind == "sign" && j.data.get("gate").and_then(Value::as_str) == Some(gate) && (role.is_empty() || j.data.get("role").and_then(Value::as_str) == Some(role)))
                // v3.8: the PRD (with its spec) and the Brief are signed as new files.
                || (matches!(gate, "prd" | "brief") && j.kind == gate))
    });
    if let Some(e) = entry {
        return rollback(ws, f, e.id);
    }
    if gate == "prd" {
        return withdraw_prd(ws, f);
    }
    if gate == "brief" {
        return Err("The Brief was not signed from Mewo; withdraw its V1.0 file by hand".to_string());
    }
    let r = policy::unsign(ws, &f.key, gate, role, &[])?;
    journal(ws, &f.key, "unsign", &format!("Signature of {} removed from {}", if role.is_empty() { "the items" } else { role }, f.gates.iter().find(|g| g.id == gate).map(|g| g.title.as_str()).unwrap_or(gate)), vec![r.get("file").and_then(Value::as_str).unwrap_or("").to_string()], "", false, json!({"gate": gate, "role": role}));
    update(ws, &f.key, |st| st.note(format!("Signature removed: {gate} / {role}")));
    Ok(r)
}

/// Withdraws a signed PRD that Mewo did not sign itself: the V1.x file
/// is removed (the drafts stay) and its Register row with it, in one
/// commit that History can revert.
fn withdraw_prd(ws: &Path, f: &Feature) -> Result<Value, String> {
    let (path, major, minor) = find_prd(ws, f).ok_or_else(|| "No PRD file found for this feature".to_string())?;
    if major < 1 {
        return Err("The PRD is a draft; there is no signature to withdraw".to_string());
    }
    let rel_ws = path.strip_prefix(ws).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tracked = policy::git(ws, &["ls-files", "--error-unmatch", "--", &rel_ws]).is_some();
    fs::remove_file(&path).map_err(|e| format!("Could not remove {name}: {e}"))?;
    // The Register's row for it.
    let reg = register_path(ws);
    let mut reg_changed = false;
    if let Ok(text) = fs::read_to_string(&reg) {
        let kept: Vec<&str> = text.lines().filter(|l| !(l.trim().starts_with('|') && l.contains(&name))).collect();
        if kept.len() != text.lines().count() {
            let mut out = kept.join("\n");
            out.push('\n');
            fs::write(&reg, out).map_err(|e| e.to_string())?;
            reg_changed = true;
        }
    }
    let mut files = Vec::new();
    if tracked {
        files.push(rel_ws.clone());
    }
    if reg_changed {
        files.push(reg.strip_prefix(ws).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
    }
    let on = policy::branch_of(&ws.to_string_lossy());
    let mut commit = String::new();
    let mut note = String::new();
    if !files.is_empty() {
        // The removal is staged with `git add -A` on those paths, since one is gone.
        let mut args: Vec<&str> = vec!["add", "-A", "--"];
        args.extend(files.iter().map(String::as_str));
        if policy::git(ws, &args).is_some() {
            let mut cargs: Vec<&str> = vec!["commit", "-q", "-m", "PRD V1 withdrawn (signature rolled back from Mewo on Fire)", "--"];
            cargs.extend(files.iter().map(String::as_str));
            if policy::git(ws, &cargs).is_some() {
                commit = head(ws);
            }
        }
        if commit.is_empty() {
            note = format!("Removed, not committed (torch-main is on '{on}').");
        }
    }
    journal(ws, &f.key, "prd_withdraw", &format!("PRD V{major}.{minor} withdrawn ({name})"), files, &commit, !commit.is_empty(), json!({"file": name}));
    update(ws, &f.key, |st| st.note(format!("PRD {name} withdrawn")));
    policy::invalidate();
    Ok(json!({"ok": true, "file": name, "committed": !commit.is_empty(), "note": note}))
}

/// Merges the feature branch into main in torch-main and every fetched
/// code repository on it, pushes, and deletes the branch (policy 10.4).
pub fn close_branches(ws: &Path, f: &Feature) -> Value {
    if !crate::main_lock::allowed() {
        return json!({"ok": false, "error": "main is locked. To merge this feature into main, run `mewo allow-main` in a terminal, then close the branches again", "results": []});
    }
    let mut results = Vec::new();
    let mut repos: Vec<PathBuf> = vec![ws.to_path_buf()];
    repos.extend(f.fetched_repos.iter().map(|r| ws.join(r)));
    for repo in repos {
        let label = repo.strip_prefix(ws).ok().map(|p| p.to_string_lossy().into_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| "torch-main".to_string());
        let dir = repo.to_string_lossy().into_owned();
        if policy::git(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", f.branch)]).is_none() {
            results.push(json!({"repo": label, "ok": true, "note": "no such branch"}));
            continue;
        }
        if policy::git(&repo, &["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=all"]).map(|s| !s.is_empty()).unwrap_or(true) {
            results.push(json!({"repo": label, "ok": false, "error": "uncommitted changes; commit or stash them first"}));
            continue;
        }
        let main = ["main", "master"].into_iter().find(|b| policy::git(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")]).is_some());
        let Some(main) = main else {
            results.push(json!({"repo": label, "ok": false, "error": "no main branch"}));
            continue;
        };
        let before = policy::branch_of(&dir);
        if policy::git(&repo, &["switch", main]).is_none() {
            results.push(json!({"repo": label, "ok": false, "error": format!("could not switch to {main}")}));
            continue;
        }
        let merged = policy::git(&repo, &["merge", "--no-ff", "--no-edit", "-m", &format!("Merge {} (released)", f.branch), &f.branch]).is_some();
        if !merged {
            let _ = policy::git(&repo, &["merge", "--abort"]);
            if !before.is_empty() {
                let _ = policy::git(&repo, &["switch", &before]);
            }
            results.push(json!({"repo": label, "ok": false, "error": "merge conflict; merge it by hand"}));
            continue;
        }
        let pushed = policy::git(&repo, &["push", "origin", main]).is_some();
        let deleted = policy::git(&repo, &["branch", "-d", &f.branch]).is_some();
        if deleted {
            let _ = policy::git(&repo, &["push", "origin", "--delete", &f.branch]);
        }
        results.push(json!({"repo": label, "ok": true, "pushed": pushed, "deleted": deleted}));
    }
    let all_ok = results.iter().all(|r| r.get("ok").and_then(Value::as_bool).unwrap_or(false));
    if all_ok {
        update(ws, &f.key, |s| {
            s.closed_at = now_ms();
            s.note("Branches merged and closed");
        });
        journal(ws, &f.key, "close", "Branches merged and closed", Vec::new(), "", false, json!({"repos": results}));
    }
    policy::invalidate();
    json!({"ok": all_ok, "repos": results})
}

/// `context/scripts/new-feature.sh {app} {slug} [--light]`.
pub fn new_feature(ws: &Path, app: &str, slug: &str, light: bool) -> Value {
    let script = ws.join("context").join("scripts").join("new-feature.sh");
    if !script.is_file() {
        return json!({"ok": false, "error": "This workspace has no context/scripts/new-feature.sh"});
    }
    let base = head(ws);
    let bash = ["/opt/homebrew/bin/bash", "/usr/local/bin/bash", "/bin/bash"].into_iter().find(|b| Path::new(b).is_file()).unwrap_or("/bin/bash");
    let mut cmd = Command::new(bash);
    cmd.arg(&script).arg(app).arg(slug);
    if light {
        cmd.arg("--light");
    }
    let out = cmd.current_dir(ws).stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0").output();
    match out {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            policy::invalidate();
            if o.status.success() {
                let key = format!("{app}/{slug}");
                let dir = format!("{}features/{slug}", policy::notebook_rel(ws, app));
                let branch = format!("{}/{app}-{slug}", if light { "fix" } else { "feature" });
                let committed = commit(ws, &branch, &[dir.clone()], &format!("Start {app} {}: {slug}", if light { "fix" } else { "feature" }));
                let repos: Vec<String> = policy::app_repos(ws).get(app).cloned().unwrap_or_default().into_iter().filter(|r| ws.join(r).join(".git").exists()).collect();
                journal(ws, &key, "new_feature", &format!("Feature {key} created"), vec![dir.clone()], "", true, json!({"branch": branch, "dir": dir, "repos": repos, "base": base}));
                json!({"ok": true, "key": key, "output": stdout, "note": stderr, "committed": committed})
            } else if stderr.contains("mapfile") || stderr.contains("syntax error") {
                // macOS ships bash 3.2; do what the script does.
                new_feature_native(ws, app, slug, light)
            } else {
                json!({"ok": false, "error": if stderr.is_empty() { stdout } else { stderr }})
            }
        }
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    }
}

/// What `new-feature.sh` does, in Rust, for a Mac whose bash is too old
/// for the script: the branch in torch-main and in the fetched code
/// repositories, the record folder from the templates.
fn new_feature_native(ws: &Path, app: &str, slug: &str, light: bool) -> Value {
    let ok_slug = !slug.is_empty() && slug.split('-').all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
    if !ok_slug {
        return json!({"ok": false, "error": "The slug must be lowercase words joined by hyphens, for example bank-reconciliation"});
    }
    if !policy::notebook(ws, app).is_dir() {
        return json!({"ok": false, "error": format!("No notebook at app-notebooks/{app}")});
    }
    let prefix = if light { "fix" } else { "feature" };
    let branch = format!("{prefix}/{app}-{slug}");
    let dest = policy::notebook(ws, app).join("features").join(slug);
    if dest.exists() {
        return json!({"ok": false, "error": format!("app-notebooks/{app}/features/{slug} already exists")});
    }
    if policy::git(ws, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_some() {
        return json!({"ok": false, "error": format!("Branch {branch} already exists in torch-main")});
    }
    if policy::git(ws, &["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=all"]).map(|s| !s.is_empty()).unwrap_or(true) {
        return json!({"ok": false, "error": "torch-main has uncommitted changes. Commit or stash them first."});
    }
    let repos: Vec<String> = policy::app_repos(ws).get(app).cloned().unwrap_or_default();
    let fetched: Vec<String> = repos.iter().filter(|r| ws.join(r).join(".git").exists()).cloned().collect();
    for r in &fetched {
        let dir = ws.join(r);
        if policy::branch_of(&dir.to_string_lossy()).is_empty() {
            return json!({"ok": false, "error": format!("{r} has no branch checked out (detached HEAD). Run `git switch main` there first.")});
        }
        if policy::git(&dir, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_some() {
            return json!({"ok": false, "error": format!("Branch {branch} already exists in {r}")});
        }
    }
    let base = head(ws);
    if policy::git(ws, &["switch", "-c", &branch]).is_none() {
        return json!({"ok": false, "error": "Could not create the branch in torch-main"});
    }
    let templates = if policy::standalone(ws) { ws.join("docs").join("templates") } else { ws.join("context").join("templates") };
    let _ = fs::create_dir_all(&dest);
    let app_display = app_name(ws, app);
    let fill = |name: &str| -> String {
        fs::read_to_string(templates.join(name))
            .unwrap_or_default()
            .replace("{App} / {Feature}", &format!("{app_display} / {slug}"))
            .replace("{App} / {short title}", &format!("{app_display} / {slug}"))
    };
    if light {
        let _ = fs::write(dest.join("LIGHT_PATH.md"), fill("LIGHT_PATH.md"));
    } else {
        let _ = fs::create_dir_all(dest.join("handoff"));
        for f in ["SESSION_PLAN.md", "HANDOFF_CHECKLIST.md", "OPEN_QUESTIONS.md", "RELEASE.md"] {
            let _ = fs::write(dest.join(f), fill(f));
        }
        let _ = fs::write(dest.join("handoff").join("README.md"), fill("HANDOFF_README.md"));
    }
    let mut branched = Vec::new();
    for r in &fetched {
        if policy::git(&ws.join(r), &["switch", "-c", &branch]).is_some() {
            branched.push(r.clone());
        }
    }
    let dir = format!("{}features/{slug}", policy::notebook_rel(ws, app));
    let why = commit_why(ws, &branch, &[dir.clone()], &format!("Start {app} {prefix}: {slug}"));
    let committed = why.is_empty();
    journal(ws, &format!("{app}/{slug}"), "new_feature", &format!("Feature {app}/{slug} created"), vec![dir.clone()], "", true, json!({"branch": branch, "dir": dir, "repos": branched, "base": base}));
    policy::invalidate();
    json!({
        "ok": true,
        "key": format!("{app}/{slug}"),
        "branch": branch,
        "repos": branched,
        "committed": committed,
        "note": why,
        "output": format!("Branch {branch} created in torch-main{}. Record folder: {dir}", if branched.is_empty() { String::new() } else { format!(" and in {}", branched.join(", ")) }),
    })
}

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use crate::policy::{Plan, PlanSession};

    #[test]
    fn sessions_without_a_prompt_are_named() {
        let s = |n: u32, effective: &str, prompt: &str| PlanSession { n, effective: effective.to_string(), prompt: prompt.to_string(), ..Default::default() };
        let plan = Plan { sessions: vec![s(24, "blocked", ""), s(25, "ready", ""), s(26, "waiting", ""), s(27, "ready", "Build it"), s(28, "ready", " \n"), s(31, "ready", "")], ..Default::default() };
        assert_eq!(without_prompt(&plan, &[]), [25, 28, 31]);
        assert_eq!(without_prompt(&plan, &[28]), [25, 31]);
        assert!(no_prompt_text(&[25]).starts_with("Session 25 has no prompt yet"));
        assert!(no_prompt_text(&[25, 28, 31]).starts_with("Sessions 25, 28 and 31 have no prompt yet"));
        assert_eq!(no_prompt_text(&[]), "");
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;
    use crate::policy::Gate;

    const RELEASED: &str = "# PRD\n\n| Field | Value |\n|---|---|\n| Version | V1.1 |\n| Status | Released 2026-12-23 (the back end, Document Center app 0.5.0 and Sales app 0.6.0) |\n\n## Changelog\n\n| Version | Date | Author | Changes | Approved by |\n|---|---|---|---|---|\n| V1.0 | 2026-12-21 | Mustafa.M | Signed. | Mustafa.M (app owner), 2026-12-21 |\n| V1.1 | 2026-12-23 | Mustafa.M, with Claude | Status: released 23 Dec 2026 | Mustafa.M, app owner |\n\n## Scope\n";

    fn signed_prd() -> String {
        RELEASED.replace("Released 2026-12-23 (the back end, Document Center app 0.5.0 and Sales app 0.6.0)", "Signed").replace("| V1.1 | 2026-12-23 | Mustafa.M, with Claude | Status: released 23 Dec 2026 | Mustafa.M, app owner |\n", "")
    }

    fn feature(gate: Gate) -> Feature {
        Feature { key: "test-app/thing".into(), app: "test-app".into(), slug: "thing".into(), branch: "feature/test-app-thing".into(), released: true, step: 12, gates: vec![gate], ..Feature::default() }
    }

    fn production(signatures: Vec<Value>, signed: bool, waived: bool) -> Gate {
        Gate { id: "production".into(), signatures, signed, waived, ..Gate::default() }
    }

    fn sig(role: &str, name: &str, date: &str) -> Value {
        json!({"role": role, "name": name, "date": date})
    }

    fn mustafa() -> Gate {
        production(vec![sig("App owner", "Mustafa.M", "2026-12-23")], true, false)
    }

    fn waived() -> Gate {
        production(vec![], false, true)
    }

    /// A workspace on the feature's branch with these PRD files.
    fn workspace(name: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
        let ws = std::env::temp_dir().join(format!("mewo-release-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ws);
        let dir = ws.join("torch-product/Business OS/Business OS - apps/Test App/PRD");
        fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(&ws).args(["init", "-q", "-b", "feature/test-app-thing"]).status().unwrap().success());
        for (n, text) in files {
            fs::write(dir.join(n), text).unwrap();
        }
        (ws, dir)
    }

    /// `(auto, detail)` of the release action.
    fn next(ws: &Path, f: &Feature, flow: &FlowState) -> (bool, String) {
        let a = next_action(ws, f, flow, &[]);
        assert_eq!(a.kind, "release");
        (a.auto, a.detail)
    }

    #[test]
    fn the_header_says_whether_it_is_released() {
        assert!(says_released(RELEASED));
        assert!(says_released("| Status | **Released** |"));
        assert!(!says_released(&signed_prd()));
        assert!(!says_released("| Status | Signed |\n\n| Status | Released |"));
        // A Status row of a table in the text is not the header.
        let body = format!("# PRD\n{}| Status | Active toggle |\n", "text\n".repeat(60));
        assert_eq!(header_value(&body, "Status"), None);
        assert!(released_text(&body, None, "Mustafa.M", "2026-12-27").unwrap_err().contains("no Status row"));
    }

    #[test]
    fn a_release_on_record_is_not_written_again() {
        let old = signed_prd();
        let (ws, dir) = workspace("record", &[("Test_App_Thing_PRD_V1.1.md", RELEASED)]);
        assert!(release_on_record(&dir.join("Test_App_Thing_PRD_V1.1.md"), RELEASED));
        // Autopilot may mark the step done, whoever signed and on any branch.
        let mut f = feature(waived());
        f.branch = "feature/another".into();
        assert!(next(&ws, &f, &FlowState::default()).0);

        // The plan names an old version; a newer one records the release.
        fs::write(dir.join("Test_App_Other_PRD_V0.1.md"), &old).unwrap();
        fs::write(dir.join("Test_App_Other_PRD_V0.4.md"), RELEASED).unwrap();
        assert!(release_on_record(&dir.join("Test_App_Other_PRD_V0.1.md"), &old));
        // An older version, or another part's PRD, does not count.
        fs::write(dir.join("Test_App_Other_PRD_V0.10.md"), &old).unwrap();
        assert!(!release_on_record(&dir.join("Test_App_Other_PRD_V0.10.md"), &old));
        fs::write(dir.join("Test_App_Third_PRD_V0.1.md"), &old).unwrap();
        assert!(!release_on_record(&dir.join("Test_App_Third_PRD_V0.1.md"), &old));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn autopilot_records_the_signature_of_the_release_record() {
        let f = feature(production(vec![sig("CEO", "Deaa", "2026-12-22"), sig("App owner", "Mustafa.M", "2026-12-23")], true, false));
        for by in ["autopilot", ""] {
            let out = released_text(&signed_prd(), production_signature(&f).as_ref(), by, "2026-12-27").unwrap();
            assert!(!out.to_ascii_lowercase().contains("autopilot"));
            assert!(!out.contains("2026-12-27"));
            assert!(out.contains("| Status | Released |\n"));
            // One row, right after the last one of the changelog.
            assert!(out.contains("| V1.0 | 2026-12-21 | Mustafa.M | Signed. | Mustafa.M (app owner), 2026-12-21 |\n| V1.1 | 2026-12-23 | Mewo, from RELEASE.md | Released to production (policy Checklist K). | App owner: Mustafa.M, 2026-12-23 |\n\n## Scope\n"));
        }
    }

    #[test]
    fn autopilot_writes_nothing_when_nobody_signed() {
        for gate in [
            waived(),
            production(vec![], true, false),
            production(vec![sig("App owner", "Mustafa.M", "")], true, false),
            production(vec![sig("App owner", "Mustafa.M", "2026-12-23")], false, false),
            production(vec![sig("App owner", "autopilot", "2026-12-23")], true, false),
        ] {
            let s = production_signature(&feature(gate));
            assert!(s.is_none());
            assert!(released_text(&signed_prd(), s.as_ref(), "autopilot", "2026-12-27").is_err());
            assert!(released_text(&signed_prd(), s.as_ref(), " ", "2026-12-27").is_err());
        }
    }

    #[test]
    fn a_person_who_records_it_signs_it_as_before() {
        for gate in [waived(), production(vec![sig("CEO", "Deaa", "2026-12-22")], true, false)] {
            let out = released_text(&signed_prd(), production_signature(&feature(gate)).as_ref(), " Mustafa.M ", "2026-12-27").unwrap();
            assert!(out.contains("| Status | Released |\n"));
            assert!(out.contains("| V1.1 | 2026-12-27 | Mustafa.M | Released to production (policy Checklist K). | Mustafa.M (app owner), 2026-12-27 |\n"));
        }
    }

    #[test]
    fn autopilot_holds_a_release_it_must_not_write() {
        let (ws, dir) = workspace("hold", &[("Test_App_Thing_PRD_V1.1.md", &signed_prd())]);
        let flow = FlowState::default();
        assert!(next(&ws, &feature(mustafa()), &flow).0);

        let (auto, why) = next(&ws, &feature(waived()), &flow);
        assert!(!auto && why.contains("names nobody"), "{why}");

        let mut f = feature(mustafa());
        f.branch = "feature/another".into();
        let (auto, why) = next(&ws, &f, &flow);
        assert!(!auto && why.contains("torch-main is on 'feature/test-app-thing'"), "{why}");

        // A folder whose branch git cannot tell.
        let (bare, _) = workspace("no-branch", &[("Test_App_Thing_PRD_V1.1.md", &signed_prd())]);
        fs::remove_dir_all(bare.join(".git")).unwrap();
        let (auto, why) = next(&bare, &feature(mustafa()), &flow);
        assert!(!auto && why.contains("cannot be read right now"), "{why}");
        let _ = fs::remove_dir_all(&bare);

        // A person rolled it back: autopilot does not do it again.
        let undone = |undone: bool| FlowState { history: vec![Journal { kind: "release".into(), undone, ..Journal::default() }], ..FlowState::default() };
        let (auto, why) = next(&ws, &feature(mustafa()), &undone(true));
        assert!(!auto && why.contains("rolled back"), "{why}");
        assert!(next(&ws, &feature(mustafa()), &undone(false)).0);

        fs::remove_file(dir.join("Test_App_Thing_PRD_V1.1.md")).unwrap();
        let (auto, why) = next(&ws, &feature(mustafa()), &flow);
        assert!(!auto && why.contains("No PRD file"), "{why}");
        let _ = fs::remove_dir_all(&ws);
    }
}

#[cfg(test)]
mod explains_tests {
    use super::*;

    #[test]
    fn a_session_that_only_explains_holds_nothing_up() {
        let f = Feature { key: "app/x".into(), ..Default::default() };
        let one = |explains: bool, state: &str| vec![Session { short: "5e55".into(), feature: "app/x".into(), state: state.into(), last_ts: 9, explains, ..Default::default() }];
        assert!(busy(&f, &one(false, "waiting")).is_some() && busy(&f, &one(true, "waiting")).is_none());
        assert!(finished_since(&f, &one(false, "idle"), 1) && !finished_since(&f, &one(true, "idle"), 1));
        assert!(policy::explains(&format!("{} Check", policy::EXPLAINS)) && !policy::explains("Explain the plan"));
    }
}
