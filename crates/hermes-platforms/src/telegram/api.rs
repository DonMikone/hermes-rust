//! Raw Telegram Bot API client (`https://api.telegram.org/bot<token>/<method>`), no framework.

use serde_json::{Value, json};
use std::time::Duration;

/// A Bot API failure, worded so the shared send-error classifier reads it like upstream's PTB text.
#[derive(Debug, Clone)]
pub enum TgError {
    /// `{"ok": false}` answer: `error_code`, `description`, `parameters.retry_after`.
    Api {
        code: i64,
        description: String,
        retry_after: Option<f64>,
    },
    /// The request never reached Telegram (connect/DNS failure): safe to resend.
    Network(String),
    /// The request left but no answer came back: it may be in the chat.
    Timeout,
}

impl std::fmt::Display for TgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TgError::Api {
                description,
                retry_after: Some(r),
                ..
            } if description.is_empty() => {
                write!(f, "Flood control exceeded. Retry in {r} seconds")
            }
            TgError::Api { description, .. } => f.write_str(description),
            TgError::Network(e) => write!(f, "Network error: {e}"),
            TgError::Timeout => f.write_str("Timed out"),
        }
    }
}

impl TgError {
    pub fn retry_after(&self) -> Option<f64> {
        match self {
            TgError::Api { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
    pub fn code(&self) -> Option<i64> {
        match self {
            TgError::Api { code, .. } => Some(*code),
            _ => None,
        }
    }
    pub fn is_bad_request(&self) -> bool {
        self.code() == Some(400)
    }
    pub fn lower(&self) -> String {
        self.to_string().to_lowercase()
    }
    /// "retry after" in the wording or a `retry_after` parameter (upstream's flood test).
    pub fn is_flood(&self) -> bool {
        self.retry_after().is_some() || self.lower().contains("retry after")
    }
    /// Upstream `is_entity_parse_error`: Telegram refused the formatting.
    pub fn is_entity_parse(&self) -> bool {
        let l = self.lower();
        matches!(self, TgError::Api { code: 400, .. })
            && ["parse", "markdown", "html", "entit"]
                .iter()
                .any(|m| l.contains(m))
    }
}

/// Bot API endpoint pair (`bot_api_urls`): a bare server URL gets `/bot` and `/file/bot`.
pub fn bot_api_urls(base_url: Option<&str>, base_file_url: Option<&str>) -> (String, String) {
    fn norm(url: &str, suffix: &str) -> String {
        let url = url.trim();
        let path = url.split_once("://").map_or(url, |x| x.1);
        let path = path.find('/').map_or("", |i| &path[i..]);
        if path.is_empty() || path == "/" {
            format!("{}{suffix}", url.trim_end_matches('/'))
        } else {
            url.to_string()
        }
    }
    match base_url.filter(|b| !b.trim().is_empty()) {
        None => (
            "https://api.telegram.org/bot".into(),
            "https://api.telegram.org/file/bot".into(),
        ),
        Some(b) => (
            norm(b, "/bot"),
            norm(
                base_file_url.filter(|f| !f.trim().is_empty()).unwrap_or(b),
                "/file/bot",
            ),
        ),
    }
}

#[derive(Clone)]
pub struct BotApi {
    http: reqwest::Client,
    /// `<base>/bot<token>` (or a `{token}` template as written).
    base: String,
    file_base: String,
    local_mode: bool,
}

fn with_token(url: &str, token: &str) -> String {
    if url.contains("{token}") {
        url.replace("{token}", token)
    } else {
        format!("{url}{token}")
    }
}

impl BotApi {
    pub fn new(
        http: reqwest::Client,
        base_url: &str,
        base_file_url: &str,
        token: &str,
        local_mode: bool,
    ) -> Self {
        BotApi {
            http,
            base: with_token(base_url, token),
            file_base: with_token(base_file_url, token),
            local_mode,
        }
    }

    async fn parse(resp: Result<reqwest::Response, reqwest::Error>) -> Result<Value, TgError> {
        let resp = resp.map_err(|e| {
            if e.is_connect() {
                TgError::Network(e.to_string())
            } else {
                TgError::Timeout
            }
        })?;
        let status = resp.status().as_u16();
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) if status >= 500 => return Err(TgError::Timeout),
            Err(e) => {
                return Err(TgError::Api {
                    code: status as i64,
                    description: e.to_string(),
                    retry_after: None,
                });
            }
        };
        if body.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(body.get("result").cloned().unwrap_or(Value::Null));
        }
        let code = body
            .get("error_code")
            .and_then(Value::as_i64)
            .unwrap_or(status as i64);
        let description = body
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let retry_after = body
            .pointer("/parameters/retry_after")
            .and_then(Value::as_f64);
        Err(TgError::Api {
            code,
            description,
            retry_after,
        })
    }

    /// JSON call with a per-request deadline.
    pub async fn call(
        &self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, TgError> {
        let req = self
            .http
            .post(format!("{}/{method}", self.base))
            .json(params)
            .timeout(timeout);
        Self::parse(req.send().await).await
    }

    /// Multipart call (file uploads).
    pub async fn call_form(
        &self,
        method: &str,
        form: reqwest::multipart::Form,
        timeout: Duration,
    ) -> Result<Value, TgError> {
        let req = self
            .http
            .post(format!("{}/{method}", self.base))
            .multipart(form)
            .timeout(timeout);
        Self::parse(req.send().await).await
    }

    /// `getFile` + download (a `--local` server returns an absolute path read from disk).
    pub async fn download_file(&self, file_id: &str) -> Result<(String, Vec<u8>), TgError> {
        let file = self
            .call(
                "getFile",
                &json!({"file_id": file_id}),
                Duration::from_secs(30),
            )
            .await?;
        let path = file
            .get("file_path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if self.local_mode && path.starts_with('/') {
            let bytes = tokio::fs::read(&path)
                .await
                .map_err(|e| TgError::Network(e.to_string()))?;
            return Ok((path, bytes));
        }
        let resp = self
            .http
            .get(format!("{}/{path}", self.file_base))
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    TgError::Network(e.to_string())
                } else {
                    TgError::Timeout
                }
            })?;
        if !resp.status().is_success() {
            return Err(TgError::Api {
                code: resp.status().as_u16() as i64,
                description: format!("file download failed: {}", resp.status()),
                retry_after: None,
            });
        }
        let bytes = resp.bytes().await.map_err(|_| TgError::Timeout)?;
        Ok((path, bytes.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_base_url_gets_bot_paths_and_custom_paths_stay() {
        assert_eq!(
            bot_api_urls(Some("http://127.0.0.1:8081/"), None),
            (
                "http://127.0.0.1:8081/bot".into(),
                "http://127.0.0.1:8081/file/bot".into()
            )
        );
        assert_eq!(
            bot_api_urls(Some("https://proxy/telegram/"), None).0,
            "https://proxy/telegram/"
        );
        assert_eq!(bot_api_urls(None, None).0, "https://api.telegram.org/bot");
    }
}
