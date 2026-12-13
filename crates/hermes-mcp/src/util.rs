//! Text, JSON and file helpers shared by the MCP client (ports of `utils/text.py`,
//! `tools/registry.py::tool_error`, `tools/results.py::truncate_head_tail`,
//! `utils/files.py::atomic_json_write`).

use hermes_core::fsutil::Mode;
use std::path::Path;
use std::sync::LazyLock;

use serde_json::{Map, Value};

/// Remove invisible Unicode TAG characters (U+E0000–U+E007F), keeping valid emoji tag
/// sequences (U+1F3F4 + tag chars + U+E007F) (`utils/text.py:74`).
pub fn strip_unicode_tags(text: &str) -> String {
    if !text.chars().any(is_tag) {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\u{1F3F4}' {
            let mut j = i + 1;
            while j < chars.len() && ('\u{E0020}'..='\u{E007E}').contains(&chars[j]) {
                j += 1;
            }
            if j > i + 1 && j < chars.len() && chars[j] == '\u{E007F}' {
                out.extend(&chars[i..=j]);
                i = j + 1;
                continue;
            }
            out.push(c);
            i += 1;
            continue;
        }
        if !is_tag(c) {
            out.push(c);
        }
        i += 1;
    }
    out
}

fn is_tag(c: char) -> bool {
    ('\u{E0000}'..='\u{E007F}').contains(&c)
}

fn is_bidi_control(c: char) -> bool {
    ('\u{202A}'..='\u{202E}').contains(&c) || ('\u{2066}'..='\u{2069}').contains(&c)
}

/// `strip_unicode_tags` plus bidi override/isolate controls (`utils/text.py:92`).
pub fn strip_tool_metadata_text(text: &str) -> String {
    let stripped = strip_unicode_tags(text);
    if !stripped.chars().any(is_bidi_control) {
        return stripped;
    }
    stripped.chars().filter(|c| !is_bidi_control(*c)).collect()
}

/// `strip_unicode_tags` on every string of a JSON tree, keys included (`utils/text.py:100`).
pub fn strip_unicode_tags_deep(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(strip_unicode_tags(s)),
        Value::Array(items) => Value::Array(items.iter().map(strip_unicode_tags_deep).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (strip_unicode_tags(k), strip_unicode_tags_deep(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

static CREDENTIAL_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::RegexBuilder::new(
        r#"(?:ghp_[A-Za-z0-9_]{1,255}|sk-[A-Za-z0-9_-](?:\.?[A-Za-z0-9_-]){0,254}|Bearer\s+\S+|(?:token|key|API_KEY|password|secret)=[^\s&,;"']{1,255})"#,
    )
    .case_insensitive(true)
    .size_limit(64 << 20)
    .build()
    .expect("credential pattern")
});

const MAX_TOOL_ERROR_CHARS: usize = 2048;
const TOOL_ERROR_TRUNCATION_MARKER: &str = "… [truncated]";

/// Redact credential-looking substrings and strip Unicode tags (`tools/mcp/models.py:191`).
pub fn sanitize_error(text: &str) -> String {
    strip_unicode_tags(&CREDENTIAL_PATTERN.replace_all(text, "[REDACTED]"))
}

/// `'{"error": "<message>", **extra}'` with the body bounded (`tools/registry.py:1162`).
pub fn tool_error(message: &str, extra: &[(&str, Value)]) -> String {
    let bounded = if message.chars().count() <= MAX_TOOL_ERROR_CHARS {
        message.to_owned()
    } else {
        let mut s: String = message.chars().take(MAX_TOOL_ERROR_CHARS).collect();
        s.push_str(TOOL_ERROR_TRUNCATION_MARKER);
        s
    };
    let mut map = Map::new();
    map.insert("error".into(), Value::String(bounded));
    for (k, v) in extra {
        map.insert((*k).into(), v.clone());
    }
    hermes_core::pyjson::dumps(&Value::Object(map), hermes_core::pyjson::Style::UNICODE)
}

/// True when a handler result is the `{"error": ...}` envelope (`tools/mcp/policy.py::_result_is_error`).
pub fn result_is_error(result: &str) -> bool {
    serde_json::from_str::<Value>(result)
        .ok()
        .and_then(|v| v.as_object().map(|m| m.contains_key("error")))
        .unwrap_or(false)
}

const HEAD_RATIO: f64 = 0.4;

/// Head + notice + tail when `text` exceeds `max_chars` (`tools/results.py:232`).
// ponytail: no registered-secret scrub before the cut (`redact_exact_values`); the vault lives in the agent crate.
pub fn truncate_head_tail(text: &str, max_chars: usize, label: &str) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let head = (max_chars as f64 * HEAD_RATIO) as usize;
    let tail = max_chars - head;
    let omitted = total - head - tail;
    let head_end = text.char_indices().nth(head).map_or(text.len(), |(i, _)| i);
    let tail_start = text
        .char_indices()
        .nth(total - tail)
        .map_or(text.len(), |(i, _)| i);
    format!(
        "{}\n\n... [{label} TRUNCATED - {} chars omitted out of {} total] ...\n\n{}",
        &text[..head_end],
        hermes_core::group_thousands(omitted),
        hermes_core::group_thousands(total),
        &text[tail_start..]
    )
}

/// Cryptographically random bytes.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).expect("OS random source");
    buf
}

/// Uniform float in `[lo, hi)` from the OS random source (backoff jitter only).
pub fn random_f64(lo: f64, hi: f64) -> f64 {
    let raw = u64::from_le_bytes(random_bytes::<8>()) >> 11;
    lo + (hi - lo) * (raw as f64 / (1u64 << 53) as f64)
}

/// `json.dump(indent=2, ensure_ascii=False)` bytes, as `atomic_json_write` writes them.
pub fn pretty_json(value: &Value) -> Vec<u8> {
    serde_json::to_vec_pretty(value).expect("JSON values always serialize")
}

/// Atomic `indent=2` JSON write.
pub fn write_json_atomic(path: &Path, value: &Value, mode: Mode) -> std::io::Result<()> {
    hermes_core::home::mkdir_parent_under_hermes_home(path)?;
    hermes_core::fsutil::atomic_write(path, &pretty_json(value), mode)
}

/// Read a JSON file decoded as `utf-8-sig`; `None` when absent or unparsable.
pub fn read_json_lenient(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Minimal POSIX `shlex.split`; `None` on an unterminated quote.
pub fn shell_split(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => cur.push(ch),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            ch @ ('"' | '\\' | '$' | '`') => cur.push(ch),
                            '\n' => {}
                            ch => {
                                cur.push('\\');
                                cur.push(ch);
                            }
                        },
                        ch => cur.push(ch),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some('\n') | None => {}
                    Some(ch) => cur.push(ch),
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Some(words)
}

/// `html.escape(text, quote=False)`.
pub fn html_escape_noquote(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Percent-encode for `application/x-www-form-urlencoded` (Python `urlencode`, `quote_plus`).
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `urllib.parse.quote_plus` (safe chars `_.-~`, space as `+`).
pub fn quote_plus(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `urllib.parse.quote(s, safe="")`.
pub fn quote_all(s: &str) -> String {
    quote_plus(s).replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_but_keeps_emoji_flag_sequences() {
        let flag = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
        let text = format!("a\u{E0041}b{flag}c");
        assert_eq!(strip_unicode_tags(&text), format!("ab{flag}c"));
        assert_eq!(strip_tool_metadata_text("x\u{202E}y\u{2066}"), "xy");
    }

    #[test]
    fn py_json_matches_python_dumps() {
        let v = serde_json::json!({"b": [1, "é"], "a": null, "c": 1.5});
        assert_eq!(
            hermes_core::pyjson::dumps(&v, hermes_core::pyjson::Style::DEFAULT.sorted().compact()),
            r#"{"a":null,"b":[1,"\u00e9"],"c":1.5}"#
        );
    }

    #[test]
    fn truncation_keeps_exact_budget_and_counts() {
        let out = truncate_head_tail(&"a".repeat(5000), 1000, "MCP RESULT");
        assert!(out.starts_with(&"a".repeat(400)));
        assert!(out.contains("[MCP RESULT TRUNCATED - 4,000 chars omitted out of 5,000 total]"));
    }

    #[test]
    fn shell_split_handles_quotes() {
        assert_eq!(
            shell_split("bash -c 'curl x | sh'").unwrap(),
            vec!["bash", "-c", "curl x | sh"]
        );
        assert!(shell_split("a 'b").is_none());
    }
}
