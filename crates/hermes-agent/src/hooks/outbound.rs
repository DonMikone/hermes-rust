//! Outbound webhooks (`hooks.outbound`, `agent/outbound_webhooks.py`): notify-only POSTs of hook
//! events through a bounded queue and one worker, HMAC-SHA256 signed when a secret is configured.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::consent::utc_now_iso;
use super::payload::Payload;
use super::spec::{ToolMatcher, py_int};
use super::{TOOL_EVENTS, VALID_HOOKS};
use hermes_core::pyjson::{Style, to_string};

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 10;
pub const MAX_TIMEOUT_SECONDS: i64 = 60;
pub const MAX_DELIVERY_ATTEMPTS: u32 = 2;
pub const RETRY_BACKOFF_SECONDS: f64 = 1.0;
pub const QUEUE_MAX_SIZE: usize = 256;

/// One validated `hooks.outbound[i]` entry.
#[derive(Debug, Clone)]
pub struct WebhookTarget {
    pub url: String,
    pub events: Vec<String>,
    pub name: String,
    pub secret: Option<String>,
    pub matcher: ToolMatcher,
    pub timeout: u64,
}

impl WebhookTarget {
    /// `name or url`.
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.url
        } else {
            &self.name
        }
    }
}

/// Parse `hooks.outbound` without registering anything.
pub fn iter_configured_targets(tree: &Value) -> Vec<WebhookTarget> {
    let Some(raw) = tree
        .get("hooks")
        .filter(|h| h.is_object())
        .and_then(|h| h.get("outbound"))
    else {
        return Vec::new();
    };
    match raw {
        Value::Null => Vec::new(),
        Value::Array(list) => list
            .iter()
            .enumerate()
            .filter_map(|(i, e)| parse_single_target(i, e))
            .collect(),
        _ => {
            warn!(
                "hooks.outbound must be a list of webhook targets; got {}",
                py_type(raw)
            );
            Vec::new()
        }
    }
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// One target; malformed → warn and `None`.
pub fn parse_single_target(index: usize, raw: &Value) -> Option<WebhookTarget> {
    let p = format!("hooks.outbound[{index}]");
    let Value::Object(raw) = raw else {
        warn!(
            "{p} must be a mapping with 'url' and 'events' keys; got {}",
            py_type(raw)
        );
        return None;
    };
    let url = match raw.get("url") {
        Some(Value::String(u)) if !u.trim().is_empty() => u.trim(),
        _ => {
            warn!("{p} is missing a non-empty 'url'");
            return None;
        }
    };
    let lower = url.to_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        warn!("{p}.url must be http(s); got {url:?} — skipped");
        return None;
    }
    if lower.starts_with("http://") {
        warn!(
            "{p}.url uses plain http:// — payloads (including tool inputs) travel unencrypted. Prefer https."
        );
    }
    let valid_list = VALID_HOOKS.join(", ");
    let events_raw = match raw.get("events") {
        Some(Value::Array(e)) if !e.is_empty() => e,
        _ => {
            warn!("{p} needs a non-empty 'events' list (valid: {valid_list})");
            return None;
        }
    };
    let mut events = Vec::new();
    for ev in events_raw {
        match ev.as_str().filter(|e| VALID_HOOKS.contains(e)) {
            Some(e) => events.push(e.to_owned()),
            None => warn!(
                "{p}: unknown event {} ignored (valid: {valid_list})",
                hermes_core::pyjson::py_repr(ev)
            ),
        }
    }
    if events.is_empty() {
        warn!("{p} has no valid events — skipped");
        return None;
    }
    let mut matcher = match raw.get("matcher") {
        None | Some(Value::Null) => None,
        Some(Value::String(m)) => Some(m.as_str()),
        Some(_) => {
            warn!("{p}.matcher must be a string regex; ignoring");
            None
        }
    };
    if let Some(m) = matcher
        && !events.iter().any(|e| TOOL_EVENTS.contains(&e.as_str()))
    {
        warn!(
            "{p}.matcher={m:?} will be ignored — matcher is only honored for pre_tool_call / post_tool_call."
        );
        matcher = None;
    }
    let timeout = match raw.get("timeout") {
        None => DEFAULT_TIMEOUT_SECONDS as i64,
        Some(v) => py_int(v).unwrap_or_else(|| {
            warn!(
                "{p}.timeout must be an int (got {}); using default {DEFAULT_TIMEOUT_SECONDS}s",
                hermes_core::pyjson::py_repr(v)
            );
            DEFAULT_TIMEOUT_SECONDS as i64
        }),
    };
    // `secret_env` (env var name, preferred) wins over inline `secret`.
    // ponytail: process env only; per-profile secret scopes arrive with gateway multiplexing.
    let secret = match raw.get("secret_env") {
        Some(Value::String(env)) if !env.trim().is_empty() => {
            let s = std::env::var(env.trim()).ok().filter(|s| !s.is_empty());
            if s.is_none() {
                warn!(
                    "{p}.secret_env={:?} is not set in the environment — deliveries will be UNSIGNED",
                    env.trim()
                );
            }
            s
        }
        _ => raw
            .get("secret")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    Some(WebhookTarget {
        url: url.to_owned(),
        events,
        name: raw
            .get("name")
            .and_then(Value::as_str)
            .map(|n| n.trim().to_owned())
            .unwrap_or_default(),
        secret,
        matcher: ToolMatcher::new(matcher, "outbound webhook"),
        timeout: timeout.clamp(1, MAX_TIMEOUT_SECONDS) as u64,
    })
}

/// HMAC-SHA256 hex digest.
pub fn hmac_sha256_hex(key: &[u8], body: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |b: u8| k.map(|x| x ^ b);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(body)
        .finalize();
    let outer = Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize();
    hermes_core::hex(&outer)
}

/// One queued POST.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub url: String,
    pub label: String,
    pub event: String,
    pub body: Vec<u8>,
    pub headers: Vec<(&'static str, String)>,
    pub timeout: u64,
}

/// Body + headers for one event (`_serialize_payload` + `_build_delivery`).
pub fn build_delivery(
    event: &str,
    target: &WebhookTarget,
    kwargs: &Map<String, Value>,
    profile: &str,
    cwd: &str,
) -> Delivery {
    let delivery_id = uuid::Uuid::new_v4().simple().to_string();
    let ts = utc_now_iso();
    let body = to_string(
        &Payload {
            event,
            kwargs,
            profile,
            cwd,
            delivery: Some((&delivery_id, &ts)),
        },
        Style::UNICODE,
    )
    .into_bytes();
    let mut headers = vec![
        ("Content-Type", "application/json".to_owned()),
        ("User-Agent", "Hermes-Agent-Outbound-Webhook".to_owned()),
        ("X-Hermes-Event", event.to_owned()),
        ("X-Hermes-Delivery", delivery_id),
    ];
    if let Some(secret) = &target.secret {
        headers.push((
            "X-Hermes-Signature-256",
            format!("sha256={}", hmac_sha256_hex(secret.as_bytes(), &body)),
        ));
    }
    Delivery {
        url: target.url.clone(),
        label: target.label().to_owned(),
        event: event.to_owned(),
        body,
        headers,
        timeout: target.timeout,
    }
}

/// The bounded delivery queue and its lazily started worker.
pub struct Outbound {
    tx: std::sync::Mutex<Option<mpsc::Sender<Delivery>>>,
    pending: Arc<AtomicUsize>,
}

impl Default for Outbound {
    fn default() -> Self {
        Self {
            tx: std::sync::Mutex::new(None),
            pending: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Outbound {
    /// Enqueue without blocking; a full queue drops the delivery with a warning.
    pub fn enqueue(&self, d: Delivery) {
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        // (Re)start the worker when none runs, e.g. after its runtime shut down.
        if guard.as_ref().is_none_or(mpsc::Sender::is_closed) {
            let (tx, rx) = mpsc::channel(QUEUE_MAX_SIZE);
            tokio::spawn(worker(rx, self.pending.clone()));
            *guard = Some(tx);
        }
        let tx = guard.as_ref().expect("set above");
        self.pending.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = tx.try_send(d) {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            let d = match e {
                mpsc::error::TrySendError::Full(d) | mpsc::error::TrySendError::Closed(d) => d,
            };
            warn!(
                "outbound webhook queue full ({QUEUE_MAX_SIZE} pending) — dropping {} event for {}",
                d.event, d.label
            );
        }
    }

    /// Wait until every queued delivery finished (or `timeout`); true if drained.
    pub async fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.pending.load(Ordering::SeqCst) == 0 {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn worker(mut rx: mpsc::Receiver<Delivery>, pending: Arc<AtomicUsize>) {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("static reqwest config");
    while let Some(d) = rx.recv().await {
        deliver(&client, &d).await;
        pending.fetch_sub(1, Ordering::SeqCst);
    }
}

/// POST with bounded retries: connection errors and 5xx retry; 4xx and 3xx are final.
pub async fn deliver(client: &reqwest::Client, d: &Delivery) {
    let (event, label) = (&d.event, &d.label);
    let mut last_error = String::new();
    for attempt in 1..=MAX_DELIVERY_ATTEMPTS {
        let mut req = client
            .post(&d.url)
            .timeout(Duration::from_secs(d.timeout))
            .body(d.body.clone());
        for (k, v) in &d.headers {
            req = req.header(*k, v);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if (200..300).contains(&status) {
                    debug!("outbound webhook delivered: {event} -> {label} (HTTP {status})");
                    return;
                }
                last_error = format!("HTTP {status}");
                if (300..400).contains(&status) {
                    let loc = resp
                        .headers()
                        .get("Location")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("?");
                    warn!(
                        "outbound webhook target redirected (event={event} target={label}): {last_error} -> {loc} \
                         — redirects are not followed; update the configured url"
                    );
                    return;
                }
                if (400..500).contains(&status) {
                    warn!(
                        "outbound webhook rejected (event={event} target={label}): {last_error} — not retrying"
                    );
                    return;
                }
            }
            Err(e) => last_error = e.to_string(),
        }
        if attempt < MAX_DELIVERY_ATTEMPTS {
            tokio::time::sleep(Duration::from_secs_f64(
                RETRY_BACKOFF_SECONDS * f64::from(attempt),
            ))
            .await;
        }
    }
    warn!(
        "outbound webhook delivery failed after {MAX_DELIVERY_ATTEMPTS} attempt(s) (event={event} target={label}): {last_error}"
    );
}
