//! Discord REST v10 client: bot auth, 429 handling, discord.py-shaped error text.

use crate::util::SleepFn;
use serde_json::{Map, Value};
use std::time::Duration;

/// Longest server `retry_after` slept inline before a request fails (discord.py's
/// `max_ratelimit_timeout`, as upstream sets for command sync).
const MAX_RATELIMIT_SLEEP: f64 = 30.0;

/// discord.py `HTTPException` text: `"{status} {reason} (error code: {code}): {message}"`.
#[derive(Debug, Clone)]
pub struct DiscordError {
    pub status: u16,
    pub code: i64,
    pub message: String,
    pub retry_after: Option<f64>,
}

impl DiscordError {
    fn transport(e: &reqwest::Error) -> Self {
        DiscordError {
            status: 0,
            code: 0,
            message: format!("ConnectError: {e}"),
            retry_after: None,
        }
    }
    /// Connection-shaped failure (`_is_discord_transport_error`).
    pub fn is_transport(&self) -> bool {
        self.status == 0
    }
    pub fn is_rate_limit(&self) -> bool {
        self.status == 429
    }
    pub fn is_unknown_interaction(&self) -> bool {
        self.code == 10062
            || (self.status == 404 && self.message.to_lowercase().contains("unknown interaction"))
    }
}

impl std::fmt::Display for DiscordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 0 {
            return f.write_str(&self.message);
        }
        let reason = reqwest::StatusCode::from_u16(self.status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("");
        write!(f, "{} {} (error code: {})", self.status, reason, self.code)?;
        if !self.message.is_empty() {
            write!(f, ": {}", self.message)?;
        }
        Ok(())
    }
}

/// Flatten Discord's nested `errors` object like discord.py (`In content: Must be …`).
fn flatten_errors(v: &Value, key: &str, out: &mut Vec<String>) {
    let Some(obj) = v.as_object() else { return };
    if let Some(errs) = obj.get("_errors").and_then(Value::as_array) {
        let msgs: Vec<&str> = errs
            .iter()
            .filter_map(|e| e.get("message").and_then(Value::as_str))
            .collect();
        out.push(format!("In {key}: {}", msgs.join(" ")));
        return;
    }
    for (k, child) in obj {
        let next = if key.is_empty() {
            k.clone()
        } else {
            format!("{key}.{k}")
        };
        flatten_errors(child, &next, out);
    }
}

#[derive(Clone)]
pub struct Rest {
    pub http: reqwest::Client,
    pub base: String,
    auth: String,
    sleep: SleepFn,
}

impl Rest {
    pub fn new(base: &str, token: &str, sleep: SleepFn) -> Self {
        Rest {
            http: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_string(),
            auth: format!("Bot {token}"),
            sleep,
        }
    }

    async fn parse(resp: reqwest::Response) -> Result<Value, DiscordError> {
        let status = resp.status().as_u16();
        let reset_after = resp
            .headers()
            .get("X-RateLimit-Reset-After")
            .or_else(|| resp.headers().get("Retry-After"))
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<f64>().ok());
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let code = body.get("code").and_then(Value::as_i64).unwrap_or(0);
        let mut message = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(errors) = body.get("errors") {
            let mut lines = Vec::new();
            flatten_errors(errors, "", &mut lines);
            if !lines.is_empty() {
                message = format!("{message}\n{}", lines.join("\n"));
            }
        }
        let retry_after = body
            .get("retry_after")
            .and_then(Value::as_f64)
            .or(reset_after)
            .map(|r| r.max(0.0));
        Err(DiscordError {
            status,
            code,
            message,
            retry_after,
        })
    }

    /// One JSON request; 429s are slept and retried while the wait stays under the cap.
    pub async fn req(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, DiscordError> {
        let mut attempts = 0;
        loop {
            let mut rb = self
                .http
                .request(method.clone(), format!("{}{path}", self.base))
                .header("Authorization", &self.auth)
                .timeout(Duration::from_secs(30));
            if let Some(b) = body {
                rb = rb.json(b);
            }
            let resp = rb.send().await.map_err(|e| DiscordError::transport(&e))?;
            match Self::parse(resp).await {
                Err(e)
                    if e.is_rate_limit()
                        && attempts < 3
                        && e.retry_after.unwrap_or(1.0) <= MAX_RATELIMIT_SLEEP =>
                {
                    attempts += 1;
                    (self.sleep)(Duration::from_secs_f64(e.retry_after.unwrap_or(1.0))).await;
                }
                other => return other,
            }
        }
    }

    pub async fn get(&self, path: &str) -> Result<Value, DiscordError> {
        self.req(reqwest::Method::GET, path, None).await
    }
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, DiscordError> {
        self.req(reqwest::Method::POST, path, Some(body)).await
    }
    pub async fn patch(&self, path: &str, body: &Value) -> Result<Value, DiscordError> {
        self.req(reqwest::Method::PATCH, path, Some(body)).await
    }
    pub async fn put(&self, path: &str, body: Option<&Value>) -> Result<Value, DiscordError> {
        self.req(reqwest::Method::PUT, path, body).await
    }
    pub async fn delete(&self, path: &str) -> Result<Value, DiscordError> {
        self.req(reqwest::Method::DELETE, path, None).await
    }

    /// `payload_json` + `files[n]` multipart (attachments).
    pub async fn post_files(
        &self,
        path: &str,
        payload: &Map<String, Value>,
        files: &[(String, Vec<u8>)],
    ) -> Result<Value, DiscordError> {
        let mut form = reqwest::multipart::Form::new()
            .text("payload_json", Value::Object(payload.clone()).to_string());
        for (i, (name, bytes)) in files.iter().enumerate() {
            form = form.part(
                format!("files[{i}]"),
                reqwest::multipart::Part::bytes(bytes.clone()).file_name(name.clone()),
            );
        }
        let resp = self
            .http
            .post(format!("{}{path}", self.base))
            .header("Authorization", &self.auth)
            .multipart(form)
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .map_err(|e| DiscordError::transport(&e))?;
        Self::parse(resp).await
    }

    /// Download an attachment URL (CDN; no auth header).
    pub async fn download(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        if max_bytes > 0 && resp.content_length().is_some_and(|l| l > max_bytes) {
            return Err(format!("attachment exceeds {max_bytes} bytes"));
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        if max_bytes > 0 && bytes.len() as u64 > max_bytes {
            return Err(format!("attachment exceeds {max_bytes} bytes"));
        }
        Ok(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_text_matches_discord_py_and_flattens_form_errors() {
        let mut lines = Vec::new();
        flatten_errors(
            &json!({"content": {"_errors": [{"code": "BASE_TYPE_MAX_LENGTH", "message": "Must be 2000 or fewer in length."}]}}),
            "",
            &mut lines,
        );
        let e = DiscordError {
            status: 400,
            code: 50035,
            message: format!("Invalid Form Body\n{}", lines.join("\n")),
            retry_after: None,
        };
        assert_eq!(
            e.to_string(),
            "400 Bad Request (error code: 50035): Invalid Form Body\nIn content: Must be 2000 or fewer in length."
        );
    }
}
