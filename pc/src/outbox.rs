//! Messages to send (PROTOCOL.md v4.3): what a session asked the user to
//! send to another person, kept as one list across sessions, by recipient.
//!
//! Claude is asked (`mewo context` for a typed prompt, `mewo listen` for
//! one from the phone) to write each such message in a fenced code block
//! under a line no Markdown renderer shows,
//!
//! ```text
//! [send]: # "Ahmed Ali | WhatsApp"
//! ```
//!
//! (a link reference definition, like the `[next]: #` line of suggest.rs).
//! The transcript reader takes the line out of the text again and hands the
//! message to the list here, which outlives the session: outbox.json in the
//! state folder.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths;

/// How the line starts.
const MARKER: &str = "[send]: #";
/// At most this many messages are taken from one text.
const MAX_DRAFTS: usize = 20;
const MAX_TO_CHARS: usize = 80;
const MAX_VIA_CHARS: usize = 40;
const MAX_TEXT_CHARS: usize = 8000;
/// The list keeps at most this many items, tombstones included.
const MAX_ITEMS: usize = 1000;
/// A sent or removed item goes after 90 days, and a message Claude wrote
/// longer ago than that is not listed any more.
const KEEP_MS: u64 = 90 * 24 * 60 * 60 * 1000;

/// What the hooks add to a prompt. It starts with `Mewo on Fire`: the
/// transcript reader cuts a phone message there (transcript.rs).
pub const INSTRUCTION: &str = "Mewo on Fire: the user keeps a list of the messages they have to \
send to other people. Whenever your reply asks the user to send, forward or say something to \
another person (a colleague, a client, a signer; by WhatsApp, Slack, email, SMS or any other \
way), write each such message complete and ready to send in its own fenced code block, and put \
one line directly above that block, after an empty line, in exactly this form:\n\
[send]: # \"Recipient name | channel\"\n\
Recipient name is the person as the user knows them, spelled the same way every time (a role \
such as App owner when no name is known). The channel is one word such as WhatsApp, Slack or \
Email and may be left out. One line and one block for each recipient. The line is not \
displayed; never mention it. Use it only for a message the user has to send to another person \
themselves: never for a prompt meant for a Claude session, a commit message, or something you \
send yourself.";

/// A message found in a reply: who it is for, how it goes there (may be
/// empty) and its text. `ts` (unix ms) is 0 from `split`; the transcript
/// reader fills it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Draft {
    pub to: String,
    pub via: String,
    pub text: String,
    pub ts: u64,
}

/// `text` without its marker lines, and the messages under them. The
/// messages themselves stay in the text: the user reads them in the chat.
/// A marker inside a code fence is ordinary text (this repository documents
/// the marker, so sessions working on it quote it).
pub fn split(text: &str) -> (String, Vec<Draft>) {
    let lines: Vec<&str> = text.lines().collect();
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    let mut drafts: Vec<Draft> = Vec::new();
    let mut fence: Option<Fence> = None;
    // The last closed code block: its fence, its first line and the line that
    // closed it. None once a marker has taken it as its message.
    let mut above: Option<(Fence, usize, usize)> = None;
    let (mut opened, mut taken) = (0, false);
    let mut found = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(open) = fence {
            if open.closed_by(line) {
                fence = None;
                above = if taken { None } else { Some((open, opened, i - 1)) };
                taken = false;
            }
            kept.push(line);
            continue;
        }
        let Some(header) = line.trim_start().strip_prefix(MARKER) else {
            fence = Fence::open(line);
            opened = i;
            kept.push(line);
            continue;
        };
        found = true;
        if drafts.len() < MAX_DRAFTS {
            let (to, via) = recipient(header);
            // Claude is asked to put the marker above the block. One right
            // under a block nobody has taken belongs to that block, unless
            // another block starts right below it.
            let under = above.filter(|&(_, _, end)| end + 2 == i && lines.get(i).map_or(true, |l| Fence::open(l).is_none()));
            let text = match under {
                Some((block, start, end)) => {
                    above = None;
                    cap(block.block(&lines[start..end]).trim(), MAX_TEXT_CHARS).to_string()
                }
                None => {
                    let (text, fenced) = body(&lines[i..]);
                    taken = fenced;
                    text
                }
            };
            if !to.is_empty() && !text.is_empty() {
                drafts.push(Draft { to, via, text, ts: 0 });
            }
        }
        // One blank line is enough where the marker was.
        let blank = |l: &&str| l.trim().is_empty();
        if kept.last().map_or(true, blank) && lines.get(i).is_some_and(blank) {
            i += 1;
        }
    }
    if !found {
        return (text.to_string(), drafts);
    }
    (kept.join("\n").trim_end().to_string(), drafts)
}

/// An open code fence: three or more backticks or tildes.
#[derive(Clone, Copy)]
struct Fence {
    ch: char,
    len: usize,
    /// Spaces before the opening fence; the block's lines lose as many.
    indent: usize,
}

impl Fence {
    /// The fence `line` opens, if it opens one.
    fn open(line: &str) -> Option<Fence> {
        let t = line.trim_start();
        let ch = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let len = t.chars().take_while(|&c| c == ch).count();
        // The fence characters are ASCII: `len` is a byte offset too.
        // "```x``` and more" is inline code, not a fence: the text after
        // an opening backtick fence holds no backtick.
        if len < 3 || (ch == '`' && t[len..].contains('`')) {
            return None;
        }
        let indent = line.chars().take_while(|c| matches!(c, ' ' | '\t')).count();
        Some(Fence { ch, len, indent })
    }

    /// At least as many of the same character, and nothing else.
    fn closed_by(&self, line: &str) -> bool {
        let t = line.trim();
        t.chars().count() >= self.len && t.chars().all(|c| c == self.ch)
    }

    /// The block's lines among `after` (what follows the opening fence), up
    /// to the closing fence or the end.
    fn block(&self, after: &[&str]) -> String {
        after
            .iter()
            .take_while(|l| !self.closed_by(l))
            .map(|l| {
                let lead = l.chars().take(self.indent).take_while(|c| matches!(c, ' ' | '\t')).count();
                &l[lead..]
            })
            .collect::<Vec<&str>>()
            .join("\n")
    }
}

fn is_quote(c: char) -> bool {
    matches!(c, '"' | '\'' | '`' | '\u{201C}' | '\u{201D}' | '\u{2018}' | '\u{2019}')
}

/// `s`, or its first `max` characters (cut between characters, never
/// inside one) without the space the cut may leave at the end.
fn cap(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((at, _)) => s[..at].trim_end(),
        None => s,
    }
}

/// (recipient, channel) from what follows the marker.
fn recipient(header: &str) -> (String, String) {
    let header = header.trim();
    // "…", (…) or '…' around it; taken as it is without either.
    let mut chars = header.chars();
    let inner = match (chars.next(), chars.next_back()) {
        (Some('"'), Some('"'))
        | (Some('('), Some(')'))
        | (Some('\''), Some('\''))
        | (Some('\u{201C}'), Some('\u{201D}')) => chars.as_str(),
        _ => header,
    };
    let (to, via) = inner.split_once('|').unwrap_or((inner, ""));
    // Quotes around a name (Claude sometimes adds them) are not part of it.
    let tidy = |s: &str, max: usize| {
        let words = s.trim().trim_matches(is_quote).split_whitespace().collect::<Vec<&str>>().join(" ");
        cap(&words, max).to_string()
    };
    (tidy(to, MAX_TO_CHARS), tidy(via, MAX_VIA_CHARS))
}

/// A line no Markdown renderer shows: `[label]: # …`, this marker or
/// another (suggest.rs). A message written as a paragraph ends there.
fn is_hidden(line: &str) -> bool {
    line.trim_start()
        .strip_prefix('[')
        .and_then(|t| t.split_once("]:"))
        .is_some_and(|(label, rest)| {
            !label.is_empty() && !label.contains(['[', ']']) && rest.trim_start().starts_with('#')
        })
}

/// One `>` and the space after it off a quoted line.
fn unquote(line: &str) -> &str {
    let t = line.trim_start();
    let t = t.strip_prefix('>').unwrap_or(t);
    t.strip_prefix(' ').unwrap_or(t)
}

/// A line that only announces what is under it: "**Message for Ahmed:**".
fn is_label(line: &str) -> bool {
    line.trim().trim_end_matches(['*', '_']).ends_with(':')
}

/// The message under a marker, from the lines after it: a fenced block (as
/// asked), else a block quote, else the paragraph. Empty when there is none.
/// And whether it is a fenced block of the reply.
fn body(after: &[&str]) -> (String, bool) {
    let filled = |lines: &[&str]| lines.iter().position(|l| !l.trim().is_empty());
    let Some(mut start) = filled(after) else {
        return (String::new(), false);
    };
    // A label between the marker and its block is not the message.
    if is_label(after[start]) {
        if let Some(next) = filled(&after[start + 1..]).map(|n| start + 1 + n) {
            if Fence::open(after[next]).is_some() {
                start = next;
            }
        }
    }
    let rest = &after[start..];
    let fenced = Fence::open(rest[0]).is_some();
    let text = if let Some(fence) = Fence::open(rest[0]) {
        fence.block(&rest[1..])
    } else if rest[0].trim_start().starts_with('>') {
        let quoted: Vec<&str> = rest
            .iter()
            .take_while(|l| l.trim_start().starts_with('>'))
            .map(|l| unquote(l))
            .collect();
        // Quoted and fenced: the fence is not part of the message either.
        let first = quoted.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
        match quoted.get(first).and_then(|l| Fence::open(l)) {
            Some(fence) => fence.block(&quoted[first + 1..]),
            None => quoted.join("\n"),
        }
    } else {
        rest.iter()
            .take_while(|l| !l.trim().is_empty() && !is_hidden(l) && Fence::open(l).is_none())
            .copied()
            .collect::<Vec<&str>>()
            .join("\n")
    };
    (cap(text.trim(), MAX_TEXT_CHARS).to_string(), fenced)
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// PROTOCOL.md v4.3 "OutboxItem". Field order matches the protocol.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    /// 16 hex characters, see `id_of`.
    pub id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub session_title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub project: String,
    pub to: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub via: String,
    pub text: String,
    /// Unix ms: when Claude wrote it.
    pub ts: u64,
    /// Unix ms: when the user marked it sent; 0 = not sent yet.
    #[serde(skip_serializing_if = "is_zero")]
    pub sent_at: u64,
    /// A tombstone: the user removed it, and it must not come back with the
    /// next scan of its transcript.
    #[serde(skip_serializing_if = "is_false")]
    pub removed: bool,
}

/// A recipient's name as the list compares it: lower case, single spaces.
pub fn person_key(name: &str) -> String {
    name.split_whitespace().collect::<Vec<&str>>().join(" ").to_lowercase()
}

/// The id of a message: the first 16 hex characters of the SHA-256 of
/// session, recipient and text. From the content on purpose: every scan
/// reads the last 4 MB of a transcript again, and after a restart every
/// transcript, so the same message is seen again and again and must be the
/// same item each time, also once it is marked sent or removed.
pub fn id_of(session_id: &str, to: &str, text: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(session_id.as_bytes());
    hash.update([0u8]);
    hash.update(person_key(to).as_bytes());
    hash.update([0u8]);
    hash.update(text.as_bytes());
    let mut id = hex::encode(hash.finalize());
    id.truncate(16);
    id
}

#[derive(Deserialize)]
struct Persisted {
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Serialize)]
struct PersistRef<'a> {
    items: &'a [Item],
}

/// The list, persisted to outbox.json on every change.
pub struct Outbox {
    path: PathBuf,
    /// In the order they were found; removed ones stay as tombstones.
    items: Vec<Item>,
}

impl Outbox {
    /// A missing file is an empty list; so is an unreadable one, with a
    /// warning.
    pub fn load(path: PathBuf) -> Outbox {
        let mut items: Vec<Item> = Vec::new();
        if let Ok(bytes) = std::fs::read(&path) {
            match serde_json::from_slice::<Persisted>(&bytes) {
                Ok(p) => {
                    // One item per id, whatever the file says.
                    let mut seen: HashSet<String> = HashSet::new();
                    items = p.items;
                    items.retain(|i| !i.id.is_empty() && seen.insert(i.id.clone()));
                }
                Err(e) => eprintln!(
                    "mewo: warning: ignoring unreadable {}: {e}",
                    path.display()
                ),
            }
        }
        let mut outbox = Outbox { path, items };
        outbox.drop_excess();
        outbox
    }

    /// Everything that is not removed, newest first.
    pub fn list(&self) -> Vec<Item> {
        let mut list: Vec<Item> = self.items.iter().filter(|i| !i.removed).cloned().collect();
        // Stable: the messages of one reply stay in the order it has them.
        list.sort_by(|a, b| b.ts.cmp(&a.ts));
        list
    }

    /// The messages a scan found in a session's transcript: new ones are
    /// listed, known ones only follow the session's title and project (an
    /// empty one changes nothing), removed ones stay removed. Returns the
    /// items that are new or changed.
    pub fn feed(&mut self, session_id: &str, title: &str, project: &str, drafts: &[Draft], now: u64) -> Vec<Item> {
        let oldest = now.saturating_sub(KEEP_MS);
        let mut fresh: HashSet<String> = HashSet::new();
        let mut touched: Vec<String> = Vec::new();
        let mut later = false;
        for draft in drafts {
            if (draft.ts != 0 && draft.ts < oldest) || draft.to.is_empty() || draft.text.is_empty() {
                continue;
            }
            let id = id_of(session_id, &draft.to, &draft.text);
            match self.items.iter_mut().find(|i| i.id == id) {
                Some(item) => {
                    // Written again later: it is as old as its last copy, so
                    // a removed or sent one is not dropped (and listed anew)
                    // while that copy can still be fed.
                    let mut changed = draft.ts > item.ts;
                    if changed {
                        item.ts = draft.ts;
                        later = true;
                    }
                    if item.removed {
                        continue;
                    }
                    if !title.is_empty() && item.session_title != title {
                        item.session_title = title.to_string();
                        changed = true;
                    }
                    if !project.is_empty() && item.project != project {
                        item.project = project.to_string();
                        changed = true;
                    }
                    if changed && !touched.contains(&id) {
                        touched.push(id);
                    }
                }
                None => {
                    self.items.push(Item {
                        id: id.clone(),
                        session_id: session_id.to_string(),
                        session_title: title.to_string(),
                        project: project.to_string(),
                        to: draft.to.clone(),
                        via: draft.via.clone(),
                        text: draft.text.clone(),
                        // A transcript line without a time: found now.
                        ts: if draft.ts == 0 { now } else { draft.ts },
                        sent_at: 0,
                        removed: false,
                    });
                    fresh.insert(id.clone());
                    touched.push(id);
                }
            }
        }
        let mut dropped = self.drop_old(now);
        dropped.extend(self.drop_excess());
        let changed: Vec<Item> = touched
            .iter()
            .filter_map(|id| self.items.iter().find(|i| &i.id == id))
            .cloned()
            .collect();
        // A new item the full list had no room for was never there.
        if later || !changed.is_empty() || dropped.iter().any(|id| !fresh.contains(id)) {
            self.persist();
        }
        changed
    }

    /// Mark an item sent (at `now`) or not sent. None for an unknown or
    /// removed id.
    pub fn set_sent(&mut self, id: &str, sent: bool, now: u64) -> Option<Item> {
        let item = self.items.iter_mut().find(|i| i.id == id && !i.removed)?;
        item.sent_at = if sent { now.max(1) } else { 0 };
        let snapshot = item.clone();
        self.drop_old(now);
        self.persist();
        Some(snapshot)
    }

    /// Take an item off the list for good; it stays as a tombstone so the
    /// next scan does not list it again. Returns it (with `removed` set);
    /// None for an unknown or already removed id.
    pub fn remove(&mut self, id: &str) -> Option<Item> {
        let item = self.items.iter_mut().find(|i| i.id == id && !i.removed)?;
        item.removed = true;
        let snapshot = item.clone();
        self.persist();
        Some(snapshot)
    }

    /// Drop the sent and the removed items that are older than 90 days
    /// (their messages are too old to be fed again). Returns their ids.
    fn drop_old(&mut self, now: u64) -> Vec<String> {
        let oldest = now.saturating_sub(KEEP_MS);
        let mut dropped: Vec<String> = Vec::new();
        self.items.retain(|i| {
            let keep = !((i.removed || i.sent_at > 0) && i.ts.max(i.sent_at) < oldest);
            if !keep {
                dropped.push(i.id.clone());
            }
            keep
        });
        dropped
    }

    /// Keep at most MAX_ITEMS: the oldest go first, removed ones before sent
    /// ones before the ones still to send. Returns the ids that went.
    fn drop_excess(&mut self) -> Vec<String> {
        let excess = self.items.len().saturating_sub(MAX_ITEMS);
        if excess == 0 {
            return Vec::new();
        }
        let mut order: Vec<(u8, u64, usize)> = self
            .items
            .iter()
            .enumerate()
            .map(|(n, i)| {
                let rank = if i.removed {
                    0
                } else if i.sent_at > 0 {
                    1
                } else {
                    2
                };
                (rank, i.ts.max(i.sent_at), n)
            })
            .collect();
        order.sort_unstable();
        let gone: HashSet<usize> = order.iter().take(excess).map(|o| o.2).collect();
        let mut dropped: Vec<String> = Vec::new();
        let mut n = 0;
        self.items.retain(|i| {
            let keep = !gone.contains(&n);
            n += 1;
            if !keep {
                dropped.push(i.id.clone());
            }
            keep
        });
        dropped
    }

    /// Mode 600: the file holds names and what was written to them.
    fn persist(&self) {
        let data = PersistRef { items: &self.items };
        let result = serde_json::to_vec(&data)
            .map_err(std::io::Error::other)
            .and_then(|bytes| paths::write_atomic(&self.path, &bytes, 0o600));
        if let Err(e) = result {
            eprintln!(
                "mewo: warning: could not write {}: {e}",
                self.path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suggest;

    fn draft(to: &str, via: &str, text: &str) -> Draft {
        Draft { to: to.to_string(), via: via.to_string(), text: text.to_string(), ts: 0 }
    }

    #[test]
    fn a_fenced_message_is_taken_and_stays_in_the_text() {
        let reply = "The PRD is ready. Please send this to Ahmed:\n\n[send]: # \"Ahmed Ali | WhatsApp\"\n```\nHi Ahmed,\n\nthe PRD is ready for your signature.\n```\n\nThen tell me when he has signed.";
        let (text, drafts) = split(reply);
        assert_eq!(drafts, vec![draft("Ahmed Ali", "WhatsApp", "Hi Ahmed,\n\nthe PRD is ready for your signature.")]);
        assert_eq!(
            text,
            "The PRD is ready. Please send this to Ahmed:\n\n```\nHi Ahmed,\n\nthe PRD is ready for your signature.\n```\n\nThen tell me when he has signed."
        );
    }

    #[test]
    fn a_blank_line_after_the_marker_does_not_double_up() {
        let (text, drafts) = split("Send this:\n\n[send]: # \"Ahmed | Slack\"\n\n```text\nShip it.\n```");
        assert_eq!(drafts, vec![draft("Ahmed", "Slack", "Ship it.")]);
        assert_eq!(text, "Send this:\n\n```text\nShip it.\n```");
        // A reply that starts with the marker does not start with a blank line.
        let (text, drafts) = split("[send]: # \"Ahmed\"\n\nShip it.");
        assert_eq!((text.as_str(), drafts.len()), ("Ship it.", 1));
    }

    #[test]
    fn a_block_quote_is_a_message() {
        let (text, drafts) = split("[send]: # \"Sara | Email\"\n> Hello Sara,\n>\n>  the invoice is attached.\n>Thanks\n\nAnything else?");
        assert_eq!(drafts, vec![draft("Sara", "Email", "Hello Sara,\n\n the invoice is attached.\nThanks")]);
        assert_eq!(text, "> Hello Sara,\n>\n>  the invoice is attached.\n>Thanks\n\nAnything else?");
        // Quoted and fenced.
        let (_, drafts) = split("[send]: # \"Sara\"\n> ```\n> Hello Sara.\n> ```\n> not this");
        assert_eq!(drafts, vec![draft("Sara", "", "Hello Sara.")]);
    }

    #[test]
    fn a_paragraph_is_a_message() {
        let (text, drafts) = split("[send]: # \"Omar | SMS\"\nThe gate code is 4411.\nSee you at nine.\n\nThat is all he needs.");
        assert_eq!(drafts, vec![draft("Omar", "SMS", "The gate code is 4411.\nSee you at nine.")]);
        assert_eq!(text, "The gate code is 4411.\nSee you at nine.\n\nThat is all he needs.");
        // It ends where a code block starts.
        let (_, drafts) = split("[send]: # \"Omar\"\nThe build is ready.\n```\nmake\n```");
        assert_eq!(drafts, vec![draft("Omar", "", "The build is ready.")]);
    }

    #[test]
    fn a_label_over_the_block_is_not_the_message() {
        for label in ["Message for Ahmed:", "**Message for Ahmed (WhatsApp):**\n", "\n_رسالة أحمد:_\n"] {
            let (text, drafts) = split(&format!("[send]: # \"Ahmed\"\n{label}\n```\nHi Ahmed.\n```"));
            assert_eq!(drafts, vec![draft("Ahmed", "", "Hi Ahmed.")], "{label}");
            assert!(text.contains(label.trim()));
        }
        // With no block under it, it is all there is.
        assert_eq!(split("[send]: # \"Ahmed\"\nNote:").1, vec![draft("Ahmed", "", "Note:")]);
    }

    #[test]
    fn a_marker_right_under_its_block_takes_that_block() {
        let (text, drafts) = split("```\nHi Ahmed.\n```\n[send]: # \"Ahmed\"\n\nTell me when he has signed.");
        assert_eq!(drafts, vec![draft("Ahmed", "", "Hi Ahmed.")]);
        assert_eq!(text, "```\nHi Ahmed.\n```\n\nTell me when he has signed.");
        // Nobody gets the message of the next person.
        let (_, drafts) = split("```\nHi Ahmed.\n```\n[send]: # \"Ahmed\"\n\n```\nHi Sara.\n```\n[send]: # \"Sara\"");
        assert_eq!(drafts, vec![draft("Ahmed", "", "Hi Ahmed."), draft("Sara", "", "Hi Sara.")]);
        // A block that has its marker above it is not taken twice.
        let (_, drafts) = split("[send]: # \"Ahmed\"\n```\nHi Ahmed.\n```\n[send]: # \"Sara\"\nHi Sara.");
        assert_eq!(drafts, vec![draft("Ahmed", "", "Hi Ahmed."), draft("Sara", "", "Hi Sara.")]);
        let (_, drafts) = split("```\nmake\n```\n[send]: # \"Sara\"\n```\nHi Sara.\n```");
        assert_eq!(drafts, vec![draft("Sara", "", "Hi Sara.")]);
    }

    #[test]
    fn two_recipients_in_one_reply() {
        let reply = "Two messages to send.\n\n[send]: # \"Ahmed Ali | WhatsApp\"\n```\nThe build is on TestFlight.\n```\n\n[send]: # \"Lina | Slack\"\n```\nQA can start.\n```";
        let (text, drafts) = split(reply);
        assert_eq!(
            drafts,
            vec![
                draft("Ahmed Ali", "WhatsApp", "The build is on TestFlight."),
                draft("Lina", "Slack", "QA can start."),
            ]
        );
        assert_eq!(text, "Two messages to send.\n\n```\nThe build is on TestFlight.\n```\n\n```\nQA can start.\n```");
    }

    #[test]
    fn the_channel_may_be_left_out() {
        let (_, drafts) = split("[send]: # \"App owner\"\n```\nPlease sign.\n```");
        assert_eq!(drafts, vec![draft("App owner", "", "Please sign.")]);
        let (_, drafts) = split("[send]: # \"App owner |\"\n```\nPlease sign.\n```");
        assert_eq!(drafts, vec![draft("App owner", "", "Please sign.")]);
        // Only the first bar separates them.
        let (_, drafts) = split("[send]: # \"Ahmed | Slack | #release\"\n```\nDone.\n```");
        assert_eq!(drafts, vec![draft("Ahmed", "Slack | #release", "Done.")]);
    }

    #[test]
    fn other_wrappings_of_the_recipient() {
        for line in [
            "[send]: # (Ahmed Ali | WhatsApp)",
            "[send]: # 'Ahmed Ali | WhatsApp'",
            "[send]: # Ahmed Ali | WhatsApp",
            "  [send]: #   \"  Ahmed   Ali  |  WhatsApp \"  ",
            "[send]: # \"\"Ahmed Ali\" | `WhatsApp`\"",
            "[send]: # \u{201C}Ahmed Ali | WhatsApp\u{201D}",
            "[send]: #\"Ahmed Ali|WhatsApp\"",
        ] {
            let (text, drafts) = split(&format!("{line}\n```\nHi.\n```"));
            assert_eq!(drafts, vec![draft("Ahmed Ali", "WhatsApp", "Hi.")], "{line}");
            assert_eq!(text, "```\nHi.\n```", "{line}");
        }
    }

    #[test]
    fn arabic_names_and_text() {
        let (text, drafts) = split("أرسل هذه الرسالة:\n\n[send]: # \"أحمد علي | واتساب\"\n```\nمرحبا أحمد، الوثيقة جاهزة للتوقيع.\n```");
        assert_eq!(drafts, vec![draft("أحمد علي", "واتساب", "مرحبا أحمد، الوثيقة جاهزة للتوقيع.")]);
        assert_eq!(text, "أرسل هذه الرسالة:\n\n```\nمرحبا أحمد، الوثيقة جاهزة للتوقيع.\n```");
    }

    #[test]
    fn a_marker_inside_a_code_fence_is_left_alone() {
        let original = "The marker looks like this:\n\n```md\n[send]: # \"Ahmed Ali | WhatsApp\"\n```\nHi Ahmed\n```";
        let (text, drafts) = split(original);
        assert_eq!(text, original);
        assert!(drafts.is_empty());
        // One outside a fence in the same reply is still taken.
        let reply = "```\n[send]: # \"Nobody\"\ntext\n```\n\n[send]: # \"Lina\"\n```\nHello.\n```";
        let (text, drafts) = split(reply);
        assert_eq!(drafts, vec![draft("Lina", "", "Hello.")]);
        assert_eq!(text, "```\n[send]: # \"Nobody\"\ntext\n```\n\n```\nHello.\n```");
    }

    #[test]
    fn a_marker_with_no_message_is_only_taken_out() {
        let (text, drafts) = split("Done.\n\n[send]: # \"Ahmed | WhatsApp\"");
        assert_eq!((text.as_str(), drafts.len()), ("Done.", 0));
        let (text, drafts) = split("[send]: # \"Ahmed\"\n```\n```\n\nNothing in it.");
        assert_eq!((text.as_str(), drafts.len()), ("```\n```\n\nNothing in it.", 0));
        // The next marker is not the first one's message.
        let (text, drafts) = split("[send]: # \"Ahmed\"\n[send]: # \"Lina\"\n```\nHello.\n```");
        assert_eq!(drafts, vec![draft("Lina", "", "Hello.")]);
        assert_eq!(text, "```\nHello.\n```");
    }

    #[test]
    fn a_marker_with_no_recipient_is_only_taken_out() {
        for line in ["[send]: #", "[send]: # \"\"", "[send]: # \" | WhatsApp\"", "[send]: # \"\"\"\""] {
            let (text, drafts) = split(&format!("Send it.\n\n{line}\n```\nHi.\n```"));
            assert!(drafts.is_empty(), "{line}");
            assert_eq!(text, "Send it.\n\n```\nHi.\n```", "{line}");
        }
    }

    #[test]
    fn tilde_fences() {
        let (text, drafts) = split("[send]: # \"Ahmed\"\n~~~\nUse ``` for code.\n~~~\nAfter.");
        assert_eq!(drafts, vec![draft("Ahmed", "", "Use ``` for code.")]);
        assert_eq!(text, "~~~\nUse ``` for code.\n~~~\nAfter.");
        // A marker inside one is text.
        let original = "~~~\n[send]: # \"Ahmed\"\n~~~";
        assert_eq!(split(original), (original.to_string(), Vec::new()));
    }

    #[test]
    fn a_longer_fence_holds_a_shorter_one() {
        let reply = "[send]: # \"Dev team | Slack\"\n````\nRun:\n```\nmake test\n```\n[send]: # \"not a marker\"\n````\n\n[send]: # \"Lina\"\n```\nSecond.\n```";
        let (text, drafts) = split(reply);
        assert_eq!(
            drafts,
            vec![
                draft("Dev team", "Slack", "Run:\n```\nmake test\n```\n[send]: # \"not a marker\""),
                draft("Lina", "", "Second."),
            ]
        );
        assert_eq!(
            text,
            "````\nRun:\n```\nmake test\n```\n[send]: # \"not a marker\"\n````\n\n```\nSecond.\n```"
        );
    }

    #[test]
    fn an_unclosed_fence_runs_to_the_end() {
        let (text, drafts) = split("[send]: # \"Ahmed\"\n```\nHi Ahmed.\n[send]: # \"Lina\"\nstill the first");
        assert_eq!(drafts, vec![draft("Ahmed", "", "Hi Ahmed.\n[send]: # \"Lina\"\nstill the first")]);
        assert_eq!(text, "```\nHi Ahmed.\n[send]: # \"Lina\"\nstill the first");
    }

    #[test]
    fn inline_code_at_the_start_of_a_line_is_not_a_fence() {
        let (text, drafts) = split("```npm test``` passes.\n\n[send]: # \"Ahmed\"\n```\nIt passes.\n```");
        assert_eq!(drafts, vec![draft("Ahmed", "", "It passes.")]);
        assert_eq!(text, "```npm test``` passes.\n\n```\nIt passes.\n```");
    }

    #[test]
    fn an_indented_fence_loses_its_indent() {
        let (text, drafts) = split("1. Tell Ahmed:\n\n   [send]: # \"Ahmed\"\n   ```\n   Line one.\n     indented more\n   ```");
        assert_eq!(drafts, vec![draft("Ahmed", "", "Line one.\n  indented more")]);
        assert_eq!(text, "1. Tell Ahmed:\n\n   ```\n   Line one.\n     indented more\n   ```");
    }

    #[test]
    fn crlf_input() {
        let (text, drafts) = split("Send it.\r\n\r\n[send]: # \"Ahmed | WhatsApp\"\r\n```\r\nHi Ahmed.\r\nBye.\r\n```\r\n");
        assert_eq!(drafts, vec![draft("Ahmed", "WhatsApp", "Hi Ahmed.\nBye.")]);
        assert_eq!(text, "Send it.\n\n```\nHi Ahmed.\nBye.\n```");
    }

    #[test]
    fn names_text_and_count_are_capped() {
        let name = "ن".repeat(200);
        let channel = "é".repeat(200);
        let long = "م".repeat(9000);
        let (_, drafts) = split(&format!("[send]: # \"{name} | {channel}\"\n```\n{long}\n```"));
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].to.chars().count(), 80);
        assert_eq!(drafts[0].via.chars().count(), 40);
        assert_eq!(drafts[0].text.chars().count(), 8000);

        let many: String = (0..25).map(|n| format!("[send]: # \"Person {n}\"\n```\nHello {n}.\n```\n\n")).collect();
        let (text, drafts) = split(&many);
        assert_eq!(drafts.len(), 20);
        assert_eq!(drafts[19].to, "Person 19");
        // Every marker line is gone, also the ones past the limit.
        assert!(!text.contains("[send]"));
        assert!(text.contains("Hello 24."));
    }

    #[test]
    fn text_without_a_marker_is_untouched() {
        for original in [
            "",
            "All tests pass.",
            "Line one.\r\nLine two.\r\n\r\n\r\n",
            "See [send]: the docs.\n\n\n[x]: # \"y\"\n   \n",
            "```\nunclosed\n[send]: # \"Ahmed\"",
        ] {
            assert_eq!(split(original), (original.to_string(), Vec::new()), "{original:?}");
        }
    }

    #[test]
    fn odd_input_does_not_panic() {
        for original in [
            "[send]: #",
            "[send]: #\n",
            "[send]: # \"",
            "[send]: # (",
            "[send]: # '|'",
            "[send]: # \u{201C}",
            "[send]: # |||",
            "[send]: # \"أ\"\n>",
            "[send]: # \"a\"\n> \n>",
            "[send]: # \"a\"\n```",
            "[send]: # \"a\"\n~~~~~~",
            "\u{3000}[send]: # \"a\"\n\u{3000}```\n\u{3000}x\n\u{3000}```",
            "[send]: # \"a\"\n\t```\n\tx\n\t```",
            "[send]: # \"é\"\n`é`",
        ] {
            let (text, _) = split(original);
            assert!(!text.contains("[send]"), "{original:?}");
        }
        let (_, drafts) = split("[send]: # \"a\"\n\t```\n\tx\n\t```");
        assert_eq!(drafts, vec![draft("a", "", "x")]);
    }

    #[test]
    fn the_suggestion_line_and_the_marker_split_in_either_order() {
        for reply in [
            "Send this to Ahmed:\n\n[send]: # \"Ahmed Ali | WhatsApp\"\n```\nThe PRD is ready.\n```\n\nDone after that?\n\n[next]: # \"He signed | Not yet\"",
            "[send]: # \"Ahmed Ali | WhatsApp\"\nThe PRD is ready.\n[next]: # \"He signed | Not yet\"",
            "[next]: # \"He signed | Not yet\"\n[send]: # \"Ahmed Ali | WhatsApp\"\n> The PRD is ready.",
        ] {
            let (without_marker, drafts) = split(reply);
            let (a, suggestions_a) = suggest::split(&without_marker);
            let (without_line, suggestions_b) = suggest::split(reply);
            let (b, drafts_b) = split(&without_line);
            assert_eq!(a, b, "{reply:?}");
            assert_eq!(drafts, drafts_b, "{reply:?}");
            assert_eq!(drafts, vec![draft("Ahmed Ali", "WhatsApp", "The PRD is ready.")], "{reply:?}");
            assert_eq!(suggestions_a, suggestions_b);
            assert_eq!(suggestions_a, vec!["He signed", "Not yet"]);
            assert!(!a.contains("[send]") && !a.contains("[next]"), "{reply:?}");
        }
    }

    #[test]
    fn the_instruction_starts_as_the_phone_text_is_cut() {
        assert!(INSTRUCTION.starts_with("Mewo on Fire"));
        assert_eq!(INSTRUCTION.lines().nth(1), Some("[send]: # \"Recipient name | channel\""));
        assert_eq!(INSTRUCTION.lines().count(), 3);
    }

    const DAY: u64 = 24 * 60 * 60 * 1000;
    /// 2026-12-14 10:00 UTC.
    const NOW: u64 = 1_797_242_400_000;

    /// Replies Claude really wrote with the instruction in its prompt (two
    /// people, a name without a channel, Arabic from the first line, and a
    /// commit message with a prompt for another session, which are nobody's
    /// message), kept as they came.
    #[test]
    fn replies_as_claude_writes_them() {
        let two = r####"Send both today. Thursday is tomorrow, 31 December (New Year's Eve), so Sara has little notice and some people may be away.

1. **Ahmed:** attach the PRD to the WhatsApp message and ask for their signature.
2. **Sara:** ask them to book the staging review for tomorrow.

I've assumed Ahmed can sign today and that the review doesn't have to wait for the signature.

[send]: # "Ahmed Ali | WhatsApp"
```
Hi Ahmed, the PRD for the Contact Center app is finished and ready for your signature. I've attached it here. Could you review and sign it today? If anything needs changing first, please let me know. Thank you!
```

[send]: # "Sara Hassan | Slack"
```
Hi Sara, could you book the staging review for the Contact Center app for tomorrow, Thursday 31 December? I know it's short notice and New Year's Eve, so if that day won't work, please let me know the closest time that does. Thanks!
```"####;
        let (text, drafts) = split(two);
        assert_eq!(drafts.len(), 2);
        assert_eq!((drafts[0].to.as_str(), drafts[0].via.as_str()), ("Ahmed Ali", "WhatsApp"));
        assert!(drafts[0].text.starts_with("Hi Ahmed, the PRD") && drafts[0].text.ends_with("Thank you!"));
        assert_eq!((drafts[1].to.as_str(), drafts[1].via.as_str()), ("Sara Hassan", "Slack"));
        assert!(drafts[1].text.starts_with("Hi Sara, could you book") && drafts[1].text.ends_with("Thanks!"));
        assert!(!text.contains("[send]"));
        assert!(text.contains("Hi Ahmed, the PRD") && text.contains("Hi Sara, could you book"));
        assert!(!text.contains("\n\n\n"));

        let no_channel = r####"Omar Khalid. Ask them to renew the key and update it in staging:

[send]: # "Omar Khalid"
```
Hi Omar, staging failed because the Finance API key has expired. Could you issue a new one and update it in staging, or let me know how you'd like to hand it over securely? Please also check whether any other environments use the same key. Thanks!
```

Once the new key is in place, re-run the staging deploy."####;
        let (text, drafts) = split(no_channel);
        assert_eq!(drafts.len(), 1);
        assert_eq!((drafts[0].to.as_str(), drafts[0].via.as_str()), ("Omar Khalid", ""));
        assert!(drafts[0].text.starts_with("Hi Omar, staging failed") && drafts[0].text.ends_with("Thanks!"));
        assert!(text.starts_with("Omar Khalid. Ask them") && text.ends_with("re-run the staging deploy."));
        assert!(!text.contains("[send]"));

        let arabic = r####"[send]: # "محمد الجبوري | WhatsApp"
```
السلام عليكم أستاذ محمد، شلونك؟
ممكن توقّع على الـ PRD مال Contact Center اليوم؟ وإذا عندك أي ملاحظة أو شي يمنع التوقيع، خبرني حتى أعالجه.
شكراً جزيلاً 🙏
```"####;
        let (text, drafts) = split(arabic);
        assert_eq!(drafts.len(), 1);
        assert_eq!((drafts[0].to.as_str(), drafts[0].via.as_str()), ("محمد الجبوري", "WhatsApp"));
        assert!(drafts[0].text.starts_with("السلام عليكم") && drafts[0].text.ends_with("🙏"));
        assert!(text.starts_with("```\nالسلام عليكم") && text.ends_with("```"));

        let nobody = r####"I haven't seen the change, so both of these assume only that it adds a login page. Adjust anything that doesn't match your code.

**Commit message**

```
Add login page

Add a page where users can sign in to the application.
```

If you can add why it's needed or how authentication works (sessions, tokens, a third-party provider), put that in the body.

**Review prompt**

```
Please review a change that adds a login page. Find the change in this repository (check git status, the uncommitted diff and recent commits) and tell me which diff you reviewed. If you can't identify it, ask me.

Read the surrounding code as well as the diff, then check:

1. Security: credential handling, password hashing and comparison, session or token creation and expiry, cookie flags, CSRF, XSS, open redirects after login, rate limiting, and whether error messages reveal which accounts exist. Check that nothing sensitive is logged.
2. Correctness: wrong password, unknown user, empty fields, double submission, network or server errors, and visiting the page while already signed in.
3. Access control: whether protected routes are actually enforced on the server, not only hidden in the UI.
4. Usability and accessibility: labels, keyboard navigation, autocomplete attributes, loading and error states.
5. Tests: what is covered and which important cases are missing.

For each finding, give the file and line, the concrete way it fails, its severity and a suggested fix. Separate what you verified from what you suspect. If some checks are handled elsewhere (an auth provider or middleware), say so instead of reporting them as missing. Don't edit any files.
```"####;
        let (text, drafts) = split(nobody);
        assert!(drafts.is_empty());
        assert_eq!(text, nobody);
    }

    /// An empty list in a fresh folder for one test, under the system temp dir.
    fn empty(name: &str) -> Outbox {
        let dir = std::env::temp_dir().join(format!("mewo-outbox-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Outbox::load(dir.join("outbox.json"))
    }

    /// The folder goes when the test is done.
    fn clean(outbox: &Outbox) {
        if let Some(dir) = outbox.path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn at(to: &str, text: &str, ts: u64) -> Draft {
        Draft { to: to.to_string(), via: "WhatsApp".to_string(), text: text.to_string(), ts }
    }

    #[test]
    fn ids_are_stable_whatever_the_case_and_spacing_of_the_name() {
        let id = id_of("s1", "Ahmed Ali", "Hi.");
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(id, id_of("s1", "Ahmed Ali", "Hi."));
        assert_eq!(id, id_of("s1", "  ahmed   ALI ", "Hi."));
        assert_ne!(id, id_of("s2", "Ahmed Ali", "Hi."));
        assert_ne!(id, id_of("s1", "Ahmed", "Hi."));
        assert_ne!(id, id_of("s1", "Ahmed Ali", "Hi!"));
        // The parts do not run into each other.
        assert_ne!(id_of("s1", "a", "b c"), id_of("s1", "a b", "c"));
        assert_eq!(person_key("  Ahmed\t ALI\n"), "ahmed ali");
        assert_eq!(person_key("أحمد  علي"), "أحمد علي");
    }

    #[test]
    fn a_draft_fed_twice_is_one_item() {
        let mut outbox = empty("twice");
        let drafts = [at("Ahmed Ali", "Hi.", NOW - 5000), at("Lina", "Hello.", NOW - 5000), at("ahmed ali", "Hi.", NOW - 1000)];
        let new = outbox.feed("s1", "Checkout fix", "shop", &drafts, NOW);
        assert_eq!(new.len(), 2);
        assert_eq!(new[0].id, id_of("s1", "Ahmed Ali", "Hi."));
        assert_eq!((new[0].to.as_str(), new[0].via.as_str(), new[0].ts), ("Ahmed Ali", "WhatsApp", NOW - 1000));
        assert_eq!((new[0].session_title.as_str(), new[0].project.as_str()), ("Checkout fix", "shop"));
        assert!(outbox.feed("s1", "Checkout fix", "shop", &drafts, NOW + 1000).is_empty());
        assert_eq!(outbox.list().len(), 2);
        // The same words in another session are another message.
        assert_eq!(outbox.feed("s2", "", "", &drafts[..1], NOW).len(), 1);
        assert_eq!(outbox.list().len(), 3);
        clean(&outbox);
    }

    #[test]
    fn a_finished_message_written_again_later_stays_finished() {
        let day = 24 * 3600 * 1000;
        for remove in [true, false] {
            let mut outbox = empty(if remove { "again-removed" } else { "again-sent" });
            let copies = [at("Ahmed", "Please sign.", NOW), at("Ahmed", "Please sign.", NOW + 30 * day)];
            let id = outbox.feed("s1", "", "", &copies[..1], NOW)[0].id.clone();
            if remove {
                outbox.remove(&id);
            } else {
                outbox.set_sent(&id, true, NOW + day);
            }
            for d in [30, 91, 92, 119, 121, 122] {
                outbox.feed("s1", "", "", &copies, NOW + d * day);
                assert!(outbox.list().iter().all(|i| i.sent_at > 0), "day {d}");
            }
            clean(&outbox);
        }
    }

    #[test]
    fn the_list_is_newest_first() {
        let mut outbox = empty("order");
        outbox.feed("s1", "", "", &[at("A", "old", NOW - 3 * DAY), at("B", "new", NOW - DAY), at("C", "no time", 0)], NOW);
        let order: Vec<String> = outbox.list().into_iter().map(|i| i.to).collect();
        assert_eq!(order, vec!["C", "B", "A"]);
        assert_eq!(outbox.list()[0].ts, NOW);
        clean(&outbox);
    }

    #[test]
    fn a_sent_or_removed_item_does_not_come_back() {
        let mut outbox = empty("back");
        let drafts = [at("Ahmed", "Hi.", NOW), at("Lina", "Hello.", NOW)];
        let new = outbox.feed("s1", "Title", "shop", &drafts, NOW);
        let (ahmed, lina) = (new[0].id.clone(), new[1].id.clone());

        let sent = outbox.set_sent(&ahmed, true, NOW + 60_000).expect("known");
        assert_eq!(sent.sent_at, NOW + 60_000);
        let removed = outbox.remove(&lina).expect("known");
        assert!(removed.removed);
        assert_eq!(removed.text, "Hello.");

        // The next scans read the same transcript, under a new title too.
        assert!(outbox.feed("s1", "Title", "shop", &drafts, NOW + 120_000).is_empty());
        assert!(outbox.feed("s1", "Renamed", "shop", &drafts[1..], NOW + 120_000).is_empty());
        let list = outbox.list();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].id.as_str(), list[0].sent_at), (ahmed.as_str(), NOW + 60_000));

        // Removed is final; sent can be taken back.
        assert_eq!(outbox.remove(&lina), None);
        assert_eq!(outbox.set_sent(&lina, true, NOW), None);
        assert_eq!(outbox.set_sent("0000000000000000", true, NOW), None);
        assert_eq!(outbox.remove("0000000000000000"), None);
        assert_eq!(outbox.set_sent(&ahmed, false, NOW + 180_000).expect("known").sent_at, 0);
        clean(&outbox);
    }

    #[test]
    fn a_changed_title_is_refreshed() {
        let mut outbox = empty("title");
        let drafts = [at("Ahmed", "Hi.", NOW)];
        outbox.feed("s1", "", "", &drafts, NOW);
        let changed = outbox.feed("s1", "Checkout fix", "shop", &drafts, NOW);
        assert_eq!(changed.len(), 1);
        assert_eq!((changed[0].session_title.as_str(), changed[0].project.as_str()), ("Checkout fix", "shop"));
        // A session that lost its title keeps the one the item has.
        assert!(outbox.feed("s1", "", "", &drafts, NOW).is_empty());
        assert_eq!(outbox.list()[0].session_title, "Checkout fix");
        let changed = outbox.feed("s1", "Coupons", "shop", &drafts, NOW);
        assert_eq!(changed[0].session_title, "Coupons");
        // A sent item follows the title as well.
        outbox.set_sent(&changed[0].id, true, NOW);
        assert_eq!(outbox.feed("s1", "Coupons, again", "shop", &drafts, NOW).len(), 1);
        clean(&outbox);
    }

    #[test]
    fn old_drafts_are_skipped_and_old_finished_items_dropped() {
        let mut outbox = empty("old");
        // Written more than 90 days ago: not listed.
        assert!(outbox.feed("s1", "", "", &[at("Ahmed", "ancient", NOW - 91 * DAY)], NOW).is_empty());
        let drafts = [at("Ahmed", "sent", NOW), at("Lina", "removed", NOW), at("Omar", "waiting", NOW)];
        let new = outbox.feed("s1", "", "", &drafts, NOW);
        outbox.set_sent(&new[0].id, true, NOW + DAY);
        outbox.remove(&new[1].id);

        // 90 days after it was written (removed) or sent, an item goes; one
        // still to send stays however old it is.
        let later = NOW + 90 * DAY + 1000;
        assert!(outbox.feed("s1", "", "", &drafts, later).is_empty());
        assert_eq!(outbox.items.len(), 2);
        let much_later = NOW + 91 * DAY + 1000;
        assert!(outbox.feed("s1", "", "", &drafts, much_later).is_empty());
        let left: Vec<&str> = outbox.items.iter().map(|i| i.to.as_str()).collect();
        assert_eq!(left, vec!["Omar"]);
        clean(&outbox);
    }

    #[test]
    fn a_full_list_drops_removed_then_sent_then_the_oldest() {
        let mut outbox = empty("full");
        let drafts: Vec<Draft> = (0..MAX_ITEMS as u64).map(|n| at("Ahmed", &format!("message {n}"), NOW + n)).collect();
        let new = outbox.feed("s1", "", "", &drafts, NOW + DAY);
        assert_eq!(new.len(), MAX_ITEMS);
        let removed = outbox.remove(&new[900].id).expect("known").id;
        let sent = outbox.set_sent(&new[800].id, true, NOW + DAY).expect("known").id;

        let more = [at("Lina", "one", NOW + DAY), at("Lina", "two", NOW + DAY), at("Lina", "three", NOW + DAY)];
        assert_eq!(outbox.feed("s1", "", "", &more, NOW + DAY).len(), 3);
        assert_eq!(outbox.items.len(), MAX_ITEMS);
        let has = |outbox: &Outbox, id: &str| outbox.items.iter().any(|i| i.id == id);
        assert!(!has(&outbox, &removed));
        assert!(!has(&outbox, &sent));
        assert!(!has(&outbox, &new[0].id));
        assert!(has(&outbox, &new[1].id));

        // A message older than everything in a full list finds no room, and
        // is not reported as new.
        assert!(outbox.feed("s1", "", "", &[at("Omar", "older", NOW - DAY)], NOW + DAY).is_empty());
        assert_eq!(outbox.items.len(), MAX_ITEMS);
        clean(&outbox);
    }

    #[test]
    fn the_list_survives_a_restart() {
        let mut outbox = empty("restart");
        let path = outbox.path.clone();
        let new = outbox.feed(
            "s1",
            "Checkout fix",
            "shop",
            &[at("أحمد علي", "مرحبا", NOW), at("Lina", "Hello.\nSecond line.", NOW + 1), at("Omar", "Bye.", NOW + 2)],
            NOW + 10,
        );
        outbox.set_sent(&new[1].id, true, NOW + 20);
        outbox.remove(&new[2].id);

        let mut again = Outbox::load(path.clone());
        assert_eq!(again.items, outbox.items);
        assert_eq!(again.list(), outbox.list());
        assert_eq!(again.list().len(), 2);
        // The tombstone is in the file: the removed message stays away.
        assert!(again.feed("s1", "Checkout fix", "shop", &[at("Omar", "Bye.", NOW + 2)], NOW + 30).is_empty());

        // What a phone gets: no empty or zero optional fields.
        let text = std::fs::read_to_string(&path).expect("written");
        assert!(text.starts_with("{\"items\":[{\"id\":\""));
        let unsent = serde_json::to_string(&again.list()[1]).expect("json");
        assert_eq!(
            unsent,
            format!(
                "{{\"id\":\"{}\",\"session_id\":\"s1\",\"session_title\":\"Checkout fix\",\"project\":\"shop\",\"to\":\"أحمد علي\",\"via\":\"WhatsApp\",\"text\":\"مرحبا\",\"ts\":{NOW}}}",
                new[0].id
            )
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("written").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // A missing file and a broken one are both an empty list.
        std::fs::write(&path, b"{not json").expect("written");
        assert!(Outbox::load(path.clone()).list().is_empty());
        let _ = std::fs::remove_file(&path);
        assert!(Outbox::load(path).list().is_empty());
        clean(&outbox);
    }
}
