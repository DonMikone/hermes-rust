//! Tool-result and utility-result rendering (ports of `handlers.py::_render_*` and the
//! content-block helpers of `schema.py`), including the gateway media-cache writers.

use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{Map, Value, json};
use tracing::{debug, warn};

use crate::schema::prefixed_tool_name;
use crate::util::{
    sanitize_error, strip_unicode_tags, strip_unicode_tags_deep, tool_error, truncate_head_tail,
};

pub(crate) const HARD_RESULT_CAP_CHARS: usize = 2_000_000;
const RESOURCE_MAX_BYTES: usize = 50 * 1024 * 1024;
const RESOURCE_MAX_B64_CHARS: usize = RESOURCE_MAX_BYTES * 4 / 3 + 4;

pub(crate) fn truncate_result(text: &str) -> String {
    truncate_head_tail(text, HARD_RESULT_CAP_CHARS, "MCP RESULT")
}

fn field<'a>(v: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    v.get(camel)
        .or_else(|| v.get(snake))
        .filter(|x| !x.is_null())
}

fn str_field<'a>(v: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    field(v, camel, snake).and_then(Value::as_str)
}

/// Reserved MCP `_meta` prefixes: a `modelcontextprotocol`/`mcp` label followed by another
/// label, or `io|org.modelcontextprotocol` (`_is_reserved_mcp_meta_key`).
pub fn is_reserved_meta_key(key: &str) -> bool {
    let Some(slash) = key.find('/').filter(|s| *s > 0) else {
        return false;
    };
    let labels: Vec<String> = key[..slash].split('.').map(str::to_lowercase).collect();
    if labels.len() >= 2
        && (labels[0] == "io" || labels[0] == "org")
        && labels[1] == "modelcontextprotocol"
    {
        return true;
    }
    labels
        .iter()
        .enumerate()
        .any(|(i, l)| (l == "modelcontextprotocol" || l == "mcp") && i < labels.len() - 1)
}

fn strip_reserved_meta(meta: Option<&Value>) -> Option<Map<String, Value>> {
    let map = meta?.as_object()?;
    let out: Map<String, Value> = map
        .iter()
        .filter(|(k, _)| !is_reserved_meta_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    (!out.is_empty()).then_some(out)
}

fn base_mime(mime: Option<&str>) -> String {
    mime.unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// `mimetypes.guess_extension` for the MIME types MCP servers send.
// ponytail: fixed table instead of the OS mime database; unknown types fall back per caller.
fn guess_extension(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        "image/tiff" => ".tiff",
        "image/svg+xml" => ".svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => ".ico",
        "image/heic" => ".heic",
        "image/avif" => ".avif",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".oga",
        "audio/opus" => ".opus",
        "audio/flac" => ".flac",
        "audio/aac" => ".aac",
        "audio/mp4" => ".m4a",
        "audio/webm" => ".weba",
        "application/pdf" => ".pdf",
        "application/json" => ".json",
        "application/zip" => ".zip",
        "application/octet-stream" => ".bin",
        "text/plain" => ".txt",
        "text/html" => ".html",
        "text/csv" => ".csv",
        "text/markdown" => ".md",
        _ => return None,
    })
}

fn looks_like_image(data: &[u8]) -> bool {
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
    if data.len() < 16 || &data[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    size >= 16
        && data.len() >= size
        && matches!(
            &data[8..12],
            b"heic" | b"heix" | b"mif1" | b"msf1" | b"avif" | b"avis"
        )
}

fn sniff_audio_ext(data: &[u8], fallback: &str) -> String {
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        return ".m4a".into();
    }
    for (prefix, ext) in [(&b"OggS"[..], ".ogg"), (b"fLaC", ".flac"), (b"ID3", ".mp3")] {
        if data.starts_with(prefix) {
            return ext.into();
        }
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WAVE" {
        return ".wav".into();
    }
    if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
        return if (data[1] & 0xF6) == 0xF0 {
            ".aac".into()
        } else {
            ".mp3".into()
        };
    }
    if data.starts_with(b"\x1a\x45\xdf\xa3") {
        return ".webm".into();
    }
    fallback.into()
}

/// Gateway media cache dir, honouring a populated legacy dir (`hermes_constants.get_hermes_dir`).
fn media_dir(home: &Path, new_subpath: &str, old_name: &str) -> PathBuf {
    let old = home.join(old_name);
    let legacy_used = std::fs::read_dir(&old).is_ok_and(|mut d| d.next().is_some());
    if legacy_used {
        old
    } else {
        home.join(new_subpath)
    }
}

fn write_private(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let path = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options.open(&path)?.write_all(data)?;
    Ok(path.display().to_string())
}

fn short_uuid() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()
}

/// `gateway.platforms.base.cache_image_from_bytes`.
pub fn cache_image_from_bytes(home: &Path, data: &[u8], ext: &str) -> Result<String, String> {
    if !looks_like_image(data) {
        let snippet = String::from_utf8_lossy(&data[..data.len().min(80)]).into_owned();
        return Err(format!(
            "Refusing to cache non-image data as {ext} (starts with: {snippet:?})"
        ));
    }
    write_private(
        &media_dir(home, "cache/images", "image_cache"),
        &format!("img_{}{ext}", short_uuid()),
        data,
    )
    .map_err(|e| e.to_string())
}

/// `gateway.platforms.base.cache_audio_from_bytes`.
pub fn cache_audio_from_bytes(home: &Path, data: &[u8], ext: &str) -> Result<String, String> {
    let ext = sniff_audio_ext(data, ext);
    write_private(
        &media_dir(home, "cache/audio", "audio_cache"),
        &format!("audio_{}{ext}", short_uuid()),
        data,
    )
    .map_err(|e| e.to_string())
}

/// `gateway.platforms.base.cache_document_from_bytes`.
pub fn cache_document_from_bytes(
    home: &Path,
    data: &[u8],
    filename: &str,
) -> Result<String, String> {
    let base = Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let mut safe = base.replace('\0', "").replace('@', "_").trim().to_owned();
    if safe.is_empty() || safe == "." || safe == ".." {
        safe = "document".into();
    }
    write_private(
        &media_dir(home, "cache/documents", "document_cache"),
        &format!("doc_{}_{safe}", short_uuid()),
        data,
    )
    .map_err(|e| e.to_string())
}

fn decode_b64(
    data: &str,
    what: &str,
    label: &str,
    cap: Option<(&str, &str)>,
    decode_fail: &str,
) -> Result<Vec<u8>, String> {
    if let Some((cap_what, suffix)) = cap
        && data.len() > RESOURCE_MAX_B64_CHARS
    {
        return Err(format!(
            "[MCP {cap_what} too large to cache: ~{} bytes{suffix}]",
            data.len() * 3 / 4
        ));
    }
    let raw = match base64::engine::general_purpose::STANDARD.decode(data.trim()) {
        Ok(raw) => raw,
        Err(e) => {
            warn!("MCP {what} decode failed ({label}): {e}");
            return Err(decode_fail.to_owned());
        }
    };
    if let Some((cap_what, suffix)) = cap
        && raw.len() > RESOURCE_MAX_BYTES
    {
        return Err(format!(
            "[MCP {cap_what} too large to cache: {} bytes{suffix}]",
            raw.len()
        ));
    }
    Ok(raw)
}

/// Image/audio block → `MEDIA:<path>`, "" when not that kind or on failure (`_cache_mcp_media_block`).
fn cache_media_block(home: &Path, block: &Value, kind: &str) -> String {
    let Some(data) = block.get("data").and_then(Value::as_str) else {
        return String::new();
    };
    let mime = base_mime(str_field(block, "mimeType", "mime_type"));
    if !mime.starts_with(&format!("{kind}/")) {
        return String::new();
    }
    let cap = (kind == "audio").then_some(("audio resource", ""));
    let raw = match decode_b64(data, &format!("{kind} block"), &mime, cap, "") {
        Ok(raw) => raw,
        Err(marker) => return marker,
    };
    let written = if kind == "image" {
        let ext = if mime == "image/jpeg" || mime == "image/jpg" {
            ".jpg"
        } else {
            guess_extension(&mime).unwrap_or(".png")
        };
        cache_image_from_bytes(home, &raw, ext)
    } else {
        let ext = match mime.as_str() {
            "audio/wav" | "audio/x-wav" | "audio/wave" => ".wav",
            m => guess_extension(m).unwrap_or(".ogg"),
        };
        cache_audio_from_bytes(home, &raw, ext)
    };
    match written {
        Ok(path) => format!("MEDIA:{path}"),
        Err(e) => {
            warn!("MCP {kind} block cache failed: {e}");
            String::new()
        }
    }
}

fn resource_filename(uri: &str, mime: &str) -> String {
    let path = reqwest::Url::parse(uri)
        .map(|u| u.path().to_owned())
        .unwrap_or_default();
    let decoded = percent_decode(&path);
    let mut name: String = Path::new(&decoded)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .chars()
        .filter(|c| !(c.is_control() && (*c as u32) < 0x80))
        .collect::<String>()
        .trim()
        .to_owned();
    if name.chars().count() > 150 {
        name = match name.rsplit_once('.') {
            Some((stem, ext)) if !ext.is_empty() && ext.chars().count() <= 12 => {
                format!(
                    "{}.{ext}",
                    stem.chars()
                        .take(150 - ext.chars().count() - 1)
                        .collect::<String>()
                )
            }
            _ => name.chars().take(150).collect(),
        };
    }
    if name.is_empty() || name == "." || name == ".." {
        name = format!(
            "resource{}",
            guess_extension(&base_mime(Some(mime))).unwrap_or(".bin")
        );
    }
    name
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Inline notice for an unsupported block (`_render_mcp_dropped_block_notice`).
fn dropped_block_notice(block: &Value, block_type: &str) -> String {
    let mut details = vec![format!("type={}", strip_unicode_tags(block_type))];
    if let Some(mime) = str_field(block, "mimeType", "mime_type") {
        details.push(format!("mimeType={}", strip_unicode_tags(mime)));
    }
    if let Some(uri) = block.get("uri").and_then(Value::as_str).or_else(|| {
        block
            .get("resource")
            .and_then(|r| r.get("uri"))
            .and_then(Value::as_str)
    }) {
        details.push(format!("uri={uri}"));
    }
    if let Some(size) = block
        .get("size")
        .or_else(|| block.get("sizeInBytes"))
        .and_then(Value::as_i64)
    {
        details.push(format!("size={size}"));
    }
    if let Some(name) = block
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
    {
        details.push(format!("name={}", strip_unicode_tags(name)));
    }
    format!(
        "[MCP content dropped: unsupported block ({})]",
        details.join(", ")
    )
}

/// `ResourceLink` / `EmbeddedResource` → text (`_render_mcp_resource_block`).
pub(crate) fn render_resource_block(home: &Path, block: &Value, server: &str) -> String {
    let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
    if block_type == "resource_link"
        || (block.get("uri").is_some() && block.get("resource").is_none() && block_type != "text")
    {
        let Some(uri) = block
            .get("uri")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        else {
            return String::new();
        };
        let name = strip_unicode_tags(block.get("name").and_then(Value::as_str).unwrap_or(""));
        let mime = strip_unicode_tags(str_field(block, "mimeType", "mime_type").unwrap_or(""));
        let mut details = format!("uri={uri}");
        if !name.is_empty() {
            details.push_str(&format!(", name={name}"));
        }
        if !mime.is_empty() {
            details.push_str(&format!(", mimeType={mime}"));
        }
        let reader = if server.is_empty() {
            "the MCP server's read_resource tool".to_owned()
        } else {
            prefixed_tool_name(server, "read_resource")
        };
        return format!("[MCP resource link: {details} — fetch it with {reader}]");
    }
    let Some(resource) = block.get("resource").filter(|r| !r.is_null()) else {
        return String::new();
    };
    if let Some(text) = resource.get("text").filter(|t| !t.is_null()) {
        return strip_unicode_tags(text.as_str().unwrap_or(&text.to_string()));
    }
    let Some(blob) = resource.get("blob").and_then(Value::as_str) else {
        return String::new();
    };
    let uri = strip_unicode_tags(resource.get("uri").and_then(Value::as_str).unwrap_or(""));
    let mime = strip_unicode_tags(str_field(resource, "mimeType", "mime_type").unwrap_or(""));
    let label = if mime.is_empty() {
        uri.clone()
    } else {
        mime.clone()
    };
    let suffix = format!(", uri={uri}");
    let raw = match decode_b64(
        blob,
        "embedded resource",
        &label,
        Some(("embedded resource", &suffix)),
        &format!("[MCP embedded resource could not be decoded: {label}]"),
    ) {
        Ok(raw) => raw,
        Err(marker) => return marker,
    };
    let kind = if mime.is_empty() {
        "unknown type".to_owned()
    } else {
        mime.clone()
    };
    match cache_document_from_bytes(home, &raw, &resource_filename(&uri, &mime)) {
        Ok(path) => format!(
            "[MCP resource saved to {path} ({kind}, {} bytes) — read it with read_file or terminal tools]",
            raw.len()
        ),
        Err(e) => {
            warn!("MCP embedded resource cache failed: {e}");
            format!("[MCP embedded resource could not be cached: {label}]")
        }
    }
}

/// `(text, usable_parts, image_paths)` of a result's content blocks (`_render_content_blocks`).
fn render_content_blocks(
    home: &Path,
    result: &Value,
    server: &str,
) -> (String, usize, Vec<String>) {
    let mut parts = Vec::new();
    let mut usable = 0;
    let mut images = Vec::new();
    for block in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(text) = block
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            parts.push(strip_unicode_tags(text));
            if !text.trim().is_empty() {
                usable += 1;
            }
            continue;
        }
        let image = cache_media_block(home, block, "image");
        if let Some(path) = image.strip_prefix("MEDIA:") {
            images.push(path.to_owned());
        }
        let rendered = if !image.is_empty() {
            image
        } else {
            let audio = cache_media_block(home, block, "audio");
            if audio.is_empty() {
                render_resource_block(home, block, server)
            } else {
                audio
            }
        };
        if !rendered.is_empty() {
            parts.push(rendered);
            usable += 1;
            continue;
        }
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if matches!(block_type, "text" | "resource" | "audio" | "image") {
            debug!("MCP {server}: content block type {block_type:?} rendered empty");
        } else {
            warn!("MCP {server}: dropping unsupported content block type {block_type:?}");
            parts.push(dropped_block_notice(block, block_type));
        }
    }
    (truncate_result(&parts.join("\n")), usable, images)
}

fn text_blocks(result: &Value) -> Vec<&str> {
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
        })
        .collect()
}

/// JSON equality without bool/int coercion (`_json_type_stable_equal`).
fn json_type_stable_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|w| json_type_stable_equal(v, w)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| json_type_stable_equal(x, y))
        }
        (Value::Number(a), Value::Number(b)) => {
            (a.is_f64() == b.is_f64()) && a.as_f64() == b.as_f64()
        }
        _ => left == right,
    }
}

fn text_is_value(text: &str, value: &Value) -> bool {
    if value.as_str() == Some(text) {
        return true;
    }
    serde_json::from_str::<Value>(text).is_ok_and(|parsed| json_type_stable_equal(&parsed, value))
}

fn collapse_sdk_wrapped_copy(
    result: &Value,
    text: String,
    structured: Value,
    usable: usize,
) -> (String, Option<Value>) {
    let Some(map) = structured
        .as_object()
        .filter(|m| m.len() == 1 && m.contains_key("result"))
    else {
        return (text, Some(structured));
    };
    let value = &map["result"];
    let texts = text_blocks(result);
    if texts.iter().any(|t| text_is_value(t, value)) {
        return (text, None);
    }
    if let Value::Array(items) = value
        && texts.len() == items.len()
        && items.len() == usable
        && texts.iter().zip(items).all(|(t, v)| text_is_value(t, v))
    {
        return (
            truncate_result(&hermes_core::pyjson::dumps(
                value,
                hermes_core::pyjson::Style::UNICODE,
            )),
            None,
        );
    }
    (text, Some(structured))
}

/// `CallToolResult` → handler JSON (`_render_call_tool_result`). `images` receives the files
/// this call's image blocks were cached to.
pub fn render_call_tool_result(
    home: &Path,
    result: &Value,
    server: &str,
    images: &mut Vec<String>,
    for_model: bool,
) -> String {
    if field(result, "isError", "is_error").and_then(Value::as_bool) == Some(true) {
        let texts: String = result
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|b| {
                b.get("text").and_then(Value::as_str).or_else(|| {
                    b.get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                })
            })
            .filter(|t| !t.is_empty())
            .map(strip_unicode_tags)
            .collect();
        let text = if texts.is_empty() {
            "MCP tool returned an error".to_owned()
        } else {
            texts
        };
        return tool_error(&sanitize_error(&truncate_result(&text)), &[]);
    }
    let (mut text, usable, cached) = render_content_blocks(home, result, server);
    images.extend(cached);
    let mut structured = field(result, "structuredContent", "structured_content").cloned();
    if let Some(s) = &structured {
        let as_json = hermes_core::pyjson::dumps(s, hermes_core::pyjson::Style::UNICODE);
        if as_json.chars().count() > HARD_RESULT_CAP_CHARS {
            structured = Some(Value::String(truncate_result(&as_json)));
        }
    }
    let meta = strip_reserved_meta(result.get("_meta"));
    if let Some(s) = structured.take() {
        if usable > 0 {
            if s.is_string() || text_blocks(result).iter().any(|t| text_is_value(t, &s)) {
                structured = None;
            } else if for_model {
                let (t, s2) = collapse_sdk_wrapped_copy(result, text, s, usable);
                text = t;
                structured = s2;
            } else {
                structured = Some(s);
            }
        } else {
            structured = Some(s);
        }
    }
    if structured.is_none() && meta.is_none() {
        return hermes_core::pyjson::dumps(
            &json!({"result": text}),
            hermes_core::pyjson::Style::UNICODE,
        );
    }
    let mut payload = Map::new();
    if !text.is_empty() {
        payload.insert("result".into(), Value::String(text.clone()));
    }
    if let Some(s) = structured {
        payload.insert(
            if text.is_empty() {
                "result"
            } else {
                "structuredContent"
            }
            .into(),
            s,
        );
    }
    if let Some(m) = meta {
        payload.insert("_meta".into(), Value::Object(m));
    }
    payload.entry("result").or_insert(Value::String(text));
    hermes_core::pyjson::dumps(&Value::Object(payload), hermes_core::pyjson::Style::UNICODE)
}

fn pick(obj: &Value, specs: &[(&str, &str, bool)]) -> Map<String, Value> {
    let mut entry = Map::new();
    for (out, attr, truthy_only) in specs {
        if let Some(v) = obj.get(*attr) {
            if *truthy_only && !hermes_core::config::truthy(v) {
                continue;
            }
            entry.insert((*out).into(), v.clone());
        }
    }
    entry
}

/// `resources/list` → `{"resources": [...]}` (`_render_resource_list`).
pub fn render_resource_list(resources: &[Value]) -> Value {
    let out: Vec<Value> = resources
        .iter()
        .map(|r| {
            let mut entry = pick(
                r,
                &[
                    ("uri", "uri", false),
                    ("name", "name", false),
                    ("description", "description", true),
                ],
            );
            if let Some(mime) = str_field(r, "mimeType", "mime_type").filter(|m| !m.is_empty()) {
                entry.insert("mimeType".into(), Value::String(mime.into()));
            }
            let uri = entry.get("uri").cloned();
            let mut entry = strip_unicode_tags_deep(&Value::Object(entry));
            if let Some(uri) = uri {
                entry["uri"] = uri;
            }
            entry
        })
        .collect();
    json!({"resources": out})
}

/// `resources/read` → `{"result": "..."}` (`_render_read_resource`).
pub fn render_read_resource(home: &Path, result: &Value, server: &str) -> Value {
    let parts: Vec<String> = result
        .get("contents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            if let Some(text) = block.get("text").filter(|t| !t.is_null()) {
                return Some(strip_unicode_tags(text.as_str().unwrap_or("")));
            }
            let blob = block.get("blob").filter(|b| !b.is_null())?;
            let rendered = render_resource_block(
                home,
                &json!({"type": "resource", "resource": block}),
                server,
            );
            Some(if rendered.is_empty() {
                format!("[binary data, {} bytes]", blob.as_str().map_or(0, str::len))
            } else {
                rendered
            })
        })
        .collect();
    json!({"result": parts.join("\n")})
}

/// `prompts/list` → `{"prompts": [...]}` (`_render_prompt_list`).
pub fn render_prompt_list(prompts: &[Value]) -> Value {
    let out: Vec<Value> = prompts
        .iter()
        .map(|p| {
            let mut entry = pick(p, &[("name", "name", false)]);
            for (k, v) in strip_unicode_tags_deep(&Value::Object(pick(
                p,
                &[("description", "description", true)],
            )))
            .as_object()
            .into_iter()
            .flatten()
            {
                entry.insert(k.clone(), v.clone());
            }
            if let Some(Value::Array(args)) = p
                .get("arguments")
                .filter(|a| hermes_core::config::truthy(a))
            {
                let rendered: Vec<Value> = args
                    .iter()
                    .map(|a| {
                        let mut arg = Map::new();
                        arg.insert("name".into(), a.get("name").cloned().unwrap_or(Value::Null));
                        let rest = strip_unicode_tags_deep(&Value::Object(pick(
                            a,
                            &[
                                ("description", "description", true),
                                ("required", "required", false),
                            ],
                        )));
                        for (k, v) in rest.as_object().into_iter().flatten() {
                            arg.insert(k.clone(), v.clone());
                        }
                        Value::Object(arg)
                    })
                    .collect();
                entry.insert("arguments".into(), Value::Array(rendered));
            }
            Value::Object(entry)
        })
        .collect();
    json!({"prompts": out})
}

/// `prompts/get` → `{"messages": [...], "description"?}` (`_render_get_prompt`).
pub fn render_get_prompt(result: &Value) -> Value {
    let messages: Vec<Value> = result
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|msg| {
            let mut entry = pick(msg, &[("role", "role", false)]);
            if let Some(content) = msg.get("content") {
                let text = match content.get("text") {
                    Some(Value::String(t)) => t.clone(),
                    _ => content.to_string(),
                };
                entry.insert("content".into(), Value::String(strip_unicode_tags(&text)));
            }
            strip_unicode_tags_deep(&Value::Object(entry))
        })
        .collect();
    let mut out = json!({"messages": messages});
    for (k, v) in strip_unicode_tags_deep(&Value::Object(pick(
        result,
        &[("description", "description", true)],
    )))
    .as_object()
    .into_iter()
    .flatten()
    {
        out[k] = v.clone();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_meta_keys() {
        for (k, reserved) in [
            ("modelcontextprotocol.io/a", true),
            ("mcp.tools.com/b", true),
            ("io.modelcontextprotocol/s", true),
            ("com.example.mcp/c", false),
            ("plain", false),
        ] {
            assert_eq!(is_reserved_meta_key(k), reserved, "{k}");
        }
    }

    #[test]
    fn content_blocks_render_golden() {
        let home = tempfile::tempdir().unwrap();
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let result = json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "data": b64(&[b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 16]].concat()), "mimeType": "image/png"},
            {"type": "audio", "data": b64(b"RIFF"), "mimeType": "audio/wav"},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "embedded body", "mimeType": "text/plain"}},
            {"type": "resource", "resource": {"uri": "file:///b.bin", "blob": b64(b"bin"), "mimeType": "application/octet-stream"}},
            {"type": "resource_link", "uri": "https://example.com/doc", "name": "Spec", "description": "API doc", "mimeType": "text/html"},
            {"type": "hologram"},
        ]});
        let mut images = Vec::new();
        let out: Value = serde_json::from_str(&render_call_tool_result(
            home.path(),
            &result,
            "srv",
            &mut images,
            true,
        ))
        .unwrap();
        let text = out["result"].as_str().unwrap();
        assert!(text.contains("hello") && text.contains("embedded body"));
        assert!(text.contains("[MCP resource link: uri=https://example.com/doc, name=Spec, mimeType=text/html — fetch it with mcp__srv__read_resource]"));
        assert!(
            text.contains("[MCP resource saved to ")
                && text.contains("(application/octet-stream, 3 bytes)")
        );
        assert!(text.contains("[MCP content dropped: unsupported block (type=hologram)]"));
        assert_eq!(images.len(), 1);
        assert!(std::path::Path::new(&images[0]).starts_with(home.path().join("cache/images")));
        assert!(text.contains(&format!("MEDIA:{}", images[0])));
    }

    #[test]
    fn structured_content_arbitration() {
        let home = tempfile::tempdir().unwrap();
        let mut images = Vec::new();
        let dual = json!({"content": [{"type": "text", "text": "{\"n\": 1}"}], "structuredContent": {"n": 1}, "_meta": {"modelcontextprotocol.io/x": 1, "com.example/y": "z"}});
        assert_eq!(
            render_call_tool_result(home.path(), &dual, "s", &mut images, false),
            r#"{"result": "{\"n\": 1}", "_meta": {"com.example/y": "z"}}"#
        );
        let summary = json!({"content": [{"type": "text", "text": "summary for k"}], "structuredContent": {"key": "k"}});
        let out: Value = serde_json::from_str(&render_call_tool_result(
            home.path(),
            &summary,
            "s",
            &mut images,
            true,
        ))
        .unwrap();
        assert_eq!(out["structuredContent"], json!({"key": "k"}));
        let only = json!({"content": [], "structuredContent": {"a": 1}});
        assert_eq!(
            render_call_tool_result(home.path(), &only, "s", &mut images, true),
            r#"{"result": {"a": 1}}"#
        );
        let wrapped = json!({"content": [{"type": "text", "text": "1"}, {"type": "text", "text": "2"}], "structuredContent": {"result": [1, 2]}});
        assert_eq!(
            render_call_tool_result(home.path(), &wrapped, "s", &mut images, true),
            r#"{"result": "[1, 2]"}"#
        );
        let err =
            json!({"isError": true, "content": [{"type": "text", "text": "bad key=hunter2"}]});
        assert_eq!(
            render_call_tool_result(home.path(), &err, "s", &mut images, true),
            r#"{"error": "bad [REDACTED]"}"#
        );
    }
}
