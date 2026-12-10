//! Constants, the result envelope and tiny config readers (`speech/transcription/settings.py`).

use serde::Serialize;
use serde_json::Value;

pub const DEFAULT_LOCAL_STT_LANGUAGE_ENV: &str = "HERMES_LOCAL_STT_LANGUAGE";
pub const DEFAULT_STT_TIMEOUT: f64 = 60.0;
pub const MAX_FILE_SIZE: u64 = 25 * 1024 * 1024;

pub const SUPPORTED_FORMATS: [&str; 13] = [
    ".mp3", ".mp4", ".mpeg", ".mpga", ".m4a", ".wav", ".webm", ".ogg", ".oga", ".opus", ".aac",
    ".flac", ".caf",
];

/// Providers with native handlers; a same-named `stt.providers.<name>` never overrides them.
pub const BUILTIN_STT_PROVIDERS: [&str; 8] = [
    "local",
    "local_command",
    "groq",
    "openai",
    "mistral",
    "xai",
    "elevenlabs",
    "deepinfra",
];
pub const CLOUD_STT_PROVIDERS: [&str; 6] = [
    "groq",
    "openai",
    "mistral",
    "xai",
    "elevenlabs",
    "deepinfra",
];

pub const OPENAI_MODELS: [&str; 4] = [
    "whisper-1",
    "gpt-4o-mini-transcribe",
    "gpt-4o-transcribe",
    "gpt-transcribe",
];
pub const GROQ_MODELS: [&str; 2] = ["whisper-large-v3-turbo", "whisper-large-v3"];
pub const RETIRED_GROQ_MODELS: [&str; 1] = ["distil-whisper-large-v3-en"];
pub const XAI_DEFAULT_MODEL: &str = "grok-voice-transcribe-2.0";

/// `os.getenv(name, default)` read per call (upstream reads these at import time; same effect per process).
pub fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

/// Non-empty trimmed env value.
pub fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Upstream result dict: `{success, transcript, error?, provider?, no_speech?, error_type?, segments?}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SttResult {
    pub success: bool,
    pub transcript: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_speech: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segments: Option<usize>,
}

impl SttResult {
    pub fn ok(transcript: impl Into<String>, provider: &str) -> Self {
        Self {
            success: true,
            transcript: transcript.into(),
            provider: Some(provider.into()),
            ..Self::default()
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }

    pub fn with_provider(mut self, provider: &str) -> Self {
        self.provider = Some(provider.into());
        self
    }
}

/// `utils.is_truthy_value`.
pub fn truthy(v: Option<&Value>, default: bool) -> bool {
    match v {
        None | Some(Value::Null) => default,
        Some(Value::String(s)) => matches!(
            s.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Some(v) => py_truthy(v),
    }
}

/// Python `bool(value)`.
pub fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Numeric config value (numbers or numeric strings), `None` on missing/bad.
pub fn cfg_f64(cfg: &Value, key: &str) -> Option<f64> {
    num(cfg.get(key)?)
}

/// A number, numeric string or bool as `f64`.
pub(crate) fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

static EMPTY: Value = Value::Null;

/// `cfg[name]` if it is a map, else an empty value (`_get_provider_section`).
pub fn section<'a>(cfg: &'a Value, name: &str) -> &'a Value {
    cfg.get(name).filter(|v| v.is_object()).unwrap_or(&EMPTY)
}

/// String config value (non-string → None).
pub fn cfg_str<'a>(cfg: &'a Value, key: &str) -> Option<&'a str> {
    cfg.get(key)?.as_str()
}

/// Language hint: `stt.<provider>.language` (+ aliases) > `stt.language` > `HERMES_LOCAL_STT_LANGUAGE` > None.
pub fn resolve_stt_language(stt: &Value, provider: &str, extra_keys: &[&str]) -> Option<String> {
    let p = section(stt, provider);
    std::iter::once("language")
        .chain(extra_keys.iter().copied())
        .filter_map(|k| cfg_str(p, k).map(str::to_owned))
        .chain(cfg_str(stt, "language").map(str::to_owned))
        .chain(std::env::var(DEFAULT_LOCAL_STT_LANGUAGE_ENV).ok())
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty())
}

/// `normalize_xai_stt_model`.
pub fn normalize_xai_stt_model(model: &str) -> String {
    let v = model.trim();
    if v.is_empty() || v == "grok-stt" {
        return env_value("STT_XAI_MODEL").unwrap_or_else(|| XAI_DEFAULT_MODEL.into());
    }
    v.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn language_resolution_order() {
        let stt = json!({"language": "fr", "groq": {"language": " "}, "elevenlabs": {"language_code": "de"}});
        assert_eq!(
            resolve_stt_language(&stt, "groq", &[]).as_deref(),
            Some("fr")
        );
        assert_eq!(
            resolve_stt_language(&stt, "elevenlabs", &["language_code"]).as_deref(),
            Some("de")
        );
        assert_eq!(
            resolve_stt_language(&json!({"openai": {"language": "it"}}), "openai", &[]).as_deref(),
            Some("it")
        );
    }

    #[test]
    fn envelope_shape_matches_upstream_dict() {
        let v = serde_json::to_value(SttResult::err("boom")).unwrap();
        assert_eq!(
            v,
            json!({"success": false, "transcript": "", "error": "boom"})
        );
        let v = serde_json::to_value(SttResult::ok("hi", "groq")).unwrap();
        assert_eq!(
            v,
            json!({"success": true, "transcript": "hi", "provider": "groq"})
        );
    }

    #[test]
    fn truthy_matches_is_truthy_value() {
        assert!(truthy(Some(&json!("Yes")), false));
        assert!(!truthy(Some(&json!("false")), true));
        assert!(truthy(None, true));
        assert!(!truthy(Some(&json!(0)), true));
    }
}
