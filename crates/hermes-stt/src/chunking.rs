//! Per-provider upload limits and long-audio splitting (`speech/transcription/chunking.py`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::audio::{find_binary, probe_duration, run_quiet, transcode_for_stt};
use crate::settings::{MAX_FILE_SIZE, SttResult};

const MB: u64 = 1024 * 1024;
const SEGMENT_HEADROOM: f64 = 0.9;
const MAX_SILENCE_LOOKBACK_SECONDS: f64 = 60.0;

/// `(max_bytes, max_seconds)` for one request.
pub fn upload_limit(provider: &str, model: Option<&str>) -> (u64, Option<f64>) {
    let bytes = match provider {
        "openai" | "groq" => 25 * MB,
        "mistral" | "xai" => 500 * MB,
        "elevenlabs" => 5 * 1024 * MB - 1,
        _ => MAX_FILE_SIZE,
    };
    let secs = match (provider, model.unwrap_or("")) {
        ("mistral", _) => Some(3600.0),
        ("openai", "gpt-4o-transcribe" | "gpt-4o-mini-transcribe") => Some(450.0),
        ("openai", "whisper-1") => Some(600.0),
        _ => None,
    };
    (bytes, secs)
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

fn fits(p: &Path, (max_bytes, max_secs): (u64, Option<f64>), duration: Option<f64>) -> bool {
    size(p) <= max_bytes
        && match (max_secs, duration) {
            (Some(m), Some(d)) => d <= m,
            _ => true,
        }
}

pub async fn exceeds_upload_limit(p: &Path, limit: (u64, Option<f64>)) -> bool {
    if size(p) > limit.0 {
        return true;
    }
    limit.1.is_some() && !fits(p, limit, probe_duration(p).await)
}

fn too_large(p: &Path, max_bytes: u64, reason: &str) -> SttResult {
    SttResult::err(format!(
        "File too large: {:.1}MB (max {:.0}MB) and it could not be split: {reason}",
        size(p) as f64 / MB as f64,
        max_bytes as f64 / MB as f64
    ))
}

async fn silence_midpoints(ffmpeg: &Path, p: &Path) -> Vec<f64> {
    let f = p.to_string_lossy();
    let args = [
        "-hide_banner",
        "-nostats",
        "-i",
        &f,
        "-af",
        "silencedetect=noise=-35dB:d=0.4",
        "-f",
        "null",
        "-",
    ];
    let Ok(out) = run_quiet(ffmpeg, &args, Duration::from_secs(300)).await else {
        return vec![];
    };
    let grab = |key: &str| -> Vec<f64> {
        out.stderr
            .split(key)
            .skip(1)
            .filter_map(|s| s.split_whitespace().next()?.parse().ok())
            .collect()
    };
    let (starts, ends) = (grab("silence_start: "), grab("silence_end: "));
    starts
        .iter()
        .zip(&ends)
        .map(|(s, e)| (s.max(0.0) + e) / 2.0)
        .collect()
}

/// Cut times giving segments ≤ `target`, each at the latest pause before the ideal cut.
pub fn cut_points(duration: f64, target: f64, silences: &[f64]) -> Vec<f64> {
    let mut cuts = Vec::new();
    let mut pos = 0.0;
    let lookback = MAX_SILENCE_LOOKBACK_SECONDS.min(target / 4.0);
    while duration - pos > target {
        let ideal = pos + target;
        pos = silences
            .iter()
            .copied()
            .filter(|s| ideal - lookback <= *s && *s <= ideal && *s > pos)
            .reduce(f64::max)
            .unwrap_or(ideal);
        cuts.push(pos);
    }
    cuts
}

async fn split(ffmpeg: &Path, p: &Path, work: &Path, cuts: &[f64]) -> Result<Vec<PathBuf>, String> {
    let pattern = work.join("part%03d.m4a");
    let times = cuts
        .iter()
        .map(|c| format!("{c:.3}"))
        .collect::<Vec<_>>()
        .join(",");
    let (f, pat) = (p.to_string_lossy(), pattern.to_string_lossy());
    let args = [
        "-y",
        "-loglevel",
        "error",
        "-i",
        &f,
        "-vn",
        "-c",
        "copy",
        "-f",
        "segment",
        "-segment_times",
        &times,
        "-reset_timestamps",
        "1",
        &pat,
    ];
    run_quiet(ffmpeg, &args, Duration::from_secs(300)).await?;
    let mut parts: Vec<PathBuf> = std::fs::read_dir(work)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("part"))
        })
        .collect();
    parts.sort();
    Ok(parts)
}

/// Fit `p` under `limit` (re-encode, else split at silences) and dispatch each piece.
pub async fn transcribe_oversized<F, Fut>(
    p: &Path,
    limit: (u64, Option<f64>),
    dispatch: F,
) -> SttResult
where
    F: Fn(PathBuf) -> Fut,
    Fut: Future<Output = SttResult>,
{
    let (max_bytes, max_secs) = limit;
    let Some(ffmpeg) = find_binary("ffmpeg") else {
        return too_large(p, max_bytes, "ffmpeg was not found");
    };
    let Ok(work) = tempfile::Builder::new()
        .prefix("hermes-stt-split-")
        .tempdir()
    else {
        return too_large(p, max_bytes, "re-encoding produced no file");
    };
    let compact = match transcode_for_stt(p, work.path()).await {
        Ok(c) => c,
        Err(e) => return too_large(p, max_bytes, &e),
    };
    let duration = probe_duration(&compact).await;
    if fits(&compact, limit, duration) {
        return dispatch(compact).await;
    }
    let Some(duration) = duration.filter(|d| *d > 0.0) else {
        return too_large(p, max_bytes, "its duration could not be read");
    };
    let mut target = max_bytes as f64 * SEGMENT_HEADROOM * duration / size(&compact) as f64;
    if let Some(m) = max_secs {
        target = target.min(m * SEGMENT_HEADROOM);
    }
    let cuts = cut_points(
        duration,
        target,
        &silence_midpoints(&ffmpeg, &compact).await,
    );
    let parts = match split(&ffmpeg, &compact, work.path(), &cuts).await {
        Ok(p) => p,
        Err(e) => return SttResult::err(format!("Transcription failed: {e}")),
    };
    let n = parts.len();
    let mut texts = Vec::new();
    let mut provider = String::new();
    for (i, part) in parts.into_iter().enumerate() {
        let r = dispatch(part).await;
        if let Some(p) = r.provider.clone().filter(|p| !p.is_empty()) {
            provider = p;
        }
        if r.no_speech {
            continue;
        }
        if !r.success {
            return SttResult::err(format!(
                "Segment {}/{n} failed: {}",
                i + 1,
                r.error.as_deref().unwrap_or("unknown error")
            ))
            .with_provider(&provider);
        }
        let t = r.transcript.trim();
        if !t.is_empty() && !is_whisper_hallucination(t) {
            texts.push(t.to_owned());
        }
    }
    if texts.is_empty() {
        return SttResult {
            no_speech: true,
            ..SttResult::err("Transcription returned an empty transcript").with_provider(&provider)
        };
    }
    SttResult {
        segments: Some(n),
        ..SttResult::ok(texts.join(" "), &provider)
    }
}

const HALLUCINATIONS: [&str; 17] = [
    "thank you",
    "thanks for watching",
    "subscribe to my channel",
    "like and subscribe",
    "please subscribe",
    "thank you for watching",
    "bye",
    "you",
    "the end",
    "продолжение следует",
    "sous-titres",
    "sous-titres réalisés par la communauté d'amara.org",
    "sottotitoli creati dalla comunità amara.org",
    "untertitel von stephanie geiges",
    "amara.org",
    "www.mooji.org",
    "ご視聴ありがとうございました",
];

static REPEAT_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)^(?:thank you|thanks|bye|you|ok|okay|the end|\.|\s|,|!)+$").unwrap()
});

/// `speech.voice_mode_transcript.is_whisper_hallucination`.
pub fn is_whisper_hallucination(t: &str) -> bool {
    let c = t.trim().to_lowercase();
    c.is_empty()
        || HALLUCINATIONS.contains(&c.trim_end_matches(['.', '!']))
        || REPEAT_RE.is_match(&c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_per_provider_and_model() {
        assert_eq!(
            upload_limit("openai", Some("whisper-1")),
            (25 * MB, Some(600.0))
        );
        assert_eq!(
            upload_limit("openai", Some("gpt-transcribe")),
            (25 * MB, None)
        );
        assert_eq!(upload_limit("mistral", None), (500 * MB, Some(3600.0)));
        assert_eq!(upload_limit("deepinfra", None), (MAX_FILE_SIZE, None));
    }

    #[test]
    fn cuts_prefer_latest_silence_in_lookback() {
        assert_eq!(cut_points(250.0, 100.0, &[]), vec![100.0, 200.0]);
        assert_eq!(
            cut_points(250.0, 100.0, &[70.0, 90.0, 95.0, 180.0]),
            vec![95.0, 180.0]
        );
        assert!(cut_points(90.0, 100.0, &[]).is_empty());
    }

    #[test]
    fn hallucinations() {
        assert!(is_whisper_hallucination("Thank you."));
        assert!(is_whisper_hallucination("thank you thank you, bye!"));
        assert!(!is_whisper_hallucination("thank you for the report"));
    }
}
