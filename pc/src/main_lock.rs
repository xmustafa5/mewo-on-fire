//! Nothing reaches `main` unless the owner says so. Merge on pass, the
//! release's "close branches" step and Claude's own Bash commands (the
//! PreToolUse hook) all ask here. The owner opens it for a while with
//! `mewo allow-main`, from a terminal.
//!
//! The command check reads the shell text; it stops mistakes, not someone
//! set on getting round it. Branch protection on GitHub does that.

use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use crate::config::now_ms;
use crate::{paths, policy, prs};

const FILE: &str = "main-allowed-until";
const DEFAULT_MIN: u64 = 15;
const MAX_MIN: u64 = 240;
/// The hook itself is given 10 seconds.
const LOOKUP: Duration = Duration::from_secs(7);

pub fn is_main(branch: &str) -> bool {
    let b = branch.trim().trim_start_matches('+');
    let b = b.strip_prefix("refs/heads/").or_else(|| b.strip_prefix("heads/")).unwrap_or(b);
    matches!(b.to_ascii_lowercase().as_str(), "main" | "master")
}

pub fn allowed() -> bool {
    let until = fs::read_to_string(paths::state_dir().join(FILE)).ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0);
    let now = now_ms();
    until > now && until - now <= MAX_MIN * 60_000
}

/// `mewo allow-main [minutes|off]`.
pub fn cli(arg: Option<&str>) -> Result<()> {
    let file = paths::state_dir().join(FILE);
    if arg == Some("off") {
        let _ = fs::remove_file(&file);
        println!("main is locked: Mewo and Claude cannot merge or push to it.");
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!("run this yourself, in a terminal");
    }
    let min = match arg {
        None => DEFAULT_MIN,
        Some(a) => match a.parse::<u64>() {
            Ok(m) if (1..=MAX_MIN).contains(&m) => m,
            _ => bail!("usage: mewo allow-main [minutes, 1 to {MAX_MIN} | off]"),
        },
    };
    paths::write_atomic(&file, (now_ms() + min * 60_000).to_string().as_bytes(), 0o600)?;
    println!("main is open for {min} minutes: Mewo and Claude may merge and push to it. Lock it again: mewo allow-main off");
    Ok(())
}

/// Why this Bash command must not run, for a session in a TORCH workspace.
pub fn check(cwd: &str, command: &str) -> Option<String> {
    policy::workspace_for(cwd)?;
    let deadline = Instant::now() + LOOKUP;
    let why = scan(cwd, command, &|dir, repo, pr| {
        let (dir, repo, pr) = (dir.to_string(), repo.to_string(), pr.to_string());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(prs::pr_base(&dir, &repo, &pr));
        });
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok().flatten()
    }, &pushes_to)?;
    Some(format!("{why} The owner of this computer keeps main locked. Do not look for another way: work on the feature branch, or ask them. Only they can open it, with `mewo allow-main` in their own terminal."))
}

/// The branch a bare `git push` in `dir` goes to.
fn pushes_to(dir: &str) -> String {
    let p = Path::new(dir);
    if let Some(up) = policy::git(p, &["rev-parse", "--abbrev-ref", "@{push}"]) {
        if let Some((_, b)) = up.trim().split_once('/') {
            return b.to_string();
        }
    }
    policy::git(p, &["branch", "--show-current"]).unwrap_or_default()
}

type Base<'a> = &'a dyn Fn(&str, &str, &str) -> Option<String>;
type Current<'a> = &'a dyn Fn(&str) -> String;

fn scan(cwd: &str, command: &str, base: Base, current: Current) -> Option<String> {
    let mut dir = cwd.to_string();
    let mut on: Option<String> = None;
    for seg in segments(command) {
        for inner in &seg.inner {
            if let Some(why) = scan(&dir, inner, base, current) {
                return Some(why);
            }
        }
        let t: Vec<&str> = seg.tokens.iter().map(String::as_str).skip_while(|t| skipped(t)).collect();
        let Some(first) = t.first() else { continue };
        let args = &t[1..];
        match first.rsplit('/').next().unwrap_or(first) {
            "cd" | "pushd" => {
                if let Some(d) = args.iter().find(|a| !a.starts_with('-')) {
                    dir = join(&dir, d);
                    on = None;
                }
            }
            "bash" | "sh" | "zsh" | "eval" => {
                for a in args.iter().filter(|a| a.contains(' ')) {
                    if let Some(why) = scan(&dir, a, base, current) {
                        return Some(why);
                    }
                }
            }
            "mewo" if args.first() == Some(&"allow-main") => return Some("Opening main is the owner's to do.".to_string()),
            "gh" => {
                if let Some(why) = gh(&dir, args, base) {
                    return Some(why);
                }
            }
            "git" => {
                if let Some(why) = git(&dir, args, &mut on, current) {
                    return Some(why);
                }
            }
            _ => {}
        }
        if seg.tokens.iter().any(|t| t.contains(FILE)) {
            return Some("Opening main is the owner's to do.".to_string());
        }
    }
    None
}

/// What may stand before the command itself: `A=b`, `then`, `sudo`...
fn skipped(t: &str) -> bool {
    matches!(t, "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "time" | "sudo" | "env" | "command" | "exec" | "nohup")
        || t.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

fn join(dir: &str, to: &str) -> String {
    if let Some(rest) = to.strip_prefix("~/").or_else(|| to.strip_prefix("$HOME/")) {
        return paths::home().join(rest).to_string_lossy().into_owned();
    }
    PathBuf::from(dir).join(to).to_string_lossy().into_owned()
}

fn gh(dir: &str, args: &[&str], base: Base) -> Option<String> {
    const VALUED: [&str; 16] = ["-R", "--repo", "-b", "--body", "-F", "--body-file", "-t", "--subject", "--match-head-commit", "-A", "--author-email", "-X", "--method", "-f", "--field", "--raw-field"];
    let (mut plain, mut repo, mut method) = (Vec::new(), String::new(), String::new());
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        let (flag, mut value) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (a, None),
        };
        if value.is_none() && VALUED.contains(&flag) {
            i += 1;
            value = args.get(i).copied();
        }
        match flag {
            "-R" | "--repo" => repo = value.unwrap_or("").to_string(),
            "-X" | "--method" => method = value.unwrap_or("").to_ascii_uppercase(),
            f if f.starts_with("-R") && f.len() > 2 => repo = f[2..].to_string(),
            f if f.starts_with("-X") && f.len() > 2 => method = f[2..].to_ascii_uppercase(),
            f if f.starts_with('-') => {}
            _ => plain.push(a),
        }
        i += 1;
    }
    let judge = |dir: &str, repo: &str, pr: &str| {
        let unknown = "Mewo could not see which branch this pull request goes into, so it is not merged. Give the pull request's full URL, written out, not in a variable.".to_string();
        if pr.contains('$') || repo.contains('$') || dir.contains('$') {
            return Some(unknown);
        }
        match base(dir, repo, pr) {
            Some(b) if is_main(&b) => Some(format!("This pull request goes into {b}.")),
            Some(b) if !b.is_empty() => None,
            _ => Some(unknown),
        }
    };
    if plain.starts_with(&["pr", "merge"]) {
        return judge(dir, &repo, plain.get(2).copied().unwrap_or(""));
    }
    if plain.first() == Some(&"api") {
        if args.iter().any(|a| a.contains("mergePullRequest") || a.contains("enablePullRequestAutoMerge")) {
            return Some("Merge with `gh pr merge` and the pull request's URL, so its branch can be checked.".to_string());
        }
        let path = plain.get(1).copied().unwrap_or("").trim_start_matches('/').split('?').next().unwrap_or("");
        let p: Vec<&str> = path.split('/').collect();
        if method == "PUT" && p.len() == 6 && p[3] == "pulls" && p[5] == "merge" {
            return judge(dir, &format!("{}/{}", p[1], p[2]), p[4]);
        }
        let to_main = path.ends_with("/merges") && args.iter().any(|a| a.strip_prefix("base=").is_some_and(is_main));
        let moves_main = matches!(method.as_str(), "PATCH" | "DELETE") && path.split_once("/git/refs/").is_some_and(|(_, r)| is_main(r));
        if to_main || moves_main {
            return Some("This changes main on GitHub.".to_string());
        }
    }
    None
}

fn git(dir: &str, args: &[&str], on: &mut Option<String>, current: Current) -> Option<String> {
    let mut dir = dir.to_string();
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        if args[i] == "-C" {
            dir = join(&dir, args.get(i + 1).copied().unwrap_or("."));
        }
        i += if matches!(args[i], "-C" | "-c") { 2 } else { 1 };
    }
    let sub = args.get(i).copied()?;
    let rest = &args[i + 1..];
    if matches!(sub, "switch" | "checkout") && !rest.contains(&"--") {
        if let Some(b) = rest.iter().find(|a| !a.starts_with('-')) {
            *on = Some(b.to_string());
        }
    }
    if sub != "push" || rest.iter().any(|a| matches!(*a, "--dry-run" | "-n")) {
        return None;
    }
    let refused = Some("This pushes to main.".to_string());
    if rest.iter().any(|a| matches!(*a, "--all" | "--branches" | "--mirror")) {
        return refused;
    }
    let mut plain = Vec::new();
    let mut j = 0;
    while j < rest.len() {
        if matches!(rest[j], "-o" | "--push-option") {
            j += 1;
        } else if !rest[j].starts_with('-') {
            plain.push(rest[j]);
        }
        j += 1;
    }
    let here = || on.clone().unwrap_or_else(|| current(&dir));
    let specs = plain.get(1..).unwrap_or(&[]);
    if specs.is_empty() {
        return if is_main(&here()) { refused } else { None };
    }
    for s in specs {
        let to = s.rsplit(':').next().unwrap_or(s);
        if is_main(to) || ((to == "HEAD" || to == "@" || to.contains('$')) && is_main(&here())) {
            return refused;
        }
    }
    None
}

#[derive(Default)]
struct Segment {
    tokens: Vec<String>,
    /// Shell text inside it: `"$(...)"`, and a here-document given to a shell.
    inner: Vec<String>,
}

/// The simple commands of a shell text, quotes and here-documents minded.
fn segments(text: &str) -> Vec<Segment> {
    let c: Vec<char> = text.chars().collect();
    let mut out = vec![Segment::default()];
    let (mut tok, mut has) = (String::new(), false);
    // Here-documents opened on this line: (delimiter, the segment they feed).
    let mut docs: Vec<(String, usize)> = Vec::new();
    let mut i = 0;
    macro_rules! flush {
        () => {
            if has {
                out.last_mut().unwrap().tokens.push(std::mem::take(&mut tok));
                has = false;
            }
        };
    }
    while i < c.len() {
        match c[i] {
            '\\' => {
                i += 1;
                if i < c.len() && c[i] != '\n' {
                    tok.push(c[i]);
                    has = true;
                }
            }
            '\'' => {
                has = true;
                i += 1;
                while i < c.len() && c[i] != '\'' {
                    tok.push(c[i]);
                    i += 1;
                }
            }
            '"' => {
                has = true;
                i += 1;
                let mut q = String::new();
                while i < c.len() && c[i] != '"' {
                    if c[i] == '\\' && i + 1 < c.len() {
                        i += 1;
                    }
                    q.push(c[i]);
                    i += 1;
                }
                for part in q.split("$(").skip(1) {
                    out.last_mut().unwrap().inner.push(part.to_string());
                }
                if let Some(part) = q.split('`').nth(1) {
                    out.last_mut().unwrap().inner.push(part.to_string());
                }
                tok.push_str(&q);
            }
            '#' if !has => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '<' if c.get(i + 1) == Some(&'<') && c.get(i + 2) != Some(&'<') => {
                flush!();
                i += 2;
                while i < c.len() && matches!(c[i], '-' | ' ') {
                    i += 1;
                }
                let mut d = String::new();
                while i < c.len() && !c[i].is_whitespace() && !matches!(c[i], ';' | '&' | '|' | ')' | '<' | '>') {
                    if !matches!(c[i], '\'' | '"' | '\\') {
                        d.push(c[i]);
                    }
                    i += 1;
                }
                docs.push((d, out.len() - 1));
                continue;
            }
            '\n' => {
                flush!();
                for (d, n) in std::mem::take(&mut docs) {
                    let mut body = String::new();
                    while i < c.len() {
                        let from = i + 1;
                        let end = (from..c.len()).find(|k| c[*k] == '\n').unwrap_or(c.len());
                        let line: String = c.get(from..end).unwrap_or(&[]).iter().collect();
                        i = end;
                        if line.trim() == d {
                            break;
                        }
                        body.push_str(&line);
                        body.push('\n');
                    }
                    let shell = out[n].tokens.iter().find(|t| !skipped(t)).is_some_and(|t| matches!(t.rsplit('/').next().unwrap_or(""), "bash" | "sh" | "zsh"));
                    if shell {
                        out[n].inner.push(body);
                    }
                }
                out.push(Segment::default());
            }
            ';' | '&' | '|' | '(' | ')' | '`' => {
                flush!();
                out.push(Segment::default());
            }
            '>' | '<' => {
                // `2>&1`: not the end of the command.
                if tok.chars().all(|x| x.is_ascii_digit()) {
                    tok.clear();
                    has = false;
                }
                flush!();
                if c.get(i + 1) == Some(&'&') {
                    i += 1;
                    while c.get(i + 1).is_some_and(|x| x.is_ascii_digit() || *x == '-') {
                        i += 1;
                    }
                }
            }
            x if x.is_whitespace() => flush!(),
            x => {
                tok.push(x);
                has = true;
            }
        }
        i += 1;
    }
    if has {
        out.last_mut().unwrap().tokens.push(tok);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PR 508 goes into main, 513 into the feature branch, others unknown;
    /// `/w/onmain` has main checked out.
    fn refused(cmd: &str) -> bool {
        scan("/w", cmd, &|_, _, pr| match pr.rsplit('/').next().unwrap_or("") {
            "508" => Some("main".into()),
            "513" | "" => Some("feature/x".into()),
            _ => None,
        }, &|d| if d == "/w/onmain" { "main".into() } else { "feature/x".into() }).is_some()
    }

    #[test]
    fn merges_and_pushes_to_main_are_refused() {
        for cmd in [
            "gh pr merge 508 --squash",
            "gh pr merge https://github.com/T/r/pull/508 --squash 2>&1 | tail -2",
            "gh pr merge --squash --subject \"a; b 513\" 508",
            "cd code/r && gh pr checks 508; gh pr merge -R T/r 508",
            "gh pr merge 999",
            "gh pr merge $PR --squash",
            "if true; then gh pr merge 508; fi",
            "X=\"$(gh pr merge 508)\"",
            "bash -c 'gh pr merge 508'",
            "bash <<'E'\ngh pr merge 508\nE",
            "git commit -F - <<'M'\nIt doesn't matter\nM\ngh pr merge 508",
            "echo hi # don't\ngh pr merge 508",
            "gh api -X PUT repos/T/r/pulls/508/merge",
            "gh api repos/T/r/merges -f base=main -f head=x",
            "git push -q origin HEAD:main && git fetch",
            "git push origin main",
            "git push origin +feature/x:refs/heads/main",
            "git -C onmain push",
            "cd onmain && git push origin HEAD",
            "git switch main && git merge feature/x && git push",
            "git push --all origin",
            "mewo allow-main",
            "~/.local/bin/mewo allow-main 60",
            "echo 9 > ~/.local/state/mewo-on-fire/main-allowed-until",
        ] {
            assert!(refused(cmd), "should be refused: {cmd}");
        }
    }

    #[test]
    fn work_on_the_feature_branch_goes_on() {
        for cmd in [
            "gh pr merge 513 --squash",
            "gh pr merge 513 --squash --subject \"into main (#508)\" --body \"it's done; main is untouched\"",
            "gh pr merge --squash",
            "gh pr view 508 --json state",
            "gh pr create --base main --title x",
            "gh api repos/T/r/git/refs/heads/main",
            "git push -q origin HEAD 2>&1 | tail -2",
            "git push -u origin feature/x",
            "git push origin main:feature/x",
            "git push origin feature/main",
            "git push --dry-run origin main",
            "git fetch origin main && git merge origin/main && git push",
            "git checkout main -- file.ts && git push",
            "git commit -m 'git push origin main'",
            "cat > notes.md <<'E'\ngh pr merge 508\ngit push origin main\nE",
            "grep -rn \"gh pr merge\" .",
        ] {
            assert!(!refused(cmd), "should pass: {cmd}");
        }
    }

    #[test]
    fn main_by_any_name() {
        assert!(is_main("main") && is_main("refs/heads/master") && is_main("+main"));
        assert!(!is_main("feature/main") && !is_main("maintenance") && !is_main(""));
    }
}
