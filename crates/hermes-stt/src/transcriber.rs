//! Public entry point and provider routing (`speech/transcription/transcriber.py`).

use std::path::{Path, PathBuf};

use hermes_core::config::Config;
use serde_json::Value;

use crate::chunking::{exceeds_upload_limit, transcribe_oversized, upload_limit};
use crate::cloud::{self, Request};
use crate::command::{resolve_command_config, transcribe_command, unregistered_provider_error};
use crate::settings::*;

/// `is_stt_enabled`.
pub fn is_stt_enabled(stt: &Value) -> bool {
    truthy(stt.get("enabled"), true)
}

fn has(env: &str) -> bool {
    env_value(env).is_some()
}

/// Availability probes for explicit selections and auto-detect (`_CLOUD_PROVIDER_SPECS`).
fn cloud_available(provider: &str, stt: &Value) -> bool {
    match provider {
        "groq" => has("GROQ_API_KEY"),
        "openai" => cloud::resolve_openai_audio(stt).is_ok(),
        "mistral" => has("MISTRAL_API_KEY"),
        "xai" => has("XAI_API_KEY"),
        "elevenlabs" => has("ELEVENLABS_API_KEY"),
        "deepinfra" => has("DEEPINFRA_API_KEY"),
        _ => false,
    }
}

/// Which provider to use (`_get_provider`). Local faster-whisper / whisper CLI backends are out of scope,
/// so `local`/`local_command` resolve to `none`.
pub fn get_provider(stt: &Value) -> String {
    if !is_stt_enabled(stt) {
        return "none".into();
    }
    match stt.get("provider") {
        Some(p) => {
            let mut p = p.as_str().map_or_else(|| p.to_string(), str::to_owned);
            if p.trim().eq_ignore_ascii_case("nous") {
                p = "openai".into();
            }
            if CLOUD_STT_PROVIDERS.contains(&p.as_str()) && !cloud_available(&p, stt) {
                tracing::warn!("STT provider '{p}' configured but unavailable");
                return "none".into();
            }
            if p == "local" || p == "local_command" {
                return "none".into();
            }
            p
        }
        None => CLOUD_STT_PROVIDERS
            .iter()
            .find(|p| cloud_available(p, stt))
            .map_or_else(|| "none".into(), |p| (*p).into()),
    }
}

/// Model for a built-in provider: override > `stt.<provider>` config > default (`_builtin_model_name`).
fn builtin_model_name(provider: &str, stt: &Value, model: Option<&str>) -> String {
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        return m.into();
    }
    let (sec, key, default, empty_missing) = match provider {
        "groq" => (
            "groq",
            "model",
            env_or("STT_GROQ_MODEL", "whisper-large-v3-turbo"),
            true,
        ),
        "openai" => (
            "openai",
            "model",
            env_or("STT_OPENAI_MODEL", "whisper-1"),
            false,
        ),
        "mistral" => (
            "mistral",
            "model",
            env_or("STT_MISTRAL_MODEL", "voxtral-mini-latest"),
            false,
        ),
        "xai" => ("xai", "model", String::new(), true),
        "elevenlabs" => (
            "elevenlabs",
            "model_id",
            env_or("STT_ELEVENLABS_MODEL", "scribe_v2"),
            false,
        ),
        _ => ("deepinfra", "model", String::new(), true),
    };
    let v = section(stt, sec).get(key);
    let resolved = match v {
        Some(v) if !empty_missing || py_truthy(v) => {
            v.as_str().map_or_else(|| v.to_string(), str::to_owned)
        }
        _ => default,
    };
    if provider == "xai" {
        normalize_xai_stt_model(&resolved)
    } else {
        resolved
    }
}

const PROMPT_CAP_CHARS: usize = 224 * 4;

/// Static `stt.prompt`, tail-truncated for whisper-family providers.
// ponytail: no pre_transcription plugin hook (Python plugin system is out); the hook layer lives in hermes-agent.
fn prompt_hint(provider: &str, stt: &Value) -> Option<String> {
    cfg_str(stt, "prompt")
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            let n = p.chars().count();
            if ["openai", "groq", "deepinfra", "local"].contains(&provider) && n > PROMPT_CAP_CHARS
            {
                p.chars().skip(n - PROMPT_CAP_CHARS).collect()
            } else {
                p.to_owned()
            }
        })
}

async fn route(
    file: &Path,
    provider: &str,
    stt: &Value,
    model: Option<&str>,
    prompt: Option<&str>,
) -> SttResult {
    if CLOUD_STT_PROVIDERS.contains(&provider) {
        let model_name = builtin_model_name(provider, stt, model);
        let r = Request {
            stt,
            file,
            model: &model_name,
            language: None,
            prompt,
        };
        return match provider {
            "groq" => cloud::transcribe_groq(&r).await,
            "openai" => cloud::transcribe_openai(&r, None, "openai").await,
            "mistral" => cloud::transcribe_mistral(&r).await,
            "xai" => cloud::transcribe_xai(&r).await,
            "elevenlabs" => cloud::transcribe_elevenlabs(&r).await,
            _ => cloud::transcribe_deepinfra(&r).await,
        };
    }
    if let Some(cfg) = resolve_command_config(stt, provider) {
        return transcribe_command(file, provider, cfg, stt, model, None).await;
    }
    no_provider_error(provider, stt)
}

fn no_provider_error(provider: &str, stt: &Value) -> SttResult {
    let key = provider.trim().to_lowercase();
    if stt.get("provider").is_some()
        && !key.is_empty()
        && !BUILTIN_STT_PROVIDERS.contains(&key.as_str())
        && key != "none"
    {
        return unregistered_provider_error(&key);
    }
    if key == "none"
        && cfg_str(stt, "provider") == Some("openai")
        && let Err(reason) = cloud::resolve_openai_audio(stt)
    {
        return SttResult::err(reason);
    }
    SttResult::err(
        "No STT provider available. Install faster-whisper for free local transcription, configure \
         HERMES_LOCAL_STT_COMMAND or install a local whisper CLI, set GROQ_API_KEY for free Groq Whisper, \
         set MISTRAL_API_KEY for Mistral Voxtral Transcribe, configure xAI OAuth or set XAI_API_KEY for xAI \
         Grok STT, set ELEVENLABS_API_KEY for ElevenLabs Scribe, or set VOICE_TOOLS_OPENAI_KEY or \
         OPENAI_API_KEY for the OpenAI Whisper API.",
    )
}

fn validate_source(file: &Path) -> Option<SttResult> {
    let shown = file.display();
    if file.is_symlink() {
        return Some(SttResult::err(format!("Path is a symbolic link: {shown}")));
    }
    if !file.exists() {
        return Some(SttResult::err(format!("Audio file not found: {shown}")));
    }
    if !file.is_file() {
        return Some(SttResult::err(format!("Path is not a file: {shown}")));
    }
    if let Err(e) = std::fs::metadata(file) {
        return Some(SttResult::err(format!("Failed to access file: {e}")));
    }
    let suffix = file
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    if !SUPPORTED_FORMATS.contains(&suffix.to_lowercase().as_str()) {
        let mut all = SUPPORTED_FORMATS.to_vec();
        all.sort_unstable();
        return Some(SttResult::err(format!(
            "Unsupported format: {suffix}. Supported: {}",
            all.join(", ")
        )));
    }
    None
}

/// Validate, preprocess and dispatch a transcription (`transcribe_audio`).
// ponytail: no `.silk` (pilk) decoding and no credential-store read guard; both live outside this crate's scope.
pub async fn transcribe_audio(cfg: &Config, file: &Path, model: Option<&str>) -> SttResult {
    if let Some(e) = validate_source(file) {
        return e;
    }
    let stt = section(&cfg.tree, "stt");
    if !is_stt_enabled(stt) {
        return SttResult::err("STT is disabled in config.yaml (stt.enabled: false).");
    }
    let provider = get_provider(stt);
    let mut path: PathBuf = file.to_path_buf();
    let _caf_dir;
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("caf"))
    {
        let Ok(dir) = tempfile::Builder::new().prefix("hermes-caf-").tempdir() else {
            return SttResult::err("CAF audio could not be converted to WAV.");
        };
        match crate::audio::convert_caf_to_wav(&path, dir.path()).await {
            Some(p) => path = p,
            None => return SttResult::err("CAF audio could not be converted to WAV."),
        }
        _caf_dir = dir;
    }
    let mut _trim_dir = None;
    if CLOUD_STT_PROVIDERS.contains(&provider.as_str())
        && let Some(dir) = crate::audio::trim_silence_for_cloud(&path, stt).await
    {
        path = crate::audio::trimmed_path(dir.path(), &path);
        _trim_dir = Some(dir);
    }
    let prompt = prompt_hint(&provider, stt);
    let limit_model = CLOUD_STT_PROVIDERS
        .contains(&provider.as_str())
        .then(|| builtin_model_name(&provider, stt, model));
    let limit = upload_limit(&provider, limit_model.as_deref().or(model));
    if exceeds_upload_limit(&path, limit).await {
        return transcribe_oversized(&path, limit, |part| {
            let (provider, prompt) = (&provider, prompt.as_deref());
            async move { route(&part, provider, stt, model, prompt).await }
        })
        .await;
    }
    route(&path, &provider, stt, model, prompt.as_deref()).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(stt: Value) -> Config {
        Config {
            tree: json!({ "stt": stt }),
        }
    }

    #[tokio::test]
    async fn unknown_provider_reports_not_registered() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.wav");
        std::fs::write(&a, b"RIFF").unwrap();
        let r = transcribe_audio(&cfg(json!({"provider": "transcribe_cpp"})), &a, None).await;
        assert_eq!(r.error_type.as_deref(), Some("provider_not_registered"));
        assert_eq!(r.provider.as_deref(), Some("transcribe_cpp"));
    }

    #[tokio::test]
    async fn command_provider_dispatch_and_guards() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.wav");
        std::fs::write(&a, b"RIFF").unwrap();
        let stt = json!({"provider": "transcribe_cpp", "language": "de",
            "providers": {"transcribe_cpp": {"type": "command", "command": "echo {language}"}}});
        assert_eq!(
            transcribe_audio(&cfg(stt), &a, None).await,
            SttResult::ok("de", "transcribe_cpp")
        );
        let r = transcribe_audio(&cfg(json!({"enabled": false})), &a, None).await;
        assert_eq!(
            r.error.as_deref(),
            Some("STT is disabled in config.yaml (stt.enabled: false).")
        );
        let txt = d.path().join("a.txt");
        std::fs::write(&txt, b"x").unwrap();
        let r = transcribe_audio(&cfg(json!({})), &txt, None).await;
        assert!(
            r.error
                .unwrap()
                .starts_with("Unsupported format: .txt. Supported: .aac, .caf")
        );
    }

    #[test]
    fn builtin_model_defaults() {
        let stt = json!({"groq": {"model": ""}, "openai": {"model": "gpt-4o-transcribe"}});
        assert_eq!(
            builtin_model_name("groq", &stt, None),
            "whisper-large-v3-turbo"
        );
        assert_eq!(
            builtin_model_name("openai", &stt, None),
            "gpt-4o-transcribe"
        );
        assert_eq!(builtin_model_name("elevenlabs", &stt, None), "scribe_v2");
        assert_eq!(
            builtin_model_name("xai", &stt, Some("grok-voice-transcribe-1.0")),
            "grok-voice-transcribe-1.0"
        );
    }
}
