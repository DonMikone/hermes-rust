//! User-declared `stt.providers.<name>: {type: command}` providers
//! (`speech/transcription/command.py`, runner from `speech/command_provider.py`).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::settings::{
    BUILTIN_STT_PROVIDERS, SttResult, num, py_truthy, resolve_stt_language, section, truthy,
};
use crate::template::{Shell, render_command_template};

pub const DEFAULT_TIMEOUT_SECONDS: f64 = 300.0;
pub const DEFAULT_LANGUAGE: &str = "en";
const OUTPUT_FORMATS: [&str; 4] = ["txt", "json", "srt", "vtt"];

fn reserved(name: &str) -> bool {
    name == "none" || BUILTIN_STT_PROVIDERS.contains(&name)
}

/// `stt.providers.<name>`, else `stt.<name>` for non-built-in names (`_named_provider_config`).
pub fn named_provider_config<'a>(stt: &'a Value, name: &str) -> &'a Value {
    let named = section(section(stt, "providers"), name);
    if named.is_object() || reserved(&name.to_lowercase()) {
        return named;
    }
    section(stt, name)
}

fn is_command_config(cfg: &Value) -> bool {
    let ptype = match cfg.get("type") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_lowercase(),
        Some(v) => v.to_string().to_lowercase(),
    };
    (ptype.is_empty() || ptype == "command")
        && cfg
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.trim().is_empty())
}

/// The command-provider config for `provider`, or `None` for built-ins / `none` / unknown / non-command.
pub fn resolve_command_config<'a>(stt: &'a Value, provider: &str) -> Option<&'a Value> {
    let key = provider.trim().to_lowercase();
    if key.is_empty() || reserved(&key) {
        return None;
    }
    Some(named_provider_config(stt, &key)).filter(|c| is_command_config(c))
}

/// `timeout` > `timeout_seconds`; invalid or non-positive → default.
pub fn command_timeout(cfg: &Value) -> f64 {
    cfg.get("timeout")
        .or_else(|| cfg.get("timeout_seconds"))
        .and_then(num)
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
}

/// Validated `format`/`output_format`, else `txt`.
pub fn output_format(cfg: &Value) -> String {
    let raw = [cfg.get("format"), cfg.get("output_format")]
        .into_iter()
        .flatten()
        .find(|v| py_truthy(v))
        .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
        .unwrap_or_default();
    let fmt = raw.trim().to_lowercase();
    let fmt = fmt.trim_start_matches('.');
    if OUTPUT_FORMATS.contains(&fmt) {
        fmt.to_owned()
    } else {
        "txt".into()
    }
}

/// Failed command: exit code (None = killed) plus captured streams.
pub enum RunError {
    Timeout,
    Exit(Option<i32>, String, String),
    Io(std::io::Error),
}

/// `stderr: ...; stdout: ...` or `no command output`.
pub fn failure_detail(stderr: &str, stdout: &str) -> String {
    let parts: Vec<String> = [("stderr", stderr), ("stdout", stdout)]
        .into_iter()
        .filter(|(_, t)| !t.is_empty())
        .map(|(n, t)| format!("{n}: {}", t.trim()))
        .collect();
    if parts.is_empty() {
        "no command output".into()
    } else {
        parts.join("; ")
    }
}

/// Run a shell command with an IDLE timeout reset on every output chunk; kills the process tree on timeout.
pub async fn run_command_provider(
    command: &str,
    timeout: f64,
    env_passthrough: &[String],
) -> Result<String, RunError> {
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    for (k, _) in std::env::vars_os() {
        if let Some(k) = k.to_str().filter(|k| {
            hermes_core::env_policy::is_scrubbed_child_env(k)
                && !env_passthrough.iter().any(|p| p == k)
        }) {
            cmd.env_remove(k);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(RunError::Io)?;
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (mut ob, mut eb) = (Vec::new(), Vec::new());
    let (mut obuf, mut ebuf) = ([0u8; 8192], [0u8; 8192]);
    let (mut o_open, mut e_open) = (true, true);
    // Negative = immediate, infinite/NaN = effectively none; never a panic.
    let idle = Duration::try_from_secs_f64(timeout.max(0.0))
        .unwrap_or(Duration::from_secs(u32::MAX.into()));
    let mut timed_out = false;
    while o_open || e_open {
        tokio::select! {
            r = out.read(&mut obuf), if o_open => match r { Ok(0) | Err(_) => o_open = false, Ok(n) => ob.extend_from_slice(&obuf[..n]) },
            r = err.read(&mut ebuf), if e_open => match r { Ok(0) | Err(_) => e_open = false, Ok(n) => eb.extend_from_slice(&ebuf[..n]) },
            _ = tokio::time::sleep(idle) => { timed_out = true; break; }
        }
    }
    let status = if timed_out {
        None
    } else {
        match tokio::time::timeout(idle, child.wait()).await {
            Ok(s) => Some(s.map_err(RunError::Io)?),
            Err(_) => None,
        }
    };
    let Some(status) = status else {
        kill_tree(&mut child).await;
        return Err(RunError::Timeout);
    };
    let stdout = String::from_utf8_lossy(&ob).into_owned();
    if !status.success() {
        return Err(RunError::Exit(
            status.code(),
            String::from_utf8_lossy(&eb).into_owned(),
            stdout,
        ));
    }
    Ok(stdout)
}

async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        // ponytail: shell out instead of a libc/windows-sys dependency for one signal.
        let mut k = if cfg!(windows) {
            let mut c = tokio::process::Command::new("taskkill");
            c.args(["/F", "/T", "/PID", &pid.to_string()]);
            c
        } else {
            let mut c = tokio::process::Command::new("kill");
            c.args(["-KILL", "--", &format!("-{pid}")]);
            c
        };
        let _ = k.stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    }
    let _ = child.kill().await;
}

/// `command_env_passthrough`: provider credentials are refused (GHSA-rhgp-j443-p4rf policy).
fn env_passthrough(cfg: &Value) -> Vec<String> {
    cfg.get("env_passthrough")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map_or_else(|| v.to_string(), str::to_owned)
                        .trim()
                        .to_owned()
                })
                .filter(|s| !s.is_empty())
                .filter(|n| {
                    let refused = hermes_core::env_policy::is_hermes_provider_credential(n);
                    if refused {
                        tracing::warn!(
                            "tts/stt command provider: refusing env_passthrough of Hermes provider credential '{n}' into command children (GHSA-rhgp-j443-p4rf policy)."
                        );
                    }
                    !refused
                })
                .collect()
        })
        .unwrap_or_default()
}

fn py_g(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Transcribe via a command provider (`_transcribe_command_stt`).
pub async fn transcribe_command(
    file: &Path,
    name: &str,
    cfg: &Value,
    stt: &Value,
    model_override: Option<&str>,
    language_override: Option<&str>,
) -> SttResult {
    let fail = |e: String| SttResult::err(e).with_provider(name);
    let template = cfg
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if template.is_empty() {
        return fail(format!("stt.providers.{name}.command is not configured"));
    }
    if !file.exists() {
        return fail(format!("Audio file not found: {}", file.display()));
    }
    let timeout = command_timeout(cfg);
    let fmt = output_format(cfg);
    let language = language_override
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            cfg.get("language")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| resolve_stt_language(stt, name, &[]))
        .unwrap_or_else(|| DEFAULT_LANGUAGE.into());
    let tmp = match tempfile::Builder::new()
        .prefix(&format!("hermes-cmd-stt-{name}-"))
        .tempdir()
    {
        Ok(t) => t,
        Err(e) => return fail(format!("STT command provider '{name}' failed: {e}")),
    };
    let abs = std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
    let input = if truthy(cfg.get("normalize"), false) {
        match crate::audio::transcode_for_stt(&abs, tmp.path()).await {
            Ok(p) => p,
            Err(e) => {
                return fail(format!(
                    "stt.providers.{name}.normalize: true but the audio could not be normalized for the command provider: {e}"
                ));
            }
        }
    } else {
        abs
    };
    let output_path = tmp.path().join(format!("transcript.{fmt}"));
    let model = model_override
        .map(str::to_owned)
        .or_else(|| {
            cfg.get("model")
                .filter(|v| py_truthy(v))
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
        })
        .unwrap_or_default();
    let (i, o, d) = (
        input.to_string_lossy().into_owned(),
        output_path.to_string_lossy().into_owned(),
        tmp.path().to_string_lossy().into_owned(),
    );
    let placeholders = [
        ("input_path", i.as_str()),
        ("output_path", o.as_str()),
        ("output_dir", d.as_str()),
        ("format", fmt.as_str()),
        ("language", language.as_str()),
        ("model", model.as_str()),
    ];
    let command = match render_command_template(template, &placeholders, Shell::host()) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let stdout = match run_command_provider(&command, timeout, &env_passthrough(cfg)).await {
        Ok(s) => s,
        Err(RunError::Timeout) => {
            return fail(format!(
                "STT command provider '{name}' timed out after {}s",
                py_g(timeout)
            ));
        }
        Err(RunError::Exit(code, stderr, stdout)) => {
            return fail(format!(
                "STT command provider '{name}' exited with code {}: {}",
                code.unwrap_or(-9),
                failure_detail(&stderr, &stdout)
            ));
        }
        Err(RunError::Io(e)) => return fail(format!("STT command provider '{name}' failed: {e}")),
    };
    let content = std::fs::read(&output_path)
        .map(|b| {
            let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b);
            String::from_utf8_lossy(b).trim().to_owned()
        })
        .unwrap_or_default();
    let text = if !content.is_empty() {
        content
    } else {
        stdout.trim().to_owned()
    };
    if text.is_empty() {
        return fail(format!(
            "Command STT provider wrote no output file at {} and produced no stdout",
            output_path.display()
        ));
    }
    SttResult::ok(text, name)
}

/// `_unregistered_stt_provider_error`.
pub fn unregistered_provider_error(provider: &str) -> SttResult {
    let key = provider.trim();
    SttResult {
        error_type: Some("provider_not_registered".into()),
        ..SttResult::err(format!(
            "stt.provider='{key}' is set but no built-in, command, or plugin provider registered that name. \
             Run `hermes plugins list` to see installed STT plugins, or configure a command provider under \
             `stt.providers.{key}.command`."
        ))
        .with_provider(key)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn env_passthrough_refuses_provider_credentials() {
        let cfg =
            json!({"env_passthrough": ["OPENAI_API_KEY", "MY_TOOL_HOME", "AUXILIARY_X_API_KEY"]});
        assert_eq!(env_passthrough(&cfg), vec!["MY_TOOL_HOME"]);
    }

    #[tokio::test]
    async fn negative_or_infinite_timeouts_do_not_panic() {
        assert!(
            run_command_provider("echo ok", f64::INFINITY, &[])
                .await
                .is_ok()
        );
        assert!(run_command_provider("sleep 1", -1.0, &[]).await.is_err());
    }

    fn wav(dir: &Path) -> std::path::PathBuf {
        let p = dir.join("input.wav");
        std::fs::write(&p, b"RIFF").unwrap();
        p
    }

    #[test]
    fn resolution_rules() {
        let stt = json!({
            "providers": {"fake": {"type": "command", "command": "x {input_path}"}, "openai": {"command": "x"}},
            "legacy": {"command": "y"},
            "groq": {"command": "z"},
            "notcmd": {"type": "plugin", "command": "w"}
        });
        assert!(resolve_command_config(&stt, "fake").is_some());
        assert!(resolve_command_config(&stt, " FAKE ").is_some());
        assert!(resolve_command_config(&stt, "legacy").is_some());
        assert!(resolve_command_config(&stt, "openai").is_none());
        assert!(resolve_command_config(&stt, "groq").is_none());
        assert!(resolve_command_config(&stt, "notcmd").is_none());
        assert!(resolve_command_config(&stt, "none").is_none());
    }

    #[test]
    fn timeout_and_format_fallbacks() {
        assert_eq!(command_timeout(&json!({"timeout": "12"})), 12.0);
        assert_eq!(command_timeout(&json!({"timeout_seconds": 7})), 7.0);
        assert_eq!(command_timeout(&json!({"timeout": -1})), 300.0);
        assert_eq!(output_format(&json!({"format": ".JSON"})), "json");
        assert_eq!(output_format(&json!({"output_format": "mp3"})), "txt");
    }

    #[tokio::test]
    async fn reads_output_file_then_stdout() {
        let d = tempfile::tempdir().unwrap();
        let a = wav(d.path());
        let cfg = json!({"command": "printf '%s' {language} > {output_path}"});
        let r = transcribe_command(&a, "fake", &cfg, &json!({}), None, None).await;
        assert_eq!(r, SttResult::ok("en", "fake"));
        let cfg = json!({"command": "echo hello-{model}", "model": "m"});
        let r = transcribe_command(&a, "fake", &cfg, &json!({"language": "de"}), None, None).await;
        assert_eq!(r.transcript, "hello-m");
    }

    #[tokio::test]
    async fn failures_are_envelopes() {
        let d = tempfile::tempdir().unwrap();
        let a = wav(d.path());
        let r = transcribe_command(
            &a,
            "f",
            &json!({"command": "echo oops >&2; exit 3"}),
            &json!({}),
            None,
            None,
        )
        .await;
        assert_eq!(
            r.error.as_deref(),
            Some("STT command provider 'f' exited with code 3: stderr: oops")
        );
        let r =
            transcribe_command(&a, "f", &json!({"command": "true"}), &json!({}), None, None).await;
        assert!(
            r.error
                .unwrap()
                .starts_with("Command STT provider wrote no output file at ")
        );
        let r = transcribe_command(
            &a,
            "f",
            &json!({"command": "sleep 5", "timeout": 0.2}),
            &json!({}),
            None,
            None,
        )
        .await;
        assert_eq!(
            r.error.as_deref(),
            Some("STT command provider 'f' timed out after 0.2s")
        );
        let r = transcribe_command(
            &d.path().join("nope.wav"),
            "f",
            &json!({"command": "x"}),
            &json!({}),
            None,
            None,
        )
        .await;
        assert!(r.error.unwrap().starts_with("Audio file not found: "));
    }
}
