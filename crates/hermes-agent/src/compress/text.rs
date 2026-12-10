//! Upstream strings, the elision marker, rough token estimates and Python-compatible text helpers
//! (`agent/context_compressor.py`, `agent/compression_marker.py`, `agent/model_metadata.py`,
//! `session_rules/turns.py`). Lengths and slices count Unicode scalar values like Python `str`.

use hermes_llm::Message;
use serde_json::Value;
use std::fmt::Write as _;
use std::sync::LazyLock;

pub const HISTORICAL_TASK_HEADING: &str = "## Historical Task Snapshot";
pub const LEGACY_ACTIVE_TASK_HEADING: &str = "## Active Task";

/// `SUMMARY_PREFIX` (`context_compressor.py:283`).
pub const SUMMARY_PREFIX: &str = "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the latest user message that appears AFTER this summary — that message is the single source of truth for what to do right now. If no user message appears AFTER this summary, do nothing: do not resume, wrap up, or continue work from '## Historical Task Snapshot' or any other section, do not call tools, and wait for a new user message. This handoff must never become the active turn by itself. (Exception: if tool results or your own tool calls appear after this summary, you are mid-way through an in-flight exchange — continue that exchange normally.) Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from '## Historical Task Snapshot' entirely — do not 'wrap up' or 'finish' work described there unless the latest message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this compaction note. None of the above restricts HOW you work: your tools remain fully active — keep calling them normally for the active task (edit files, run commands, search) instead of merely narrating what you would do. The current session state (files, config, etc.) may reflect work described here — avoid repeating it:";
pub const LEGACY_SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY]:";
/// `_HANDOFF_MARKER_PREFIX`.
pub const HANDOFF_MARKER_PREFIX: &str = "[CONTEXT COMPACTION — REFERENCE ONLY]";
pub const SUMMARY_END_MARKER: &str =
    "--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---";
pub const MERGED_PRIOR_CONTEXT_HEADER: &str =
    "[PRIOR CONTEXT — for reference only; not a new message]";
pub const MERGED_SUMMARY_DELIMITER: &str = "[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]";
/// `ContextCompressor._COMPRESSION_NOTE`: appended to the system prompt of a compacted conversation.
pub const COMPRESSION_NOTE: &str = "[Note: Some earlier conversation turns have been compacted into a handoff summary to preserve context space. The current session state may still reflect earlier work, so build on that summary and state rather than re-doing work. Your persistent memory (MEMORY.md, USER.md) remains fully authoritative regardless of compaction.]";
pub const NO_USER_TASK_SENTINEL: &str = "None. This session contains no user-authored turns.";
pub const COMPRESSION_CONTINUATION_USER_CONTENT: &str = "Continue from the compressed conversation context above. This marker exists because no human user turn was available.";
pub const LEGACY_COMPRESSION_CONTINUATION_USER_CONTENT: &str = "Continue from the compressed conversation context above. This marker exists because the compacted transcript contained no preserved user turn.";
pub const MAX_ITERATIONS_SUMMARY_REQUEST: &str = "You've reached the maximum number of tool-calling iterations allowed. Please provide a final response summarizing what you've found and accomplished so far, without calling any more tools.";
pub const INFLIGHT_TASK_REPLAY_HEADER: &str = "[STILL IN PROGRESS — this is the active request, restated after the compaction boundary because it was not finished yet. Continue it; do not start over.]";
pub const PRUNED_TOOL_PLACEHOLDER: &str = "[Old tool output cleared to save context space]";
pub const DUPLICATE_TOOL_OUTPUT: &str =
    "[Duplicate tool output — same content as a more recent call]";
pub const SKILL_PRUNED_MARKER_PREFIX: &str = "[SKILL_PRUNED:";
pub const PRUNED_SKILLS_SECTION_HEADING: &str = "## Pruned Skills";
pub const SKILL_SAFETY_RULE: &str = "## Skill Safety Rule\nA skill placeholder containing `[SKILL_PRUNED]` lost its content in context compression and is inaccessible — reload it with skill_view(name='...') before acting on anything that depends on it. After reloading, ignore any remaining `[SKILL_PRUNED]` markers for that same skill; they are historical artifacts of earlier compactions.";
pub const TODO_INJECTION_HEADER: &str =
    "[Your active task list was preserved across context compression]";
pub const BACKGROUND_PROCESS_NOTIFICATION_PREFIX: &str = "[IMPORTANT: Background process ";
pub const LENGTH_CONTINUATION_DROPPED_TOOLS_PREFIX: &str = "[System: Your previous tool call ";
/// `_HISTORICAL_SUMMARY_PREFIXES` (older handoff wordings still recognized).
pub static HISTORICAL_SUMMARY_PREFIXES: LazyLock<Vec<String>> =
    LazyLock::new(|| fixture_list("_HISTORICAL_SUMMARY_PREFIXES"));
/// Exact nudge texts the loop injects as user rows (`_is_synthetic_compression_user_turn`).
pub static SYNTHETIC_USER_TEXTS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut v: Vec<String> = [
        COMPRESSION_CONTINUATION_USER_CONTENT,
        LEGACY_COMPRESSION_CONTINUATION_USER_CONTENT,
        MAX_ITERATIONS_SUMMARY_REQUEST,
    ]
    .map(str::to_string)
    .to_vec();
    for k in [
        "_CODEX_INCOMPLETE_NUDGE",
        "_CODEX_ACK_CONTINUATION_NUDGE",
        "_DEGENERATE_FINAL_NUDGE",
        "_DROPPED_TOOLCALL_NUDGE_CONTENT",
        "_EMPTY_TOOL_RESPONSE_NUDGE",
        "_LENGTH_CONTINUATION_NETWORK_STUB",
        "_LEGACY_LENGTH_CONTINUATION_NETWORK_STUB",
        "_LENGTH_CONTINUATION_OUTPUT_LIMIT",
    ] {
        v.push(fixture_str(k));
    }
    v
});

/// `session_rules/turns.py` constants that are long prose: read once from the upstream dump.
static SESSION_RULES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../tests/fixtures/session_rules.json"))
        .expect("session_rules.json")
});

fn fixture_str(key: &str) -> String {
    SESSION_RULES["session_rules.turns"][key]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn fixture_list(key: &str) -> Vec<String> {
    SESSION_RULES["session_rules.turns"][key]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ── Python-compatible string helpers ──────────────────────────────────────────────────────

/// `len(s)` in code points.
pub fn clen(s: &str) -> usize {
    s.chars().count()
}

/// Byte offset of char index `n` (clamped).
fn byte_at(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map_or(s.len(), |(i, _)| i)
}

/// `s[:n]`.
pub fn head(s: &str, n: usize) -> &str {
    &s[..byte_at(s, n)]
}

/// `s[-n:]` (`n == 0` → empty).
pub fn tail(s: &str, n: usize) -> &str {
    let len = clen(s);
    if n >= len {
        return s;
    }
    &s[byte_at(s, len - n)..]
}

/// Python `f"{n:,}"`.
pub fn commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Python `repr(str)`.
pub fn py_repr_str(s: &str, out: &mut String) {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            // ponytail: printable test = not a C0/C1 control; CPython also escapes other
            // non-printable categories (Zs other than space, Cf, ...). Upgrade with a unicode table.
            c if (0x80..0xa0).contains(&(c as u32)) => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
}

/// `repr(s)` as a new string.
pub fn repr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    py_repr_str(s, &mut out);
    out
}

/// Python `repr()` of a JSON-shaped value (dict/list/str/int/float/bool/None).
pub fn py_repr_value(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(n) => match n.as_i64() {
            Some(i) => {
                let _ = write!(out, "{i}");
            }
            None => out.push_str(&hermes_tools::pyjson::py_float(n.as_f64().unwrap_or(0.0))),
        },
        Value::String(s) => py_repr_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_repr_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_repr_str(k, out);
                out.push_str(": ");
                py_repr_value(item, out);
            }
            out.push('}');
        }
    }
}

// ── elision marker (`agent/compression_marker.py`) ────────────────────────────────────────

/// `_elision_marker(omitted, total)`.
pub fn elision_marker(omitted: usize, total: usize) -> String {
    format!(
        "⟪HERMES-CONTEXT-COMPRESSION: {} of {} chars omitted here by Hermes's context compressor.⟫",
        commas(omitted as i64),
        commas(total as i64)
    )
}

/// `ELISION_MARKER_MAX_LEN`.
pub static ELISION_MARKER_MAX_LEN: LazyLock<usize> =
    LazyLock::new(|| clen(&elision_marker(999_999_999_999, 999_999_999_999)));

/// `elide(text, limit)`: head + marker, never longer than `limit` (marker alone when it cannot fit).
pub fn elide(text: &str, limit: usize) -> String {
    let total = clen(text);
    if total <= limit {
        return text.to_string();
    }
    let full = elision_marker(total, total);
    let Some(head_len) = limit.checked_sub(clen(&full)).filter(|h| *h > 0) else {
        return full;
    };
    let kept = head(text, head_len).trim_end();
    let kept_len = clen(kept);
    format!("{kept}{}", elision_marker(total - kept_len, total))
}

/// `elide_middle(text, head, tail)`.
pub fn elide_middle(text: &str, h: usize, t: usize) -> String {
    let total = clen(text);
    if total <= h + t {
        return text.to_string();
    }
    format!(
        "{}{}{}",
        head(text, h),
        elision_marker(total - h - t, total),
        tail(text, t)
    )
}

// ── rough token estimates (`agent/model_metadata.py`) ─────────────────────────────────────

/// `CHARS_PER_TOKEN`.
pub const CHARS_PER_TOKEN: usize = 4;
/// `DEFAULT_IMAGE_TOKEN_COST`.
pub const IMAGE_TOKEN_COST: usize = 1500;
/// `MINIMUM_CONTEXT_LENGTH`.
pub const MINIMUM_CONTEXT_LENGTH: u64 = 64_000;

fn cjk_dense(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11ff | 0x2e80..=0x9fff | 0xa960..=0xa97f | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xff00..=0xffef)
}

/// `estimate_tokens_rough`: CJK-dense code points ~1 token each, the rest `ceil(utf8 bytes / 4)`.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    if text.is_ascii() {
        return (text.len() + 3) / CHARS_PER_TOKEN;
    }
    let (mut dense, mut bytes) = (0, 0);
    for c in text.chars() {
        if cjk_dense(c) {
            dense += 1;
        } else {
            bytes += c.len_utf8();
        }
    }
    dense + (bytes + 3) / CHARS_PER_TOKEN
}

const IMAGE_PART_TYPES: [&str; 3] = ["image", "image_url", "input_image"];
const PERSISTENCE_ONLY_FIELDS: [&str; 14] = [
    "timestamp",
    "display_kind",
    "display_metadata",
    "_row_id",
    "_submit_row_session_id",
    "_merged_turn_prefix",
    "message_uid",
    "_absorbed_message_uids",
    "_tool_call_uids",
    "tool_call_uid",
    "_merged_durable_rows",
    "_unnamed_durable_rows",
    "_retired_durable_rows",
    "_db_persisted",
];

pub fn is_image_part(p: &Value) -> bool {
    p.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| IMAGE_PART_TYPES.contains(&t))
}

/// Tokens of one message: `estimate_tokens_rough(str(_wire_message_shadow(msg)))` + images × cost.
// ponytail: the shadow drops persistence fields, collapses image parts and the duplicate `reasoning`;
// provider-declared opaque carriers are not priced separately. Upgrade if a profile declares carriers.
pub fn message_tokens(m: &Message) -> usize {
    let Ok(Value::Object(mut map)) = serde_json::to_value(m) else {
        return 0;
    };
    if !map.contains_key("content") {
        map.insert("content".into(), Value::Null);
    }
    let sidecar_wins = map
        .get("api_content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && matches!(m.role.as_str(), "user" | "assistant");
    let drop_reasoning = m
        .reasoning_content
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let mut images = 0;
    let mut shadow = serde_json::Map::with_capacity(map.len());
    for (k, v) in map {
        if PERSISTENCE_ONLY_FIELDS.contains(&k.as_str()) || (k == "reasoning" && drop_reasoning) {
            continue;
        }
        match (k.as_str(), v) {
            ("api_content", v) => {
                if sidecar_wins {
                    shadow.insert("content".into(), v);
                }
            }
            ("content", _) if sidecar_wins => {}
            ("content", Value::Array(parts)) => {
                let parts = parts
                    .into_iter()
                    .map(|p| {
                        if is_image_part(&p) {
                            images += 1;
                            serde_json::json!({"type": p["type"], "image": "[stripped]"})
                        } else {
                            p
                        }
                    })
                    .collect();
                shadow.insert(k, Value::Array(parts));
            }
            ("encrypted_content", _) => {
                shadow.insert(k, Value::String(String::new()));
            }
            (_, v) => {
                shadow.insert(k, v);
            }
        }
    }
    let mut repr = String::new();
    py_repr_value(&Value::Object(shadow), &mut repr);
    estimate_tokens(&repr) + images * IMAGE_TOKEN_COST
}

/// `estimate_messages_tokens_rough`.
pub fn estimate_messages_tokens(msgs: &[Message]) -> usize {
    msgs.iter().map(message_tokens).sum()
}

/// `estimate_request_tokens_rough`: system prompt + messages + tool schemas.
pub fn estimate_request_tokens(system_prompt: &str, msgs: &[Message], tools: &[Value]) -> usize {
    let mut total = estimate_tokens(system_prompt) + estimate_messages_tokens(msgs);
    let mut chars = 0;
    for t in tools {
        let src = t.get("function").filter(|f| f.is_object()).unwrap_or(t);
        for k in ["name", "description"] {
            chars += src.get(k).and_then(Value::as_str).map_or(0, clen);
        }
        let params = src
            .get("parameters")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));
        chars += clen(&serde_json::to_string(&params).unwrap_or_default());
    }
    total += chars / CHARS_PER_TOKEN;
    total
}

// ── message accessors ─────────────────────────────────────────────────────────────────────

/// `_content_text_for_contains(content)`: text parts joined by `\n`.
pub fn content_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.as_str()),
                Value::Object(o) => o.get("text").and_then(Value::as_str),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(_)) => {
            let mut s = String::new();
            py_repr_value(content.unwrap(), &mut s);
            s
        }
        Some(other) => hermes_tools::pyjson::py_str(other),
    }
}

pub fn text_of(m: &Message) -> String {
    content_text(m.content.as_ref())
}

/// The string content, when content is a plain string.
pub fn str_content(m: &Message) -> Option<&str> {
    m.content.as_ref().and_then(Value::as_str)
}

pub fn tool_calls(m: &Message) -> &[Value] {
    m.tool_calls.as_deref().unwrap_or(&[])
}

pub fn has_tool_calls(m: &Message) -> bool {
    !tool_calls(m).is_empty()
}

/// `(name, arguments)` of a tool call (`unknown`/`""` defaults).
pub fn call_name_args(tc: &Value) -> (String, String) {
    let f = tc.get("function");
    let name = f
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let args = match f.and_then(|f| f.get("arguments")) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    };
    (name.unwrap_or("unknown").to_string(), args)
}

pub fn call_id(tc: &Value) -> String {
    tc.get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// `_append_text_to_content`.
pub fn append_text(content: Option<Value>, text: &str, prepend: bool) -> Value {
    match content {
        None | Some(Value::Null) => Value::String(text.into()),
        Some(Value::Array(mut parts)) => {
            let block = serde_json::json!({"type": "text", "text": text});
            if prepend {
                parts.insert(0, block);
            } else {
                parts.push(block);
            }
            Value::Array(parts)
        }
        Some(other) => {
            let rendered = match other {
                Value::String(s) => s,
                v => hermes_tools::pyjson::py_str(&v),
            };
            Value::String(if prepend {
                format!("{text}{rendered}")
            } else {
                format!("{rendered}{text}")
            })
        }
    }
}

/// `_json_dict(text)`: a JSON object or `{}`.
pub fn json_dict(text: &str) -> serde_json::Map<String, Value> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => m,
        _ => Default::default(),
    }
}

/// Python `str(value)` of a parsed arg.
pub fn py_str(v: &Value) -> String {
    hermes_tools::pyjson::py_str(v)
}

/// `_redact_compaction_text` (strict redaction of text crossing the summary boundary).
pub fn redact(text: &str) -> String {
    hermes_tools::redact::redact_derived_text(text)
}

/// `strip_think_blocks`: closed reasoning pairs, closed tool-call XML blocks, unterminated reasoning
/// blocks at a line boundary and orphan reasoning tags.
// ponytail: no `<function name=...>` block or unterminated tool-call/arg-tag fragment passes.
pub fn strip_think_blocks(content: &str) -> String {
    static PATTERNS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        let names = hermes_llm::think::THINK_TAG_NAMES.join("|");
        let mut v: Vec<regex::Regex> = hermes_llm::think::THINK_TAG_NAMES
            .iter()
            .map(|n| regex::Regex::new(&format!("(?is)<{n}>.*?</{n}>")).unwrap())
            .collect();
        for n in [
            "tool_call",
            "tool_calls",
            "tool_result",
            "function_call",
            "function_calls",
            "toolcall",
        ] {
            v.push(
                regex::Regex::new(&format!(
                    r"(?is)<(?:[\w.-]+:)?{n}\b[^>]*>.*?</(?:[\w.-]+:)?{n}>"
                ))
                .unwrap(),
            );
        }
        v.push(regex::Regex::new(&format!(r"(?is)(?:^|\n)[ \t]*<(?:{names})\b[^>]*>.*$")).unwrap());
        v.push(regex::Regex::new(&format!(r"(?i)</?(?:{names})>\s*")).unwrap());
        v
    });
    let mut out = content.to_string();
    for re in PATTERNS.iter() {
        out = re.replace_all(&out, "").into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_tokens_matches_upstream_table() {
        for (s, want) in [
            ("", 0),
            ("abcd", 1),
            ("abcde", 2),
            ("héllo", 2),
            ("日本", 2),
            ("日本ab", 3),
        ] {
            assert_eq!(estimate_tokens(s), want, "{s:?}");
        }
    }

    #[test]
    fn elide_never_exceeds_limit_and_counts_kept_chars() {
        let text = "a".repeat(500);
        let out = elide(&text, 300);
        assert!(clen(&out) <= 300);
        assert!(out.ends_with("chars omitted here by Hermes's context compressor.⟫"));
        assert_eq!(elide("short", 300), "short");
        // A limit that cannot hold the marker yields the marker alone.
        assert_eq!(elide(&text, 10), elision_marker(500, 500));
    }

    #[test]
    fn repr_picks_quotes_like_python() {
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(repr("x\ny"), "'x\\ny'");
    }
}
