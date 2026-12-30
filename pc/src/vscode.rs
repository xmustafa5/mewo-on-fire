//! Opening a project, and a Claude Code tab in it, in VS Code on this PC
//! (PROTOCOL.md v4.0): for a session a phone starts or reopens. VS Code is
//! started when it is closed. Blocking: call from spawn_blocking.
//!
//! The Claude Code extension opens a tab for `vscode://anthropic.claude-code/open`
//! (`?session=<id>` reopens that session). VS Code hands such a link to the
//! window named by `windowId=<n>`, and without a number to the one used last.
//! The number is in VS Code's own logs (`window<n>`), and `code --status`
//! shows it too, but not for every window (v4.19, see `Windows`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::runner;

const LINK: &str = "vscode://anthropic.claude-code/open";
/// How long a closed VS Code, or a folder not open yet, gets to show its window.
const WINDOW_WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(1500);
/// A new window's extensions start a moment after the window shows.
const SETTLE: Duration = Duration::from_secs(3);
const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
/// v4.19: the window is open, and its number not known yet: asked this often.
const NUMBER_TRIES: u32 = 4;

/// Opens `cwd` in VS Code (starting it, or bringing its window forward) and
/// a Claude Code tab there: a new session, or `session` again. Ok once the
/// link is handed to VS Code.
pub fn open(cwd: &str, session: Option<&str>) -> Result<(), String> {
    let folder = Path::new(cwd);
    if !folder.is_dir() {
        return Err(format!("{cwd} is not a folder on this PC"));
    }
    if let Some(id) = session {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err("Not a session id".to_string());
        }
    }
    let app = app().ok_or("VS Code is not installed on this PC")?;
    if !extension_installed() {
        return Err("The Claude Code extension is not installed in VS Code on this PC".to_string());
    }
    let name = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut window = status().filter(|w| w.is_open(&name)).and_then(|w| number_of(&w, folder, &name));
    // Opens the folder's window, or brings it forward; starts VS Code when it is closed.
    launch(&app, &[folder.as_os_str()])?;
    if window.is_none() {
        let deadline = Instant::now() + WINDOW_WAIT;
        let (mut running, mut seen) = (false, 0);
        while Instant::now() < deadline {
            std::thread::sleep(POLL);
            let Some(windows) = status() else {
                running = false;
                continue;
            };
            running = true;
            if windows.is_open(&name) {
                window = number_of(&windows, folder, &name);
                seen += 1;
                if window.is_some() || seen >= NUMBER_TRIES {
                    break;
                }
            }
        }
        if window.is_none() && !running {
            return Err(format!("VS Code did not open {name}"));
        }
        std::thread::sleep(SETTLE);
        // No number: the link goes to the window used last. The user may have
        // gone to another one meanwhile, so the folder's comes forward again.
        if window.is_none() {
            launch(&app, &[folder.as_os_str()])?;
            std::thread::sleep(POLL);
        }
    }
    let mut params: Vec<String> = Vec::new();
    if let Some(id) = session {
        params.push(format!("session={id}"));
    }
    if let Some(n) = window {
        params.push(format!("windowId={n}"));
    }
    let url = if params.is_empty() { LINK.to_string() } else { format!("{LINK}?{}", params.join("&")) };
    open_link(&app, &url)
}

/// VS Code's program: on Linux the Electron binary its launcher runs (it
/// takes folders and `--open-url`), on macOS the app for `open -a`.
fn app() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        let app = PathBuf::from("/Applications/Visual Studio Code.app");
        return app.is_dir().then_some(app);
    }
    if let Some(code) = runner::find_tool("code") {
        // /usr/bin/code → /usr/share/code/bin/code → /usr/share/code/code
        if let Ok(real) = std::fs::canonicalize(&code) {
            if let Some(root) = real.parent().filter(|p| p.ends_with("bin")).and_then(Path::parent) {
                let electron = root.join("code");
                if electron.is_file() {
                    return Some(electron);
                }
            }
        }
        return Some(code);
    }
    ["/usr/share/code/code", "/opt/visual-studio-code/code", "/snap/bin/code"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

/// The `code` command (for `--status`).
fn cli() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        let bin = PathBuf::from("/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code");
        if bin.is_file() {
            return Some(bin);
        }
    }
    runner::find_tool("code")
}

fn extension_installed() -> bool {
    let dir = std::env::var("VSCODE_EXTENSIONS")
        .ok()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::home().join(".vscode/extensions"));
    std::fs::read_dir(dir)
        .map(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("anthropic.claude-code-")))
        .unwrap_or(false)
}

/// What `code --status` tells of the windows. Its process list has their
/// numbers, but leaves out each window whose pid is lower than VS Code's own
/// (`ps` sorts by pid, and a child is dropped when its parent comes later):
/// every new window, once the pids of a Mac have started again from the
/// bottom. The titles under "Workspace Stats" are complete.
#[derive(Debug, Default, PartialEq)]
struct Windows {
    numbered: Vec<(u32, String)>,
    titles: Vec<String>,
}

impl Windows {
    fn is_open(&self, name: &str) -> bool {
        self.titles.iter().any(|t| names(t, name)) || window_of(&self.numbered, name).is_some()
    }
}

/// The number of the folder's open window: from the logs, which know the
/// whole path, else by the title.
fn number_of(windows: &Windows, folder: &Path, name: &str) -> Option<u32> {
    data_dir().and_then(|d| logged_window(&d, folder)).or_else(|| window_of(&windows.numbered, name))
}

/// Where VS Code keeps its logs and what it knows of each folder.
fn data_dir() -> Option<PathBuf> {
    let home = crate::paths::home();
    let dir = if cfg!(target_os = "macos") { home.join("Library/Application Support/Code") } else { home.join(".config/Code") };
    dir.is_dir().then_some(dir)
}

/// v4.19: the window `folder` was opened in last, in the VS Code that runs
/// now: `logs/<start>/window<n>/exthost/exthost.log` names the folder's
/// storage, and `User/workspaceStorage/<id>/workspace.json` its path. A
/// closed window has a log as well: only for a folder known to be open.
fn logged_window(data: &Path, folder: &Path) -> Option<u32> {
    // `code --status` leaves an empty folder of its own each time.
    let run = std::fs::read_dir(data.join("logs")).ok()?.flatten().map(|e| e.path()).filter(|p| p.join("main.log").is_file()).max()?;
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let wanted = real(folder);
    std::fs::read_dir(run)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().strip_prefix("window")?.parse::<u32>().ok()?;
            let log = std::fs::read(e.path().join("exthost/exthost.log")).ok()?;
            let id = storage_id(&String::from_utf8_lossy(&log))?;
            let text = std::fs::read_to_string(data.join("User/workspaceStorage").join(id).join("workspace.json")).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            let path = PathBuf::from(crate::dashboard::unpercent(v.get("folder")?.as_str()?.strip_prefix("file://")?));
            (real(&path) == wanted).then_some(n)
        })
        .max()
}

/// The last `workspaceStorage/<id>` of a log: a window can change its folder.
fn storage_id(log: &str) -> Option<String> {
    let rest = log.rsplit("workspaceStorage/").next().filter(|r| r.len() < log.len())?;
    let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    (!id.is_empty()).then_some(id)
}

/// VS Code's windows; None when it is not running.
fn status() -> Option<Windows> {
    let cli = cli()?;
    let mut child = runner::with_desktop(&mut Command::new(cli))
        .arg("--status")
        .env("PATH", runner::session_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut out, &mut s);
        s
    });
    let deadline = Instant::now() + STATUS_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let text = reader.join().ok()?;
    let windows = Windows { numbered: parse_status(&text), titles: parse_titles(&text) };
    (windows != Windows::default()).then_some(windows)
}

/// `window [3] (Claude Code - torch-main - Visual Studio Code)` lines.
fn parse_status(text: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(i) = line.find("window [") else { continue };
        let rest = &line[i + "window [".len()..];
        let Some(end) = rest.find(']') else { continue };
        let Ok(n) = rest[..end].trim().parse::<u32>() else { continue };
        let title = rest[end + 1..].trim();
        let title = title.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or(title);
        out.push((n, title.to_string()));
    }
    out
}

/// `|  Window (notes.md — torch-main)` lines, of every window.
fn parse_titles(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim_start().strip_prefix('|')?.trim().strip_prefix("Window (")?.strip_suffix(')'))
        .map(str::to_string)
        .collect()
}

/// Whether a window's title names the folder: `… - <name> - Visual Studio Code`,
/// on macOS `… — <name>`.
fn names(title: &str, name: &str) -> bool {
    !name.is_empty() && title.split(" — ").flat_map(|t| t.split(" - ")).any(|part| part.trim().trim_start_matches('●').trim() == name)
}

fn window_of(windows: &[(u32, String)], name: &str) -> Option<u32> {
    windows.iter().find(|(_, title)| names(title, name)).map(|(n, _)| *n)
}

/// Runs VS Code with `args`, in a scope of its own: a VS Code this starts
/// outlives a restart of the daemon.
fn launch(app: &Path, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg("-a").arg(app);
        c
    } else {
        runner::outliving(app)
    };
    cmd.args(args)
        .env("PATH", runner::session_path())
        .env_remove("VSCODE_CLI")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("Could not start VS Code: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn open_link(app: &Path, url: &str) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let mut child = Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Could not open the link: {e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Ok(());
    }
    launch(app, &[std::ffi::OsStr::new("--open-url"), std::ffi::OsStr::new(url)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_window_of_a_folder() {
        let text = "    0\t137\t278782\twindow [1] (Claude Code - torch-main - Visual Studio Code)\n\
                    0\t95\t824403\twindow [3] (● notes.md - cloude-notification - Visual Studio Code)\n\
                    0\t0\t940632\t       /usr/bin/zsh -c something window\n";
        let w = parse_status(text);
        assert_eq!(w.len(), 2);
        assert_eq!(window_of(&w, "torch-main"), Some(1));
        assert_eq!(window_of(&w, "cloude-notification"), Some(3));
        assert_eq!(window_of(&w, "pray"), None);
    }

    /// On macOS a title has long dashes, and no name of the app.
    #[test]
    fn finds_the_window_of_a_folder_on_a_mac() {
        let text = "   70\t74810771154\t 44398\twindow [3] (Session 22 Threads and T… — torch-main)\n\
                    0\t92622859524\t 89000\twindow [5] (notes - old.md — mewo-on-fire-main)\n\
                    0\t92622859524\t 89001\twindow [6] (pray)\n";
        let w = parse_status(text);
        assert_eq!(w.len(), 3);
        assert_eq!(window_of(&w, "torch-main"), Some(3));
        assert_eq!(window_of(&w, "mewo-on-fire-main"), Some(5));
        assert_eq!(window_of(&w, "pray"), Some(6));
        assert_eq!(window_of(&w, "torch"), None);
    }

    /// As seen on 2026-12-30: the window of S21 is open and has no number.
    #[test]
    fn an_open_window_without_a_number_is_seen() {
        let text = "    2\t81935606502\t 44398\twindow [3] (Session 22 summary from … — torch-main)\n\
                    \nWorkspace Stats: \n\
                    |  Window (.env.example — Contact-Center-S21)\n\
                    |  Window (Session 22 summary from … — torch-main)\n\
                    |    Folder (Contact-Center-S21): 993 files\n";
        let w = Windows { numbered: parse_status(text), titles: parse_titles(text) };
        assert_eq!(w.titles.len(), 2);
        assert!(w.is_open("Contact-Center-S21") && w.is_open("torch-main"));
        assert!(!w.is_open("Contact-Center"));
        assert_eq!(window_of(&w.numbered, "Contact-Center-S21"), None);
    }

    #[test]
    fn the_logs_tell_a_window_s_number() {
        let data = std::env::temp_dir().join(format!("mewo-vscode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let put = |path: &str, text: &str| {
            let p = data.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        let line = |id: &str| format!("[info] Skipping acquiring lock for /x/User/workspaceStorage/{id}.\n");
        put("User/workspaceStorage/aa1/workspace.json", r#"{"folder": "file:///nowhere/my%20app"}"#);
        put("User/workspaceStorage/bb2/workspace.json", r#"{"folder": "file:///nowhere/other"}"#);
        put("logs/20261226T203553/main.log", "");
        put("logs/20261226T203553/window2/exthost/exthost.log", &line("aa1"));
        put("logs/20261226T203553/window8/exthost/exthost.log", &line("aa1"));
        // Showed the app first, then another folder.
        put("logs/20261226T203553/window9/exthost/exthost.log", &(line("aa1") + &line("bb2")));
        // An older VS Code, and the empty folder of a `code --status`.
        put("logs/20261220T100000/main.log", "");
        put("logs/20261220T100000/window30/exthost/exthost.log", &line("aa1"));
        std::fs::create_dir_all(data.join("logs/20261230T180814")).unwrap();
        assert_eq!(logged_window(&data, Path::new("/nowhere/my app")), Some(8));
        assert_eq!(logged_window(&data, Path::new("/nowhere/other")), Some(9));
        assert_eq!(logged_window(&data, Path::new("/nowhere/app")), None);
        let _ = std::fs::remove_dir_all(&data);
        assert_eq!(storage_id("nothing here"), None);
    }

    /// By hand, on a computer with VS Code open: MEWO_FOLDER=<folder> cargo test … -- --ignored --nocapture
    /// With MEWO_SESSION=<id> it opens that session there too.
    #[test]
    #[ignore]
    fn tells_the_window_of_a_real_folder() {
        let folder = PathBuf::from(std::env::var("MEWO_FOLDER").unwrap());
        let name = folder.file_name().unwrap().to_string_lossy().into_owned();
        let w = status().unwrap();
        println!("open {} number {:?} (by title {:?})", w.is_open(&name), number_of(&w, &folder, &name), window_of(&w.numbered, &name));
        if let Ok(id) = std::env::var("MEWO_SESSION") {
            println!("opened {:?}", super::open(&folder.to_string_lossy(), Some(&id)));
        }
    }
}
