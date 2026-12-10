//! Text, JSON and file helpers shared by the MCP client (ports of `utils/text.py`,
//! `tools/registry.py::tool_error`, `tools/results.py::truncate_head_tail`,
//! `utils/files.py::atomic_json_write`).

use std::io::Write;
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
    py_json(&Value::Object(map))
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
        group_thousands(omitted),
        group_thousands(total),
        &text[tail_start..]
    )
}

fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Python truthiness of a JSON value.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `json.dumps(value, sort_keys=True, separators=(",", ":"))` with Python's default
/// `ensure_ascii=True`: the byte form fingerprints are hashed over.
pub fn py_json_compact_sorted(value: &Value) -> String {
    let mut out = String::new();
    write_py(
        value,
        &mut out,
        PyStyle {
            sort_keys: true,
            ensure_ascii: true,
            compact: true,
        },
    );
    out
}

/// `json.dumps(value, sort_keys=True)`: default separators, ASCII escapes (route-name digests).
pub fn py_json_sorted_default(value: &Value) -> String {
    let mut out = String::new();
    write_py(
        value,
        &mut out,
        PyStyle {
            sort_keys: true,
            ensure_ascii: true,
            compact: false,
        },
    );
    out
}

/// `json.dumps(value, ensure_ascii=False)`: default `", "`/`": "` separators, insertion order —
/// the shape every upstream tool result and `tool_error` has.
pub fn py_json(value: &Value) -> String {
    let mut out = String::new();
    write_py(
        value,
        &mut out,
        PyStyle {
            sort_keys: false,
            ensure_ascii: false,
            compact: false,
        },
    );
    out
}

#[derive(Clone, Copy)]
struct PyStyle {
    sort_keys: bool,
    ensure_ascii: bool,
    compact: bool,
}

fn write_py(value: &Value, out: &mut String, style: PyStyle) {
    let (item_sep, key_sep) = if style.compact {
        (",", ":")
    } else {
        (", ", ": ")
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(f) = n.as_f64().filter(|_| n.is_f64()) {
                out.push_str(&py_float_repr(f));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_py_str(s, out, style.ensure_ascii),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_py(item, out, style);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            if style.sort_keys {
                keys.sort();
            }
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_py_str(key, out, style.ensure_ascii);
                out.push_str(key_sep);
                write_py(&map[*key], out, style);
            }
            out.push('}');
        }
    }
}

fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let s = format!("{f:?}");
    if let Some((mantissa, exp)) = s.split_once('e') {
        let exp: i32 = exp.parse().unwrap_or(0);
        let mantissa = if mantissa.contains('.') {
            mantissa.to_owned()
        } else {
            format!("{mantissa}.0")
        };
        let mantissa = mantissa.trim_end_matches(".0").to_owned();
        return format!(
            "{mantissa}e{}{:02}",
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        );
    }
    s
}

fn write_py_str(s: &str, out: &mut String, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (ensure_ascii && (c as u32) > 0x7e) => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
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

/// Atomic write (temp file in the same directory + rename), mode applied from creation
/// (`utils/files.py::atomic_json_write`). `mode` is ignored off Unix.
pub fn atomic_write(path: &Path, data: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("tmp");
    let tmp = dir.join(format!(".{stem}_{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode.unwrap_or_else(|| existing_mode(path).unwrap_or(0o644)));
    }
    #[cfg(not(unix))]
    let _ = mode;
    let result = (|| {
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn existing_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o7777)
}

/// Atomic `indent=2` JSON write.
pub fn write_json_atomic(path: &Path, value: &Value, mode: Option<u32>) -> std::io::Result<()> {
    atomic_write(path, &pretty_json(value), mode)
}

/// Read a JSON file decoded as `utf-8-sig`; `None` when absent or unparsable.
pub fn read_json_lenient(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// `fnmatch.fnmatchcase`: `*`, `?`, `[seq]`, `[!seq]`, case-sensitive.
pub fn fnmatch(name: &str, pattern: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    glob_at(&n, &p)
}

fn glob_at(n: &[char], p: &[char]) -> bool {
    let (mut ni, mut pi) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, ni));
                    pi += 1;
                    continue;
                }
                '?' => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next)) = class_match(&p[pi..], n[ni]) {
                        if matched {
                            ni += 1;
                            pi += next;
                            continue;
                        }
                    } else if n[ni] == '[' {
                        ni += 1;
                        pi += 1;
                        continue;
                    }
                }
                c if c == n[ni] => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, sn)) => {
                pi = sp + 1;
                ni = sn + 1;
                star = Some((sp, sn + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// `(matched, consumed pattern chars)` for a `[...]` class at the start of `p`; `None` when
/// the class is unterminated (then `[` is literal, as in fnmatch).
fn class_match(p: &[char], c: char) -> Option<(bool, usize)> {
    let mut i = 1;
    let negate = i < p.len() && p[i] == '!';
    if negate {
        i += 1;
    }
    let start = i;
    let mut matched = false;
    while i < p.len() {
        if p[i] == ']' && i > start {
            return Some((matched != negate, i + 1));
        }
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if p[i] <= c && c <= p[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if p[i] == c {
                matched = true;
            }
            i += 1;
        }
    }
    None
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
    fn fnmatch_matches_python_semantics() {
        assert!(fnmatch("read_issue", "read_*"));
        assert!(!fnmatch("delete_issue", "read_*"));
        assert!(fnmatch("a1", "a[0-9]"));
        assert!(!fnmatch("a1", "a[!0-9]"));
        assert!(fnmatch("crash_now", "crash_*"));
        assert!(fnmatch("x?y", "x[?]y"));
        assert!(!fnmatch("Echo", "echo"));
    }

    #[test]
    fn py_json_matches_python_dumps() {
        let v = serde_json::json!({"b": [1, "é"], "a": null, "c": 1.5});
        assert_eq!(
            py_json_compact_sorted(&v),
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
