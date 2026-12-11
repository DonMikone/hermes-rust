//! Wire helpers shared by the API server and the dashboard (upstream
//! `gateway/platforms/api_server.py` module-level helpers).

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// `MAX_NORMALIZED_TEXT_LENGTH`.
pub const MAX_NORMALIZED_TEXT_LENGTH: usize = 65_536;
/// `MAX_CONTENT_LIST_SIZE`.
pub const MAX_CONTENT_LIST_SIZE: usize = 1_000;
/// `MAX_REQUEST_BYTES`.
pub const MAX_REQUEST_BYTES: usize = 10_000_000;
/// `_MAX_SESSION_HEADER_LEN`.
pub const MAX_SESSION_HEADER_LEN: usize = 256;

/// `match $e { Ok(v) => v, Err(r) => return r }` for handlers returning a bare `Response`.
macro_rules! ok_or_return {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}
pub(crate) use ok_or_return;

/// A JSON response with a status and extra headers.
pub fn json_response(status: u16, body: Value, headers: &[(&str, String)]) -> Response {
    let mut r = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(body),
    )
        .into_response();
    add_headers(r.headers_mut(), headers);
    r
}

/// Insert headers, skipping invalid ones.
pub fn add_headers(map: &mut HeaderMap, headers: &[(&str, String)]) {
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.insert(k, v);
        }
    }
}

/// `_redact_api_error_text`.
pub fn redact(text: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(
        text,
        hermes_tools::redact::Redact {
            force: true,
            ..Default::default()
        },
    )
}

/// `_openai_error`: `{"error": {message, type, param, code}}`.
pub fn openai_error(
    message: &str,
    err_type: &str,
    param: Option<&str>,
    code: Option<&str>,
) -> Value {
    json!({"error": {"message": redact(message), "type": err_type, "param": param, "code": code}})
}

/// `_error_response`.
pub fn error_response(
    message: &str,
    status: u16,
    err_type: &str,
    param: Option<&str>,
    code: Option<&str>,
) -> Response {
    json_response(status, openai_error(message, err_type, param, code), &[])
}

/// `_error_response(message, status)` with the default type.
pub fn err(message: &str, status: u16) -> Response {
    error_response(message, status, "invalid_request_error", None, None)
}

/// `_error_response(message, status, code=…)`.
pub fn err_code(message: &str, status: u16, code: &str) -> Response {
    error_response(message, status, "invalid_request_error", None, Some(code))
}

/// `_invalid_request`: bare `{message, type}` envelope.
pub fn invalid_request(message: &str) -> Response {
    json_response(
        400,
        json!({"error": {"message": message, "type": "invalid_request_error"}}),
        &[],
    )
}

/// `_coerce_request_bool`.
pub fn coerce_bool(v: Option<&Value>, default: bool) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        None | Some(Value::Null) => default,
        Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => default,
    }
}

/// Python truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(hermes_core::config::truthy)
}

/// `_coerce_request_bool` for a query string value.
pub fn coerce_query_bool(v: Option<&str>, default: bool) -> bool {
    coerce_bool(v.map(|s| Value::String(s.into())).as_ref(), default)
}

fn cap_text(s: &str) -> String {
    if s.chars().count() > MAX_NORMALIZED_TEXT_LENGTH {
        s.chars().take(MAX_NORMALIZED_TEXT_LENGTH).collect()
    } else {
        s.to_string()
    }
}

const TEXT_PART_TYPES: [&str; 3] = ["text", "input_text", "output_text"];
const IMAGE_PART_TYPES: [&str; 2] = ["image_url", "input_image"];
const FILE_PART_TYPES: [&str; 2] = ["file", "input_file"];

fn part_type(p: &Map<String, Value>) -> String {
    match p.get("type") {
        Some(Value::String(s)) => s.trim().to_lowercase(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string().trim().to_lowercase(),
    }
}

/// Python `type(v).__name__` for a JSON value.
pub fn py_type_name(v: &Value) -> &'static str {
    hermes_tools::pyjson::py_type_name(v)
}

/// Python `str(v)` for JSON scalars.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => hermes_core::config::py_display(other),
    }
}

/// `_normalize_chat_content`: flatten text parts into one string.
pub fn normalize_chat_content(content: &Value) -> String {
    fn go(content: &Value, depth: usize) -> String {
        if depth > 10 {
            return String::new();
        }
        match content {
            Value::Null => String::new(),
            Value::String(s) => cap_text(s),
            Value::Array(items) => {
                let mut parts = Vec::new();
                let mut total = 0;
                for item in items.iter().take(MAX_CONTENT_LIST_SIZE) {
                    let part = match item {
                        Value::String(s) => s.clone(),
                        Value::Object(o) if TEXT_PART_TYPES.contains(&part_type(o).as_str()) => {
                            match o.get("text") {
                                Some(Value::Null) | None => String::new(),
                                Some(t) => py_str(t),
                            }
                        }
                        Value::Array(_) => go(item, depth + 1),
                        _ => String::new(),
                    };
                    if !part.is_empty() {
                        let part = cap_text(&part);
                        total += part.chars().count();
                        parts.push(part);
                    }
                    if total >= MAX_NORMALIZED_TEXT_LENGTH {
                        break;
                    }
                }
                cap_text(&parts.join("\n"))
            }
            other => cap_text(&py_str(other)),
        }
    }
    go(content, 0)
}

/// A `_normalize_multimodal_content` rejection: `(code, message)`.
#[derive(Debug, PartialEq)]
pub struct ContentError(pub String, pub String);

fn normalize_image_part(part: &Map<String, Value>) -> Result<Value, ContentError> {
    let mut detail = part.get("detail").cloned();
    let url = match part.get("image_url") {
        Some(Value::Object(o)) => {
            if let Some(d) = o.get("detail") {
                detail = Some(d.clone());
            }
            o.get("url").cloned()
        }
        other => other.cloned(),
    };
    let url = match url {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return Err(ContentError(
                "invalid_image_url".into(),
                "Image parts must include a non-empty image URL.".into(),
            ));
        }
    };
    let lowered = url.to_lowercase();
    if lowered.starts_with("data:") {
        if !lowered.starts_with("data:image/") || !url.contains(',') {
            return Err(ContentError(
                "unsupported_content_type".into(),
                "Only image data URLs are supported. Non-image data payloads are not supported."
                    .into(),
            ));
        }
    } else if !(lowered.starts_with("http://") || lowered.starts_with("https://")) {
        return Err(ContentError(
            "invalid_image_url".into(),
            "Image inputs must use http(s) URLs or data:image/... URLs.".into(),
        ));
    }
    let mut out = json!({"type": "image_url", "image_url": {"url": url}});
    match detail {
        None | Some(Value::Null) => {}
        Some(Value::String(d)) if !d.trim().is_empty() => {
            out["image_url"]["detail"] = json!(d.trim());
        }
        Some(_) => {
            return Err(ContentError(
                "invalid_content_part".into(),
                "Image detail must be a non-empty string when provided.".into(),
            ));
        }
    }
    Ok(out)
}

/// `_normalize_multimodal_content`: a string when text-only, else canonical parts.
pub fn normalize_multimodal_content(content: &Value) -> Result<Value, ContentError> {
    let items = match content {
        Value::Null => return Ok(json!("")),
        Value::String(s) => return Ok(json!(cap_text(s))),
        Value::Array(a) => a,
        other => return Ok(json!(normalize_chat_content(other))),
    };
    let mut parts: Vec<Value> = Vec::new();
    for part in items.iter().take(MAX_CONTENT_LIST_SIZE) {
        let obj = match part {
            Value::String(s) => {
                if !s.is_empty() {
                    parts.push(json!({"type": "text", "text": cap_text(s)}));
                }
                continue;
            }
            Value::Object(o) => o,
            _ => continue,
        };
        let ty = part_type(obj);
        if TEXT_PART_TYPES.contains(&ty.as_str()) {
            if let Some(t) = obj.get("text").filter(|t| !t.is_null()) {
                let t = py_str(t);
                if !t.is_empty() {
                    parts.push(json!({"type": "text", "text": cap_text(&t)}));
                }
            }
        } else if IMAGE_PART_TYPES.contains(&ty.as_str()) {
            parts.push(normalize_image_part(obj)?);
        } else if FILE_PART_TYPES.contains(&ty.as_str()) {
            return Err(ContentError(
                "unsupported_content_type".into(),
                "Inline image inputs are supported, but uploaded files and document inputs are not supported on this endpoint.".into(),
            ));
        } else {
            let raw = match obj.get("type") {
                None | Some(Value::Null) => "None".to_string(),
                Some(Value::String(s)) => format!("'{s}'"),
                Some(v) => py_str(v),
            };
            return Err(ContentError(
                "unsupported_content_type".into(),
                format!(
                    "Unsupported content part type {raw}. Only text and image_url/input_image parts are supported."
                ),
            ));
        }
    }
    if parts.is_empty() {
        return Ok(json!(""));
    }
    if parts.iter().all(|p| p["type"] == "text") {
        let texts: Vec<&str> = parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .filter(|t| !t.is_empty())
            .collect();
        return Ok(json!(texts.join("\n")));
    }
    Ok(Value::Array(parts))
}

/// `_content_has_visible_payload`.
pub fn content_has_visible_payload(content: &Value) -> bool {
    match content {
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(parts) => parts.iter().any(|p| {
            p.as_object().is_some_and(|o| {
                let ty = part_type(o);
                IMAGE_PART_TYPES.contains(&ty.as_str())
                    || (TEXT_PART_TYPES.contains(&ty.as_str())
                        && o.get("text").is_some_and(|t| !py_str(t).trim().is_empty()))
            })
        }),
        _ => false,
    }
}

/// `_multimodal_validation_error`.
pub fn multimodal_error(e: ContentError, param: &str) -> Response {
    error_response(&e.1, 400, "invalid_request_error", Some(param), Some(&e.0))
}

/// Text of normalized content for persistence (parts → joined text).
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        other => normalize_chat_content(other),
    }
}

/// `_sse_frame`.
pub fn sse_frame(data: &Value, event: Option<&str>, id: Option<u64>, ensure_ascii: bool) -> String {
    let mut out = String::new();
    if let Some(id) = id {
        out.push_str(&format!("id: {id}\n"));
    }
    if let Some(e) = event {
        out.push_str(&format!("event: {e}\n"));
    }
    let body = if ensure_ascii {
        hermes_state::pyfmt::json_dumps(data, false)
    } else {
        py_dumps_unicode(data)
    };
    out.push_str(&format!("data: {body}\n\n"));
    out
}

/// `json.dumps(v, ensure_ascii=False)` (Python separators `", "` / `": "`).
pub fn py_dumps_unicode(v: &Value) -> String {
    hermes_tools::pyjson::dumps(v, false)
}

/// `sha256(text).hexdigest()`.
pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `_derive_chat_session_id` (no profile namespace: a single-profile listener).
pub fn derive_chat_session_id(system_prompt: Option<&str>, first_user: &str) -> String {
    let seed = format!("{}\n{first_user}", system_prompt.unwrap_or(""));
    format!("api-{}", &sha256_hex(seed.as_bytes())[..16])
}

/// `uuid.uuid4().hex`.
pub fn hex_uuid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// `time.time()`.
pub fn now() -> f64 {
    hermes_state::now()
}

/// `int(time.time())`.
pub fn now_secs() -> i64 {
    now() as i64
}

/// `_is_path_unsafe` (strict).
pub fn is_path_unsafe(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.contains("..") || s.contains('/') || s.contains('\\') {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// `re.search(r'[\r\n\x00]', s)`.
pub fn has_control(s: &str) -> bool {
    s.contains(['\r', '\n', '\0'])
}

/// Constant-time string comparison (`secrets.compare_digest`).
pub fn secrets_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8 | u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

/// `secrets.token_urlsafe(n)`.
pub fn token_urlsafe(n: usize) -> String {
    use base64::Engine;
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("os randomness");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// `has_usable_secret(value, min_length)` (`hermes_cli/auth.py`); `min_length` ≥ 4, the
/// floor `hermes_llm::resolve::has_usable_secret` applies.
pub fn has_usable_secret(value: &str, min_length: usize) -> bool {
    value.trim().chars().count() >= min_length && hermes_llm::resolve::has_usable_secret(value)
}

/// `_chat_usage_payload`.
pub fn chat_usage(usage: &Value) -> Value {
    let g = |k: &str| usage.get(k).cloned().unwrap_or(json!(0));
    json!({"prompt_tokens": g("input_tokens"), "completion_tokens": g("output_tokens"), "total_tokens": g("total_tokens")})
}

/// `_responses_usage_payload`.
pub fn responses_usage(usage: &Value) -> Value {
    let g = |k: &str| usage.get(k).cloned().unwrap_or(json!(0));
    json!({"input_tokens": g("input_tokens"), "output_tokens": g("output_tokens"), "total_tokens": g("total_tokens")})
}

/// `{k: v[k] for k in keys if v.get(k) is not None}`.
pub fn pick(v: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|k| Some(((*k).into(), v.get(*k).filter(|x| !x.is_null())?.clone())))
        .collect()
}

/// `[k for k in v if …]` helper: a string field.
pub fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerce_bool_matches_upstream() {
        assert!(!coerce_bool(Some(&json!("false")), true));
        assert!(coerce_bool(Some(&json!(" YES ")), false));
        assert!(coerce_bool(Some(&json!("maybe")), true));
        assert!(!coerce_bool(Some(&json!(0)), true));
        assert!(coerce_bool(None, true));
        assert!(!coerce_bool(Some(&json!([1])), false));
    }

    #[test]
    fn multimodal_text_only_collapses_to_string() {
        let v = normalize_multimodal_content(
            &json!([{"type": "input_text", "text": "a"}, "b", {"type": "refusal"}]),
        );
        // refusal is an unknown dict type → rejected like upstream.
        assert_eq!(v.unwrap_err().0, "unsupported_content_type");
        let v = normalize_multimodal_content(&json!([{"type": "text", "text": "a"}, "b"])).unwrap();
        assert_eq!(v, json!("a\nb"));
    }

    #[test]
    fn multimodal_image_validation() {
        let ok = normalize_multimodal_content(&json!([
            {"type": "input_image", "image_url": "https://x/y.png", "detail": "low"}
        ]))
        .unwrap();
        assert_eq!(
            ok,
            json!([{"type": "image_url", "image_url": {"url": "https://x/y.png", "detail": "low"}}])
        );
        let e = normalize_multimodal_content(
            &json!([{"type": "image_url", "image_url": {"url": "data:text/plain,x"}}]),
        )
        .unwrap_err();
        assert_eq!(e.0, "unsupported_content_type");
        let e =
            normalize_multimodal_content(&json!([{"type": "image_url", "image_url": "ftp://x"}]))
                .unwrap_err();
        assert_eq!(e.0, "invalid_image_url");
        let e = normalize_multimodal_content(&json!([{"type": "input_file", "file_id": "f"}]))
            .unwrap_err();
        assert!(e.1.starts_with("Inline image inputs are supported"));
    }

    #[test]
    fn visible_payload() {
        assert!(!content_has_visible_payload(&json!("  ")));
        assert!(content_has_visible_payload(
            &json!([{"type": "image_url", "image_url": {"url": "https://x"}}])
        ));
        assert!(!content_has_visible_payload(
            &json!([{"type": "text", "text": " "}])
        ));
    }

    #[test]
    fn derived_session_id_is_stable_and_seeded() {
        let a = derive_chat_session_id(Some("sys"), "hi");
        assert_eq!(a, derive_chat_session_id(Some("sys"), "hi"));
        assert_ne!(a, derive_chat_session_id(None, "hi"));
        assert!(a.starts_with("api-") && a.len() == 20);
        // sha256("\nhi")[:16]
        assert_eq!(
            derive_chat_session_id(None, "hi"),
            format!("api-{}", &sha256_hex(b"\nhi")[..16])
        );
    }

    #[test]
    fn usable_secret_rules() {
        assert!(!has_usable_secret("short", 16));
        assert!(!has_usable_secret("xxxxxxxxxxxxxxxxxxxx", 16));
        assert!(!has_usable_secret("sk-xxxxxxxxxxxxxxxxx", 16));
        assert!(!has_usable_secret("your_api_key_here_really_here", 16));
        assert!(has_usable_secret("0123456789abcdef", 16));
        assert!(!has_usable_secret("  0123456789abcde  ", 16));
    }

    #[test]
    fn path_unsafe() {
        assert!(is_path_unsafe("../x"));
        assert!(is_path_unsafe("a/b"));
        assert!(is_path_unsafe("C:x"));
        assert!(!is_path_unsafe("api-abc"));
    }

    #[test]
    fn sse_frame_shape() {
        assert_eq!(
            sse_frame(&json!({"a": "ü"}), Some("x"), Some(3), true),
            "id: 3\nevent: x\ndata: {\"a\": \"\\u00fc\"}\n\n"
        );
        assert_eq!(
            sse_frame(&json!({"a": "ü"}), None, None, false),
            "data: {\"a\": \"ü\"}\n\n"
        );
    }
}
