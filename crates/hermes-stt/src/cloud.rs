//! Cloud STT backends (`speech/transcription/cloud.py`): OpenAI-shaped (openai, groq, deepinfra),
//! Mistral Voxtral, and the REST multipart backends (xAI, ElevenLabs).

use std::path::Path;
use std::time::Duration;

use reqwest::multipart::{Form, Part};
use serde_json::Value;

use crate::settings::*;

pub const USER_AGENT: &str = concat!("Hermes-Agent/", env!("CARGO_PKG_VERSION"));

/// Provider call inputs after hint resolution.
pub struct Request<'a> {
    pub stt: &'a Value,
    pub file: &'a Path,
    pub model: &'a str,
    pub language: Option<&'a str>,
    pub prompt: Option<&'a str>,
}

impl Request<'_> {
    /// The explicit language, else the configured hint for `provider`.
    fn language_for(&self, provider: &str, extra_keys: &[&str]) -> Option<String> {
        self.language
            .map(str::to_owned)
            .or_else(|| resolve_stt_language(self.stt, provider, extra_keys))
    }
}

/// `stt.<provider>.base_url` > `env` > `default`, trimmed and without a trailing `/`.
fn base_url(stt: &Value, provider: &str, env: &str, default: &str) -> String {
    cfg_str(section(stt, provider), "base_url")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| env_value(env))
        .unwrap_or_else(|| default.into())
        .trim()
        .trim_end_matches('/')
        .to_owned()
}

enum Failure {
    /// Already a complete message.
    Message(String),
    Io(std::io::Error),
    Http(reqwest::Error),
}

impl From<reqwest::Error> for Failure {
    fn from(e: reqwest::Error) -> Self {
        Failure::Http(e)
    }
}

fn client(timeout: Option<f64>) -> reqwest::Client {
    let mut b = reqwest::Client::builder().user_agent(USER_AGENT);
    // Negative = immediate timeout, infinite/NaN = none (httpx semantics), never a panic.
    if let Some(t) = timeout.and_then(|t| Duration::try_from_secs_f64(t.max(0.0)).ok()) {
        b = b.timeout(t);
    }
    b.build().expect("reqwest client")
}

async fn file_part(path: &Path) -> Result<Part, Failure> {
    let bytes = tokio::fs::read(path).await.map_err(Failure::Io)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Part::bytes(bytes).file_name(name))
}

fn io_message(e: &std::io::Error, file: &Path) -> Option<String> {
    (e.kind() == std::io::ErrorKind::PermissionDenied)
        .then(|| format!("Permission denied: {}", file.display()))
}

static ASR_TEXT_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?is)^\s*language\s+[\w.-]+(?:\s*<audio_language>[^<]*</audio_language>)?\s*<asr_text>\s*(?P<text>.*)",
    )
    .unwrap()
});

/// Voxtral-style `language xx <asr_text> ...` prefix stripper + text normalizer (`_extract_transcript_text`).
fn extract_text(body: &Value) -> Result<String, String> {
    let text = match body {
        Value::String(s) => s.trim().to_owned(),
        Value::Object(m) => match m.get("text") {
            Some(Value::String(s)) => s.trim().to_owned(),
            _ => {
                return Err(match m.get("error") {
                    Some(e) if py_truthy(e) => {
                        e.as_str().map_or_else(|| e.to_string(), str::to_owned)
                    }
                    _ => "Transcription response contained no text".into(),
                });
            }
        },
        other => other.to_string().trim().to_owned(),
    };
    Ok(ASR_TEXT_RE
        .captures(&text)
        .map_or(text.clone(), |c| c["text"].trim().to_owned()))
}

// ---- OpenAI SDK shape -----------------------------------------------------

enum SdkError {
    Status(u16, String),
    Connection(String),
    Other(Failure),
}

/// One `audio.transcriptions.create` call with the SDK's retry policy (`max_retries`).
async fn sdk_create(
    http: &reqwest::Client,
    api_key: &str,
    base_url: &str,
    file: &Path,
    fields: &[(&str, String)],
    max_retries: u32,
) -> Result<Value, SdkError> {
    let url = format!("{}/audio/transcriptions", base_url.trim_end_matches('/'));
    let mut attempt = 0;
    loop {
        let mut form = Form::new().part("file", file_part(file).await.map_err(SdkError::Other)?);
        for (k, v) in fields {
            form = form.text(k.to_string(), v.clone());
        }
        let res = http
            .post(&url)
            .bearer_auth(api_key)
            .multipart(form)
            .send()
            .await;
        let retryable = match &res {
            Ok(r) => matches!(r.status().as_u16(), 408 | 409 | 429) || r.status().is_server_error(),
            Err(_) => true,
        };
        if retryable && attempt < max_retries {
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
            continue;
        }
        let r = res.map_err(|e| {
            SdkError::Connection(if e.is_timeout() {
                "Request timed out.".into()
            } else {
                "Connection error.".into()
            })
        })?;
        let status = r.status().as_u16();
        let json_ct = r
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("json"));
        let body = r.text().await.map_err(|e| SdkError::Other(e.into()))?;
        if !(200..300).contains(&status) {
            return Err(SdkError::Status(status, body));
        }
        return Ok(if json_ct {
            serde_json::from_str(&body).unwrap_or(Value::String(body))
        } else {
            Value::String(body)
        });
    }
}

/// `_with_openai_client` error mapping around one SDK body.
fn sdk_error(e: SdkError, file: &Path, label: &str) -> SttResult {
    match e {
        SdkError::Connection(m) => SttResult::err(format!("Connection error: {m}")),
        // ponytail: SDK renders the body as a Python dict repr; we pass the raw body text.
        SdkError::Status(code, body) => {
            SttResult::err(format!("API error: Error code: {code} - {body}"))
        }
        SdkError::Other(Failure::Io(e)) => SttResult::err(
            io_message(&e, file).unwrap_or_else(|| format!("Transcription failed: {e}")),
        ),
        SdkError::Other(Failure::Message(m)) => SttResult::err(m),
        SdkError::Other(Failure::Http(e)) => {
            tracing::error!("{label} transcription failed: {e}");
            SttResult::err(format!("Transcription failed: {e}"))
        }
    }
}

fn openai_transport(stt: &Value) -> (f64, u32) {
    let cfg = section(stt, "openai");
    let timeout = cfg_f64(cfg, "timeout").unwrap_or(DEFAULT_STT_TIMEOUT);
    let retries = cfg_f64(cfg, "max_retries").map_or(1, |v| v.max(0.0) as u32);
    (timeout, retries)
}

fn sdk_prompt_fields(language: Option<&str>, prompt: Option<&str>) -> Vec<(&'static str, String)> {
    [("language", language), ("prompt", prompt)]
        .into_iter()
        .filter_map(|(k, v)| v.filter(|s| !s.is_empty()).map(|v| (k, v.to_owned())))
        .collect()
}

pub async fn transcribe_groq(r: &Request<'_>) -> SttResult {
    let Some(api_key) = env_value("GROQ_API_KEY") else {
        return SttResult::err("GROQ_API_KEY not set");
    };
    let mut model = r.model.to_owned();
    if OPENAI_MODELS.contains(&r.model) || RETIRED_GROQ_MODELS.contains(&r.model) {
        model = env_or("STT_GROQ_MODEL", "whisper-large-v3-turbo");
    }
    let language = r.language_for("groq", &[]);
    let mut fields = vec![("model", model), ("response_format", "text".to_owned())];
    fields.extend(sdk_prompt_fields(language.as_deref(), r.prompt));
    let (timeout, retries) = openai_transport(r.stt);
    let base = env_or("GROQ_BASE_URL", "https://api.groq.com/openai/v1");
    match sdk_create(
        &client(Some(timeout)),
        &api_key,
        &base,
        r.file,
        &fields,
        retries,
    )
    .await
    {
        Ok(v) => match extract_text(&v) {
            Ok(t) => SttResult::ok(t, "groq"),
            Err(m) => SttResult::err(m),
        },
        Err(e) => sdk_error(e, r.file, "Groq"),
    }
}

fn is_local_or_private_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .to_lowercase();
    if host == "localhost"
        || [".local", ".lan", ".internal"]
            .iter()
            .any(|s| host.ends_with(s))
    {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(a)) => a.is_private() || a.is_loopback() || a.is_link_local(),
        Ok(std::net::IpAddr::V6(a)) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => false,
    }
}

/// `(api_key, base_url)`: config key > keyless local base_url > `VOICE_TOOLS_OPENAI_KEY` > `OPENAI_API_KEY`.
// ponytail: managed Nous tool gateway is out of scope (PARITY), so the ladder ends at env keys.
pub fn resolve_openai_audio(stt: &Value) -> Result<(String, String), String> {
    // `read_selection("stt") == "nous"`: the managed gateway only, never the user's own key.
    // The Nous Tool Gateway is out of scope, so it is always unavailable here.
    let selected_nous = stt
        .get("use_gateway")
        .is_some_and(hermes_core::config::truthy)
        || ["provider", "backend", "cloud_provider"]
            .iter()
            .filter_map(|k| stt.get(*k).filter(|v| !v.is_null()))
            .map(hermes_core::config::py_display)
            .find(|p| !p.trim().is_empty())
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("nous"));
    if selected_nous {
        return Err("stt is configured to use nous (set via hermes tools), but the Nous Tool Gateway is not available (not entitled or unreachable). Run 'hermes tools' to change it.".into());
    }
    let cfg = section(stt, "openai");
    let key = cfg_str(cfg, "api_key").unwrap_or("").trim();
    let base = cfg_str(cfg, "base_url").unwrap_or("").trim();
    let default_base = env_or("STT_OPENAI_BASE_URL", "https://api.openai.com/v1");
    let base_or_default = if base.is_empty() {
        default_base
    } else {
        base.to_owned()
    };
    if !key.is_empty() {
        return Ok((key.to_owned(), base_or_default));
    }
    if !base.is_empty() && is_local_or_private_url(base) {
        return Ok(("not-needed".into(), base.to_owned()));
    }
    env_value("VOICE_TOOLS_OPENAI_KEY")
        .or_else(|| env_value("OPENAI_API_KEY"))
        .map(|k| (k, base_or_default))
        .ok_or_else(|| {
            "Neither stt.openai.api_key in config nor VOICE_TOOLS_OPENAI_KEY/OPENAI_API_KEY is set"
                .into()
        })
}

pub async fn transcribe_openai(
    r: &Request<'_>,
    creds: Option<(String, String)>,
    provider_label: &str,
) -> SttResult {
    let (api_key, base_url) = match creds {
        Some(c) => c,
        None => match resolve_openai_audio(r.stt) {
            Ok(c) => c,
            Err(m) => return SttResult::err(m),
        },
    };
    let language = r.language_for(provider_label, &[]);
    let mut model = r.model.to_owned();
    if provider_label == "openai"
        && (GROQ_MODELS.contains(&r.model) || RETIRED_GROQ_MODELS.contains(&r.model))
    {
        model = env_or("STT_OPENAI_MODEL", "whisper-1");
    }
    let mut fields = vec![(
        "response_format",
        if model == "whisper-1" { "text" } else { "json" }.to_owned(),
    )];
    if let Some(lang) = language.as_deref().filter(|s| !s.is_empty()) {
        // gpt-transcribe takes a `languages` list (SDK extra_body → multipart array field).
        fields.push(if model == "gpt-transcribe" {
            ("languages[]", lang.to_owned())
        } else {
            ("language", lang.to_owned())
        });
    }
    if let Some(p) = r.prompt.filter(|s| !s.is_empty()) {
        fields.push(("prompt", p.to_owned()));
    }
    fields.insert(0, ("model", model));
    let (timeout, retries) = openai_transport(r.stt);
    let http = client(Some(timeout));
    let first = sdk_create(&http, &api_key, &base_url, r.file, &fields, retries).await;
    let result = match first {
        Err(SdkError::Status(code, body)) => {
            let server = code >= 500;
            let lower = format!("Error code: {code} - {body}").to_lowercase();
            if !server
                && !["unsupported", "corrupted", "invalid file"]
                    .iter()
                    .any(|k| lower.contains(k))
            {
                Err(SdkError::Status(code, body))
            } else {
                let work = match tempfile::Builder::new().prefix("hermes-stt-").tempdir() {
                    Ok(w) => w,
                    Err(e) => return SttResult::err(format!("Transcription failed: {e}")),
                };
                match crate::audio::transcode_for_stt(r.file, work.path()).await {
                    Err(_) if server => Err(SdkError::Status(code, body)),
                    Err(m) => return SttResult::err(m),
                    Ok(converted) => {
                        sdk_create(&http, &api_key, &base_url, &converted, &fields, retries).await
                    }
                }
            }
        }
        other => other,
    };
    match result {
        Ok(v) => match extract_text(&v) {
            Ok(t) => SttResult::ok(t, provider_label),
            Err(m) => SttResult::err(m),
        },
        Err(e) => sdk_error(e, r.file, provider_label),
    }
}

pub async fn transcribe_mistral(r: &Request<'_>) -> SttResult {
    let Some(api_key) = env_value("MISTRAL_API_KEY") else {
        return SttResult::err("MISTRAL_API_KEY not set");
    };
    let language = r.language_for("mistral", &[]);
    let run = async {
        let mut form = Form::new()
            .text("model", r.model.to_owned())
            .part("file", file_part(r.file).await?);
        for (k, v) in sdk_prompt_fields(language.as_deref(), r.prompt) {
            form = form.text(k, v);
        }
        let resp = client(None)
            .post("https://api.mistral.ai/v1/audio/transcriptions")
            .bearer_auth(&api_key)
            .multipart(form)
            .send()
            .await?;
        if !resp.status().is_success() {
            // ponytail: upstream reports the SDK exception class name; HTTP failures raise `SDKError`.
            return Err(Failure::Message("SDKError".into()));
        }
        extract_text(&resp.json::<Value>().await?).map_err(Failure::Message)
    };
    match run.await {
        Ok(t) => SttResult::ok(t, "mistral"),
        Err(Failure::Io(e)) if io_message(&e, r.file).is_some() => {
            SttResult::err(io_message(&e, r.file).unwrap())
        }
        Err(Failure::Message(m)) if m != "SDKError" => SttResult::err(m),
        Err(f) => {
            let kind = match f {
                Failure::Message(m) => m,
                Failure::Io(_) => "OSError".into(),
                Failure::Http(_) => "ConnectError".into(),
            };
            SttResult::err(format!("Mistral transcription failed: {kind}"))
        }
    }
}

/// Shared multipart REST flow (`_rest_provider`).
async fn rest_provider(
    file: &Path,
    provider: &str,
    label: &str,
    req: reqwest::RequestBuilder,
    data: Vec<(&'static str, String)>,
    detail: fn(&Value) -> String,
    text: fn(&Value) -> Result<String, String>,
) -> SttResult {
    let run = async {
        let mut form = Form::new().part("file", file_part(file).await?);
        for (k, v) in data {
            form = form.text(k, v);
        }
        let resp = req.multipart(form).send().await?;
        let status = resp.status().as_u16();
        let body = resp.text().await?;
        if status != 200 {
            let d = serde_json::from_str::<Value>(&body)
                .ok()
                .map(|v| detail(&v))
                .filter(|d| !d.is_empty());
            let d = d.unwrap_or_else(|| body.chars().take(300).collect());
            return Ok(SttResult::err(format!(
                "{label} API error (HTTP {status}): {d}"
            )));
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| Failure::Message(e.to_string()))?;
        Ok(match text(&v) {
            Err(m) => SttResult::err(m),
            Ok(t) if t.is_empty() => SttResult {
                no_speech: true,
                ..SttResult::err(format!("{label} returned empty transcript"))
            },
            Ok(t) => SttResult::ok(t, provider),
        })
    };
    match run.await {
        Ok(r) => r,
        Err(Failure::Io(e)) => SttResult::err(
            io_message(&e, file).unwrap_or_else(|| format!("{label} transcription failed: {e}")),
        ),
        Err(Failure::Message(m)) => SttResult::err(format!("{label} transcription failed: {m}")),
        Err(Failure::Http(e)) => SttResult::err(format!("{label} transcription failed: {e}")),
    }
}

pub async fn transcribe_xai(r: &Request<'_>) -> SttResult {
    // ponytail: xAI OAuth credentials are out of scope (provider OAuth flows); API key only.
    let Some(api_key) = env_value("XAI_API_KEY") else {
        return SttResult::err(
            "No xAI credentials found. Configure xAI OAuth in `hermes model` or set XAI_API_KEY",
        );
    };
    let cfg = section(r.stt, "xai");
    let base = base_url(r.stt, "xai", "XAI_STT_BASE_URL", "https://api.x.ai/v1");
    let language = r.language_for("xai", &[]).unwrap_or_default();
    let mut data = vec![("model", normalize_xai_stt_model(r.model))];
    if !language.is_empty() {
        data.push(("language", language.clone()));
        if truthy(cfg.get("format"), true) {
            data.push(("format", "true".into()));
        }
    }
    if truthy(cfg.get("diarize"), false) {
        data.push(("diarize", "true".into()));
    }
    let req = client(Some(120.0))
        .post(format!("{base}/stt"))
        .bearer_auth(&api_key);
    rest_provider(r.file, "xai", "xAI STT", req, data, xai_detail, xai_text).await
}

fn xai_detail(b: &Value) -> String {
    b.pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn xai_text(b: &Value) -> Result<String, String> {
    Ok(b.get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned())
}

fn elevenlabs_detail(b: &Value) -> String {
    let v = b
        .get("detail")
        .filter(|v| py_truthy(v))
        .or_else(|| b.get("error"));
    match v {
        Some(Value::Object(m)) => m.get("message").filter(|v| py_truthy(v)).map_or_else(
            || Value::Object(m.clone()).to_string(),
            |v| v.as_str().map_or_else(|| v.to_string(), str::to_owned),
        ),
        Some(v) if py_truthy(v) => v.as_str().map_or_else(|| v.to_string(), str::to_owned),
        _ => String::new(),
    }
}

pub async fn transcribe_elevenlabs(r: &Request<'_>) -> SttResult {
    let Some(api_key) = env_value("ELEVENLABS_API_KEY") else {
        return SttResult::err("ELEVENLABS_API_KEY not set");
    };
    let cfg = section(r.stt, "elevenlabs");
    let base = base_url(
        r.stt,
        "elevenlabs",
        "ELEVENLABS_STT_BASE_URL",
        "https://api.elevenlabs.io/v1",
    );
    let lang = r
        .language_for("elevenlabs", &["language_code"])
        .unwrap_or_default();
    let mut data = vec![
        ("model_id", r.model.to_owned()),
        (
            "tag_audio_events",
            truthy(cfg.get("tag_audio_events"), false).to_string(),
        ),
        ("diarize", truthy(cfg.get("diarize"), false).to_string()),
    ];
    if !lang.is_empty() {
        data.push(("language_code", lang));
    }
    let req = client(Some(120.0))
        .post(format!("{base}/speech-to-text"))
        .header("xi-api-key", api_key);
    rest_provider(
        r.file,
        "elevenlabs",
        "ElevenLabs STT",
        req,
        data,
        elevenlabs_detail,
        extract_text,
    )
    .await
}

/// First live-catalog model tagged `stt` (`deepinfra_model_ids("stt")`).
async fn deepinfra_stt_model(api_key: &str) -> Option<String> {
    let base = env_value("DEEPINFRA_BASE_URL")
        .unwrap_or_else(|| "https://api.deepinfra.com/v1/openai".into());
    let url = format!(
        "{}/models?filter=true&sort_by=hermes",
        base.trim_end_matches('/')
    );
    let v: Value = client(Some(5.0))
        .get(url)
        .bearer_auth(api_key)
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    v.get("data")?.as_array()?.iter().find_map(|item| {
        let tags = item.get("metadata")?.get("tags")?.as_array()?;
        tags.iter()
            .any(|t| t == "stt")
            .then(|| item.get("id")?.as_str().map(str::to_owned))?
    })
}

pub async fn transcribe_deepinfra(r: &Request<'_>) -> SttResult {
    let Some(api_key) = env_value("DEEPINFRA_API_KEY") else {
        return SttResult::err("DEEPINFRA_API_KEY not set");
    };
    let base = base_url(
        r.stt,
        "deepinfra",
        "DEEPINFRA_BASE_URL",
        "https://api.deepinfra.com/v1/openai",
    );
    let model = if r.model.is_empty() {
        deepinfra_stt_model(&api_key).await
    } else {
        Some(r.model.to_owned())
    };
    let Some(model) = model else {
        return SttResult::err(
            "No DeepInfra STT model available. Pin one in config.yaml under stt.deepinfra.model, \
             or check connectivity to api.deepinfra.com so the live catalog can be fetched.",
        );
    };
    let req = Request {
        model: &model,
        ..*r
    };
    transcribe_openai(&req, Some((api_key, base)), "deepinfra").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nous_selection_never_falls_back_to_direct_openai_key() {
        for stt in [
            json!({"provider": "nous"}),
            json!({"provider": "openai", "use_gateway": true}),
        ] {
            let e = resolve_openai_audio(&stt).unwrap_err();
            assert!(e.starts_with("stt is configured to use nous"), "{e}");
        }
        let _ = client(Some(-1.0));
        let _ = client(Some(f64::INFINITY));
    }

    #[test]
    fn transcript_text_normalization() {
        assert_eq!(extract_text(&json!(" hi ")).unwrap(), "hi");
        assert_eq!(
            extract_text(&json!({"text": "language de<asr_text> hallo"})).unwrap(),
            "hallo"
        );
        assert_eq!(
            extract_text(&json!({"text": null, "error": "quota"})).unwrap_err(),
            "quota"
        );
        assert_eq!(
            extract_text(&json!({"x": 1})).unwrap_err(),
            "Transcription response contained no text"
        );
    }

    #[test]
    fn local_urls_are_keyless() {
        for u in [
            "http://localhost:8000/v1",
            "http://192.168.1.4/v1",
            "http://box.lan/v1",
            "http://127.0.0.1/v1",
        ] {
            assert!(is_local_or_private_url(u), "{u}");
        }
        assert!(!is_local_or_private_url("https://api.openai.com/v1"));
        let stt = json!({"openai": {"base_url": "http://127.0.0.1:9/v1"}});
        assert_eq!(resolve_openai_audio(&stt).unwrap().0, "not-needed");
    }

    #[test]
    fn elevenlabs_error_detail_shapes() {
        assert_eq!(
            elevenlabs_detail(&json!({"detail": {"message": "bad key"}})),
            "bad key"
        );
        assert_eq!(elevenlabs_detail(&json!({"error": "nope"})), "nope");
        assert_eq!(elevenlabs_detail(&json!({})), "");
    }

    async fn capture(
        status: u16,
        ct: &'static str,
        reply: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let s2 = seen.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let seen = s2.clone();
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let auth = parts
                    .headers
                    .get("authorization")
                    .or(parts.headers.get("xi-api-key"));
                *seen.lock().unwrap() = format!(
                    "{} {} auth={:?}\n{}",
                    parts.method,
                    parts.uri,
                    auth,
                    String::from_utf8_lossy(&bytes)
                );
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    [("content-type", ct)],
                    reply,
                )
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}/v1"), seen)
    }

    fn audio() -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.ogg");
        std::fs::write(&p, b"OggS").unwrap();
        (d, p)
    }

    #[tokio::test]
    async fn openai_shape_sends_multipart_and_reads_json() {
        let (base, seen) = capture(200, "application/json", r#"{"text":" hallo "}"#).await;
        let (_d, file) = audio();
        let stt = json!({"openai": {"max_retries": 0}});
        let r = Request {
            stt: &stt,
            file: &file,
            model: "gpt-transcribe",
            language: Some("de"),
            prompt: None,
        };
        let res = transcribe_openai(&r, Some(("k".into(), base)), "deepinfra").await;
        assert_eq!(res, SttResult::ok("hallo", "deepinfra"));
        let body = seen.lock().unwrap().clone();
        assert!(
            body.starts_with("POST /v1/audio/transcriptions auth=Some(\"Bearer k\")"),
            "{body}"
        );
        for field in [
            "name=\"model\"\r\n\r\ngpt-transcribe",
            "name=\"response_format\"\r\n\r\njson",
            "name=\"languages[]\"\r\n\r\nde",
            "filename=\"a.ogg\"",
        ] {
            assert!(body.contains(field), "missing {field}: {body}");
        }
        assert!(!body.contains("name=\"prompt\""));
    }

    #[tokio::test]
    async fn openai_status_error_envelope() {
        let (base, _) = capture(401, "application/json", r#"{"error":"bad key"}"#).await;
        let (_d, file) = audio();
        let stt = json!({"openai": {"max_retries": 0}});
        let r = Request {
            stt: &stt,
            file: &file,
            model: "whisper-1",
            language: None,
            prompt: None,
        };
        let res = transcribe_openai(&r, Some(("k".into(), base)), "openai").await;
        assert_eq!(
            res.error.as_deref(),
            Some(r#"API error: Error code: 401 - {"error":"bad key"}"#)
        );
    }

    #[tokio::test]
    async fn rest_provider_errors_and_empty_transcript() {
        let (_d, file) = audio();
        let (detail, text) = (xai_detail, xai_text);
        let (base, _) = capture(
            400,
            "application/json",
            r#"{"error":{"message":"Field 'language' is required"}}"#,
        )
        .await;
        let req = client(None).post(format!("{base}/stt"));
        let r = rest_provider(
            &file,
            "xai",
            "xAI STT",
            req,
            vec![("model", "m".into())],
            detail,
            text,
        )
        .await;
        assert_eq!(
            r.error.as_deref(),
            Some("xAI STT API error (HTTP 400): Field 'language' is required")
        );
        let (base, seen) = capture(200, "application/json", r#"{"text":"  "}"#).await;
        let req = client(None).post(format!("{base}/stt"));
        let r = rest_provider(
            &file,
            "xai",
            "xAI STT",
            req,
            vec![("diarize", "true".into())],
            detail,
            text,
        )
        .await;
        assert!(r.no_speech && r.error.as_deref() == Some("xAI STT returned empty transcript"));
        assert!(
            seen.lock()
                .unwrap()
                .contains("name=\"diarize\"\r\n\r\ntrue")
        );
    }
}
