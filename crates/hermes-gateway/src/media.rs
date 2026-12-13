//! Media directives and the inbound media cache (upstream `gateway/platforms/base.py`
//! `extract_media` / `extract_images` / `extract_local_files`, `validate_media_delivery_path`,
//! `cache_*_from_bytes`, `gateway/media_policy.py`).
//!
//! Span offsets are byte offsets; masking replaces each masked char with as many spaces as it
//! has bytes, so offsets found on the masked copy stay valid on the original (upstream does the
//! same with code-point offsets).

use fancy_regex::Regex as FRegex;
use hermes_core::Config;
use regex::Regex;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};
use std::time::SystemTime;

/// `MEDIA_DELIVERY_EXTS`.
pub const MEDIA_DELIVERY_EXTS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tiff", ".svg", ".mp4", ".mov", ".avi",
    ".mkv", ".webm", ".3gp", ".mp3", ".m2a", ".wav", ".ogg", ".opus", ".m4a", ".flac", ".pdf",
    ".docx", ".doc", ".odt", ".rtf", ".txt", ".md", ".epub", ".xlsx", ".xls", ".ods", ".csv",
    ".tsv", ".json", ".xml", ".yaml", ".yml", ".kmz", ".kml", ".geojson", ".gpx", ".pptx", ".ppt",
    ".odp", ".key", ".zip", ".tar", ".gz", ".tgz", ".bz2", ".xz", ".7z", ".rar", ".apk", ".ipa",
    ".html", ".htm",
];
/// `_AUDIO_MIME_TYPES`.
pub const AUDIO_MIME_TYPES: &[(&str, &str)] = &[
    (".ogg", "audio/ogg"),
    (".opus", "audio/opus"),
    (".mp3", "audio/mpeg"),
    (".m2a", "audio/mpeg"),
    (".wav", "audio/wav"),
    (".m4a", "audio/m4a"),
    (".flac", "audio/flac"),
];
/// `_VIDEO_EXTS` (outbound dispatch partition).
pub const VIDEO_EXTS: &[&str] = &[".mp4", ".mov", ".avi", ".mkv", ".webm", ".3gp"];
/// `_IMAGE_EXTS` (outbound dispatch partition).
pub const IMAGE_EXTS: &[&str] = &[".jpg", ".jpeg", ".png", ".webp", ".gif"];
const SUPPORTED_IMAGE_DOCUMENT_TYPES: &[(&str, &str)] = &[
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".png", "image/png"),
    (".webp", "image/webp"),
    (".gif", "image/gif"),
];
const SUPPORTED_VIDEO_TYPES: &[(&str, &str)] = &[
    (".mp4", "video/mp4"),
    (".mov", "video/quicktime"),
    (".webm", "video/webm"),
    (".mkv", "video/x-matroska"),
    (".avi", "video/x-msvideo"),
];
/// `SUPPORTED_DOCUMENT_TYPES`.
pub const SUPPORTED_DOCUMENT_TYPES: &[(&str, &str)] = &[
    (".pdf", "application/pdf"),
    (".md", "text/markdown"),
    (".txt", "text/plain"),
    (".csv", "text/csv"),
    (".log", "text/plain"),
    (".json", "application/json"),
    (".xml", "application/xml"),
    (".yaml", "application/yaml"),
    (".yml", "application/yaml"),
    (".toml", "application/toml"),
    (".ini", "text/plain"),
    (".cfg", "text/plain"),
    (".zip", "application/zip"),
    (".doc", "application/msword"),
    (".xls", "application/vnd.ms-excel"),
    (".ppt", "application/vnd.ms-powerpoint"),
    (
        ".docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        ".xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        ".pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (".ts", "text/plain"),
    (".py", "text/plain"),
    (".sh", "text/plain"),
];
/// `DEFAULT_INBOUND_MEDIA_MAX_BYTES` (`gateway.max_inbound_media_bytes`).
pub const DEFAULT_INBOUND_MEDIA_MAX_BYTES: u64 = 134_217_728;
const TRUST_RECENT_DEFAULT_SECONDS: f64 = 600.0;
const DENIED_PREFIXES: &[&str] = &[
    "/etc", "/proc", "/sys", "/dev", "/root", "/boot", "/var/log", "/var/lib", "/var/run",
];
const DENIED_HOME_SUBPATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".config",
    ".azure",
    ".gcloud",
    "Library/Keychains",
];
const ROOT_CREDENTIAL_PATHS: &[&str] = &[
    ".env",
    ".op.env",
    "auth.json",
    "auth.lock",
    "credentials",
    "config.yaml",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "auth/google_oauth.json",
    "webhook_subscriptions.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "webapp",
    "sessions",
    "browser-profile",
    "state.db",
    "state.db-wal",
    "state.db-shm",
    "state.db-journal",
    "kanban.db",
    "kanban.db-wal",
    "kanban.db-shm",
    "kanban.db-journal",
];
const PROJECT_ENV_BASENAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.production",
    ".env.test",
    ".env.staging",
    ".envrc",
];
const CACHE_SUBDIRS: &[&str] = &[
    "images",
    "audio",
    "videos",
    "documents",
    "screenshots",
    "generated",
];
const CJK_TERMINATORS: &str = "（）〈〉《》：，。；！？、\u{201c}\u{201d}\u{2018}\u{2019}【】";
const TERMINAL_SENTINEL: &str = "<|eos|>";

/// Media delivery policy (`gateway.strict`, `gateway.media_delivery_allow_dirs`,
/// `gateway.trust_recent_files`, `gateway.max_inbound_media_bytes`; env wins).
#[derive(Clone, Debug)]
pub struct MediaPolicy {
    pub home: PathBuf,
    pub strict: bool,
    pub allow_dirs: Vec<PathBuf>,
    /// 0 = pure allowlist in strict mode.
    pub trust_recent_seconds: f64,
    /// 0 = unlimited.
    pub max_inbound_bytes: u64,
}

fn flag(v: Option<&serde_json::Value>, default: bool, fail_safe: bool) -> bool {
    match v {
        None | Some(serde_json::Value::Null) => default,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(other) => {
            let s = match other {
                serde_json::Value::String(s) => s.clone(),
                o => o.to_string(),
            };
            match s
                .trim()
                .trim_matches(['"', '\''])
                .trim()
                .to_lowercase()
                .as_str()
            {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" | "" => false,
                _ => fail_safe,
            }
        }
    }
}

fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

impl MediaPolicy {
    /// Policy for `home` from its config (upstream `apply_media_policy_env` + env readers).
    pub fn from_config(home: &Path, cfg: &Config) -> Self {
        let strict = match env_nonempty("HERMES_MEDIA_DELIVERY_STRICT") {
            Some(v) => flag(Some(&serde_json::Value::String(v)), false, false),
            None => flag(cfg.get("gateway.strict"), false, true),
        };
        let trust = match env_nonempty("HERMES_MEDIA_TRUST_RECENT_FILES") {
            Some(v) => flag(Some(&serde_json::Value::String(v)), true, true),
            None => flag(cfg.get("gateway.trust_recent_files"), true, false),
        };
        let trust_recent_seconds = if !trust {
            0.0
        } else {
            env_nonempty("HERMES_MEDIA_TRUST_RECENT_SECONDS")
                .and_then(|s| s.trim().parse::<f64>().ok().map(|f| f.max(0.0)))
                .unwrap_or(TRUST_RECENT_DEFAULT_SECONDS)
        };
        let raw_dirs = env_nonempty("HERMES_MEDIA_ALLOW_DIRS").unwrap_or_else(|| {
            match cfg.get("gateway.media_delivery_allow_dirs") {
                Some(serde_json::Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(path_sep()),
                Some(serde_json::Value::String(s)) => s.clone(),
                _ => String::new(),
            }
        });
        let allow_dirs = raw_dirs
            .split(path_sep())
            .flat_map(|c| c.split(','))
            .map(|r| expanduser(r.trim()))
            .filter(|p| p.is_absolute())
            .collect();
        let max_inbound_bytes = match cfg.get("gateway.max_inbound_media_bytes") {
            Some(v) => v
                .as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .map_or(DEFAULT_INBOUND_MEDIA_MAX_BYTES, |n| {
                    if n <= 0 { 0 } else { n as u64 }
                }),
            None => DEFAULT_INBOUND_MEDIA_MAX_BYTES,
        };
        MediaPolicy {
            home: home.to_path_buf(),
            strict,
            allow_dirs,
            trust_recent_seconds,
            max_inbound_bytes,
        }
    }

    fn default_for_process() -> Self {
        let home = hermes_core::home::Resolver::process().hermes_home();
        MediaPolicy {
            home,
            strict: false,
            allow_dirs: Vec::new(),
            trust_recent_seconds: TRUST_RECENT_DEFAULT_SECONDS,
            max_inbound_bytes: DEFAULT_INBOUND_MEDIA_MAX_BYTES,
        }
    }
}

fn path_sep() -> &'static str {
    if cfg!(windows) { ";" } else { ":" }
}

static POLICY: LazyLock<RwLock<Option<MediaPolicy>>> = LazyLock::new(|| RwLock::new(None));

/// Install the process-wide policy (the owner calls this at startup, like upstream's env bridge).
pub fn configure(policy: MediaPolicy) {
    *POLICY.write().unwrap_or_else(|e| e.into_inner()) = Some(policy);
}

/// The active policy.
pub fn policy() -> MediaPolicy {
    POLICY
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(MediaPolicy::default_for_process)
}

/// `gateway.max_inbound_media_bytes` (0 disables the cap).
pub fn max_inbound_media_bytes(cfg: &Config) -> u64 {
    MediaPolicy::from_config(Path::new(""), cfg).max_inbound_bytes
}

/// `os.path.expanduser`.
pub fn expanduser(p: &str) -> PathBuf {
    if (p == "~" || p.starts_with("~/"))
        && let Some(h) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(h).join(p.trim_start_matches('~').trim_start_matches('/'));
    }
    PathBuf::from(p)
}

fn ext_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

fn is_project_env_basename(name: &str) -> bool {
    PROJECT_ENV_BASENAMES.contains(&name.to_lowercase().as_str())
}

fn resolve(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok()
}

fn credential_home_roots(home: &Path) -> Vec<PathBuf> {
    let root = home
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "profiles"))
        .and_then(Path::parent)
        .map_or_else(|| home.to_path_buf(), Path::to_path_buf);
    let mut v = vec![home.to_path_buf()];
    if !v.contains(&root) {
        v.push(root.clone());
    }
    v.extend(profile_dirs(&root).into_iter().filter(|p| p != home));
    v
}

fn profile_dirs(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root.join("profiles"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

fn allowed_roots(pol: &MediaPolicy) -> Vec<PathBuf> {
    let h = &pol.home;
    let mut v: Vec<PathBuf> = [
        "image_cache",
        "audio_cache",
        "video_cache",
        "document_cache",
        "browser_screenshots",
    ]
    .iter()
    .map(|d| h.join(d))
    .collect();
    v.extend(CACHE_SUBDIRS.iter().map(|d| h.join("cache").join(d)));
    let roots = credential_home_roots(h);
    let root = roots.get(1).cloned().unwrap_or_else(|| h.clone());
    for p in profile_dirs(&root) {
        v.extend(CACHE_SUBDIRS.iter().map(|d| p.join("cache").join(d)));
        v.push(p.join("downloads").join("connectors"));
    }
    v.push(h.join("downloads").join("connectors"));
    v.extend(pol.allow_dirs.iter().cloned());
    v
}

fn under_denied_prefix(resolved: &Path, pol: &MediaPolicy) -> bool {
    let user_home = expanduser("~");
    let home_resolved = resolve(&user_home);
    let mut denied: Vec<PathBuf> = DENIED_PREFIXES.iter().map(PathBuf::from).collect();
    let mut homes = vec![user_home];
    homes.extend(
        credential_home_roots(&pol.home)
            .into_iter()
            .map(|r| r.join("home")),
    );
    for h in &homes {
        denied.extend(DENIED_HOME_SUBPATHS.iter().map(|s| h.join(s)));
    }
    for r in credential_home_roots(&pol.home) {
        denied.extend(ROOT_CREDENTIAL_PATHS.iter().map(|rel| r.join(rel)));
    }
    denied.into_iter().any(|d| {
        resolve(&d)
            .is_some_and(|rd| resolved.starts_with(&rd) && Some(&rd) != home_resolved.as_ref())
    })
}

/// Upstream `_normalize_media_tag_path`.
pub fn normalize_media_tag_path(raw: &str) -> String {
    let mut p = raw.trim();
    if p.len() >= 2 {
        let f = p.chars().next().unwrap_or(' ');
        if f == p.chars().last().unwrap_or(' ') && "`\"'".contains(f) {
            p = p[f.len_utf8()..p.len() - f.len_utf8()].trim();
        }
    }
    p.trim_start_matches(['`', '"', '\''])
        .trim_end_matches(['`', '"', '\'', ',', '.', ';', ':', ')', '}', ']'])
        .to_string()
}

/// Safe absolute file path for native media delivery, else `None`
/// (upstream `validate_media_delivery_path`).
// ponytail: docker container-path translation (`/workspace/...` → host sandbox) is not ported;
// container-absolute MEDIA paths that do not exist on the host are skipped with a warning.
pub fn validate_media_delivery_path(path: &str) -> Option<String> {
    validate_with(path, &policy())
}

fn validate_with(path: &str, pol: &MediaPolicy) -> Option<String> {
    let candidate = normalize_media_tag_path(path);
    if candidate.is_empty() || candidate.contains('\0') {
        return None;
    }
    let expanded = expanduser(&candidate);
    if !expanded.is_absolute() {
        return None;
    }
    let resolved = resolve(&expanded)?;
    if !resolved.is_file() {
        return None;
    }
    if resolved
        .file_name()
        .is_some_and(|n| is_project_env_basename(&n.to_string_lossy()))
    {
        return None;
    }
    for root in allowed_roots(pol) {
        if let Some(rr) = resolve(&root)
            && resolved.starts_with(&rr)
        {
            return Some(resolved.to_string_lossy().into_owned());
        }
    }
    if !pol.strict {
        return (!under_denied_prefix(&resolved, pol))
            .then(|| resolved.to_string_lossy().into_owned());
    }
    let recent = pol.trust_recent_seconds > 0.0
        && std::fs::metadata(&resolved)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age.as_secs_f64() <= pol.trust_recent_seconds);
    (recent && !under_denied_prefix(&resolved, pol))
        .then(|| resolved.to_string_lossy().into_owned())
}

fn ext_alternation() -> String {
    let mut exts: Vec<&str> = MEDIA_DELIVERY_EXTS
        .iter()
        .map(|e| e.trim_start_matches('.'))
        .collect();
    exts.sort_by_key(|e| std::cmp::Reverse(e.len()));
    exts.join("|")
}

static MEDIA_TAG_CLEANUP_RE: LazyLock<FRegex> = LazyLock::new(|| {
    let alt = ext_alternation();
    let cjk = CJK_TERMINATORS;
    FRegex::new(&format!(
        r#"(?i)[`"'*_]{{0,3}}MEDIA:\s*(?P<path>`[^`\n]+?`|"[^"\n]+?"|'[^'\n]+?'|(?:~/|/|[A-Za-z]:[/\\])\S+?(?:[^\S\n]+\S+?)*?\.(?:{alt}))(?:(?=[\s`"'*_,;:)\]}}\[{cjk}]|MEDIA:|\.(?:\s|$)|$)[`"'*_]{{0,3}}\.?|(?:\\[nrt])+(?=[\s`"'*_,;:)\]}}\[{cjk}]|MEDIA:|$))"#
    ))
    .expect("media tag regex")
});

static MEDIA_EXTENSIONLESS_TAG_RE: LazyLock<FRegex> = LazyLock::new(|| {
    let cjk = CJK_TERMINATORS;
    FRegex::new(&format!(
        r#"(?i)[`"'*_]{{0,3}}MEDIA:\s*(?P<path>`[^`\n]+`|"[^"\n]+"|'[^'\n]+'|(?:~/|/|[A-Za-z]:[/\\])[^\s\n`"']+?)(?=[`"'\s,;:)\]}}{cjk}]|MEDIA:|$)[`"'*_]{{0,3}}\s*"#
    ))
    .expect("extensionless regex")
});

static FENCED_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```[^\n]*\n.*?```").expect("re"));
static INLINE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`[^`\n]+`").expect("re"));
static BLOCKQUOTE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^>.*$").expect("re"));
static MEDIA_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"MEDIA:\s*$").expect("re"));
static JSON_VALUE_RE: LazyLock<FRegex> =
    LazyLock::new(|| FRegex::new(r#"(?<=[:,{\[])\s*"((?:[^"\\\n]|\\.)*)""#).expect("re"));
static JSON_MEDIA_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"MEDIA:\s*(?:~/|/|[A-Za-z]:[/\\])").expect("re"));
static MULTI_NEWLINE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").expect("re"));
static MD_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!\[([^\]]*)\]\((https?://[^\s\)]+)\)").expect("re"));
static HTML_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<img\s+src=["']?(https?://[^\s"'<>]+)["']?\s*/?>\s*(?:</img>)?"#).expect("re")
});
static LOCAL_PATH_RE: LazyLock<FRegex> = LazyLock::new(|| {
    let alt: Vec<&str> = MEDIA_DELIVERY_EXTS
        .iter()
        .map(|e| e.trim_start_matches('.'))
        .collect();
    FRegex::new(&format!(
        r"(?i)(?<![/:\w.])(?:~/|/|[A-Za-z]:[/\\])(?:[\w.\-]+[/\\])*[\w.\-]+\.(?:{})\b",
        alt.join("|")
    ))
    .expect("re")
});
static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[ \t]*[^ \t]+").expect("re"));
const IMAGE_URL_MARKERS: &[&str] = &[
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    "fal.media",
    "fal-cdn",
    "replicate.delivery",
];

fn blank_spans(text: &str, spans: &[(usize, usize)]) -> String {
    let mut out = text.as_bytes().to_vec();
    for &(s, e) in spans {
        let seg = &text[s..e];
        let mut i = s;
        for ch in seg.chars() {
            if ch != '\n' {
                for b in &mut out[i..i + ch.len_utf8()] {
                    *b = b' ';
                }
            }
            i += ch.len_utf8();
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

fn delete_spans(text: &str, spans: &[(usize, usize)]) -> String {
    if spans.is_empty() {
        return text.to_string();
    }
    let mut sorted = spans.to_vec();
    sorted.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in sorted {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (s, e) in merged {
        out.push_str(&text[pos..s]);
        pos = e;
    }
    out.push_str(&text[pos..]);
    out
}

fn mask_protected_spans(content: &str) -> String {
    let mut spans: Vec<(usize, usize)> = FENCED_CODE_RE
        .find_iter(content)
        .map(|m| (m.start(), m.end()))
        .collect();
    for m in INLINE_CODE_RE.find_iter(content) {
        let start = m.start();
        let back = content[..start]
            .char_indices()
            .rev()
            .nth(19)
            .map_or(0, |(i, _)| i);
        if MEDIA_TAIL_RE.is_match(&content[back..start]) {
            continue;
        }
        let inner = m.as_str()[1..m.as_str().len() - 1].trim();
        if inner.len() >= 6 && inner[..6].eq_ignore_ascii_case("MEDIA:") {
            let cand = normalize_media_tag_path(&inner[6..]);
            if !cand.is_empty() && validate_media_delivery_path(&cand).is_some() {
                continue;
            }
        }
        spans.push((start, m.end()));
    }
    spans.extend(
        BLOCKQUOTE_RE
            .find_iter(content)
            .map(|m| (m.start(), m.end())),
    );
    blank_spans(content, &spans)
}

fn mask_json_string_media(content: &str) -> String {
    if !content.contains('"') || !content.contains("MEDIA:") {
        return content.to_string();
    }
    let spans: Vec<(usize, usize)> = JSON_VALUE_RE
        .captures_iter(content)
        .flatten()
        .filter_map(|c| c.get(1))
        .filter(|g| JSON_MEDIA_RE.is_match(g.as_str()))
        .map(|g| (g.start(), g.end()))
        .collect();
    blank_spans(content, &spans)
}

fn terminal_sentinel_start(text: &str) -> Option<usize> {
    let end = text.trim_end().len();
    let mut start = end;
    while start >= TERMINAL_SENTINEL.len() && text[..start].ends_with(TERMINAL_SENTINEL) {
        start -= TERMINAL_SENTINEL.len();
    }
    (start < end).then_some(start)
}

fn mask_media_scan_text(text: &str) -> String {
    let masked = mask_json_string_media(&mask_protected_spans(text));
    match terminal_sentinel_start(text) {
        Some(s) => blank_spans(&masked, &[(s, text.trim_end().len())]),
        None => masked,
    }
}

fn existing_regular_file(raw: &str) -> bool {
    expanduser(raw).is_file()
}

/// `(match_start, safe_path, end_offset)` for every validated extension-less / unknown-ext tag.
fn extensionless_matches(masked: &str) -> Vec<(usize, String, usize)> {
    let known: Vec<(usize, usize)> = MEDIA_TAG_CLEANUP_RE
        .captures_iter(masked)
        .flatten()
        .filter(|c| {
            c.name("path").is_some_and(|p| {
                !p.as_str().contains("MEDIA:")
                    && existing_regular_file(&normalize_media_tag_path(p.as_str()))
            })
        })
        .filter_map(|c| c.get(0).map(|m| (m.start(), m.end())))
        .collect();
    let mut out = Vec::new();
    for c in MEDIA_EXTENSIONLESS_TAG_RE.captures_iter(masked).flatten() {
        let (Some(m), Some(p)) = (c.get(0), c.name("path")) else {
            continue;
        };
        let path = normalize_media_tag_path(p.as_str());
        let lacks_ext = !MEDIA_DELIVERY_EXTS.contains(&ext_lower(&path).as_str());
        if path.is_empty()
            || !lacks_ext
            || known.iter().any(|&(s, e)| s <= m.start() && m.start() < e)
        {
            continue;
        }
        if let Some((safe, end)) = match_extensionless_path(masked, p.start(), p.end(), &path) {
            out.push((m.start(), safe, end));
        }
    }
    out
}

fn match_extensionless_path(
    scan: &str,
    start: usize,
    end: usize,
    path: &str,
) -> Option<(String, usize)> {
    if let Some(safe) = validate_media_delivery_path(path) {
        return Some((safe, end));
    }
    let mut segment = scan[start..].split('\n').next().unwrap_or("");
    if let Some(n) = segment.get(1..).and_then(|s| s.find("MEDIA:")) {
        segment = &segment[..n + 1];
    }
    let mut pos = end - start;
    for _ in 0..8 {
        let Some(tok) = segment.get(pos..).and_then(|s| TOKEN_RE.find(s)) else {
            break;
        };
        let tok_end = pos + tok.end();
        if let Some(safe) =
            validate_media_delivery_path(&normalize_media_tag_path(&segment[..tok_end]))
        {
            return Some((safe, start + tok_end));
        }
        pos = tok_end;
    }
    None
}

fn real_media_tag_spans(masked: &str) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = MEDIA_TAG_CLEANUP_RE
        .find_iter(masked)
        .flatten()
        .map(|m| (m.start(), m.end()))
        .collect();
    spans.extend(
        extensionless_matches(masked)
            .into_iter()
            .map(|(s, _, e)| (s, e)),
    );
    spans
}

fn deliverable_tag_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = real_media_tag_spans(&mask_media_scan_text(text));
    if !spans.is_empty()
        && let Some(s) = terminal_sentinel_start(text)
    {
        spans.push((s, text.trim_end().len()));
    }
    spans
}

fn collapse(text: &str) -> String {
    MULTI_NEWLINE_RE
        .replace_all(text, "\n\n")
        .trim()
        .to_string()
}

/// Extract `MEDIA:<path>` tags and strip `[[audio_as_voice]]` / `[[as_document]]` →
/// `([(path, is_voice)], cleaned)` (upstream `extract_media`).
pub fn extract_media(content: &str) -> (Vec<(String, bool)>, String) {
    let has_voice_tag = content.contains("[[audio_as_voice]]");
    let mut cleaned = content
        .replace("[[audio_as_voice]]", "")
        .replace("[[as_document]]", "");
    let scan = mask_media_scan_text(content);
    let mut media: Vec<(String, bool)> = Vec::new();
    let mut dropped_nul = false;
    let mut add = |path: String, media: &mut Vec<(String, bool)>| {
        if path.contains('\0') {
            dropped_nul = true;
            return;
        }
        if !media.iter().any(|(p, _)| *p == path) {
            let voice =
                has_voice_tag && AUDIO_MIME_TYPES.iter().any(|(e, _)| *e == ext_lower(&path));
            media.push((path, voice));
        }
    };
    for c in MEDIA_TAG_CLEANUP_RE.captures_iter(&scan).flatten() {
        if let Some(p) = c.name("path") {
            let path = normalize_media_tag_path(p.as_str());
            if !path.is_empty() {
                let path = if path.contains('\0') {
                    path
                } else {
                    expanduser(&path).to_string_lossy().into_owned()
                };
                add(path, &mut media);
            }
        }
    }
    for (_, safe, _) in extensionless_matches(&scan) {
        add(safe, &mut media);
    }
    if !media.is_empty() || dropped_nul {
        let spans = deliverable_tag_spans(&cleaned);
        if !spans.is_empty() {
            cleaned = collapse(&delete_spans(&cleaned, &spans));
        }
    }
    (media, cleaned)
}

/// Remove MEDIA tags and voice/document markers from display text
/// (upstream `strip_media_directives_for_display`).
pub fn strip_media_directives_for_display(text: &str) -> String {
    if !has_media_directives(text) {
        return text.to_string();
    }
    let cleaned = text
        .replace("[[audio_as_voice]]", "")
        .replace("[[as_document]]", "");
    let stripped = delete_spans(&cleaned, &deliverable_tag_spans(&cleaned));
    MULTI_NEWLINE_RE
        .replace_all(&stripped, "\n\n")
        .trim_end()
        .to_string()
}

/// Whether `text` carries any media directive.
pub fn has_media_directives(text: &str) -> bool {
    text.contains("MEDIA:")
        || text.contains("[[audio_as_voice]]")
        || text.contains("[[as_document]]")
}

/// `![alt](url)` / `<img src=…>` image URLs → `([(url, alt)], cleaned)` (upstream `extract_images`).
pub fn extract_images(content: &str) -> (Vec<(String, String)>, String) {
    let mut images: Vec<(String, String)> = MD_IMAGE_RE
        .captures_iter(content)
        .filter(|c| {
            let url = c[2].to_lowercase();
            IMAGE_URL_MARKERS
                .iter()
                .any(|m| url.ends_with(m) || url.contains(m))
        })
        .map(|c| (c[2].to_string(), c[1].to_string()))
        .collect();
    images.extend(
        HTML_IMAGE_RE
            .captures_iter(content)
            .map(|c| (c[1].to_string(), String::new())),
    );
    if images.is_empty() {
        return (images, content.to_string());
    }
    let urls: Vec<&str> = images.iter().map(|(u, _)| u.as_str()).collect();
    let cleaned = MD_IMAGE_RE.replace_all(content, |c: &regex::Captures| {
        if urls.contains(&&c[2]) {
            String::new()
        } else {
            c[0].to_string()
        }
    });
    let cleaned = HTML_IMAGE_RE.replace_all(&cleaned, |c: &regex::Captures| {
        if urls.contains(&&c[1]) {
            String::new()
        } else {
            c[0].to_string()
        }
    });
    (images, collapse(&cleaned))
}

/// Bare absolute / `~/` paths with deliverable extensions that exist on disk →
/// `(expanded_paths, cleaned)` (upstream `extract_local_files`).
pub fn extract_local_files(content: &str) -> (Vec<String>, String) {
    let code: Vec<(usize, usize)> = FENCED_CODE_RE
        .find_iter(content)
        .chain(INLINE_CODE_RE.find_iter(content))
        .map(|m| (m.start(), m.end()))
        .collect();
    let mut unique: Vec<(String, String)> = Vec::new();
    for m in LOCAL_PATH_RE.find_iter(content).flatten() {
        if code.iter().any(|&(s, e)| s <= m.start() && m.start() < e) {
            continue;
        }
        let raw = m.as_str();
        let expanded = expanduser(raw).to_string_lossy().into_owned();
        if Path::new(&expanded).is_file() {
            if !unique.iter().any(|(e, _)| *e == expanded) {
                unique.push((expanded, raw.to_string()));
            }
        } else {
            tracing::info!("Skipping bare file path in reply (no file on disk): {raw}");
        }
    }
    if unique.is_empty() {
        return (Vec::new(), content.to_string());
    }
    let mut cleaned = content.to_string();
    for (_, raw) in &unique {
        cleaned = cleaned.replace(raw.as_str(), "");
    }
    (
        unique.into_iter().map(|(e, _)| e).collect(),
        collapse(&cleaned),
    )
}

/// Upstream `get_hermes_dir(new_subpath, old_name)`: a populated legacy dir wins.
fn hermes_dir(home: &Path, new_subpath: &str, old_name: &str) -> PathBuf {
    let old = home.join(old_name);
    let populated = std::fs::read_dir(&old).is_ok_and(|mut rd| rd.next().is_some());
    if populated {
        old
    } else {
        home.join(new_subpath)
    }
}

/// Cache directory for `kind` (`images|audio|videos|documents|screenshots`).
pub fn cache_dir(home: &Path, kind: &str) -> PathBuf {
    let legacy = match kind {
        "images" => "image_cache",
        "audio" => "audio_cache",
        "videos" => "video_cache",
        "documents" => "document_cache",
        "screenshots" => "browser_screenshots",
        other => other,
    };
    hermes_dir(home, &format!("cache/{kind}"), legacy)
}

fn secure_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_cache_file(dir: &Path, prefix: &str, ext: &str, data: &[u8]) -> io::Result<PathBuf> {
    // The extension is joined into a filename; refuse anything that could carry a path.
    let tail = ext.strip_prefix('.').unwrap_or("");
    if !ext.is_empty()
        && (tail.is_empty() || tail.len() > 8 || !tail.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid cache file extension: {ext:?}"),
        ));
    }
    secure_dir(dir)?;
    let path = dir.join(format!(
        "{prefix}_{}{ext}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(&path)?.write_all(data)?;
    Ok(path)
}

fn validate_size(len: usize, media_type: &str) -> io::Result<()> {
    let limit = policy().max_inbound_bytes;
    if limit > 0 && len as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Inbound {media_type} payload is too large ({len} bytes > {limit} bytes)"),
        ));
    }
    Ok(())
}

/// Upstream `_looks_like_image` (magic bytes, incl. HEIF/AVIF `ftyp` brands).
pub fn looks_like_image(data: &[u8]) -> bool {
    if data.len() >= 4
        && (data.starts_with(b"\x89PNG\r\n\x1a\n")
            || data.starts_with(b"\xff\xd8\xff")
            || data.starts_with(b"GIF87a")
            || data.starts_with(b"GIF89a")
            || data.starts_with(b"BM")
            || (data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WEBP"))
    {
        return true;
    }
    if data.len() < 12 || &data[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if !(16..=data.len()).contains(&size) {
        return false;
    }
    matches!(
        &data[8..12],
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis"
    )
}

/// Upstream `sniff_audio_ext`.
pub fn sniff_audio_ext(data: &[u8], fallback: &str) -> String {
    let fallback = if fallback.starts_with('.') {
        fallback.to_string()
    } else {
        format!(".{fallback}")
    };
    let c = if data.len() >= 8 && &data[4..8] == b"ftyp" {
        if data.len() >= 12
            && matches!(
                data[8..12].to_ascii_lowercase().as_slice(),
                b"m4a " | b"m4b "
            )
        {
            "m4a"
        } else {
            "mp4"
        }
    } else if data.starts_with(b"OggS") {
        "ogg"
    } else if data.starts_with(b"fLaC") {
        "flac"
    } else if data.starts_with(b"ID3") {
        "mp3"
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WAVE" {
        "wav"
    } else if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
        if (data[1] & 0xF6) == 0xF0 {
            "aac"
        } else {
            "mp3"
        }
    } else if data.starts_with(b"\x1a\x45\xdf\xa3") {
        "webm"
    } else {
        return fallback;
    };
    if c == "mp4" {
        ".m4a".into()
    } else {
        format!(".{c}")
    }
}

/// Cache image bytes (refuses non-image payloads).
pub fn cache_image_from_bytes(home: &Path, data: &[u8], ext: &str) -> io::Result<PathBuf> {
    validate_size(data.len(), "image")?;
    if !looks_like_image(data) {
        let snippet = String::from_utf8_lossy(&data[..data.len().min(80)]).into_owned();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Refusing to cache non-image data as {ext} (starts with: {snippet:?})"),
        ));
    }
    write_cache_file(&cache_dir(home, "images"), "img", ext, data)
}

/// Cache audio bytes under the sniffed container extension.
pub fn cache_audio_from_bytes(home: &Path, data: &[u8], ext: &str) -> io::Result<PathBuf> {
    validate_size(data.len(), "audio")?;
    write_cache_file(
        &cache_dir(home, "audio"),
        "audio",
        &sniff_audio_ext(data, ext),
        data,
    )
}

/// Cache video bytes.
pub fn cache_video_from_bytes(home: &Path, data: &[u8], ext: &str) -> io::Result<PathBuf> {
    validate_size(data.len(), "video")?;
    write_cache_file(&cache_dir(home, "videos"), "video", ext, data)
}

/// Cache document bytes as `doc_<uuid12>_<sanitized name>`.
pub fn cache_document_from_bytes(home: &Path, data: &[u8], filename: &str) -> io::Result<PathBuf> {
    let dir = cache_dir(home, "documents");
    secure_dir(&dir)?;
    let base = Path::new(filename)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut safe = base.replace('\0', "").replace('@', "_").trim().to_string();
    if safe.is_empty() || safe == "." || safe == ".." {
        safe = "document".into();
    }
    let path = dir.join(format!(
        "doc_{}_{safe}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    if path.parent() != Some(dir.as_path()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Path traversal rejected: {filename:?}"),
        ));
    }
    std::fs::write(&path, data)?;
    Ok(path)
}

/// One cached attachment (upstream `CachedMedia`).
#[derive(Clone, Debug, PartialEq)]
pub struct CachedMedia {
    pub path: PathBuf,
    pub media_type: String,
    /// `image` | `video` | `audio` | `document`.
    pub kind: &'static str,
    pub display_name: String,
}

impl CachedMedia {
    /// Transcript note pointing the agent at the file.
    pub fn context_note(&self) -> String {
        format!(
            "[{} '{}' saved at: {}]",
            self.kind,
            self.display_name,
            self.path.display()
        )
    }
}

fn lookup(table: &[(&str, &'static str)], ext: &str) -> Option<&'static str> {
    table.iter().find(|(e, _)| *e == ext).map(|(_, m)| *m)
}

/// Classify and cache attachment bytes (upstream `cache_media_bytes`); `Ok(None)` only for image
/// payloads that fail validation.
pub fn cache_media_bytes(
    home: &Path,
    data: &[u8],
    filename: &str,
    mime_type: &str,
    default_kind: Option<&str>,
) -> io::Result<Option<CachedMedia>> {
    let mime = mime_type.to_lowercase();
    let mut ext = ext_lower(filename);
    if ext.is_empty() {
        ext = [
            SUPPORTED_DOCUMENT_TYPES,
            SUPPORTED_VIDEO_TYPES,
            SUPPORTED_IMAGE_DOCUMENT_TYPES,
        ]
        .iter()
        .flat_map(|t| t.iter())
        .find(|(_, m)| *m == mime)
        .map(|(e, _)| e.to_string())
        .unwrap_or_default();
    }
    static DISPLAY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w.\- ]").expect("re"));
    let display = if filename.is_empty() {
        let e = ext.trim_start_matches('.');
        if e.is_empty() {
            "file".to_string()
        } else {
            e.to_string()
        }
    } else {
        DISPLAY_RE.replace_all(filename, "_").into_owned()
    };
    type CacheFn = fn(&Path, &[u8], &str) -> io::Result<PathBuf>;
    type Kind<'a> = (
        &'static str,
        &'a [(&'a str, &'static str)],
        &'a str,
        CacheFn,
        bool,
    );
    let kinds: [Kind; 3] = [
        (
            "image",
            SUPPORTED_IMAGE_DOCUMENT_TYPES,
            ".jpg",
            cache_image_from_bytes,
            true,
        ),
        (
            "video",
            SUPPORTED_VIDEO_TYPES,
            ".mp4",
            cache_video_from_bytes,
            false,
        ),
        (
            "audio",
            AUDIO_MIME_TYPES,
            ".ogg",
            cache_audio_from_bytes,
            true,
        ),
    ];
    for (kind, table, default_ext, cache_fn, passthrough) in kinds {
        if !(mime.starts_with(&format!("{kind}/"))
            || lookup(table, &ext).is_some()
            || default_kind == Some(kind))
        {
            continue;
        }
        let kind_ext = if lookup(table, &ext).is_some() {
            ext.as_str()
        } else {
            default_ext
        };
        let path = match cache_fn(home, data, kind_ext) {
            Ok(p) => p,
            Err(e) if kind == "image" && e.kind() == io::ErrorKind::InvalidData => return Ok(None),
            Err(e) => return Err(e),
        };
        let out_mime = if passthrough && mime.starts_with(&format!("{kind}/")) {
            mime.clone()
        } else {
            lookup(table, kind_ext).unwrap_or_default().to_string()
        };
        return Ok(Some(CachedMedia {
            path,
            media_type: out_mime,
            kind,
            display_name: display,
        }));
    }
    let fallback = if !filename.is_empty() {
        filename.to_string()
    } else if !ext.is_empty() {
        format!("document{ext}")
    } else {
        "document.bin".into()
    };
    let path = cache_document_from_bytes(home, data, &fallback)?;
    let out_mime = lookup(SUPPORTED_DOCUMENT_TYPES, &ext)
        .map(str::to_string)
        .or_else(|| (!mime.is_empty()).then(|| mime.clone()))
        .unwrap_or_else(|| "application/octet-stream".into());
    let display_name = if display.is_empty() {
        fallback
    } else {
        display
    };
    Ok(Some(CachedMedia {
        path,
        media_type: out_mime,
        kind: "document",
        display_name,
    }))
}

/// Outbound dispatch partition of a local media path.
pub fn media_kind_for_path(path: &str, is_voice: bool) -> crate::platform::MediaKind {
    use crate::platform::MediaKind;
    let ext = ext_lower(path);
    if IMAGE_EXTS.contains(&ext.as_str()) {
        if ext == ".gif" {
            MediaKind::Animation
        } else {
            MediaKind::Image
        }
    } else if VIDEO_EXTS.contains(&ext.as_str()) {
        MediaKind::Video
    } else if AUDIO_MIME_TYPES.iter().any(|(e, _)| *e == ext) {
        if is_voice {
            MediaKind::Voice
        } else {
            MediaKind::Audio
        }
    } else {
        MediaKind::Document
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static POLICY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_policy(home: &Path) -> std::sync::MutexGuard<'static, ()> {
        let guard = POLICY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        configure(MediaPolicy {
            home: home.to_path_buf(),
            strict: false,
            allow_dirs: vec![],
            trust_recent_seconds: 600.0,
            max_inbound_bytes: 1024,
        });
        guard
    }

    #[test]
    fn cache_file_extension_cannot_carry_a_path() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [".x\\..\\..\\a.bat", "./../a", ".a/b", ".", ".toolongext"] {
            assert!(
                write_cache_file(dir.path(), "img", bad, b"x").is_err(),
                "{bad}"
            );
        }
        let p = write_cache_file(dir.path(), "img", ".png", b"x").unwrap();
        assert_eq!(p.parent(), Some(dir.path()));
    }

    #[test]
    fn media_tags_are_extracted_and_stripped() {
        let (media, cleaned) = extract_media(
            "Here you go\nMEDIA:/tmp/report.pdf\n[[audio_as_voice]]\nMEDIA:/tmp/a.ogg",
        );
        assert_eq!(
            media,
            vec![
                ("/tmp/report.pdf".to_string(), false),
                ("/tmp/a.ogg".to_string(), true)
            ]
        );
        assert_eq!(cleaned, "Here you go");
    }

    #[test]
    fn media_tags_in_code_and_json_values_are_not_delivered() {
        let (media, cleaned) = extract_media("Example:\n```\nMEDIA:/tmp/x.png\n```");
        assert!(media.is_empty());
        assert!(cleaned.contains("MEDIA:/tmp/x.png"));
        let (media, _) = extract_media(r#"{"result": "MEDIA:/tmp/stale.png"}"#);
        assert!(media.is_empty());
    }

    #[test]
    fn emphasis_wrapped_and_glued_tags() {
        let (media, _) = extract_media("**MEDIA:/tmp/x.pdf** and MEDIA:/a/b.pngMEDIA:/c/d.png");
        let paths: Vec<_> = media.iter().map(|m| m.0.as_str()).collect();
        assert_eq!(paths, ["/tmp/x.pdf", "/a/b.png", "/c/d.png"]);
    }

    #[test]
    fn markdown_images_extracted_only_for_image_urls() {
        let (imgs, cleaned) =
            extract_images("look ![cat](https://x.org/cat.png) and ![doc](https://x.org/page)");
        assert_eq!(
            imgs,
            vec![("https://x.org/cat.png".to_string(), "cat".to_string())]
        );
        assert_eq!(cleaned, "look  and ![doc](https://x.org/page)");
    }

    #[test]
    fn validation_denies_credentials_allows_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let _g = with_policy(&home);
        std::fs::write(home.join("config.yaml"), "x").unwrap();
        let cached = cache_document_from_bytes(&home, b"hi", "notes.txt").unwrap();
        assert!(validate_media_delivery_path(&cached.to_string_lossy()).is_some());
        assert!(
            validate_media_delivery_path(&home.join("config.yaml").to_string_lossy()).is_none()
        );
        std::fs::write(home.join(".env.local"), "S=1").unwrap();
        assert!(validate_media_delivery_path(&home.join(".env.local").to_string_lossy()).is_none());
        assert!(validate_media_delivery_path("relative/x.png").is_none());
    }

    #[test]
    fn cache_media_rejects_html_as_image_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let _g = with_policy(tmp.path());
        assert_eq!(
            cache_media_bytes(tmp.path(), b"<html>nope", "x.png", "image/png", None).unwrap(),
            None
        );
        let png = b"\x89PNG\r\n\x1a\n0000";
        let got = cache_media_bytes(tmp.path(), png, "x.png", "", None)
            .unwrap()
            .unwrap();
        assert_eq!((got.kind, got.media_type.as_str()), ("image", "image/png"));
        assert!(got.path.starts_with(tmp.path().join("cache/images")));
        assert!(cache_video_from_bytes(tmp.path(), &[0u8; 2048], ".mp4").is_err());
        let doc = cache_media_bytes(tmp.path(), b"a,b", "../../evil@x.csv", "", None)
            .unwrap()
            .unwrap();
        assert_eq!(doc.kind, "document");
        assert!(
            doc.path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("_evil_x.csv")
        );
    }

    #[test]
    fn audio_container_sniffing() {
        assert_eq!(sniff_audio_ext(b"OggS....", ".mp3"), ".ogg");
        assert_eq!(sniff_audio_ext(b"\0\0\0\x18ftypM4A ", ".ogg"), ".m4a");
        assert_eq!(sniff_audio_ext(b"????", "oga"), ".oga");
    }
}
