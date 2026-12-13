//! Session auto-titling (`agent/title_generator.py`): an instant derived title from the opening
//! message, then a background model upgrade through `auxiliary.title_generation`.

use crate::strings::{list, s, value};
use hermes_core::Config;
use hermes_llm::Message;
use hermes_state::Store;
use serde_json::{Value, json};
use std::sync::Arc;

pub const MAX_TITLE_INPUT_CHARS: usize = 1000;
pub const MAX_DERIVED_TITLE_CHARS: usize = 48;
pub const TITLE_MAX_TOKENS: u64 = 512;
const MAX_TITLE_WORDS: usize = 12;
const PROVISIONAL_GREETING_TITLE: &str = "friendly greeting";

/// `is_titleable_user_message`.
pub fn is_titleable(text: &str) -> bool {
    let t = text.trim_start();
    !text.trim().is_empty()
        && !list("TITLE_MACHINE_PREFIXES")
            .iter()
            .any(|p| t.starts_with(p))
}

/// `derive_title`: first meaningful line trimmed to a word boundary.
// ponytail: no `/skill` invocation summary, control-wrapper strip or paste-preview merge
// (`build_title_input`); hermes-rs surfaces never send those wrappers in a user turn.
pub fn derive_title(text: &str) -> Option<String> {
    let input: String = text.chars().take(MAX_TITLE_INPUT_CHARS).collect();
    let first = input
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut line = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > MAX_DERIVED_TITLE_CHARS {
        let cut: String = line.chars().take(MAX_DERIVED_TITLE_CHARS).collect();
        let space = cut
            .rfind(' ')
            .filter(|&i| cut[..i].chars().count() > MAX_DERIVED_TITLE_CHARS / 2);
        let base = match space {
            Some(i) => &cut[..i],
            None => cut.as_str(),
        };
        line = format!(
            "{}…",
            base.trim_end_matches([' ', ',', '.', ';', ':', '—', '-'])
        );
    }
    (!line.is_empty()).then_some(line)
}

fn strip_title_prefix(t: &str) -> &str {
    match t.get(..6) {
        Some(p) if p.eq_ignore_ascii_case("title:") => t[6..].trim(),
        _ => t,
    }
}

/// `_extract_title_text`: strict JSON, loose `"title": "…"`, else first-line prose.
pub fn extract_title_text(content: &str) -> String {
    let mut raw = content.trim().to_string();
    if raw.is_empty() {
        return raw;
    }
    if raw.starts_with("```") && raw.ends_with("```") && raw.len() > 6 {
        let inner = raw[3..raw.len() - 3].trim_start_matches("json");
        raw = inner.trim().to_string();
    }
    if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&raw)
        && let Some(t) = o.get("title").and_then(Value::as_str)
    {
        return t.trim().to_string();
    }
    let re = regex::Regex::new(r#""title"\s*:\s*"((?:[^"\\]|\\.)*)""#).unwrap();
    if let Some(c) = re.captures(&raw) {
        return serde_json::from_str::<String>(&format!("\"{}\"", &c[1]))
            .unwrap_or_else(|_| c[1].to_string())
            .trim()
            .to_string();
    }
    if raw.starts_with("{\"")
        || raw.starts_with("[\"")
        || raw.starts_with("[{")
        || (raw.starts_with("```") && raw.matches("```").count() % 2 == 1)
    {
        return String::new();
    }
    let prose = crate::reasoning::strip_think_blocks(&raw);
    let first = prose
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    strip_title_prefix(first)
        .trim_matches(['"', '\''])
        .trim()
        .to_string()
}

/// `_clean_title`.
pub fn clean_title(text: &str) -> Option<String> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let t = strip_title_prefix(joined.trim_matches(['"', '\'']).trim())
        .trim_end_matches(['.', '!', ',', ';', ':'])
        .to_string();
    let t = if t.chars().count() > 80 {
        format!("{}...", t.chars().take(77).collect::<String>().trim_end())
    } else {
        t
    };
    (!t.is_empty()).then_some(t)
}

fn normalized(t: &str) -> String {
    t.trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

/// Model output that answered instead of titling, or parroted a prompt example.
pub fn rejected(raw: &str, title: &str) -> bool {
    if raw.split_whitespace().count() > MAX_TITLE_WORDS {
        return true;
    }
    let n = normalized(title);
    list("TITLE_PROMPT_GOOD_EXAMPLES")
        .iter()
        .filter(|e| **e != "Friendly greeting")
        .chain(std::iter::once(&s("TITLE_PROMPT_VAGUE_EXAMPLE")))
        .any(|e| e.to_lowercase() == n)
}

fn enabled(config: &Config, key: &str) -> bool {
    config
        .get(&format!("auxiliary.title_generation.{key}"))
        .is_none_or(hermes_core::config::truthy)
}

/// The title-generation request (`generate_title`).
pub fn title_request(config: &Config, user_text: &str) -> hermes_llm::auxiliary::AuxRequest {
    let language = config
        .get_str("auxiliary.title_generation.language")
        .unwrap_or("")
        .trim()
        .to_string();
    let rule = if language.is_empty() {
        s("TITLE_LANGUAGE_RULE_MATCH_USER").to_string()
    } else {
        s("TITLE_LANGUAGE_RULE_PINNED").replace("{language}", &language)
    };
    let prompt = s("TITLE_PROMPT_TEMPLATE").replace("__LANGUAGE_RULE__", &rule);
    let snippet: String = user_text.chars().take(MAX_TITLE_INPUT_CHARS).collect();
    let mut extra = serde_json::Map::new();
    extra.insert(
        "response_format".into(),
        value("TITLE_RESPONSE_FORMAT").clone(),
    );
    hermes_llm::auxiliary::AuxRequest {
        messages: vec![
            Message {
                role: "system".into(),
                content: Some(Value::String(prompt)),
                ..Default::default()
            },
            Message {
                role: "user".into(),
                content: Some(Value::String(snippet)),
                ..Default::default()
            },
        ],
        max_tokens: Some(TITLE_MAX_TOKENS),
        extra_body: extra,
        reasoning: Some(json!({"enabled": false})),
        ..Default::default()
    }
}

/// Instant derived title now, model upgrade in the background (`maybe_auto_title`).
/// `on_title(title)` fires for every persisted title.
pub fn maybe_auto_title(
    store: Arc<Store>,
    session_id: String,
    user_text: String,
    real_user_turns: usize,
    ctx: (
        Arc<Config>,
        crate::runtime::Secrets,
        String,
        hermes_llm::resolve::Runtime,
    ),
    on_title: Arc<dyn Fn(String) + Send + Sync>,
) {
    let (config, secrets, home, main) = ctx;
    if user_text.trim().is_empty() || !is_titleable(&user_text) || !enabled(&config, "enabled") {
        return;
    }
    tokio::spawn(async move {
        let sid = session_id.clone();
        let source = crate::persist::blocking(&store, move |s| s.get_session_title_source(&sid))
            .await
            .ok()
            .flatten();
        let upgraded = source.as_deref().is_some_and(|s| s != "derived");
        if real_user_turns > 1 && (upgraded || real_user_turns > 3) {
            return;
        }
        if source.is_none()
            && let Some(t) = derive_title(&user_text)
        {
            let (sid, t2) = (session_id.clone(), t.clone());
            if crate::persist::blocking(&store, move |s| s.set_auto_title(&sid, &t2, "derived"))
                .await
                .unwrap_or(false)
            {
                on_title(t);
            }
        }
        if !enabled(&config, "model_upgrade_enabled") || upgraded {
            return;
        }
        let req = title_request(&config, &user_text);
        let resp = match crate::runtime::aux_call(
            &config,
            &secrets,
            &home,
            "title_generation",
            &Default::default(),
            Some(&main),
            &req,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("Title generation failed: {e}");
                return;
            }
        };
        let raw = extract_title_text(&resp.message.text());
        let Some(title) = clean_title(&raw) else {
            return;
        };
        if rejected(&raw, &title) {
            return;
        }
        let src = if normalized(&title) == PROVISIONAL_GREETING_TITLE {
            "derived"
        } else {
            "llm"
        };
        let (sid, t2) = (session_id.clone(), title.clone());
        if crate::persist::blocking(&store, move |s| s.set_auto_title(&sid, &t2, src))
            .await
            .unwrap_or(false)
        {
            on_title(title);
        }
    });
}

impl crate::agent::Agent {
    /// Turn-start titling (`_maybe_title_session_at_turn_start`): skipped for cron / subagent /
    /// one-shot sessions and review forks.
    pub(crate) fn maybe_title(&self, input: &crate::turn::TurnInput, user_text: &str) {
        let o = &self.opts;
        if crate::turn::UNTITLED_PLATFORMS.contains(&o.platform.as_str())
            || o.oneshot
            || o.background_review
            || !o.persist
        {
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let text = input.title_text.as_deref().unwrap_or(user_text).to_string();
        let turns = self.messages.iter().filter(|m| m.role == "user").count();
        let events = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sid = self.session_id.clone();
        let on_title: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |title| {
            if let Some(tx) = &events {
                let _ = tx.send(crate::event::Event::SessionTitle {
                    session_id: sid.clone(),
                    title,
                });
            }
        });
        let ctx = (
            o.config.clone(),
            self.secrets.clone(),
            o.home.display().to_string(),
            self.provider.active.runtime.clone(),
        );
        maybe_auto_title(store, self.session_id.clone(), text, turns, ctx, on_title);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_prefix_strip_is_char_boundary_safe() {
        assert_eq!(strip_title_prefix("a日本"), "a日本");
        assert_eq!(strip_title_prefix("AI助手设置"), "AI助手设置");
        assert_eq!(strip_title_prefix("Title:  Fix it"), "Fix it");
    }

    #[test]
    fn derived_title_trims_to_word_boundary() {
        assert_eq!(
            derive_title("  fix the parser\nsecond line").as_deref(),
            Some("fix the parser")
        );
        let long =
            "Investigate and fix the issue where the login button does not respond on mobile";
        let t = derive_title(long).unwrap();
        assert!(
            t.ends_with('…') && t.chars().count() <= MAX_DERIVED_TITLE_CHARS + 1,
            "{t}"
        );
        assert_eq!(derive_title("   "), None);
    }

    #[test]
    fn machine_openers_are_not_titled() {
        assert!(!is_titleable("[CONTEXT COMPACTION — REFERENCE ONLY] x"));
        assert!(is_titleable("hello there"));
    }

    #[test]
    fn extracts_title_from_json_loose_and_prose() {
        assert_eq!(extract_title_text(r#"{"title": "Fix build"}"#), "Fix build");
        assert_eq!(
            extract_title_text("```json\n{\"title\": \"A b\"}\n```"),
            "A b"
        );
        assert_eq!(
            extract_title_text(r#"Sure: "title": "Loose one""#),
            "Loose one"
        );
        assert_eq!(extract_title_text(r#"{"title"#), "");
        assert_eq!(
            extract_title_text("Title: Prose title\nmore"),
            "Prose title"
        );
    }

    #[test]
    fn rejects_answers_and_example_echoes() {
        assert!(rejected(
            "I do not know what that is but here is a long answer for you today",
            "x"
        ));
        assert!(rejected(
            "Fix login button on mobile",
            "Fix login button on mobile"
        ));
        assert!(!rejected("Friendly greeting", "Friendly greeting"));
        assert_eq!(
            clean_title("\"Postgres pool exhaustion.\"").as_deref(),
            Some("Postgres pool exhaustion")
        );
    }
}
