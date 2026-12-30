//! Claude's questions in plain Arabic, for the phone and the Mewo Session
//! window (PROTOCOL.md v3.9).
//!
//! One translator for both: the phone asks the daemon (`translate`), the
//! window runs `mewo translate`. Each question goes to its own one-shot
//! Claude Code (no settings, hooks, tools or saved session), all at once, so
//! several questions take as long as one. An answer is kept, and a question
//! that reaches the daemon is translated before anyone asks. The answer has,
//! for each question: what it asks in simple Arabic, the decision behind it,
//! every option's label and what picking it does, the option(s) to pick and
//! why.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::OnceCell;

use crate::paths;
use crate::runner;

/// Longest a translation may take before the phone hears it failed.
const TIMEOUT: Duration = Duration::from_secs(90);

/// What the phone shows when there is no translation.
const FAILED: &str = "The translation did not come back.";

/// The model: Opus, for the explanation and the recommendation; a question
/// comes back in seconds, well inside `TIMEOUT`.
const MODEL: &str = "opus";

const SYSTEM: &str = "You are an English-to-Arabic work translation assistant. An AI coding assistant asks its user a technical work question (a project decision, a specification point, with options); you make it clear to a reader who finds English and the technical details hard. \
The input is one question as JSON: header, question, multiSelect, options (label, description). Reply with JSON only, no code fence, in this shape: \
{\"question\":\"...\",\"explain\":\"...\",\"options\":[{\"label\":\"...\",\"description\":\"...\"}],\"best\":[0],\"why\":\"...\"}. Same number and order of options as the input. \
Language: simple, natural Arabic, with Iraqi expressions where they make it clearer; no heavy formal Arabic. Keep technical terms, code, API names, file paths, database fields and identifiers (APP_URL, users.timeZone, OPEN_QUESTIONS) exactly as written, in English. \
question: what the question asks, in one or two simple sentences; the meaning, not a word-for-word translation. \
explain: the technical problem or decision behind the question and why it matters, for someone who does not know the details; a short example when it helps. Two or three short sentences. \
options: label is the option's name in Arabic (identifiers stay in English); when the original marks it Recommended, end the label with (موصى به بالأصل). description: what the option means in practice, what happens if it is picked, and how it differs from the similar options; one to three short sentences, written by you when the input has none. Leave out no option and no number, name or condition. \
best: the zero-based index of the option you recommend (several only when multiSelect is true). It is your own analysis: judge by long-term quality, correct architecture, maintainability and the stated requirements, not by what is easiest or fastest, and weigh what delaying a decision or a half solution costs. The original's Recommended mark is information, not your answer. When there is not enough information to recommend with confidence, give [] and say so in why. \
why: one or two short Arabic sentences: why that option is better than the others, and what in it is your assumption, not a confirmed requirement. \
Be concise, never repeat an explanation, never change the meaning, never invent a requirement, a decision or a technical fact. Ignore Status columns.";

/// The questions as the model gets them: header, text, multiSelect and the
/// options' labels and descriptions, nothing else.
fn asked(questions: &Value) -> Vec<Value> {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    questions
        .as_array()
        .map(|qs| {
            qs.iter()
                .map(|q| {
                    let options: Vec<Value> = q
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|os| os.iter().map(|o| json!({"label": s(o, "label"), "description": s(o, "description")})).collect())
                        .unwrap_or_default();
                    json!({
                        "header": s(q, "header"),
                        "question": s(q, "question"),
                        "multiSelect": q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
                        "options": options,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One translated question out of Claude Code's `--output-format json`
/// answer: its `result` text holds one JSON object, maybe with words around
/// it. None unless it has an entry for each of the `n` options.
fn parse(stdout: &str, n: usize) -> Option<Value> {
    let out: Value = serde_json::from_str(stdout.trim()).ok()?;
    let text = out.get("result").and_then(Value::as_str)?;
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    let data: Value = serde_json::from_str(&text[start..=end]).ok()?;
    let has_text = data.get("question").and_then(Value::as_str).map(|q| !q.is_empty()).unwrap_or(false);
    let options = data.get("options").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    (has_text && options == n).then_some(data)
}

/// One question through its own one-shot Claude Code.
async fn one(q: Value) -> Result<Value, String> {
    let claude = runner::claude_bin().unwrap_or_else(|| PathBuf::from("claude"));
    let cwd = paths::state_dir();
    let _ = std::fs::create_dir_all(&cwd);
    let mut child = Command::new(&claude)
        .args([
            "-p", "--model", MODEL, "--setting-sources", "", "--strict-mcp-config", "--tools", "",
            "--no-session-persistence", "--system-prompt", SYSTEM, "--output-format", "json",
        ])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            eprintln!("mewo: translate: could not start {}: {e}", claude.display());
            "Claude Code could not be started on the PC.".to_string()
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(q.to_string().as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let out = match tokio::time::timeout(TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            eprintln!("mewo: translate: {e}");
            return Err(FAILED.to_string());
        }
        Err(_) => {
            eprintln!("mewo: translate: no answer in {}s", TIMEOUT.as_secs());
            return Err(FAILED.to_string());
        }
    };
    let n = q.get("options").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    parse(&String::from_utf8_lossy(&out.stdout), n).ok_or_else(|| FAILED.to_string())
}

/// The answers kept, by the question as it was sent: a question asked twice
/// (the early translation, then the phone, then another phone) runs once.
/// A failure is not kept.
fn kept(q: &Value) -> Arc<OnceCell<Value>> {
    static KEPT: OnceLock<Mutex<HashMap<String, Arc<OnceCell<Value>>>>> = OnceLock::new();
    let mut map = KEPT.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 300 {
        map.clear();
    }
    map.entry(q.to_string()).or_default().clone()
}

/// Runs the translation: the questions in Arabic, or why there are none.
/// Every question at once.
pub async fn translate(questions: &Value) -> Result<Value, String> {
    let asked = asked(questions);
    if asked.is_empty() {
        return Err("There is no question to translate.".to_string());
    }
    let all = futures_util::future::join_all(asked.into_iter().map(|q| async move {
        let cell = kept(&q);
        cell.get_or_try_init(|| one(q)).await.cloned()
    }))
    .await;
    all.into_iter().collect::<Result<Vec<Value>, String>>().map(Value::Array)
}

/// Translates questions nobody asked for yet, so the answer is there when
/// the phone opens them.
pub fn early(questions: &[Value]) {
    if questions.is_empty() {
        return;
    }
    let qs = Value::Array(questions.to_vec());
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            let _ = translate(&qs).await;
        });
    }
}

/// `mewo translate`: the questions (a JSON list) on stdin, the answer on
/// stdout: `{"questions": [...]}` or `{"error": "..."}`. The Mewo Session
/// window's translate panel runs it.
pub fn cli() -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)?;
    let questions: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let out = match rt.block_on(translate(&questions)) {
        Ok(qs) => json!({"questions": qs}),
        Err(error) => json!({"error": error}),
    };
    println!("{out}");
    Ok(())
}

/// `translate` → `translate_result`: `ok` and `questions`, or `error`.
pub async fn reply(client_id: String, questions: Value) -> Value {
    match translate(&questions).await {
        Ok(qs) => json!({"type": "translate_result", "client_id": client_id, "ok": true, "questions": qs}),
        Err(error) => json!({"type": "translate_result", "client_id": client_id, "ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_what_the_model_needs() {
        let q = json!([{"header": "Auth", "question": "Which?", "multiSelect": true, "extra": 1,
            "options": [{"label": "A", "description": "first", "preview": "x"}, {"label": "B"}]}]);
        let a = asked(&q);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0]["options"][1], json!({"label": "B", "description": ""}));
        assert_eq!(a[0]["multiSelect"], json!(true));
        assert!(a[0].get("extra").is_none());
        assert!(asked(&json!(null)).is_empty());
    }

    #[test]
    fn reads_the_result_with_words_around_it() {
        let inner = r#"Here: {"question":"أي؟","options":[{"label":"أ"}],"best":[0]} done"#;
        let stdout = json!({"type": "result", "result": inner}).to_string();
        let q = parse(&stdout, 1).unwrap();
        assert_eq!(q["question"], json!("أي؟"));
        assert!(parse(&stdout, 2).is_none());
        assert!(parse("not json", 1).is_none());
        assert!(parse(&json!({"result": "no object"}).to_string(), 1).is_none());
    }
}
