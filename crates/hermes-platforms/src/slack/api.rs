//! Slack Web API client (the `slack_sdk` `AsyncWebClient` calls the adapter makes): one form-encoded
//! POST per method, Bearer auth, `ok:false` → [`SlackError`], 429 slept and retried while the
//! server's `Retry-After` stays under the cap.

use crate::util::SleepFn;
use serde_json::Value;
use std::time::Duration;

pub const DEFAULT_API_BASE: &str = "https://slack.com/api";
/// Longest `Retry-After` slept inline (same rule as the Discord client's `MAX_RATELIMIT_SLEEP`).
const MAX_RATELIMIT_SLEEP: u64 = 30;
const MAX_ATTEMPTS: usize = 3;

/// A failed call: `error` is Slack's error code (`channel_not_found`, `ratelimited`, …); `status` 0
/// means the request never got an HTTP answer (connection error, timeout).
#[derive(Debug, Clone, Default)]
pub struct SlackError {
    pub error: String,
    pub status: u16,
    pub retry_after: Option<u64>,
    /// The response body (`needed`/`provided` of a `missing_scope`), `Null` for transport errors.
    pub body: Value,
}

impl SlackError {
    fn transport(e: impl std::fmt::Display) -> Self {
        SlackError {
            error: format!("ConnectionError: {e}"),
            ..Default::default()
        }
    }

    /// No HTTP answer at all (`_is_transient_transport_error`).
    pub fn is_transport(&self) -> bool {
        self.status == 0
    }
}

impl std::fmt::Display for SlackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 0 || self.status == 200 {
            f.write_str(&self.error)
        } else {
            write!(f, "{} (status: {})", self.error, self.status)
        }
    }
}

/// `User-Agent` (`hermes_user_agent("HermesAgent")`, then the client).
fn user_agent() -> String {
    format!("HermesAgent/{} hermes-rs", env!("CARGO_PKG_VERSION"))
}

/// One form value, as slack_sdk sends it: bools as `1`/`0`, nested values as JSON strings.
fn form_value(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "1" } else { "0" }.into()),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

#[derive(Clone)]
pub struct Api {
    pub base: String,
    pub http: reqwest::Client,
    sleep: SleepFn,
}

impl Api {
    pub fn new(base: &str, sleep: SleepFn) -> Self {
        Api {
            base: base.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .user_agent(user_agent())
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            sleep,
        }
    }

    /// `POST {base}/{method}` with `params` (an object) form-encoded.
    pub async fn call(
        &self,
        token: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, SlackError> {
        let form: Vec<(String, String)> = params
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| form_value(v).map(|s| (k.clone(), s)))
            .collect();
        let url = format!("{}/{method}", self.base);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let resp = self
                .http
                .post(&url)
                .bearer_auth(token)
                .form(&form)
                .send()
                .await
                .map_err(|e| SlackError::transport(e.without_url()))?;
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            if status == 429 {
                let wait = retry_after.unwrap_or(1);
                if attempt < MAX_ATTEMPTS && wait <= MAX_RATELIMIT_SLEEP {
                    (self.sleep)(Duration::from_secs(wait)).await;
                    continue;
                }
                return Err(SlackError {
                    error: "ratelimited".into(),
                    status,
                    retry_after: Some(wait),
                    body,
                });
            }
            if body.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(body);
            }
            let error = body
                .get("error")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("http_{status}"));
            return Err(SlackError {
                error,
                status,
                retry_after,
                body,
            });
        }
    }

    /// Raw byte POST to a `files.getUploadURLExternal` upload URL (`_upload_file`).
    pub async fn post_bytes(&self, url: &str, data: Vec<u8>) -> Result<(), SlackError> {
        let resp = self
            .http
            .post(url)
            .body(data)
            .send()
            .await
            .map_err(|e| SlackError::transport(e.without_url()))?;
        let status = resp.status().as_u16();
        if status >= 400 {
            return Err(SlackError {
                error: format!("upload failed with HTTP {status}"),
                status,
                ..Default::default()
            });
        }
        Ok(())
    }
}
