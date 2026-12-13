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
            Some(Value::String(s)) => hermes_core::truthy_str(&s),
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
            _ => default,
        }
    }

    /// Comma/list allowlist (`_extra_str_set`; a JSON list literal in env is decoded).
    pub fn str_set(&self, key: &str, env: &str) -> BTreeSet<String> {
        csv_set(self.raw(key, env).as_ref())
    }
}

/// A CSV string, a JSON list literal, or a YAML list → trimmed non-empty strings.
pub fn csv_set(v: Option<&Value>) -> BTreeSet<String> {
    match v {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(hermes_core::pyjson::py_str)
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
        Some(other) => csv_set(Some(&Value::String(hermes_core::pyjson::py_str(other)))),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hermes_core::hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn py_json_matches_python_dumps() {
        let v: Value = serde_json::from_str(r#"{"a": ["x", 1, true, null], "é": "ü\n"}"#).unwrap();
        assert_eq!(
            hermes_core::pyjson::dumps(&v, hermes_core::pyjson::Style::DEFAULT),
            r#"{"a": ["x", 1, true, null], "\u00e9": "\u00fc\n"}"#
        );
        assert_eq!(
            hermes_core::pyjson::dumps(&v, hermes_core::pyjson::Style::UNICODE.indent(2)),
            "{\n  \"a\": [\n    \"x\",\n    1,\n    true,\n    null\n  ],\n  \"é\": \"ü\\n\"\n}"
        );
    }

    #[test]
    fn python_float_display() {
        assert_eq!(hermes_core::pyjson::py_float(30.0), "30.0");
        assert_eq!(hermes_core::pyjson::py_float(2.5), "2.5");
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
