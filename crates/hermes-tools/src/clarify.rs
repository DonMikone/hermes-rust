//! `clarify` tool (`tools/clarify_tool.py`): structured questions to the user through the
//! platform's clarify hook.

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::redact::{Redact, redact_sensitive_text};
use crate::registry::tool_error;
use crate::spec::{ClarifyQuestion, ClarifyReply, ToolCtx, ToolResult};
use hermes_core::pyjson;

pub const MAX_CHOICES: usize = 4;
pub const MAX_QUESTIONS: usize = 5;
pub const MAX_CHOICE_CHARS: usize = 8000;
pub const RECOMMENDED_LABEL: &str = "(Recommended)";
const UNAVAILABLE: &str = "Clarify tool is not available in this execution context.";
const SHAPE: &str =
    "Pass questions=[{question, choices?, multi_select?}]; a single question is a one-entry array.";

pub fn check(_: &ToolCtx) -> bool {
    true
}

/// `strip_recommended`.
pub fn strip_recommended(text: &str) -> String {
    let s = text.trim();
    if s.to_lowercase()
        .ends_with(&RECOMMENDED_LABEL.to_lowercase())
    {
        return s[..s.len() - RECOMMENDED_LABEL.len()].trim().to_owned();
    }
    s.to_owned()
}

/// `mark_recommended`: suffix the first choice when there is more than one.
pub fn mark_recommended(choices: &[String]) -> Vec<String> {
    let first = choices.first().map_or("", |c| c.trim());
    if choices.len() < 2 || first != strip_recommended(first) {
        return choices.to_vec();
    }
    let mut out = vec![format!("{first} {RECOMMENDED_LABEL}")];
    out.extend(choices[1..].iter().cloned());
    out
}

/// `_normalize_questions`.
pub fn normalize_questions(questions: Option<&Value>) -> Result<Vec<ClarifyQuestion>, String> {
    let list = match questions {
        Some(Value::Array(l)) if !l.is_empty() => l,
        _ => return Err(format!("questions must be a non-empty array. {SHAPE}")),
    };
    if list.len() > MAX_QUESTIONS {
        return Err(format!("questions supports at most {MAX_QUESTIONS} items."));
    }
    let mut out = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let Value::Object(item) = item else {
            return Err(format!("questions[{i}] must be an object. {SHAPE}"));
        };
        let text = item
            .get("question")
            .filter(|v| hermes_core::config::truthy(v))
            .map(pyjson::py_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if text.is_empty() {
            return Err(format!("questions[{i}].question must be non-empty text."));
        }
        let mut choices: Option<Vec<String>> = None;
        if let Some(c) = item.get("choices").filter(|v| !v.is_null()) {
            let Some(raw) = c.as_array().filter(|a| a.iter().all(Value::is_string)) else {
                return Err(format!("questions[{i}].choices must be a list of strings."));
            };
            let raw: Vec<&str> = raw.iter().filter_map(Value::as_str).collect();
            for (pos, ch) in raw.iter().enumerate() {
                let n = ch.trim().chars().count();
                if n > MAX_CHOICE_CHARS {
                    return Err(format!(
                        "questions[{i}].choices[{pos}] is {n} characters; the limit is {MAX_CHOICE_CHARS}. Move detail into the question text and resend."
                    ));
                }
            }
            let cleaned: Vec<String> = raw
                .iter()
                .map(|c| c.trim())
                .filter(|c| !c.is_empty())
                .take(MAX_CHOICES)
                .map(str::to_owned)
                .collect();
            if !raw.is_empty() && cleaned.is_empty() {
                return Err(format!(
                    "questions[{i}].choices has {} entries but all are blank. Send real labels, or omit choices to ask open-ended.",
                    raw.len()
                ));
            }
            choices = (!cleaned.is_empty()).then_some(cleaned);
        }
        out.push(ClarifyQuestion {
            qid: format!("q{i}"),
            question: text,
            choices: choices.as_deref().map(mark_recommended),
            multi_select: item
                .get("multi_select")
                .is_some_and(hermes_core::config::truthy)
                && choices.is_some(),
            choices_offered: choices,
        });
    }
    Ok(out)
}

fn clean_answer(raw: &Value, multi: bool) -> Value {
    if !multi {
        return strip_recommended(&pyjson::py_str(raw)).into();
    }
    let items: Vec<Value> = match raw {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(a)) => a,
            _ => vec![raw.clone()],
        },
        Value::Array(a) => a.clone(),
        other => vec![other.clone()],
    };
    Value::Array(
        items
            .iter()
            .filter(|i| !pyjson::py_str(i).trim().is_empty())
            .map(|i| strip_recommended(&pyjson::py_str(i)).into())
            .collect(),
    )
}

/// `_result`.
pub fn result_json(
    normalized: &[ClarifyQuestion],
    shown: &[ClarifyQuestion],
    reply: &ClarifyReply,
) -> String {
    let mut responses = Vec::with_capacity(normalized.len());
    for (entry, seen) in normalized.iter().zip(shown) {
        let raw = reply.answers.get(&entry.qid);
        let cleaned = raw
            .filter(|r| !r.is_null() && r.as_str() != Some(""))
            .map(|r| clean_answer(r, entry.multi_select))
            .filter(hermes_core::config::truthy);
        let (status, mut value) = match cleaned {
            Some(v) => ("answered", v),
            None => (
                if raw.is_some() {
                    "skipped"
                } else {
                    "unanswered"
                },
                Value::Null,
            ),
        };
        if let (Some(seen_c), Some(raw_c)) = (&seen.choices_offered, &entry.choices_offered) {
            let back = |v: &str| {
                seen_c
                    .iter()
                    .position(|s| s == v)
                    .and_then(|i| raw_c.get(i))
                    .cloned()
                    .unwrap_or_else(|| v.to_owned())
            };
            value = match value {
                Value::String(s) => back(&s).into(),
                Value::Array(a) => {
                    Value::Array(a.iter().map(|v| back(&pyjson::py_str(v)).into()).collect())
                }
                v => v,
            };
        }
        responses.push(json!({"question": entry.question, "choices_offered": entry.choices_offered, "status": status, "user_response": value}));
    }
    let mut m = Map::new();
    m.insert("responses".into(), Value::Array(responses));
    m.insert("outcome".into(), reply.outcome.clone().into());
    if let Some(n) = reply.notice.as_ref().filter(|n| !n.is_empty()) {
        m.insert("notice".into(), n.clone().into());
    }
    pyjson::dumps(&Value::Object(m), pyjson::Style::UNICODE)
}

/// `redact_approval_display(prose=True)`: secrets masked for display.
// ponytail: sanitize_command_for_display's control-char/bidi scrub is approximated by dropping
// control characters other than newline/tab.
fn prose(t: &str) -> String {
    redact_sensitive_text(t, Redact::default())
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

pub fn handle(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move {
        let normalized = match normalize_questions(args.get("questions")) {
            Ok(n) => n,
            Err(e) => return Ok(tool_error(&e)),
        };
        let Some(cb) = ctx.clarify.clone() else {
            return Ok(tool_error(UNAVAILABLE));
        };
        let shown: Vec<ClarifyQuestion> = normalized
            .iter()
            .map(|q| {
                let offered = q.choices_offered.as_ref().map(|c| {
                    let mut out: Vec<String> = Vec::with_capacity(c.len());
                    for t in c.iter().map(|t| prose(t)) {
                        let (mut label, mut n) = (t.clone(), 1);
                        while out.contains(&label) {
                            n += 1;
                            label = format!("{t} ({n})");
                        }
                        out.push(label);
                    }
                    out
                });
                ClarifyQuestion {
                    question: prose(&q.question),
                    choices: offered.as_deref().map(mark_recommended),
                    choices_offered: offered,
                    ..q.clone()
                }
            })
            .collect();
        Ok(match cb(shown.clone()).await {
            Ok(reply) => result_json(&normalized, &shown, &reply),
            Err(e) => tool_error(&format!("Failed to get user input: {e}")),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_errors_and_marks() {
        assert_eq!(
            normalize_questions(None).unwrap_err(),
            format!("questions must be a non-empty array. {SHAPE}")
        );
        assert_eq!(
            normalize_questions(Some(&json!([1]))).unwrap_err(),
            format!("questions[0] must be an object. {SHAPE}")
        );
        assert_eq!(
            normalize_questions(Some(&json!([{"question": " "}]))).unwrap_err(),
            "questions[0].question must be non-empty text."
        );
        assert_eq!(
            normalize_questions(Some(&json!([{"question": "q", "choices": "a"}]))).unwrap_err(),
            "questions[0].choices must be a list of strings."
        );
        assert_eq!(
            normalize_questions(Some(&json!([{"question": "q", "choices": [" ", ""]}])))
                .unwrap_err(),
            "questions[0].choices has 2 entries but all are blank. Send real labels, or omit choices to ask open-ended."
        );
        assert_eq!(normalize_questions(Some(&json!([{"question": "a"}, {"question": "b"}, {"question": "c"}, {"question": "d"}, {"question": "e"}, {"question": "f"}]))).unwrap_err(), "questions supports at most 5 items.");
        let q = normalize_questions(Some(&json!([{"question": "Pick", "choices": ["a", "b", "c", "d", "e"], "multi_select": true}, {"question": "Why?", "multi_select": true}]))).unwrap();
        assert_eq!(
            q[0].choices.as_ref().unwrap(),
            &["a (Recommended)", "b", "c", "d"]
        );
        assert_eq!(q[0].choices_offered.as_ref().unwrap().len(), 4);
        assert!(q[0].multi_select);
        assert!(!q[1].multi_select, "open-ended cannot be multi-select");
        assert_eq!(mark_recommended(&["only".into()]), vec!["only".to_owned()]);
    }

    #[test]
    fn result_statuses() {
        let q = normalize_questions(Some(&json!([{"question": "A", "choices": ["x", "y"]}, {"question": "B", "choices": ["m", "n"], "multi_select": true}, {"question": "C"}]))).unwrap();
        let mut answers = Map::new();
        answers.insert("q0".into(), "x (Recommended)".into());
        answers.insert("q1".into(), r#"["m", "n (Recommended)"]"#.into());
        answers.insert("q2".into(), Value::Null);
        let r: Value = serde_json::from_str(&result_json(
            &q,
            &q,
            &ClarifyReply {
                answers,
                outcome: "submitted".into(),
                notice: None,
            },
        ))
        .unwrap();
        assert_eq!(r["responses"][0]["user_response"], "x");
        assert_eq!(r["responses"][1]["user_response"], json!(["m", "n"]));
        assert_eq!(r["responses"][2]["status"], "skipped");
        assert_eq!(r["outcome"], "submitted");
        let r: Value = serde_json::from_str(&result_json(
            &q,
            &q,
            &ClarifyReply {
                outcome: "timed_out".into(),
                notice: Some("no answer".into()),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(r["responses"][0]["status"], "unanswered");
        assert_eq!(r["notice"], "no answer");
    }

    #[tokio::test]
    async fn unavailable_without_hook() {
        let d = tempfile::tempdir().unwrap();
        let c = ToolCtx::new(
            std::sync::Arc::new(hermes_core::Config::default()),
            d.path().into(),
            d.path().into(),
        );
        let r = handle(c, json!({"questions": [{"question": "x"}]}))
            .await
            .unwrap();
        assert!(r.contains(UNAVAILABLE));
    }
}
