//! Opening a project, and a Claude Code tab in it, in VS Code on this PC
//! (PROTOCOL.md v4.0): for a session a phone starts or reopens. VS Code is
//! started when it is closed. Blocking: call from spawn_blocking.
//!
//! The Claude Code extension opens a tab for `vscode://anthropic.claude-code/open`
//! (`?session=<id>` reopens that session). VS Code hands such a link to the
//! window named by `windowId=<n>`; the number is the one `code --status`
//! shows for the window whose title names the folder.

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
    let mut window = status().and_then(|w| window_of(&w, &name));
    // Opens the folder's window, or brings it forward; starts VS Code when it is closed.
    launch(&app, &[folder.as_os_str()])?;
    if window.is_none() {
        let deadline = Instant::now() + WINDOW_WAIT;
        let mut running = false;
        while Instant::now() < deadline {
            std::thread::sleep(POLL);
            match status() {
                Some(windows) => {
                    running = running || !windows.is_empty();
                    window = window_of(&windows, &name);
                    if window.is_some() {
                        break;
                    }
                }
                None => running = false,
            }
        }
        // A window title without the folder's name (a custom `window.title`):
        // the link goes to the window in front, the one just opened.
        if window.is_none() && !running {
            return Err(format!("VS Code did not open {name}"));
        }
        std::thread::sleep(SETTLE);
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

/// VS Code's windows (number, title); None when it is not running.
fn status() -> Option<Vec<(u32, String)>> {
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
    let windows = parse_status(&text);
    (!windows.is_empty()).then_some(windows)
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

/// The window whose title names the folder: `… - <name> - Visual Studio Code`,
/// on macOS `… — <name>`.
fn window_of(windows: &[(u32, String)], name: &str) -> Option<u32> {
    if name.is_empty() {
        return None;
    }
    windows
        .iter()
        .find(|(_, title)| title.split(" — ").flat_map(|t| t.split(" - ")).any(|part| part.trim().trim_start_matches('●').trim() == name))
        .map(|(n, _)| *n)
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
}
