//! v2.6: headless Claude Code sessions for the build autopilot. Claude
//! Desktop's deep link only types the prompt in and waits for Enter; the
//! command-line tool runs it to the end by itself. The hooks still report
//! the session, so it shows on the console and the phones like any other.

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::PathBuf;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::{config::now_ms, paths};

/// Exit codes of the runs that finished, by pid.
static EXITS: Mutex<Option<HashMap<u32, i32>>> = Mutex::new(None);

/// What a message calls this computer.
const HERE: &str = if cfg!(target_os = "macos") { "this Mac" } else { "this PC" };

/// Where the Claude Code command is on this computer, when it is installed.
pub fn claude_bin() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    [
        format!("{home}/.local/bin/claude"),
        "/opt/homebrew/bin/claude".to_string(),
        "/usr/local/bin/claude".to_string(),
        format!("{home}/.claude/local/claude"),
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

/// v2.9: the Mac stays awake while a build runs. `caffeinate -i` tied to
/// the daemon's own pid prevents idle sleep; it is stopped when no build
/// is on. (A closed lid still sleeps a MacBook unless it is plugged in
/// with an external display: keep the lid open.)
static AWAKE: Mutex<Option<std::process::Child>> = Mutex::new(None);

pub fn keep_awake(on: bool) {
    let mut g = AWAKE.lock().unwrap_or_else(|p| p.into_inner());
    let alive = g.as_mut().map(|c| c.try_wait().ok().flatten().is_none()).unwrap_or(false);
    if on && !alive {
        *g = Command::new("caffeinate").args(["-i", "-w", &std::process::id().to_string()]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok();
    } else if !on && alive {
        if let Some(mut c) = g.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Signed in? The command keeps its sign-in in the login keychain under
/// "Claude Code-credentials" on macOS, in `~/.claude/.credentials.json` on
/// Linux (only whether the file is there is looked at); without it every
/// run stops at once.
pub fn signed_in() -> bool {
    if !cfg!(target_os = "macos") {
        let dir = std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude"));
        return dir.join(".credentials.json").is_file() || std::env::var("ANTHROPIC_API_KEY").is_ok_and(|k| !k.is_empty());
    }
    Command::new("security").args(["find-generic-password", "-s", "Claude Code-credentials"]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// What stands in the way of a headless run, in one line; nothing when
/// it can run.
pub fn ready() -> Result<(), String> {
    if claude_bin().is_none() {
        return Err(format!("Claude Code is not installed on {HERE}: run the installer from claude.ai (curl -fsSL https://claude.ai/install.sh | bash)"));
    }
    if !signed_in() {
        return Err("Claude Code is installed but not signed in: run `claude` in a terminal, then `/login`, once".to_string());
    }
    Ok(())
}

/// The model for a plan tier: the account's default for Tier 1, Opus
/// for Tier 2, Haiku for Tier 3 (policy 9.1 moves a repeat one tier up).
pub fn model_for(tier: u8) -> Option<&'static str> {
    match tier {
        2 => Some("opus"),
        3 => Some("haiku"),
        _ => None,
    }
}

/// The models a person may pick for a feature's build sessions, by Claude
/// Code's own aliases. The name goes into a session's script as it is, so
/// nothing outside this list gets that far.
pub const MODELS: [&str; 4] = ["opus", "fable", "sonnet", "haiku"];

/// The model a build session starts on: the picked one, whatever the tier;
/// with none picked (or one this build does not know), the tier's.
pub fn pick_model(picked: &str, tier: u8) -> Option<&'static str> {
    MODELS.iter().copied().find(|m| *m == picked).or_else(|| model_for(tier))
}

#[cfg(test)]
mod model_tests {
    use super::{model_for, pick_model};

    #[test]
    fn a_picked_model_wins_over_the_tier() {
        for tier in 0..=3 {
            assert_eq!(pick_model("sonnet", tier), Some("sonnet"));
            assert_eq!(pick_model("", tier), model_for(tier));
            assert_eq!(pick_model("opus; rm -rf ~", tier), model_for(tier));
        }
    }
}

/// launchd and systemd give the daemon a short PATH; a session needs
/// where Homebrew, the installer and the user put their tools.
pub(crate) fn session_path() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/Library/Developer/CommandLineTools/usr/bin:{}", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()))
}

/// Starts a session in `folder` that runs `prompt` to the end with
/// permissions skipped (the Mewo guard hook still refuses pushes to
/// main). Returns its pid; its output goes to `<state>/runs/<tag>-<ts>.log`.
pub fn spawn(folder: &str, prompt: &str, model: Option<&str>, tag: &str) -> Result<u32, String> {
    ready()?;
    let bin = claude_bin().ok_or_else(|| format!("Claude Code is not installed on {HERE}"))?;
    if !std::path::Path::new(folder).is_dir() {
        return Err(format!("No such folder on {HERE}: {folder}"));
    }
    let dir = paths::state_dir().join("runs");
    let _ = fs::create_dir_all(&dir);
    let safe: String = tag.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let log = dir.join(format!("{safe}-{}.log", now_ms()));
    let out = File::create(&log).map_err(|e| e.to_string())?;
    let err = File::create(log.with_extension("err")).map_err(|e| e.to_string())?;
    // As for a session in a window: it finds the run's conversation later (`reports::by_folder`).
    let _ = fs::write(log.with_extension("prompt"), prompt);
    // v4.6: with auto-continue on, `mewo headless` stands around the run: it
    // resumes the same conversation after the internet dropped, under one pid.
    let around = if crate::config::auto_continue() { std::env::current_exe().ok() } else { None };
    let mut cmd = outliving(around.as_deref().unwrap_or(&bin));
    cmd.current_dir(folder);
    if around.is_some() {
        cmd.arg("headless").arg(crate::reconnect::new_session_id()).arg(&bin).arg(prompt);
    } else {
        cmd.arg("-p").arg(prompt);
    }
    cmd.arg("--dangerously-skip-permissions").arg("--output-format").arg("text");
    if let Some(m) = model {
        cmd.arg("--model").arg(m);
    }
    cmd.env("PATH", session_path()).env("MEWO_HEADLESS", "1").stdin(Stdio::null()).stdout(out).stderr(err);
    // The pinned GitHub account, whatever gh has active.
    cmd.envs(crate::github::envs());
    // Its own process group (launchd) and scope (systemd): a daemon restart must not take the session down.
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("could not start claude: {e}"))?;
    let pid = child.id();
    // Reap it when it ends, and remember how it ended.
    std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        let mut g = EXITS.lock().unwrap_or_else(|p| p.into_inner());
        g.get_or_insert_with(HashMap::new).insert(pid, code);
    });
    Ok(pid)
}

/// v3.0: the Mewo Session window (console/linux/mewo-session), v3.1 the
/// page of its chat and v3.3 the host that runs a chat's session apart
/// from the window, written next to the state when a session opens, so
/// they always match the daemon.
const SESSION_WINDOW: &str = include_str!("../console/linux/mewo-session");
const SESSION_CHAT: &str = include_str!("../console/linux/mewo-session-chat.html");
const SESSION_HOST: &str = include_str!("../console/linux/mewo-session-host");

/// The console's colours, for a terminal that is not the Mewo Session
/// window: foreground, background, cursor, then the sixteen ANSI colours.
const COLOURS: &str = "printf '\\033]10;#dbeafe\\007\\033]11;#04070c\\007\\033]12;#4fd1ff\\007\\033]4;0;#0b1220;1;#ff3d1f;2;#3dd68c;3;#ffb347;4;#2f6bff;5;#b98cff;6;#4fd1ff;7;#dbeafe;8;#3a4a5e;9;#ff6b35;10;#6ee7a8;11;#ffd08a;12;#6b93ff;13;#d4b0ff;14;#8fe3ff;15;#ffffff\\007'";

/// v3.0: a session you watch ("Build with me"): Claude Code where you see
/// it, in `folder`, with `prompt` as its first message. On Linux it is the
/// Mewo Session window, its header following the session: since v3.1 a
/// chat drawn the way the Claude Code extension draws it, over Claude Code
/// in its stream mode (the script's `chat` argument), and since v3.3 a tab
/// of the one chat window, its session run by a host of its own that
/// outlives the window; without WebKitGTK, or with `session_terminal` in
/// config.json, Claude Code in a terminal in a window of its own;
/// elsewhere a terminal app in the console's colours.
/// Permissions are skipped as for a headless run, but a question waits for
/// you, in the window and on the phones. A small script under
/// `<state>/runs/` records its pid and then becomes Claude Code, so the
/// returned pid is the session's own: alive while its tab (its host) or
/// its terminal window is open.
/// `info` carries what the header shows (n, goal, feature, workspace,
/// branch, model_label, title).
pub fn spawn_visible(folder: &str, prompt: &str, model: Option<&str>, tag: &str, info: serde_json::Value) -> Result<u32, String> {
    ready()?;
    let bin = claude_bin().ok_or_else(|| format!("Claude Code is not installed on {HERE}"))?;
    if !std::path::Path::new(folder).is_dir() {
        return Err(format!("No such folder on {HERE}: {folder}"));
    }
    let dir = paths::state_dir().join("runs");
    let _ = fs::create_dir_all(&dir);
    let safe: String = tag.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let base = format!("{safe}-{}", now_ms());
    let prompt_file = dir.join(format!("{base}.prompt"));
    let pid_file = dir.join(format!("{base}.pid"));
    let script = dir.join(format!("{base}.sh"));
    fs::write(&prompt_file, prompt).map_err(|e| e.to_string())?;
    let title = info.get("title").and_then(serde_json::Value::as_str).unwrap_or(tag).to_string();
    let sq = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let mut sh = String::from("#!/bin/sh\n# Mewo on Fire: a build session to watch (Build with me).\n");
    sh.push_str(&format!("export PATH={}\n", sq(&session_path())));
    // The pinned GitHub account, read from gh's store here: no token on disk.
    let user = crate::github::user();
    if let (Some(gh), false) = (crate::prs::gh_path(), user.is_empty()) {
        sh.push_str(&format!("GH_TOKEN=$(env -u GH_TOKEN {} auth token --user {} 2>/dev/null) && [ -n \"$GH_TOKEN\" ] && export GH_TOKEN\n", sq(&gh.to_string_lossy()), sq(&user)));
    }
    sh.push_str(&format!("echo $$ > {}\n", sq(&pid_file.to_string_lossy())));
    let model_arg = model.map(|m| format!(" --model {m}")).unwrap_or_default();
    // The chat: JSON lines on stdin and stdout; the window sends the prompt and answers what asks.
    sh.push_str(&format!(
        "if [ \"$1\" = chat ]; then\n  cd {} || exit 1\n  export MEWO_CHAT=1\n  exec {} -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --permission-prompt-tool stdio --dangerously-skip-permissions{}\nfi\n",
        sq(folder),
        sq(&bin.to_string_lossy()),
        model_arg
    ));
    sh.push_str(&format!("printf '\\033]0;%s\\007' {}\n", sq(&title)));
    sh.push_str(COLOURS);
    sh.push('\n');
    sh.push_str(&format!("cd {} || exit 1\n", sq(folder)));
    // Named, so the window, Claude Code's own list and the phone say which session of the plan it is.
    let name_arg = info.get("name").and_then(serde_json::Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(|n| format!(" --name {}", sq(n))).unwrap_or_default();
    sh.push_str(&format!(
        "exec {} --dangerously-skip-permissions{}{} \"$(cat {})\"\n",
        sq(&bin.to_string_lossy()),
        model_arg,
        name_arg,
        sq(&prompt_file.to_string_lossy())
    ));
    fs::write(&script, sh).map_err(|e| e.to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let script_s = script.to_string_lossy().into_owned();
    let mut info = info;
    if let Some(o) = info.as_object_mut() {
        o.insert("prompt_file".into(), prompt_file.to_string_lossy().into_owned().into());
        o.insert("model".into(), model.unwrap_or("").into());
        o.insert("mode".into(), if crate::config::session_terminal() { "terminal" } else { "chat" }.into());
    }
    if !open_session_window(folder, &script_s, &dir.join(format!("{base}.json")), info) {
        open_terminal(&script_s)?;
    }
    // The window takes a moment; its script writes the pid first thing.
    for _ in 0..60 {
        std::thread::sleep(std::time::Duration::from_millis(250));
        if let Some(pid) = fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<u32>().ok()).filter(|p| *p != 0) {
            return Ok(pid);
        }
    }
    Err(format!("No window opened on {HERE} for the session"))
}

/// v4.11: a session that has ended goes on in a terminal window: the same
/// conversation (`claude --resume`), with `prompt` as the next message when
/// given. Permissions are asked for as usual. The pid of its Claude Code.
/// `reads`: one that only explains (`explain`) gets no tools to edit files now either.
pub fn resume(folder: &str, session: &str, prompt: Option<&str>, title: &str, reads: bool) -> Result<u32, String> {
    ready()?;
    let bin = claude_bin().ok_or_else(|| format!("Claude Code is not installed on {HERE}"))?;
    if session.is_empty() || !session.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err("Not a session id".to_string());
    }
    let mut args = vec!["--resume", session];
    if reads {
        args.push(NO_EDITS);
    }
    args.extend(prompt);
    in_terminal(&bin, folder, &format!("resume-{}", session.chars().take(8).collect::<String>()), title, &args)
}

/// v4.12: a new session in a terminal window that explains something in
/// `folder`. It has no tools to edit files, and asks before it runs
/// anything that is not only reading: another session may be at work there.
/// `session` is the id it gets, so whoever asked can open its chat.
pub fn explain(folder: &str, session: &str, prompt: &str, title: &str) -> Result<u32, String> {
    ready()?;
    let bin = claude_bin().ok_or_else(|| format!("Claude Code is not installed on {HERE}"))?;
    in_terminal(&bin, folder, "explain", title, &explain_args(session, prompt))
}

/// With `=`: the option takes every word after it otherwise, the prompt too.
const NO_EDITS: &str = "--disallowedTools=Edit,Write,NotebookEdit";

fn explain_args<'a>(session: &'a str, prompt: &'a str) -> [&'a str; 4] {
    ["--session-id", session, NO_EDITS, prompt]
}

/// Claude Code with `args` in a terminal window of its own, in `folder`.
/// Its pid.
fn in_terminal(bin: &std::path::Path, folder: &str, tag: &str, title: &str, args: &[&str]) -> Result<u32, String> {
    if !std::path::Path::new(folder).is_dir() {
        return Err(format!("Its folder is gone: {folder}"));
    }
    let dir = paths::state_dir().join("runs");
    let _ = fs::create_dir_all(&dir);
    let base = format!("{tag}-{}", now_ms());
    let (script, pid_file) = (dir.join(format!("{base}.sh")), dir.join(format!("{base}.pid")));
    fs::write(&script, terminal_script(folder, args, title, &bin.to_string_lossy(), &pid_file.to_string_lossy())).map_err(|e| e.to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    open_terminal(&script.to_string_lossy())?;
    for _ in 0..48 {
        std::thread::sleep(std::time::Duration::from_millis(250));
        if let Some(pid) = fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<u32>().ok()).filter(|p| *p != 0) {
            return Ok(pid);
        }
    }
    // A window that opens after all must not go on with it: by then it may
    // have been opened another way. (Or it came just now: pid first, then
    // the look for this file, so one of the two sees the other.)
    let _ = fs::write(pid_file.with_extension("pid.late"), "");
    if let Some(pid) = fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<u32>().ok()).filter(|p| *p != 0) {
        return Ok(pid);
    }
    Err(format!("No window opened on {HERE} for the session"))
}

fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn terminal_script(folder: &str, args: &[&str], title: &str, bin: &str, pid_file: &str) -> String {
    // No control characters: they would end the title's escape sequence.
    let title: String = title.chars().filter(|c| !c.is_control()).collect();
    let words: String = args.iter().map(|a| format!(" {}", quoted(a))).collect();
    format!(
        "#!/bin/sh\n# Mewo on Fire: a session opened from the console's Sessions view.\nexport PATH={}\necho $$ > {}\n[ -e {} ] && {{ echo 'This window opened too late. Press the button in the Mewo Console again.'; exit 1; }}\nprintf '\\033]0;%s\\007' {}\n{COLOURS}\ncd {} || exit 1\nexec {}{words}\n",
        quoted(&session_path()), quoted(pid_file), quoted(&format!("{pid_file}.late")), quoted(&title), quoted(folder), quoted(bin)
    )
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    /// The script itself, run with a stand-in for Claude Code.
    #[test]
    fn the_script_resumes_the_conversation_in_its_folder() {
        let dir = std::env::temp_dir().join(format!("mewo-resume-{}/it's a folder", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (folder, pid) = (dir.to_string_lossy().into_owned(), dir.join("pid"));
        let run = |args: &[&str]| {
            let sh = terminal_script(&folder, args, "It's $(touch bad)\u{7}", "/bin/echo", &pid.to_string_lossy());
            let out = Command::new("/bin/sh").arg("-c").arg(sh).output().unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).lines().last().unwrap_or("").rsplit('\u{7}').next().unwrap_or("").to_string()
        };
        assert_eq!(run(&["--resume", "5e55-01"]), "--resume 5e55-01");
        assert_eq!(run(&["--resume", "5e55-01", "Try again"]), "--resume 5e55-01 Try again");
        // What another session wrote is only text here, whatever is in it.
        assert_eq!(run(&explain_args("5e55-02", "Why \"$(touch bad)\" or `touch bad`; it's $HOME?")), "--session-id 5e55-02 --disallowedTools=Edit,Write,NotebookEdit Why \"$(touch bad)\" or `touch bad`; it's $HOME?");
        assert!(fs::read_to_string(&pid).unwrap().trim().parse::<u32>().is_ok());
        // Given up on: a window that comes late starts nothing.
        fs::write(dir.join("pid.late"), "").unwrap();
        let sh = terminal_script(&folder, &["--resume", "5e55-01"], "x", "/bin/echo", &pid.to_string_lossy());
        let late = Command::new("/bin/sh").arg("-c").arg(sh).output().unwrap();
        assert!(!late.status.success() && !String::from_utf8_lossy(&late.stdout).contains("--resume"));
        assert!(!dir.join("bad").exists() && !std::path::Path::new("bad").exists());
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }
}

/// A new session in a Mewo Session window, in `folder` (the home folder
/// when empty), with `prompt` as its first message: what the console's
/// New session, a flow step, the design notes and the phone open. Mewo
/// never hands a session to Claude Desktop.
pub fn open_window(folder: &str, prompt: &str, title: &str) -> Result<u32, String> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err("The first message is empty".to_string());
    }
    let folder = match folder.trim() {
        "" => std::env::var("HOME").unwrap_or_else(|_| "/".to_string()),
        f => f.to_string(),
    };
    let title = if title.trim().is_empty() { "New session" } else { title.trim() };
    let tag: String = title.chars().take(40).collect();
    eprintln!("mewo: new session in a Mewo session window ({} chars, in {folder})", prompt.chars().count());
    spawn_visible(&folder, prompt, None, &tag, serde_json::json!({ "title": title }))
}

/// The Mewo Session window, when this computer can show it (Linux with
/// GTK 3 for Python and WebKitGTK for the chat or VTE for the terminal),
/// started so a restart of the daemon leaves it open. A chat starts its
/// host, which hands the session to the chat window (opening it when none
/// is); a terminal opens a window of its own. False: use a terminal app.
fn open_session_window(folder: &str, script: &str, info_file: &std::path::Path, mut info: serde_json::Value) -> bool {
    if cfg!(target_os = "macos") {
        return false;
    }
    let Some(python) = find_tool("python3") else { return false };
    let check = "import gi\ngi.require_version('Gtk', '3.0')\nfrom gi.repository import Gtk\ntry:\n    gi.require_version('WebKit2', '4.1')\n    from gi.repository import WebKit2\n    print('chat')\nexcept (ValueError, ImportError):\n    gi.require_version('Vte', '2.91')\n    from gi.repository import Vte\n    print('terminal')";
    let Some(body) = Command::new(&python).args(["-c", check]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()) else {
        return false;
    };
    let chat_mode = body == "chat" && info.get("mode").and_then(serde_json::Value::as_str) == Some("chat");
    let window = paths::state_dir().join("mewo-session");
    let chat = paths::state_dir().join("mewo-session-chat.html");
    let host = paths::state_dir().join("mewo-session-host");
    for (path, text) in [(&window, SESSION_WINDOW), (&chat, SESSION_CHAT), (&host, SESSION_HOST)] {
        if fs::read_to_string(path).ok().as_deref() != Some(text) && fs::write(path, text).is_err() {
            return false;
        }
    }
    let data = std::env::var("XDG_DATA_HOME").ok().filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share"));
    if let Some(o) = info.as_object_mut() {
        o.insert("folder".into(), folder.into());
        o.insert("script".into(), script.into());
        o.insert("socket".into(), paths::socket_path().to_string_lossy().into_owned().into());
        o.insert("icon".into(), data.join("mewo-on-fire/console/mewo-console.png").to_string_lossy().into_owned().into());
        // Grouped with Mewo Console in the dock.
        o.insert("app_id".into(), "com.torchcorp.mewo-on-fire.console".into());
        if !chat_mode {
            o.insert("mode".into(), "terminal".into());
        }
    }
    if fs::write(info_file, info.to_string()).is_err() {
        return false;
    }
    let mut cmd = outliving(&python);
    cmd.arg(if chat_mode { &host } else { &window }).arg(info_file);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// A command that outlives a restart of the daemon. Stopping a systemd
/// service ends every process in its cgroup, whatever its process group,
/// and `mewo install` restarts the service; so under systemd a session, a
/// review or a window starts in a scope of its own. `systemd-run --scope`
/// becomes the command, so the pid, the exit code, the folder, the
/// environment and the output stay the program's. Under launchd, and when
/// the daemon runs outside systemd, its own process group is enough.
pub(crate) fn outliving(program: &std::path::Path) -> Command {
    if cfg!(target_os = "linux") && std::env::var_os("INVOCATION_ID").is_some() {
        if let Some(run) = find_tool("systemd-run") {
            let mut c = Command::new(run);
            c.args(["--user", "--scope", "--quiet", "--collect", "--"]).arg(program);
            with_desktop(&mut c);
            return c;
        }
    }
    let mut c = Command::new(program);
    with_desktop(&mut c);
    c
}

/// The desktop's display for a program with windows (VS Code, a terminal,
/// a browser). The daemon starts at boot, before the desktop session, and
/// keeps the environment it started with, so it has no display; the
/// user's systemd manager learns it when the session starts. Without a
/// desktop session nothing is set.
pub(crate) fn with_desktop(cmd: &mut Command) -> &mut Command {
    for (k, v) in desktop_env() {
        cmd.env(k, v);
    }
    cmd
}

fn desktop_env() -> Vec<(String, String)> {
    const KEYS: [&str; 7] = [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "DESKTOP_SESSION",
    ];
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let Some(systemctl) = find_tool("systemctl") else { return Vec::new() };
    let Ok(out) = Command::new(systemctl)
        .args(["--user", "show-environment"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(k, v)| KEYS.contains(k) && !v.is_empty() && !v.starts_with('$'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A tool on the session PATH (the daemon's own is short).
pub(crate) fn find_tool(name: &str) -> Option<PathBuf> {
    session_path().split(':').chain(["/usr/bin", "/bin"]).map(|d| PathBuf::from(d).join(name)).find(|p| p.is_file())
}

/// Runs `script` in a new terminal window: Terminal on macOS; on Linux
/// the desktop's default terminal (xdg-terminal-exec), else the first
/// known one installed.
fn open_terminal(script: &str) -> Result<(), String> {
    let s = script.to_string();
    let tries: Vec<(&str, Vec<String>)> = if cfg!(target_os = "macos") {
        vec![("open", vec!["-a".into(), "Terminal".into(), s])]
    } else {
        vec![
            ("xdg-terminal-exec", vec![s.clone()]),
            ("ptyxis", vec!["--new-window".into(), "--".into(), s.clone()]),
            ("gnome-terminal", vec!["--".into(), s.clone()]),
            ("konsole", vec!["-e".into(), s.clone()]),
            ("xfce4-terminal", vec!["-x".into(), s.clone()]),
            ("kitty", vec![s.clone()]),
            ("alacritty", vec!["-e".into(), s.clone()]),
            ("x-terminal-emulator", vec!["-e".into(), s.clone()]),
            ("xterm", vec!["-e".into(), s]),
        ]
    };
    for (name, args) in tries {
        let Some(bin) = find_tool(name) else { continue };
        let mut cmd = outliving(&bin);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
        if let Ok(mut child) = cmd.spawn() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
    }
    Err(format!("No terminal app found on {HERE} to open the session in"))
}

/// Still running?
pub fn alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if EXITS.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|m| m.contains_key(&pid)).unwrap_or(false) {
        return false;
    }
    Command::new("kill").arg("-0").arg(pid.to_string()).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// How a run ended, when it did.
pub fn exit_code(pid: u32) -> Option<i32> {
    EXITS.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(&pid).copied())
}
