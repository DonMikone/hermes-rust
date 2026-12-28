//! Mattermost REST v4 client (`_api`, `_upload_file`, the attachment GET): bearer auth, 30 s
//! timeouts (PUT relies on the client default, as upstream), `..` path guard.

use reqwest::Method;
use serde_json::Value;
use std::time::Duration;
use tracing::error;

/// A failed call: HTTP status (0 = transport/guard) and the response body or error text.
#[derive(Debug, Clone)]
pub struct MmError {
    pub status: u16,
    pub body: String,
}

impl std::fmt::Display for MmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.body)
    }
}

#[derive(Clone)]
pub struct Rest {
    base: String,
    token: String,
    http: reqwest::Client,
}

impl Rest {
    /// `base` is the server URL; a trailing `/` is dropped.
    pub fn new(base: &str, token: &str) -> Self {
        Rest {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http: reqwest::Client::new(),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn auth(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// `{method} /api/v4/{path}`; status >= 400 and network errors are logged and returned.
    async fn api(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Value>,
    ) -> Result<Value, MmError> {
        if path.contains("..") {
            error!("MM API path traversal blocked: {path}");
            return Err(MmError {
                status: 0,
                body: String::new(),
            });
        }
        let url = format!("{}/api/v4/{}", self.base, path.trim_start_matches('/'));
        let mut rb = self
            .http
            .request(method.clone(), url)
            .header("Authorization", self.auth());
        if let Some(p) = payload {
            rb = rb.json(p);
        }
        if method != Method::PUT {
            rb = rb.timeout(Duration::from_secs(30));
        }
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => {
                error!("MM API {method} {path} network error: {e}");
                return Err(MmError {
                    status: 0,
                    body: e.to_string(),
                });
            }
        };
        let status = resp.status().as_u16();
        if status >= 400 {
            let body = resp.text().await.unwrap_or_default();
            error!(
                "MM API {method} {path} → {status}: {}",
                body.chars().take(200).collect::<String>()
            );
            return Err(MmError { status, body });
        }
        Ok(resp.json().await.unwrap_or(Value::Null))
    }

    pub async fn get(&self, path: &str) -> Result<Value, MmError> {
        self.api(Method::GET, path, None).await
    }
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, MmError> {
        self.api(Method::POST, path, Some(body)).await
    }
    pub async fn delete(&self, path: &str) -> Result<Value, MmError> {
        self.api(Method::DELETE, path, None).await
    }
    pub async fn put(&self, path: &str, body: &Value) -> Result<Value, MmError> {
        self.api(Method::PUT, path, Some(body)).await
    }

    /// Multipart `POST files` → the first `file_infos[].id`, or `None` on failure.
    pub async fn upload(
        &self,
        channel_id: &str,
        bytes: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> Option<String> {
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str(mime)
            .ok()?;
        let form = reqwest::multipart::Form::new()
            .text("channel_id", channel_id.to_string())
            .part("files", part);
        let resp = self
            .http
            .post(format!("{}/api/v4/files", self.base))
            .header("Authorization", self.auth())
            .multipart(form)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .ok()?;
        let status = resp.status().as_u16();
        if status >= 400 {
            let body = resp.text().await.unwrap_or_default();
            error!(
                "MM file upload → {status}: {}",
                body.chars().take(200).collect::<String>()
            );
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        v.pointer("/file_infos/0/id")
            .and_then(Value::as_str)
            .map(String::from)
    }

    /// `GET files/{id}` with the bearer header, capped at `max_bytes` (0 = no cap).
    pub async fn download(&self, file_id: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
        if file_id.contains("..") || file_id.contains('/') {
            return Err(format!("invalid file id: {file_id}"));
        }
        let mut resp = self
            .http
            .get(format!("{}/api/v4/files/{file_id}", self.base))
            .header("Authorization", self.auth())
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().as_u16() >= 400 {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let too_large = |size: u64| {
            format!("Inbound attachment payload is too large ({size} bytes > {max_bytes} bytes)")
        };
        if max_bytes > 0
            && let Some(l) = resp.content_length().filter(|l| *l > max_bytes)
        {
            return Err(too_large(l));
        }
        let mut body = Vec::new();
        while let Some(c) = resp.chunk().await.map_err(|e| e.to_string())? {
            body.extend_from_slice(&c);
            if max_bytes > 0 && body.len() as u64 > max_bytes {
                return Err(too_large(body.len() as u64));
            }
        }
        Ok(body)
    }
}
