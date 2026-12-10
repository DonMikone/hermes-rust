//! Host file operations (`tools/file_operations.py` native POSIX paths): paginated reads with
//! binary detection, raw reads, atomic verified writes with BOM/CRLF preservation and a lint
//! delta, deletes/moves, and find-and-replace patches.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::safety::{self, IMAGE_EXTENSIONS};
use super::tracking::{Version, hex};
use crate::difflib;

/// `_RAW_READ_MAX_BYTES`.
pub const RAW_READ_MAX_BYTES: u64 = 50 * 1024 * 1024;
const UTF8_BOM: &str = "\u{feff}";

/// Output limits (`tool_output.*`).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub max_line_length: usize,
}

impl Limits {
    pub fn from_config(cfg: &hermes_core::Config) -> Self {
        let get = |k: &str, d: usize| match cfg.get(&format!("tool_output.{k}")) {
            Some(Value::Number(n)) => n.as_i64().filter(|v| *v >= 1).map_or(d, |v| v as usize),
            Some(Value::String(s)) => s
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|v| *v >= 1)
                .map_or(d, |v| v as usize),
            _ => d,
        };
        Limits {
            max_bytes: get("max_bytes", 50_000),
            max_lines: get("max_lines", 2000),
            max_line_length: get("max_line_length", 2000),
        }
    }
}

/// `ReadResult` (field order = `to_dict` order; `None`/empty omitted).
#[derive(Debug, Default, Clone)]
pub struct ReadResult {
    pub content: String,
    pub total_lines: u64,
    pub file_size: u64,
    pub truncated: bool,
    pub truncated_lines: Option<bool>,
    pub hint: Option<String>,
    pub is_binary: bool,
    pub is_image: bool,
    pub error: Option<String>,
    pub not_found: bool,
    pub similar_files: Vec<String>,
    pub snapshot: Option<Version>,
    pub content_sha256: Option<String>,
    pub too_large: bool,
}

impl ReadResult {
    pub fn err(e: impl Into<String>) -> Self {
        ReadResult {
            error: Some(e.into()),
            ..Default::default()
        }
    }

    pub fn to_dict(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("content".into(), self.content.clone().into());
        m.insert("total_lines".into(), self.total_lines.into());
        m.insert("file_size".into(), self.file_size.into());
        m.insert("truncated".into(), self.truncated.into());
        if let Some(t) = self.truncated_lines {
            m.insert("truncated_lines".into(), t.into());
        }
        if let Some(h) = &self.hint {
            m.insert("hint".into(), h.clone().into());
        }
        m.insert("is_binary".into(), self.is_binary.into());
        m.insert("is_image".into(), self.is_image.into());
        if let Some(e) = &self.error {
            m.insert("error".into(), e.clone().into());
        }
        m.insert("not_found".into(), self.not_found.into());
        if !self.similar_files.is_empty() {
            m.insert("similar_files".into(), self.similar_files.clone().into());
        }
        m
    }
}

/// `WriteResult`.
#[derive(Debug, Default, Clone)]
pub struct WriteResult {
    pub bytes_written: usize,
    pub dirs_created: bool,
    pub verified: Option<bool>,
    pub content_sha256: Option<String>,
    pub lint: Option<Value>,
    pub error: Option<String>,
}

impl WriteResult {
    pub fn err(e: impl Into<String>) -> Self {
        WriteResult {
            error: Some(e.into()),
            ..Default::default()
        }
    }

    pub fn to_dict(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("bytes_written".into(), self.bytes_written.into());
        m.insert("dirs_created".into(), self.dirs_created.into());
        if let Some(v) = self.verified {
            m.insert("verified".into(), v.into());
        }
        if let Some(l) = &self.lint {
            m.insert("lint".into(), l.clone());
        }
        if let Some(e) = &self.error {
            m.insert("error".into(), e.clone().into());
        }
        m
    }
}

/// `PatchResult`.
#[derive(Debug, Default, Clone)]
pub struct PatchResult {
    pub success: bool,
    pub diff: String,
    pub files_modified: Vec<String>,
    pub files_created: Vec<String>,
    pub files_deleted: Vec<String>,
    pub lint: Option<Value>,
    pub error: Option<String>,
    pub no_change: bool,
    pub note: Option<String>,
    /// (path, read sha256, written sha256).
    pub writes: Vec<(String, Option<String>, Option<String>)>,
}

impl PatchResult {
    pub fn err(e: impl Into<String>) -> Self {
        PatchResult {
            error: Some(e.into()),
            ..Default::default()
        }
    }

    pub fn to_dict(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("success".into(), self.success.into());
        if self.no_change {
            m.insert("no_change".into(), true.into());
        }
        if let Some(n) = self.note.as_ref().filter(|n| !n.is_empty()) {
            m.insert("note".into(), n.clone().into());
        }
        if !self.diff.is_empty() {
            m.insert("diff".into(), self.diff.clone().into());
        }
        for (k, v) in [
            ("files_modified", &self.files_modified),
            ("files_created", &self.files_created),
            ("files_deleted", &self.files_deleted),
        ] {
            if !v.is_empty() {
                m.insert(k.into(), v.clone().into());
            }
        }
        if let Some(l) = self
            .lint
            .as_ref()
            .filter(|l| l.as_object().is_none_or(|o| !o.is_empty()))
        {
            m.insert("lint".into(), l.clone());
        }
        if let Some(e) = self.error.as_ref().filter(|e| !e.is_empty()) {
            m.insert("error".into(), e.clone().into());
        }
        m
    }
}

/// Magic-byte names (`_MAGIC_SIGNATURES`).
const MAGIC: &[(&[u8], &str)] = &[
    (b"\x89PNG\r\n\x1a\n", "PNG image data"),
    (b"\xff\xd8\xff", "JPEG image data"),
    (b"GIF87a", "GIF image data"),
    (b"GIF89a", "GIF image data"),
    (b"%PDF-", "PDF document"),
    (b"PK\x03\x04", "Zip archive data"),
    (b"\x1f\x8b", "gzip compressed data"),
    (b"\x7fELF", "ELF executable"),
    (b"MZ", "Windows PE executable"),
    (b"\xcf\xfa\xed\xfe", "Mach-O executable (64-bit)"),
    (b"\xca\xfe\xba\xbe", "Mach-O universal binary / Java class"),
    (b"SQLite format 3\x00", "SQLite database"),
    (b"OggS", "Ogg container"),
    (b"fLaC", "FLAC audio"),
    (b"ID3", "MP3 audio (ID3 tag)"),
    (b"\x00\x00\x00", "ISO media container (MP4/MOV family)"),
    (b"BM", "BMP image data"),
    (b"II*\x00", "TIFF image data (little-endian)"),
    (b"MM\x00*", "TIFF image data (big-endian)"),
];

pub fn identify_binary_bytes(sample: &[u8]) -> &'static str {
    for (prefix, name) in MAGIC {
        if sample.starts_with(prefix) {
            if name.starts_with("ISO media") && sample.get(4..8) != Some(b"ftyp") {
                continue;
            }
            return name;
        }
    }
    "unknown binary"
}

/// `describe_binary_file`.
pub fn describe_binary_file(sample: &[u8], size: u64) -> String {
    let kind = identify_binary_bytes(sample);
    let s = if size >= 1024 * 1024 {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    } else if size >= 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else {
        format!("{size} bytes")
    };
    format!("Binary file ({kind}, {s}) — cannot display as text.")
}

/// `_is_likely_binary_bytes`.
pub fn is_likely_binary_bytes(sample: &[u8]) -> bool {
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    match std::str::from_utf8(sample) {
        Ok(_) => false,
        Err(e) => !(e.valid_up_to() >= sample.len().saturating_sub(3) && e.error_len().is_none()),
    }
}

/// Python `bytes.decode("utf-8", errors="replace")`.
fn decode_replace(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `_add_line_numbers`.
pub fn add_line_numbers(content: &str, start: u64, max_line_length: usize) -> String {
    let content = content.strip_suffix('\n').unwrap_or(content);
    let mut out = String::with_capacity(content.len() + 8 * (content.len() / 40 + 1));
    for (i, line) in content.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&(start + i as u64).to_string());
        out.push('|');
        if line.chars().count() <= max_line_length {
            out.push_str(line);
        } else {
            out.extend(line.chars().take(max_line_length));
            out.push_str("... [truncated]");
        }
    }
    out
}

fn not_regular_error(path: &str) -> ReadResult {
    ReadResult::err(format!(
        "Cannot read '{path}': not a regular file (directory, dangling symlink, FIFO, socket, or device). Reading it could block indefinitely."
    ))
}

/// `_suggest_similar_files`.
fn suggest_similar_files(path: &str) -> ReadResult {
    let p = Path::new(path);
    let dir = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let filename = p
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = filename.to_lowercase();
    let stem = |s: &str| {
        let t = s.trim_start_matches('.');
        let off = s.len() - t.len();
        t.rfind('.')
            .map_or(s.to_owned(), |i| s[..off + i].to_owned())
    };
    let base_no_ext = stem(&filename).to_lowercase();
    let ext = safety::splitext_lower(&filename);
    let mut entries: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    entries.truncate(50);
    let mut scored: Vec<(u32, String)> = Vec::new();
    for f in entries {
        let lf = f.to_lowercase();
        let mut score = if lf == lower {
            100
        } else if stem(&f).to_lowercase() == base_no_ext {
            90
        } else if lf.starts_with(&lower) || lower.starts_with(&lf) {
            70
        } else if lf.contains(&lower) {
            60
        } else if lower.contains(&lf) && lf.chars().count() > 2 {
            40
        } else if !ext.is_empty() && safety::splitext_lower(&f) == ext {
            let a: std::collections::HashSet<char> = lower.chars().collect();
            let b: std::collections::HashSet<char> = lf.chars().collect();
            let common = a.intersection(&b).count() as f64;
            if common >= (lower.chars().count().max(lf.chars().count()) as f64) * 0.4 {
                30
            } else {
                0
            }
        } else {
            0
        };
        if score == 0 && difflib::ratio(&lower, &lf) >= 0.8 {
            score = 50;
        }
        if score > 0 {
            let shown = if dir == Path::new(".") && !path.contains('/') {
                format!("./{f}").trim_start_matches("./").to_owned()
            } else {
                dir.join(&f).to_string_lossy().into_owned()
            };
            scored.push((score, shown));
        }
    }
    scored.sort_by_key(|s| std::cmp::Reverse(s.0));
    ReadResult {
        error: Some(format!("File not found: {path}")),
        not_found: true,
        similar_files: scored.into_iter().take(5).map(|s| s.1).collect(),
        ..Default::default()
    }
}

/// Native paginated read (`_read_file_native`). `path` is absolute.
pub fn read_file(path: &str, offset: u64, limit: u64, limits: Limits) -> ReadResult {
    let full = Path::new(path);
    let md = match std::fs::metadata(full) {
        Ok(m) => m,
        Err(_) => {
            if std::fs::symlink_metadata(full).is_ok() {
                return not_regular_error(path);
            }
            return suggest_similar_files(path);
        }
    };
    if !md.is_file() {
        return not_regular_error(path);
    }
    let file_size = md.len();
    if IMAGE_EXTENSIONS.contains(&safety::splitext_lower(path).as_str()) {
        return ReadResult {
            is_image: true,
            is_binary: true,
            file_size,
            hint: Some("Image file detected. Automatically redirected to vision_analyze tool. Use vision_analyze with this file path to inspect the image contents.".into()),
            ..Default::default()
        };
    }
    let clamp = 4 * limits.max_line_length + 1;
    let end_line = offset + limit - 1;
    let Ok(mut fh) = std::fs::File::open(full) else {
        return ReadResult::err(format!("Failed to read file: {path}"));
    };
    let mut sample = vec![0u8; 1000];
    let n = read_up_to(&mut fh, &mut sample);
    sample.truncate(n);
    if safety::has_binary_extension(path) || is_likely_binary_bytes(&sample) {
        if let Some(r) = try_read_utf16(path, offset, limit, file_size, limits) {
            return r;
        }
        return ReadResult {
            is_binary: true,
            file_size,
            error: Some(describe_binary_file(&sample, file_size)),
            ..Default::default()
        };
    }
    let Ok(mut fh) = std::fs::File::open(full) else {
        return ReadResult::err(format!("Failed to read file: {path}"));
    };
    let mut digest = Sha256::new();
    let mut page: Vec<u8> = Vec::new();
    let mut total_lines = 0u64;
    let mut lineno = 1u64;
    let mut kept: Vec<u8> = Vec::new();
    let mut have_partial = false;
    let mut last_byte: Option<u8> = None;
    let mut chunk = vec![0u8; 1 << 20];
    loop {
        let n = match fh.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return ReadResult::err(format!("Failed to read file: {path}")),
        };
        let c = &chunk[..n];
        digest.update(c);
        last_byte = c.last().copied();
        if lineno > end_line {
            total_lines += c.iter().filter(|b| **b == b'\n').count() as u64;
            have_partial = c.last() != Some(&b'\n');
            continue;
        }
        let mut pos = 0;
        while pos < n {
            let in_page = offset <= lineno && lineno <= end_line;
            match c[pos..].iter().position(|b| *b == b'\n') {
                None => {
                    if in_page && kept.len() < clamp {
                        let take = (clamp - kept.len()).min(n - pos);
                        kept.extend_from_slice(&c[pos..pos + take]);
                    }
                    have_partial = true;
                    break;
                }
                Some(rel) => {
                    let nl = pos + rel;
                    if in_page {
                        if kept.len() < clamp {
                            let end = nl.min(pos + (clamp - kept.len()));
                            kept.extend_from_slice(&c[pos..end]);
                        }
                        page.extend_from_slice(&kept);
                        page.push(b'\n');
                    }
                    kept.clear();
                    have_partial = false;
                    total_lines += 1;
                    lineno += 1;
                    pos = nl + 1;
                }
            }
        }
    }
    if have_partial && offset <= lineno && lineno <= end_line {
        page.extend_from_slice(&kept);
        page.push(b'\n');
    }
    let read_output = decode_replace(&page);
    let ends_nl = (file_size > 0).then_some(last_byte == Some(b'\n'));
    let mut r = assemble_read_result(
        read_output,
        offset,
        end_line,
        total_lines,
        file_size,
        ends_nl,
        limits,
    );
    let m = super::tracking::file_metadata(path);
    r.snapshot = m.map(|m| (m, digest.finalize().into()));
    r
}

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n
}

/// `_assemble_read_result`.
fn assemble_read_result(
    mut read_output: String,
    offset: u64,
    end_line: u64,
    mut total_lines: u64,
    file_size: u64,
    ends_nl: Option<bool>,
    limits: Limits,
) -> ReadResult {
    if file_size > 0 && ends_nl == Some(false) {
        total_lines += 1;
    }
    if offset == 1
        && let Some(s) = read_output.strip_prefix(UTF8_BOM)
    {
        read_output = s.to_owned();
    }
    let truncated = total_lines > end_line;
    let hint = truncated.then(|| {
        format!("Use offset={} to continue reading (showing {offset}-{end_line} of {total_lines} lines)", end_line + 1)
    });
    if !truncated && read_output.ends_with('\n') && ends_nl == Some(false) {
        read_output.pop();
    }
    if file_size == 0 {
        return ReadResult {
            hint: Some("File is empty (0 bytes).".into()),
            ..Default::default()
        };
    }
    if offset > total_lines && total_lines > 0 {
        return ReadResult {
            total_lines,
            file_size,
            hint: Some(format!(
                "Note: offset {offset} is beyond the end of the file ({total_lines} lines total). Retry with offset <= {total_lines}."
            )),
            ..Default::default()
        };
    }
    let truncated_lines = read_output
        .split('\n')
        .any(|l| l.chars().count() > limits.max_line_length);
    ReadResult {
        content: add_line_numbers(&read_output, offset, limits.max_line_length),
        total_lines,
        file_size,
        truncated,
        hint,
        truncated_lines: truncated_lines.then_some(true),
        ..Default::default()
    }
}

/// UTF-16 rescue (`_try_read_utf16`): BOM or zero-byte parity over the first 512 bytes.
fn try_read_utf16(
    path: &str,
    offset: u64,
    limit: u64,
    file_size: u64,
    limits: Limits,
) -> Option<ReadResult> {
    if safety::has_binary_extension(path) || file_size > 10 * 1024 * 1024 {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    let sample = &data[..data.len().min(512)];
    let le = if sample.starts_with(&[0xfe, 0xff]) {
        false
    } else if sample.starts_with(&[0xff, 0xfe]) {
        true
    } else {
        let odd = sample
            .iter()
            .skip(1)
            .step_by(2)
            .filter(|b| **b == 0)
            .count();
        let even = sample.iter().step_by(2).filter(|b| **b == 0).count();
        if even == 0 && odd >= 2 {
            true
        } else if odd == 0 && even >= 2 {
            false
        } else {
            return None;
        }
    };
    let enc = if le { "UTF-16-LE" } else { "UTF-16-BE" };
    let units: Vec<u16> = data
        .chunks(2)
        .map(|c| {
            let pair = [c[0], *c.get(1).unwrap_or(&0)];
            if le {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        })
        .collect();
    let mut text = String::from_utf16_lossy(&units);
    if data.len() % 2 == 1 {
        text.pop();
        text.push('\u{fffd}');
    }
    let text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let total = lines.len() as u64;
    let content = lines
        .iter()
        .skip((offset - 1) as usize)
        .take(limit as usize)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let end_line = offset + limit - 1;
    let truncated = total > end_line;
    let mut hint = vec![format!(
        "Transcoded from {enc} to UTF-8 for display. Text edits via patch/write_file would re-encode as UTF-8."
    )];
    if truncated {
        hint.push(format!(
            "Use offset={} to continue reading (showing {offset}-{end_line} of {total} lines)",
            end_line + 1
        ));
    }
    let tl = content
        .split('\n')
        .any(|l| l.chars().count() > limits.max_line_length);
    Some(ReadResult {
        content: add_line_numbers(&content, offset, limits.max_line_length),
        total_lines: total,
        file_size,
        truncated,
        hint: Some(hint.join(" ")),
        truncated_lines: tl.then_some(true),
        ..Default::default()
    })
}

/// `read_file_raw`: whole file, BOM stripped, lossless (invalid UTF-8 refused as binary).
pub fn read_file_raw(path: &str) -> ReadResult {
    let p = Path::new(path);
    let md = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(_) => {
            if std::fs::symlink_metadata(p).is_ok() {
                return not_regular_error(path);
            }
            return suggest_similar_files(path);
        }
    };
    if !md.is_file() {
        return not_regular_error(path);
    }
    let size = md.len();
    if IMAGE_EXTENSIONS.contains(&safety::splitext_lower(path).as_str()) {
        return ReadResult {
            is_image: true,
            is_binary: true,
            file_size: size,
            ..Default::default()
        };
    }
    if size > RAW_READ_MAX_BYTES {
        return ReadResult {
            file_size: size,
            too_large: true,
            error: Some(format!(
                "File is too large ({} bytes, limit is {}). Read a range with offset/limit instead.",
                group(size),
                group(RAW_READ_MAX_BYTES)
            )),
            ..Default::default()
        };
    }
    let data = match std::fs::read(p) {
        Ok(d) => d,
        Err(e) => return ReadResult::err(format!("Failed to read file: {e}")),
    };
    let sample = &data[..data.len().min(1000)];
    if safety::has_binary_extension(path) || is_likely_binary_bytes(sample) {
        return ReadResult {
            is_binary: true,
            file_size: size,
            error: Some(describe_binary_file(sample, size)),
            ..Default::default()
        };
    }
    // ponytail: bytes past the 1000-byte sample that are not UTF-8 are refused instead of
    // round-tripped via surrogateescape; widen if real files hit it.
    let Ok(text) = String::from_utf8(data.clone()) else {
        return ReadResult {
            is_binary: true,
            file_size: size,
            error: Some(describe_binary_file(sample, size)),
            ..Default::default()
        };
    };
    let content = text
        .strip_prefix(UTF8_BOM)
        .map(str::to_owned)
        .unwrap_or(text);
    ReadResult {
        content,
        file_size: size,
        content_sha256: Some(hex(&Sha256::digest(&data))),
        ..Default::default()
    }
}

/// `f"{n:,}"`.
pub fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn detect_line_ending(sample: &str) -> Option<&'static str> {
    let head: String = sample.chars().take(4096).collect();
    if head.contains("\r\n") {
        Some("\r\n")
    } else if head.contains('\n') {
        Some("\n")
    } else {
        None
    }
}

fn normalize_line_endings(text: &str, target: &str) -> String {
    let lf = text.replace("\r\n", "\n").replace('\r', "\n");
    if target == "\r\n" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

/// In-process syntax linters (`LINTERS_INPROC`): `(ok, error)`; `None` = no linter.
fn lint_inproc(ext: &str, content: &str) -> Option<(bool, String)> {
    match ext {
        ".json" => Some(
            match serde_json::from_str::<serde::de::IgnoredAny>(content) {
                Ok(_) => (true, String::new()),
                Err(e) => (false, format!("JSONDecodeError: {e}")),
            },
        ),
        ".yaml" | ".yml" => Some(match yaml_rust2::YamlLoader::load_from_str(content) {
            Ok(_) => (true, String::new()),
            Err(e) => (false, format!("YAMLError: {e}")),
        }),
        // ponytail: .py/.toml in-process linters (ast/tomllib) are not ported; they report skipped.
        _ => None,
    }
}

const FAIL_CLOSED_EXTS: [&str; 4] = [".json", ".yaml", ".yml", ".toml"];

fn lint_result(ext: &str, content: &str) -> Value {
    match lint_inproc(ext, content) {
        None => json!({"status": "skipped", "message": format!("No linter for {ext} files")}),
        Some((true, _)) => json!({"status": "ok", "output": ""}),
        Some((false, e)) => json!({"status": "error", "output": e}),
    }
}

/// `_check_lint_delta`.
fn lint_delta(ext: &str, pre: Option<&str>, post: &str) -> Value {
    let p = lint_result(ext, post);
    if p["status"] != "error" {
        return p;
    }
    let Some(pre) = pre else { return p };
    let before = lint_result(ext, pre);
    let Some(pre_out) = before["output"]
        .as_str()
        .filter(|o| before["status"] == "error" && !o.is_empty())
    else {
        return p;
    };
    let pre_lines: std::collections::HashSet<&str> = pre_out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let post_out = p["output"].as_str().unwrap_or_default();
    let new: Vec<&str> = post_out
        .lines()
        .filter(|l| !l.trim().is_empty() && !pre_lines.contains(l.trim()))
        .collect();
    if new.is_empty() {
        return json!({"status": "error", "output": post_out, "message": "Pre-existing lint errors — this edit didn't introduce new ones but the file is still broken."});
    }
    json!({"status": "error", "output": format!("New lint errors introduced by this edit (pre-existing errors filtered out):\n{}", new.join("\n"))})
}

/// Atomic write keeping a symlink's target and an existing file's mode.
fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mode = if target.exists() {
        hermes_core::fsutil::Mode::Preserve
    } else {
        hermes_core::fsutil::Mode::PreserveOr(0o644)
    };
    hermes_core::fsutil::atomic_write(&target, data, mode).map_err(|e| e.to_string())
}

/// `write_file`: deny list → syntax gate → BOM/CRLF preservation → atomic write → verify → lint.
pub fn write_file(
    path: &str,
    content: &str,
    pre_content: Option<&str>,
    home: &Path,
) -> WriteResult {
    let p = Path::new(path);
    if let Some(d) = safety::get_write_denied_error(p, home, "Write") {
        return WriteResult::err(d);
    }
    let ext = safety::splitext_lower(path);
    if FAIL_CLOSED_EXTS.contains(&ext.as_str())
        && let Some((false, err)) = lint_inproc(&ext, content)
    {
        return WriteResult::err(format!(
            "Refusing to write '{path}': candidate content fails {ext} syntax validation ({err}). The file was NOT created or modified. Fix the content and retry."
        ));
    }
    let existing = std::fs::read(p).ok();
    let has_bom = existing
        .as_ref()
        .is_some_and(|d| d.starts_with(UTF8_BOM.as_bytes()));
    let pre_owned;
    let pre = match pre_content {
        Some(p) => Some(p),
        None if lint_inproc(&ext, "").is_some() => {
            pre_owned = existing
                .as_ref()
                .and_then(|d| String::from_utf8(d.clone()).ok());
            pre_owned.as_deref()
        }
        None => None,
    };
    let original_ending = existing
        .as_ref()
        .and_then(|d| detect_line_ending(&String::from_utf8_lossy(&d[..d.len().min(8192)])));
    let mut content = content.to_owned();
    if original_ending == Some("\r\n") {
        content = normalize_line_endings(&content, "\r\n");
    }
    if has_bom && !content.starts_with(UTF8_BOM) {
        content.insert_str(0, UTF8_BOM);
    }
    let dirs_created = p.parent().is_some_and(|d| !d.as_os_str().is_empty());
    let bytes = content.as_bytes();
    if let Err(e) = atomic_write(p, bytes) {
        return WriteResult::err(format!("Failed to write file: {e}"));
    }
    let sha = hex(&Sha256::digest(bytes));
    let verified = match std::fs::read(p) {
        Ok(d) if hex(&Sha256::digest(&d)) == sha => true,
        Ok(_) => {
            return WriteResult::err(format!(
                "Post-write verification failed for {path}: on-disk sha256 does not match the intended content. The write did not persist correctly; re-read the file and retry."
            ));
        }
        Err(_) => {
            return WriteResult::err(format!(
                "Post-write verification failed: could not re-read {path}"
            ));
        }
    };
    let lint = lint_delta(&ext, pre, &content);
    WriteResult {
        bytes_written: bytes.len(),
        dirs_created,
        verified: Some(verified),
        content_sha256: Some(sha),
        lint: Some(lint),
        error: None,
    }
}

/// `entry_write_denied` (delete/move act on the directory entry).
pub fn entry_write_denied(path: &str, home: &Path, verb: &str) -> Option<String> {
    let p = Path::new(path);
    let entry = p
        .parent()
        .map(safety::resolve_lenient)
        .map(|parent| parent.join(p.file_name().unwrap_or_default()));
    safety::get_write_denied_error(p, home, verb)
        .or_else(|| entry.and_then(|e| safety::get_write_denied_error(&e, home, verb)))
}

pub fn delete_file(path: &str, home: &Path) -> WriteResult {
    if let Some(d) = entry_write_denied(path, home, "Delete") {
        return WriteResult::err(d);
    }
    let p = Path::new(path);
    let res = match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => Err(format!("is a directory: {path}")),
        Ok(_) => std::fs::remove_file(p).map_err(|e| e.to_string()),
        Err(_) => Ok(()),
    };
    match res {
        Ok(()) => WriteResult::default(),
        Err(e) => WriteResult::err(format!("Failed to delete {path}: {e}")),
    }
}

pub fn move_file(src: &str, dst: &str, home: &Path) -> WriteResult {
    for p in [src, dst] {
        if let Some(d) = entry_write_denied(p, home, "Move") {
            return WriteResult::err(d);
        }
    }
    if let Some(parent) = Path::new(dst)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::rename(src, dst) {
        Ok(()) => WriteResult::default(),
        Err(e) => WriteResult::err(format!("Failed to move {src} -> {dst}: {e}")),
    }
}

/// `patch_replace`.
pub fn patch_replace(
    path: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    home: &Path,
) -> PatchResult {
    if let Some(d) = safety::get_write_denied_error(Path::new(path), home, "Write") {
        return PatchResult::err(d);
    }
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(_) => return PatchResult::err(format!("Failed to read file: {path}")),
    };
    let Ok(raw) = String::from_utf8(data.clone()) else {
        return PatchResult::err(format!("Failed to read file: {path}"));
    };
    let content = raw.strip_prefix(UTF8_BOM).unwrap_or(&raw);
    let mut notes = Vec::new();
    let (mut new_content, count, strategy, error) = crate::fuzzy_match::fuzzy_find_and_replace(
        content,
        old,
        new,
        replace_all,
        Some(&mut notes),
    );
    if error.is_some() || count == 0 {
        if crate::fuzzy_match::is_already_applied(content, old, new) {
            return PatchResult {
                success: true,
                no_change: true,
                note: Some(format!(
                    "File already contains the target text — the edit appears to be already applied to {path}. No write performed; do not re-send this patch."
                )),
                ..Default::default()
            };
        }
        let mut msg =
            error.unwrap_or_else(|| format!("Could not find match for old_string in {path}"));
        msg += &crate::fuzzy_match::format_no_match_hint(&msg, count, old, content);
        return PatchResult::err(msg);
    }
    if let Some(ending) = detect_line_ending(content) {
        new_content = normalize_line_endings(&new_content, ending);
    }
    let w = write_file(path, &new_content, Some(&raw), home);
    if let Some(e) = w.error {
        return PatchResult::err(format!("Failed to write changes: {e}"));
    }
    if let Some(e) = verify_patch_persisted(path, &new_content) {
        return PatchResult::err(e);
    }
    let note: Vec<String> = notes
        .into_iter()
        .chain(crate::fuzzy_match::boundary_note(
            [strategy.as_deref()],
            "old_string's",
            "",
        ))
        .collect();
    PatchResult {
        success: true,
        diff: difflib::text_diff(
            content,
            &new_content,
            &format!("a/{path}"),
            &format!("b/{path}"),
        ),
        files_modified: vec![path.to_owned()],
        lint: w.lint,
        note: (!note.is_empty()).then(|| note.join("\n")),
        writes: vec![(
            path.to_owned(),
            Some(hex(&Sha256::digest(&data))),
            w.content_sha256,
        )],
        ..Default::default()
    }
}

/// `_verify_patch_persisted`.
pub fn verify_patch_persisted(path: &str, new_content: &str) -> Option<String> {
    let Ok(data) = std::fs::read(path) else {
        return Some(format!(
            "Post-write verification failed: could not re-read {path}"
        ));
    };
    let text = String::from_utf8_lossy(&data);
    let bomless = text.strip_prefix(UTF8_BOM).unwrap_or(&text);
    let on_disk = bomless.replace("\r\n", "\n").replace('\r', "\n");
    let intended = new_content.replace("\r\n", "\n").replace('\r', "\n");
    (on_disk != intended).then(|| {
        format!(
            "Post-write verification failed for {path}: on-disk content differs from intended write (wrote {} chars, read back {} chars after normalizing line endings). The patch did not persist. Re-read the file and try again.",
            intended.chars().count(),
            on_disk.chars().count()
        )
    })
}

/// `directory_listing` (`ls -la` view), capped at 500 entries and `max_chars`.
pub fn directory_listing(path: &Path, max_chars: usize) -> Map<String, Value> {
    struct Item {
        name: String,
        kind: &'static str,
        size: u64,
        mtime: String,
        target: Option<String>,
    }
    let mut items: Vec<Item> = std::fs::read_dir(path)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let md = std::fs::symlink_metadata(e.path()).ok()?;
                    let ft = md.file_type();
                    let kind = if ft.is_dir() {
                        "dir"
                    } else if ft.is_symlink() {
                        "link"
                    } else if ft.is_file() {
                        "file"
                    } else {
                        "other"
                    };
                    let mtime = md
                        .modified()
                        .ok()
                        .map(|t| {
                            chrono::DateTime::<chrono::Local>::from(t)
                                .format("%Y-%m-%d %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default();
                    let target = (kind == "link").then(|| {
                        std::fs::read_link(e.path())
                            .map(|t| t.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    });
                    Some(Item {
                        name: e.file_name().to_string_lossy().into_owned(),
                        kind,
                        size: md.len(),
                        mtime,
                        target,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    items.sort_by(|a, b| (a.kind != "dir", &a.name).cmp(&(b.kind != "dir", &b.name)));
    let dirs = items.iter().filter(|i| i.kind == "dir").count();
    let shown_path = path.to_string_lossy();
    let header = format!(
        "{shown_path}: {} entries ({dirs} dirs, {} other). size  mtime  name",
        items.len(),
        items.len() - dirs
    );
    let mut used = header.chars().count();
    let mut rows = vec![header];
    let mut shown = 0;
    for it in items.iter().take(500) {
        let name = format!("{}{}", it.name, if it.kind == "dir" { "/" } else { "" });
        let link = it
            .target
            .as_ref()
            .map(|t| format!(" -> {t}"))
            .unwrap_or_default();
        let mut display = format!("{name}{link}");
        if display.chars().any(|c| c.is_control()) {
            display = format!("{display:?}").replace('"', "'");
        }
        let row = format!("{:>10}  {}  {display}", it.size, it.mtime);
        used += 1 + row.chars().count();
        if used > max_chars {
            break;
        }
        rows.push(row);
        shown += 1;
    }
    let mut m = Map::new();
    m.insert("path".into(), shown_path.into_owned().into());
    m.insert("is_directory".into(), true.into());
    m.insert("total_entries".into(), items.len().into());
    m.insert("content".into(), rows.join("\n").into());
    if items.len() > shown {
        m.insert("truncated".into(), true.into());
        m.insert(
            "hint".into(),
            format!("Showing {shown} of {} entries. Use search_files with target='files' and a glob to narrow it.", items.len()).into(),
        );
    }
    m
}

/// Resolve `path` with `~` and the task base (helper for tests and callers outside mod.rs).
pub fn join_base(base: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lim() -> Limits {
        Limits {
            max_bytes: 50_000,
            max_lines: 2000,
            max_line_length: 2000,
        }
    }

    #[test]
    fn read_paginates_and_hints() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.txt");
        std::fs::write(&f, "one\ntwo\nthree\n").unwrap();
        let r = read_file(f.to_str().unwrap(), 1, 2, lim());
        assert_eq!(r.content, "1|one\n2|two");
        assert_eq!(r.total_lines, 3);
        assert!(r.truncated);
        assert_eq!(
            r.hint.as_deref(),
            Some("Use offset=3 to continue reading (showing 1-2 of 3 lines)")
        );
        let r = read_file(f.to_str().unwrap(), 3, 10, lim());
        assert_eq!(r.content, "3|three");
        assert!(!r.truncated);
    }

    #[test]
    fn read_no_trailing_newline_and_empty() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("b.txt");
        std::fs::write(&f, "x\ny").unwrap();
        let r = read_file(f.to_str().unwrap(), 1, 10, lim());
        assert_eq!((r.content.as_str(), r.total_lines), ("1|x\n2|y", 2));
        std::fs::write(&f, "").unwrap();
        let r = read_file(f.to_str().unwrap(), 1, 10, lim());
        assert_eq!(r.hint.as_deref(), Some("File is empty (0 bytes)."));
        let r = read_file(d.path().join("nope.txt").to_str().unwrap(), 1, 10, lim());
        assert!(r.not_found);
    }

    #[test]
    fn binary_detection() {
        assert!(is_likely_binary_bytes(b"a\x00b"));
        assert!(!is_likely_binary_bytes("héllo".as_bytes()));
        assert!(!is_likely_binary_bytes(&"é".as_bytes()[..1]));
        assert_eq!(
            describe_binary_file(b"\x89PNG\r\n\x1a\nxx", 2048),
            "Binary file (PNG image data, 2.0 KB) — cannot display as text."
        );
    }

    #[test]
    fn write_preserves_crlf_and_bom() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.txt");
        std::fs::write(&f, "\u{feff}a\r\nb\r\n").unwrap();
        let w = write_file(f.to_str().unwrap(), "x\ny\n", None, d.path());
        assert_eq!(w.error, None);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "\u{feff}x\r\ny\r\n");
        assert_eq!(w.verified, Some(true));
    }

    #[test]
    fn json_write_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.json");
        let w = write_file(f.to_str().unwrap(), "{bad", None, d.path());
        assert!(w.error.unwrap().contains("fails .json syntax validation"));
        assert!(!f.exists());
    }

    #[test]
    fn patch_replace_diff_and_already_applied() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("p.py");
        std::fs::write(&f, "a = 1\nb = 2\n").unwrap();
        let p = f.to_str().unwrap();
        let r = patch_replace(p, "b = 2", "b = 3", false, d.path());
        assert!(r.success, "{:?}", r.error);
        assert_eq!(
            r.diff,
            format!("--- a/{p}\n+++ b/{p}\n@@ -1,2 +1,2 @@\n a = 1\n-b = 2\n+b = 3\n")
        );
        let r = patch_replace(p, "zzz_missing", "b = 3", false, d.path());
        assert!(
            r.error
                .unwrap()
                .starts_with("Could not find a match for old_string in the file")
        );
    }
}
