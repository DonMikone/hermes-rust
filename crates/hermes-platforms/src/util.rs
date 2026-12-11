//! Small shared helpers: config/env readers with upstream precedence, Python number display,
//! the injectable sleep used by retry paths, and the adapter stop signal.

use hermes_gateway::config::{GatewayConfig, PlatformConfig};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Sleep used by retry/backoff paths; tests swap in a recorder (the Go port's `Options.Sleep`).
pub type SleepFn =
    Arc<dyn Fn(Duration) -> hermes_gateway::platform::BoxFut<'static, ()> + Send + Sync>;

pub fn tokio_sleep() -> SleepFn {
    Arc::new(|d| Box::pin(tokio::time::sleep(d)))
}

/// Python `str(float)`: integral values keep one decimal (`30.0`).
pub fn py_float(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// Python truthiness of a config scalar rendered as string (`true/1/yes/on`).
pub fn truthy_str(s: &str) -> bool {
    matches!(
        s.trim().to_lowercase().as_str(),
        "true" | "1" | "yes" | "on"
    )
}

/// Python truthiness of a JSON value (metadata flags).
pub fn truthy_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Settings view of one platform: env (process, then YAML-bridged) wins over `extra`.
#[derive(Clone)]
pub struct Settings {
    pub gw: Arc<GatewayConfig>,
    pub pc: PlatformConfig,
}

impl Settings {
    pub fn extra(&self) -> &Map<String, Value> {
        &self.pc.extra
    }

    pub fn env(&self, key: &str) -> Option<String> {
        self.gw.env_var(key)
    }

    /// Raw gate value: env → `extra[key]` → `None` (`_extra_or_secret`).
    pub fn raw(&self, key: &str, env: &str) -> Option<Value> {
        if let Some(v) = self.env(env).filter(|v| !v.trim().is_empty()) {
            return Some(Value::String(v));
        }
        self.pc.extra.get(key).filter(|v| !v.is_null()).cloned()
    }

    /// Boolean gate (`_extra_bool`).
    pub fn flag(&self, key: &str, env: &str, default: bool) -> bool {
        match self.raw(key, env) {
            Some(Value::Bool(b)) => b,
            Some(Value::String(s)) => truthy_str(&s),
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
            _ => default,
        }
    }

    /// Comma/list allowlist (`_extra_str_set`; a JSON list literal in env is decoded).
    pub fn str_set(&self, key: &str, env: &str) -> BTreeSet<String> {
        csv_set(self.raw(key, env).as_ref())
    }

    pub fn extra_f64(&self, key: &str, default: f64) -> f64 {
        match self.pc.extra.get(key) {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
            Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
            _ => default,
        }
    }
}

/// A CSV string, a JSON list literal, or a YAML list → trimmed non-empty strings.
pub fn csv_set(v: Option<&Value>) -> BTreeSet<String> {
    match v {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(scalar_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.starts_with('[') {
                if let Ok(Value::Array(a)) = serde_json::from_str::<Value>(t) {
                    return csv_set(Some(&Value::Array(a)));
                }
            }
            s.split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect()
        }
        Some(other) => csv_set(Some(&Value::String(scalar_str(other)))),
    }
}

/// Python `str()` of a JSON scalar.
pub fn scalar_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// Python `json.dumps(v)` with default separators and `ensure_ascii=True`.
pub fn py_json(v: &Value) -> String {
    py_json_with(v, None, true)
}

/// Python `json.dumps(v, indent=…, ensure_ascii=…)` (default separators).
pub fn py_json_with(v: &Value, indent: Option<usize>, ensure_ascii: bool) -> String {
    fn esc(s: &str, ascii: bool, out: &mut String) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 || (ascii && !c.is_ascii()) => {
                    let mut buf = [0u16; 2];
                    for u in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{u:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    fn go(v: &Value, indent: Option<usize>, depth: usize, ascii: bool, out: &mut String) {
        let (open_sep, item_sep, close_sep) = match indent {
            Some(n) => (
                format!("\n{}", " ".repeat(n * (depth + 1))),
                format!(",\n{}", " ".repeat(n * (depth + 1))),
                format!("\n{}", " ".repeat(n * depth)),
            ),
            None => (String::new(), ", ".to_string(), String::new()),
        };
        match v {
            Value::String(s) => esc(s, ascii, out),
            Value::Array(a) if a.is_empty() => out.push_str("[]"),
            Value::Object(o) if o.is_empty() => out.push_str("{}"),
            Value::Array(a) => {
                out.push('[');
                out.push_str(&open_sep);
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(&item_sep);
                    }
                    go(x, indent, depth + 1, ascii, out);
                }
                out.push_str(&close_sep);
                out.push(']');
            }
            Value::Object(o) => {
                out.push('{');
                out.push_str(&open_sep);
                for (i, (k, x)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push_str(&item_sep);
                    }
                    esc(k, ascii, out);
                    out.push_str(": ");
                    go(x, indent, depth + 1, ascii, out);
                }
                out.push_str(&close_sep);
                out.push('}');
            }
            Value::Number(n) if n.is_f64() => out.push_str(&py_float(n.as_f64().unwrap_or(0.0))),
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    go(v, indent, 0, ensure_ascii, &mut out);
    out
}

/// Stop signal shared by an adapter's background tasks.
#[derive(Clone)]
pub struct Stop(pub tokio::sync::watch::Sender<bool>);

impl Stop {
    pub fn new() -> Self {
        Stop(tokio::sync::watch::channel(false).0)
    }
    pub fn fire(&self) {
        self.0.send_replace(true);
    }
    pub fn reset(&self) {
        self.0.send_replace(false);
    }
    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }
    /// Resolves once the stop is fired.
    pub async fn wait(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
}

impl Default for Stop {
    fn default() -> Self {
        Self::new()
    }
}

/// HMAC-SHA256 (RFC 2104) over `sha2`; the only MAC the adapters need.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time string comparison (`secrets_match` / `hmac.compare_digest`).
pub fn secrets_match(provided: &str, expected: &str) -> bool {
    let (a, b) = (provided.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Current UNIX time in seconds.
pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn py_json_matches_python_dumps() {
        let v: Value = serde_json::from_str(r#"{"a": ["x", 1, true, null], "é": "ü\n"}"#).unwrap();
        assert_eq!(
            py_json(&v),
            r#"{"a": ["x", 1, true, null], "\u00e9": "\u00fc\n"}"#
        );
        assert_eq!(
            py_json_with(&v, Some(2), false),
            "{\n  \"a\": [\n    \"x\",\n    1,\n    true,\n    null\n  ],\n  \"é\": \"ü\\n\"\n}"
        );
    }

    #[test]
    fn python_float_display() {
        assert_eq!(py_float(30.0), "30.0");
        assert_eq!(py_float(2.5), "2.5");
    }

    #[test]
    fn csv_set_decodes_json_list_literal() {
        let v = Value::String(r#"["1", " 2 "]"#.into());
        assert_eq!(
            csv_set(Some(&v)).into_iter().collect::<Vec<_>>(),
            vec!["1", "2"]
        );
        let v = Value::String("a, b,,".into());
        assert_eq!(csv_set(Some(&v)).len(), 2);
    }
}
