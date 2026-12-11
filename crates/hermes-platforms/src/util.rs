//! Small shared helpers: config/env readers with upstream precedence, Python number display,
//! the injectable sleep used by retry paths, the adapter stop signal, interaction hand-off and
//! per-key update lanes.

use hermes_gateway::config::{GatewayConfig, PlatformConfig};
use hermes_gateway::platform::{Inbound, InboundSink, Interaction, InteractionReply};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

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
            if t.starts_with('[')
                && let Ok(Value::Array(a)) = serde_json::from_str::<Value>(t)
            {
                return csv_set(Some(&Value::Array(a)));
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

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    use hmac::{KeyInit, Mac};
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC takes any key");
    mac.update(data);
    mac.finalize().into_bytes().into()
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

/// `v` with every object's keys sorted (Python `sort_keys=True`).
pub(crate) fn sort_keys(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sort_keys(&o[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_keys).collect()),
        other => other.clone(),
    }
}

/// Prompt ids start at a random point so a card left from before a restart never answers a new one.
pub(crate) fn seed_prompt_id() -> u64 {
    (uuid::Uuid::new_v4().as_u128() % 1_000_000_000_000) as u64 + 1
}

/// Hand an interaction to the gateway and wait for its verdict (no sink / dropped sender = 0).
pub(crate) async fn interact(sink: Option<InboundSink>, i: Interaction) -> InteractionReply {
    let Some(sink) = sink else {
        return InteractionReply::default();
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if sink.send(Inbound::Interaction(i, tx)).is_err() {
        return InteractionReply::default();
    }
    rx.await.unwrap_or_default()
}

/// Per-key FIFO lanes: one key's items run in arrival order, keys run concurrently.
pub(crate) struct Lanes<K>(Mutex<HashMap<K, UnboundedSender<Value>>>);

impl<K: Hash + Eq + Clone + Send + 'static> Lanes<K> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Lanes(Mutex::new(HashMap::new())))
    }

    /// Queue `item` on `key`'s lane, starting a worker that runs `run` per item when idle.
    pub(crate) fn push<F, Fut>(self: &Arc<Self>, key: K, item: Value, run: F)
    where
        F: Fn(Value) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let mut lanes = self.0.lock().unwrap();
        let item = match lanes.get(&key) {
            Some(tx) => match tx.send(item) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => item,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(item);
        lanes.insert(key.clone(), tx);
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let next = match rx.try_recv() {
                    Ok(v) => v,
                    Err(_) => {
                        // Idle: retire the lane unless a sender raced a new item in.
                        let mut lanes = me.0.lock().unwrap();
                        match rx.try_recv() {
                            Ok(v) => {
                                drop(lanes);
                                v
                            }
                            Err(_) => {
                                lanes.remove(&key);
                                return;
                            }
                        }
                    }
                };
                run(next).await;
            }
        });
    }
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
