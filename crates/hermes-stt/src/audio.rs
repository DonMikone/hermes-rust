//! ffmpeg/ffprobe helpers: transcode, cloud silence trim, duration probe (`speech/transcription/audio.py`).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use crate::settings::{cfg_f64, truthy};

const COMMON_LOCAL_BIN_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// Binary from Homebrew/local prefixes first, then `PATH` (`_find_binary`).
pub fn find_binary(name: &str) -> Option<PathBuf> {
    let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    COMMON_LOCAL_BIN_DIRS
        .iter()
        .map(|d| Path::new(d).join(&exe))
        .chain(std::env::var_os("PATH").into_iter().flat_map(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join(&exe))
                .collect::<Vec<_>>()
        }))
        .find(|p| p.is_file())
}

pub struct Output {
    pub stdout: String,
    pub stderr: String,
}

/// Run a helper binary: checked, captured, no stdin. Err = stderr > stdout > reason (`_process_error_detail`).
pub async fn run_quiet(program: &Path, args: &[&str], timeout: Duration) -> Result<Output, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = match tokio::time::timeout(timeout, cmd.output()).await {
        Err(_) => return Err(format!("timed out after {}s", timeout.as_secs())),
        Ok(Err(e)) => return Err(e.to_string()),
        Ok(Ok(o)) => o,
    };
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if out.status.success() {
        return Ok(Output { stdout, stderr });
    }
    Err([stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("exit status {}", out.status)))
}

const STT_M4A_ENCODE_ARGS: [&str; 11] = [
    "-vn",
    "-ac",
    "1",
    "-ar",
    "16000",
    "-c:a",
    "aac",
    "-b:a",
    "32k",
    "-movflags",
    "+faststart",
];

async fn ffmpeg_stt_encode(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    filter: Option<&str>,
) -> Result<(), String> {
    let (i, o) = (input.to_string_lossy(), output.to_string_lossy());
    let mut args = vec!["-y", "-i", &i];
    if let Some(f) = filter {
        args.extend(["-af", f]);
    }
    args.extend(STT_M4A_ENCODE_ARGS);
    args.push(&o);
    run_quiet(ffmpeg, &args, Duration::from_secs(120))
        .await
        .map(|_| ())
}

fn stem(p: &Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "audio".into())
}

/// 16 kHz mono AAC/m4a in `work_dir` (`_transcode_audio_for_stt`).
pub async fn transcode_for_stt(file: &Path, work_dir: &Path) -> Result<PathBuf, String> {
    let ffmpeg = find_binary("ffmpeg")
        .ok_or("audio needs transcoding for the STT API, but ffmpeg was not found")?;
    let out = work_dir.join(format!("{}-stt.m4a", stem(file)));
    ffmpeg_stt_encode(&ffmpeg, file, &out, None)
        .await
        .map(|_| out)
        .map_err(|d| format!("failed to transcode audio for the STT API: {d}"))
}

/// Duration in seconds via ffprobe (`_probe_audio_duration`).
pub async fn probe_duration(file: &Path) -> Option<f64> {
    let ffprobe = find_binary("ffprobe")?;
    let f = file.to_string_lossy();
    let args = [
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        &f,
    ];
    run_quiet(&ffprobe, &args, Duration::from_secs(30))
        .await
        .ok()?
        .stdout
        .trim()
        .parse()
        .ok()
}

const TRIM_MIN_SAVING: f64 = 0.10;
const TRIM_MIN_RESULT_SECONDS: f64 = 0.3;
const TRIM_MIN_INPUT_SECONDS: f64 = 12.0;

/// `(enabled, threshold_db, keep_ms)` (`_cloud_trim_settings`).
pub fn cloud_trim_settings(stt: &Value) -> (bool, i64, i64) {
    let enabled = truthy(stt.get("cloud_trim_silence"), true);
    let threshold = cfg_f64(stt, "cloud_trim_threshold_db").map_or(-40, |v| v as i64);
    let keep = cfg_f64(stt, "cloud_trim_keep_ms").map_or(300, |v| v as i64);
    (enabled, threshold, keep.max(0))
}

/// Silence-trimmed copy for cloud upload, or `None` (= upload the original). The caller owns the returned dir.
pub async fn trim_silence_for_cloud(file: &Path, stt: &Value) -> Option<tempfile::TempDir> {
    let (enabled, threshold, keep_ms) = cloud_trim_settings(stt);
    if !enabled {
        return None;
    }
    let ffmpeg = find_binary("ffmpeg")?;
    let original = probe_duration(file).await.filter(|d| *d > 0.0)?;
    if original < TRIM_MIN_INPUT_SECONDS {
        return None;
    }
    let keep = keep_ms as f64 / 1000.0;
    let filter = format!(
        "silenceremove=start_periods=1:start_threshold={threshold}dB:start_silence={}:stop_periods=-1:stop_threshold={threshold}dB:stop_silence={}",
        py_float(keep),
        py_float(keep)
    );
    let dir = tempfile::Builder::new()
        .prefix("hermes-stt-trim-")
        .tempdir()
        .ok()?;
    let out = trimmed_path(dir.path(), file);
    ffmpeg_stt_encode(&ffmpeg, file, &out, Some(&filter))
        .await
        .ok()?;
    let trimmed = probe_duration(&out).await?;
    if trimmed < TRIM_MIN_RESULT_SECONDS.max(2.0 * keep)
        || trimmed > original * (1.0 - TRIM_MIN_SAVING)
    {
        return None;
    }
    tracing::info!("Trimmed silence before cloud STT upload ({original:.1}s -> {trimmed:.1}s)");
    Some(dir)
}

/// Path of the trimmed file inside the dir returned by [`trim_silence_for_cloud`].
pub fn trimmed_path(dir: &Path, original: &Path) -> PathBuf {
    dir.join(format!("{}-trimmed.m4a", stem(original)))
}

/// Python `str(float)` for the small values used in filter expressions.
fn py_float(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// CAF → WAV via ffmpeg or afconvert (`_convert_caf_to_wav`).
pub async fn convert_caf_to_wav(file: &Path, work_dir: &Path) -> Option<PathBuf> {
    let wav = work_dir.join(format!("{}.wav", stem(file)));
    let (f, w) = (file.to_string_lossy(), wav.to_string_lossy());
    if let Some(ffmpeg) = find_binary("ffmpeg")
        && run_quiet(&ffmpeg, &["-y", "-i", &f, &w], Duration::from_secs(300))
            .await
            .is_ok()
    {
        return Some(wav);
    }
    let afconvert = find_binary("afconvert")?;
    run_quiet(
        &afconvert,
        &[&f, &w, "-d", "LEI16", "-f", "WAVE"],
        Duration::from_secs(300),
    )
    .await
    .ok()
    .map(|_| wav)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trim_settings_defaults_and_overrides() {
        assert_eq!(cloud_trim_settings(&json!({})), (true, -40, 300));
        let s = json!({"cloud_trim_silence": "false", "cloud_trim_threshold_db": -30, "cloud_trim_keep_ms": -5});
        assert_eq!(cloud_trim_settings(&s), (false, -30, 0));
        assert_eq!(
            cloud_trim_settings(&json!({"cloud_trim_keep_ms": "bad"})).2,
            300
        );
    }
}
