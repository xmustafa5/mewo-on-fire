//! Pending phone requests (PROTOCOL.md v1.1): prompts forwarded by
//! `mewo ask`, each waiting for the first answer from a phone.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use crate::store::Event;

/// Pending requests older than this are dropped (resolved by "timeout").
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How many resolved request ids to remember, so a late answer can be told
/// who resolved the request.
const RECENT_RESOLVED: usize = 64;
/// v4.2: what Claude is told when the console denies or rejects without a
/// reason (ask.rs would say "from phone" for a missing message).
const CONSOLE_DENY_MESSAGE: &str = "Denied in the Mewo console";
const CONSOLE_REJECT_MESSAGE: &str = "Plan rejected in the Mewo console";

/// PROTOCOL.md "Request". Field order matches the protocol.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Request {
    pub id: String,
    pub ts: u64,
    pub kind: String,
    pub project: String,
    pub session: String,
    pub tool: String,
    pub title: String,
    pub summary: String,
    pub detail: String,
    pub can_allow_always: bool,
    pub questions: Vec<Value>,
}

/// What a waiting `ask` gets: the phone's answer, or an error reply
/// (`cancelled` / `timeout`) when the request is resolved without one.
#[derive(Debug)]
pub enum AskReply {
    Answer(Value),
    Error(&'static str),
}

struct Pending {
    request: Request,
    /// Private (never sent to phones): set for a prompt from a subagent.
    agent_id: String,
    reply_tx: oneshot::Sender<AskReply>,
    created: Instant,
    /// v4.2: the session's own `needs_input` for a prompt on the PC, which
    /// was dropped as a duplicate of this request (`keep_dropped`).
    dropped: Option<Event>,
}

#[derive(Default)]
pub struct Requests {
    pending: HashMap<String, Pending>,
    recent: VecDeque<(String, &'static str)>,
}

impl Requests {
    pub fn count(&self) -> usize {
        self.pending.len()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.pending.contains_key(id)
    }

    /// A pending request, to check an answer against before it is resolved.
    pub fn get(&self, id: &str) -> Option<&Request> {
        self.pending.get(id).map(|p| &p.request)
    }

    /// Register a request (id/ts already assigned). Returns the receiver its
    /// reply will arrive on.
    pub fn insert(&mut self, request: Request, agent_id: String) -> oneshot::Receiver<AskReply> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending.insert(
            request.id.clone(),
            Pending {
                request,
                agent_id,
                reply_tx,
                created: Instant::now(),
                dropped: None,
            },
        );
        reply_rx
    }

    /// v4.2: `ev`, the session's `needs_input` for a prompt on the PC, is a
    /// duplicate of the requests pending for this session and is not stored.
    /// It is kept with each of them, the last one said: a request given back
    /// to the PC leaves that prompt with nothing else to tell of it. False
    /// if no request is pending for the session (nothing is kept).
    pub fn keep_dropped(&mut self, session: &str, ev: &Event) -> bool {
        if session.is_empty() {
            return false;
        }
        let mut kept = false;
        for pending in self.pending.values_mut().filter(|p| p.request.session == session) {
            pending.dropped = Some(ev.clone());
            kept = true;
        }
        kept
    }

    /// v4.2: the `needs_input` kept with a pending request (`keep_dropped`),
    /// taken as the request is resolved. Any other resolve drops it.
    pub fn take_dropped(&mut self, id: &str) -> Option<Event> {
        self.pending.get_mut(id)?.dropped.take()
    }

    /// Remove a pending request and remember who resolved it. Returns the
    /// reply sender and the request, or None if the request is unknown /
    /// already resolved.
    pub fn resolve(
        &mut self,
        id: &str,
        by: &'static str,
    ) -> Option<(oneshot::Sender<AskReply>, Request)> {
        let pending = self.pending.remove(id)?;
        self.recent.push_back((id.to_string(), by));
        while self.recent.len() > RECENT_RESOLVED {
            self.recent.pop_front();
        }
        Some((pending.reply_tx, pending.request))
    }

    /// Who resolved a recently finished request.
    pub fn resolved_by(&self, id: &str) -> Option<&'static str> {
        self.recent
            .iter()
            .rev()
            .find(|(rid, _)| rid == id)
            .map(|(_, by)| *by)
    }

    /// Ids of requests pending for longer than `max_age`.
    pub fn expired(&self, max_age: Duration) -> Vec<String> {
        self.pending
            .iter()
            .filter(|(_, p)| p.created.elapsed() > max_age)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Ids of the requests pending for this session that did not come from
    /// a subagent.
    pub fn main_chain(&self, session: &str) -> Vec<String> {
        if session.is_empty() {
            return Vec::new();
        }
        self.pending
            .iter()
            .filter(|(_, p)| p.request.session == session && p.agent_id.is_empty())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// True if a request is pending for this session.
    pub fn has_session(&self, session: &str) -> bool {
        !session.is_empty() && self.pending.values().any(|p| p.request.session == session)
    }

    /// All pending requests, oldest first.
    pub fn snapshot(&self) -> Vec<Request> {
        let mut list: Vec<Request> = self.pending.values().map(|p| p.request.clone()).collect();
        list.sort_by_key(|r| r.ts);
        list
    }
}

/// v4.2: checks an answer from a console window against its request, before
/// anything is resolved. Gives the Answer to deliver, built again from the
/// parts that count (unknown fields are dropped), or a short sentence saying
/// why it does not fit. A phone's answer is not checked this way: the hook
/// falls back to Claude Code's own prompt for one that does not fit.
pub fn console_answer(request: &Request, answer: &Value) -> Result<Value, &'static str> {
    let action = answer.get("action").and_then(Value::as_str).unwrap_or("");
    let message = |default: &str| {
        let typed = answer.get("message").and_then(Value::as_str).unwrap_or("").trim();
        if typed.is_empty() { default.to_string() } else { typed.to_string() }
    };
    match (request.kind.as_str(), action) {
        ("permission", "allow") => Ok(json!({"action": "allow"})),
        ("permission", "allow_always") if request.can_allow_always => Ok(json!({"action": "allow_always"})),
        ("permission", "allow_always") => Err("Always allow is not offered for this request"),
        ("permission", "deny") => Ok(json!({"action": "deny", "message": message(CONSOLE_DENY_MESSAGE)})),
        ("permission", _) => Err("A permission request takes allow, always allow or deny"),
        ("plan", "approve") => Ok(json!({"action": "approve"})),
        ("plan", "reject") => Ok(json!({"action": "reject", "message": message(CONSOLE_REJECT_MESSAGE)})),
        ("plan", _) => Err("A plan takes approve or reject"),
        ("question", _) => question_answers(request, answer),
        _ => Err("This kind of request cannot be answered here"),
    }
}

/// The `answers` of a question request: one for every question that has a
/// text, none for anything else, each a text that is not blank.
fn question_answers(request: &Request, answer: &Value) -> Result<Value, &'static str> {
    // An action here would reach the hook as a deny: a question is answered.
    if answer.get("action").is_some() {
        return Err("A question takes answers, not an action");
    }
    let given = answer.get("answers").and_then(Value::as_object).ok_or("The answers are missing")?;
    let texts: Vec<&str> = request
        .questions
        .iter()
        .filter_map(|q| q.get("question").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .collect();
    if texts.is_empty() {
        return Err("This request has no question to answer");
    }
    if given.keys().any(|key| !texts.contains(&key.as_str())) {
        return Err("An answer is for a question that was not asked");
    }
    let mut answers = Map::new();
    for text in texts {
        let value = match given.get(text) {
            Some(Value::String(value)) => value.trim(),
            Some(_) => return Err("An answer is not text"),
            None => return Err("A question has no answer"),
        };
        if value.is_empty() {
            return Err("An answer is empty");
        }
        answers.insert(text.to_string(), json!(value));
    }
    Ok(json!({"answers": answers}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(kind: &str) -> Request {
        Request { id: "ab12cd34".to_string(), kind: kind.to_string(), ..Request::default() }
    }

    fn question() -> Request {
        Request {
            questions: vec![
                json!({"question": "Which database?", "header": "Database", "multiSelect": false, "options": [{"label": "SQLite", "description": "One file"}, {"label": "PostgreSQL", "description": "A server"}]}),
                json!({"question": "Which checks?", "header": "Checks", "multiSelect": true, "options": [{"label": "Lint", "description": ""}, {"label": "Tests", "description": ""}]}),
            ],
            ..request("question")
        }
    }

    #[test]
    fn a_permission_is_allowed_or_denied() {
        let r = request("permission");
        assert_eq!(console_answer(&r, &json!({"action": "allow", "message": "x", "extra": 1})), Ok(json!({"action": "allow"})));
        assert_eq!(console_answer(&r, &json!({"action": "deny", "message": "  not this folder \n"})), Ok(json!({"action": "deny", "message": "not this folder"})));
        // The hook would say "Denied from phone" for a missing message.
        assert_eq!(console_answer(&r, &json!({"action": "deny"})), Ok(json!({"action": "deny", "message": "Denied in the Mewo console"})));
        assert_eq!(console_answer(&r, &json!({"action": "deny", "message": "   "})), Ok(json!({"action": "deny", "message": "Denied in the Mewo console"})));
        assert_eq!(console_answer(&r, &json!({"action": "deny", "message": 7})), Ok(json!({"action": "deny", "message": "Denied in the Mewo console"})));
    }

    #[test]
    fn always_allow_only_when_the_request_offers_it() {
        let mut r = request("permission");
        assert_eq!(console_answer(&r, &json!({"action": "allow_always"})), Err("Always allow is not offered for this request"));
        r.can_allow_always = true;
        assert_eq!(console_answer(&r, &json!({"action": "allow_always"})), Ok(json!({"action": "allow_always"})));
    }

    #[test]
    fn a_plan_is_approved_or_rejected() {
        let r = request("plan");
        assert_eq!(console_answer(&r, &json!({"action": "approve", "message": "x"})), Ok(json!({"action": "approve"})));
        assert_eq!(console_answer(&r, &json!({"action": "reject", "message": " split step 2 "})), Ok(json!({"action": "reject", "message": "split step 2"})));
        assert_eq!(console_answer(&r, &json!({"action": "reject"})), Ok(json!({"action": "reject", "message": "Plan rejected in the Mewo console"})));
        assert_eq!(console_answer(&r, &json!({"action": "reject", "message": ""})), Ok(json!({"action": "reject", "message": "Plan rejected in the Mewo console"})));
    }

    #[test]
    fn an_action_of_another_kind_is_refused() {
        // What the hook itself would let through (ask.rs hook_output).
        assert!(console_answer(&request("permission"), &json!({"action": "approve"})).is_err());
        assert!(console_answer(&request("permission"), &json!({"action": "reject"})).is_err());
        assert!(console_answer(&request("plan"), &json!({"action": "allow"})).is_err());
        assert!(console_answer(&request("plan"), &json!({"action": "allow_always"})).is_err());
        assert!(console_answer(&request("plan"), &json!({"action": "deny"})).is_err());
        assert!(console_answer(&request("permission"), &json!({"answers": {"Which database?": "SQLite"}})).is_err());
        assert!(console_answer(&request("plan"), &json!({})).is_err());
        assert!(console_answer(&request("permission"), &json!("allow")).is_err());
        assert!(console_answer(&request("permission"), &Value::Null).is_err());
        assert!(console_answer(&request("note"), &json!({"action": "allow"})).is_err());
        assert!(console_answer(&request(""), &json!({"action": "allow"})).is_err());
    }

    #[test]
    fn a_question_takes_one_answer_for_each_question() {
        let r = question();
        // In the order of the questions, trimmed, nothing else kept.
        assert_eq!(
            console_answer(&r, &json!({"answers": {"Which checks?": " Lint, Tests, and the build ", "Which database?": "SQLite"}, "extra": true})),
            Ok(json!({"answers": {"Which database?": "SQLite", "Which checks?": "Lint, Tests, and the build"}}))
        );
        let text = serde_json::to_string(&console_answer(&r, &json!({"answers": {"Which checks?": "Lint", "Which database?": "SQLite"}})).unwrap()).unwrap();
        assert_eq!(text, r#"{"answers":{"Which database?":"SQLite","Which checks?":"Lint"}}"#);
    }

    #[test]
    fn a_question_answer_that_does_not_fit_is_refused() {
        let r = question();
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": "SQLite"}})), Err("A question has no answer"));
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": "SQLite", "Which checks?": "Lint", "Which colour?": "Red"}})), Err("An answer is for a question that was not asked"));
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": "SQLite", "Which checks?": "  "}})), Err("An answer is empty"));
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": "SQLite", "Which checks?": ""}})), Err("An answer is empty"));
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": "SQLite", "Which checks?": ["Lint", "Tests"]}})), Err("An answer is not text"));
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": 1, "Which checks?": "Lint"}})), Err("An answer is not text"));
        assert_eq!(console_answer(&r, &json!({"answers": ["SQLite", "Lint"]})), Err("The answers are missing"));
        assert_eq!(console_answer(&r, &json!({})), Err("The answers are missing"));
        // A deny would reach the hook as a refusal of the question.
        assert_eq!(console_answer(&r, &json!({"action": "deny"})), Err("A question takes answers, not an action"));
        assert_eq!(console_answer(&r, &json!({"action": "allow", "answers": {"Which database?": "SQLite", "Which checks?": "Lint"}})), Err("A question takes answers, not an action"));
    }

    #[test]
    fn a_question_request_with_no_question_is_refused() {
        let mut r = request("question");
        assert_eq!(console_answer(&r, &json!({"answers": {}})), Err("This request has no question to answer"));
        r.questions = vec![json!({"question": "", "options": []}), json!({"header": "No text"}), json!("text")];
        assert_eq!(console_answer(&r, &json!({"answers": {}})), Err("This request has no question to answer"));
        // A question without a text takes no answer; the others still do.
        r.questions.push(json!({"question": "Which database?"}));
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": "SQLite"}})), Ok(json!({"answers": {"Which database?": "SQLite"}})));
        assert_eq!(console_answer(&r, &json!({"answers": {"Which database?": "SQLite", "": "x"}})), Err("An answer is for a question that was not asked"));
    }

    #[test]
    fn a_checked_answer_always_gives_the_hook_something_to_print() {
        let hook = |tool: &str, input: Value| json!({"hook_event_name": "PermissionRequest", "tool_name": tool, "tool_input": input});
        let decision = |hook_input: &Value, request: &Request, answer: Value| {
            let checked = console_answer(request, &answer).unwrap();
            let out = crate::ask::hook_output(hook_input, &checked).expect("the hook prints a decision");
            out["hookSpecificOutput"]["decision"].clone()
        };

        let bash = hook("Bash", json!({"command": "npm test"}));
        let mut r = request("permission");
        assert_eq!(decision(&bash, &r, json!({"action": "allow"})), json!({"behavior": "allow"}));
        assert_eq!(decision(&bash, &r, json!({"action": "deny"})), json!({"behavior": "deny", "message": "Denied in the Mewo console"}));
        assert_eq!(decision(&bash, &r, json!({"action": "deny", "message": " no "})), json!({"behavior": "deny", "message": "no"}));
        r.can_allow_always = true;
        let mut suggested = bash.clone();
        suggested["permission_suggestions"] = json!([{"type": "addRules", "behavior": "allow"}]);
        assert_eq!(decision(&suggested, &r, json!({"action": "allow_always"})), json!({"behavior": "allow", "updatedPermissions": [{"type": "addRules", "behavior": "allow"}]}));

        let plan = hook("ExitPlanMode", json!({"plan": "1. Do it"}));
        let r = request("plan");
        assert_eq!(decision(&plan, &r, json!({"action": "approve"})), json!({"behavior": "allow", "updatedInput": {"plan": "1. Do it"}}));
        assert_eq!(decision(&plan, &r, json!({"action": "reject"})), json!({"behavior": "deny", "message": "Plan rejected in the Mewo console"}));

        let r = question();
        let ask = hook("AskUserQuestion", json!({"questions": r.questions}));
        let d = decision(&ask, &r, json!({"answers": {"Which database?": "SQLite", "Which checks?": "Lint, Tests"}}));
        assert_eq!(d["behavior"], "allow");
        assert_eq!(d["updatedInput"]["answers"], json!({"Which database?": "SQLite", "Which checks?": "Lint, Tests"}));
        assert_eq!(d["updatedInput"]["questions"], json!(r.questions));
    }

    #[test]
    fn the_first_to_resolve_a_request_wins() {
        let mut requests = Requests::default();
        let mut reply_rx = requests.insert(request("permission"), String::new());
        assert_eq!(requests.get("ab12cd34").map(|r| r.kind.as_str()), Some("permission"));
        assert!(requests.get("ffffffff").is_none());
        assert_eq!(requests.resolved_by("ab12cd34"), None);

        let (reply_tx, resolved) = requests.resolve("ab12cd34", "pc").expect("pending");
        assert_eq!(resolved.id, "ab12cd34");
        assert!(requests.resolve("ab12cd34", "phone").is_none());
        assert!(requests.get("ab12cd34").is_none());
        assert_eq!(requests.resolved_by("ab12cd34"), Some("pc"));

        reply_tx.send(AskReply::Answer(json!({"action": "allow"}))).unwrap();
        assert!(matches!(reply_rx.try_recv(), Ok(AskReply::Answer(a)) if a == json!({"action": "allow"})));
    }

    #[test]
    fn a_dropped_needs_input_is_kept_with_the_requests_of_its_session() {
        let of = |id: &str, session: &str| Request { id: id.to_string(), session: session.to_string(), ..request("permission") };
        let said = |message: &str| Event { kind: "needs_input".to_string(), detail: "permission_prompt".to_string(), message: message.to_string(), ..Event::default() };
        let mut requests = Requests::default();
        // No request for the session: no duplicate, nothing kept.
        assert!(!requests.keep_dropped("5e550000", &said("first")));
        let _main = requests.insert(of("aa11bb22", "5e550000"), String::new());
        let _agent = requests.insert(of("cc33dd44", "5e550000"), "agent-1".to_string());
        let _other = requests.insert(of("ee55ff66", "0ther000"), String::new());
        let _nameless = requests.insert(of("ab12cd34", ""), String::new());
        assert!(!requests.keep_dropped("", &said("no session")));
        assert!(!requests.keep_dropped("5e55", &said("another session")));
        assert!(requests.take_dropped("aa11bb22").is_none());

        // With each request of the session, the last one said.
        assert!(requests.keep_dropped("5e550000", &said("first")));
        assert!(requests.keep_dropped("5e550000", &said("second")));
        assert_eq!(requests.take_dropped("aa11bb22").map(|e| e.message), Some("second".to_string()));
        assert!(requests.take_dropped("aa11bb22").is_none());
        assert_eq!(requests.take_dropped("cc33dd44").map(|e| e.message), Some("second".to_string()));
        assert!(requests.take_dropped("ee55ff66").is_none());
        assert!(requests.take_dropped("ab12cd34").is_none());
        assert!(requests.take_dropped("ffffffff").is_none());

        // It goes with a request that is resolved.
        assert!(requests.keep_dropped("5e550000", &said("third")));
        assert!(requests.resolve("aa11bb22", "pc").is_some());
        assert!(requests.take_dropped("aa11bb22").is_none());
        assert_eq!(requests.count(), 3);
    }
}
