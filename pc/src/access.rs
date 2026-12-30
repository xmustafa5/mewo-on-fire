//! v4.18: whether macOS lets this daemon into the folders its projects are in.
//!
//! macOS holds a program that enters Documents, Downloads or the Desktop
//! until the user answers "mewo would like to access…", and asks again after
//! every update of mewo. Each thread that goes in hangs until then; a few of
//! them used to be the whole daemon, which then answered nobody. So one
//! thread of its own goes in first. While it hangs, `waiting()` is true and
//! nothing else goes there (policy.rs), and `message()` says what to do.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long the daemon's start waits for the folders: they answer in
/// milliseconds unless macOS asks.
const START_WAIT: Duration = Duration::from_secs(2);
/// A folder that was refused is tried again this often.
const RETRY: Duration = Duration::from_secs(60);

#[derive(Clone, PartialEq, Debug)]
enum Gate {
    Open,
    /// The user has not answered for this folder yet.
    Asked(String),
    /// macOS says no for this folder.
    Refused(String),
}

static GATE: Mutex<Gate> = Mutex::new(Gate::Open);

fn gate() -> Gate {
    GATE.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn set(g: Gate) {
    *GATE.lock().unwrap_or_else(|p| p.into_inner()) = g;
}

/// True while macOS waits for the user's answer: stay out of the projects.
pub fn waiting() -> bool {
    matches!(gate(), Gate::Asked(_))
}

/// What the user has to do, or "".
pub fn message() -> String {
    text(&gate())
}

fn text(g: &Gate) -> String {
    match g {
        Gate::Open => String::new(),
        Gate::Asked(f) => format!("Click Allow on your Mac. macOS is asking whether mewo may use your {f} folder. Until then Mewo cannot see your projects."),
        Gate::Refused(f) => format!("Mewo is not allowed to use your {f} folder. On your Mac, open System Settings > Privacy & Security > Files and Folders and turn {f} on for mewo."),
    }
}

/// The folders macOS asks about that hold one of `paths`, each once.
fn guarded(home: &Path, paths: &[String]) -> Vec<PathBuf> {
    ["Documents", "Downloads", "Desktop"].iter().map(|n| home.join(n)).filter(|root| paths.iter().any(|p| Path::new(p).starts_with(root))).collect()
}

fn name_of(root: &Path) -> String {
    root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Goes into each folder in turn with `enter`, which hangs while macOS asks,
/// and keeps `report` up to date. The folders that were refused.
fn walk(roots: &[PathBuf], enter: &dyn Fn(&Path) -> std::io::Result<()>, report: &dyn Fn(Gate)) -> Vec<PathBuf> {
    let mut refused = Vec::new();
    for root in roots {
        report(Gate::Asked(name_of(root)));
        if enter(root).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
            refused.push(root.clone());
        }
    }
    report(refused.first().map_or(Gate::Open, |r| Gate::Refused(name_of(r))));
    refused
}

fn enter(root: &Path) -> std::io::Result<()> {
    std::fs::read_dir(root).map(|_| ())
}

/// Goes into the folders that hold `paths`, before anything else of the
/// daemon does. Returns when that is done, or after two seconds with
/// `waiting()` true until the user answers.
pub fn start(paths: &[String]) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let mut roots = guarded(&crate::paths::home(), paths);
    if roots.is_empty() {
        return;
    }
    let (done, first) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("mewo-access".to_string()).spawn(move || {
        roots = walk(&roots, &enter, &set);
        let _ = done.send(());
        while !roots.is_empty() {
            std::thread::sleep(RETRY);
            // Not `walk`: the answer is there, so nothing has to wait for it.
            roots.retain(|r| enter(r).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied));
            set(roots.first().map_or(Gate::Open, |r| Gate::Refused(name_of(r))));
        }
    });
    if spawned.is_err() {
        return;
    }
    let began = Instant::now();
    if first.recv_timeout(START_WAIT).is_err() {
        eprintln!("mewo: after {} s: {}", began.elapsed().as_secs(), message());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn only_the_folders_that_hold_a_project() {
        let home = Path::new("/Users/me");
        let paths = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(guarded(home, &paths(&["/Users/me/Documents/dev/torch", "/Users/me/Documents/x", "/Users/me/code/y"])), [home.join("Documents")]);
        assert_eq!(guarded(home, &paths(&["/Users/me/Downloads/mewo", "/Users/me/Documents"])), [home.join("Documents"), home.join("Downloads")]);
        assert!(guarded(home, &paths(&["/Users/me/DocumentsOld/x", "/srv/Documents/x", ""])).is_empty());
    }

    #[test]
    fn it_waits_for_the_answer_and_then_opens() {
        let (answer, asked) = mpsc::channel::<()>();
        let (said, heard) = mpsc::channel::<Gate>();
        let t = std::thread::spawn(move || {
            walk(&[PathBuf::from("/Users/me/Documents")], &move |_| { asked.recv().unwrap(); Ok(()) }, &move |g| said.send(g).unwrap())
        });
        let g = heard.recv().unwrap();
        assert_eq!(g, Gate::Asked("Documents".to_string()));
        assert!(text(&g).starts_with("Click Allow on your Mac"));
        // Nothing more is said while the user has not answered.
        assert!(heard.recv_timeout(Duration::from_millis(50)).is_err());
        answer.send(()).unwrap();
        assert_eq!(heard.recv().unwrap(), Gate::Open);
        assert!(t.join().unwrap().is_empty());
    }

    #[test]
    fn a_refused_folder_says_where_to_turn_it_on() {
        let said = Mutex::new(Vec::new());
        let no = |p: &Path| if p.ends_with("Downloads") { Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)) } else { Err(std::io::Error::from(std::io::ErrorKind::NotFound)) };
        let refused = walk(&[PathBuf::from("/h/Documents"), PathBuf::from("/h/Downloads")], &no, &|g| said.lock().unwrap().push(g));
        assert_eq!(refused, [PathBuf::from("/h/Downloads")]);
        let last = said.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last, Gate::Refused("Downloads".to_string()));
        assert!(text(&last).contains("Files and Folders"));
    }
}
