//! File tools (`tools/file_tools.py`): `read_file`, `write_file`, `patch`, `search_files` with
//! upstream guard order, read dedup / loop detection, stale-overwrite blocking, redaction and
//! result shapes.
//!
//! ponytail: file tools act on the host filesystem (upstream's local-backend native path). With
//! the docker backend upstream routes them through the container shell; here relative paths
//! resolve against the task cwd on the host. Upgrade: a container FileOps over `docker exec`.

pub mod extract;
pub mod ops;
pub mod safety;
pub mod search;
pub mod tracking;
pub mod v4a;

use std::path::{Path, PathBuf};

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::redact::{Redact, is_secret_file_arg, redact_sensitive_text};
use crate::registry::{tool_error, tool_error_with, upstream_const, upstream_schema, upstream_str};
use crate::spec::{ToolCtx, ToolResult};
use hermes_core::pyjson;
use ops::Limits;

const DEFAULT_MAX_READ_CHARS: usize = 100_000;
const LARGE_FILE_HINT_BYTES: u64 = 512_000;
const REWRITE_HINT_MIN_CHARS: usize = 20_000;
const REWRITE_HINT_MAX_CHARS: usize = 400_000;
const GUARDRAIL_REFUSAL_KEY: &str = "_guardrail_refusal";
pub const READ_DEDUP_STATUS_MESSAGE: &str = "File unchanged since last read. The content from the earlier read_file result in this conversation is still current — refer to that instead of re-reading.";

// ── Schemas ──────────────────────────────────────────────────────────────

/// Whether the main model is OpenAI-family (`_is_openai_family_main`): V4A is advertised.
fn is_openai_family_main(ctx: &ToolCtx) -> bool {
    let provider = ctx
        .config
        .get_str("model.provider")
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let model = if ctx.model.is_empty() {
        ctx.config
            .get_str("model.default")
            .or_else(|| ctx.config.get_str("model"))
            .unwrap_or("")
            .trim()
            .to_lowercase()
    } else {
        ctx.model.trim().to_lowercase()
    };
    if [
        "openai",
        "openai-chat",
        "openai-codex",
        "azure-openai",
        "codex",
    ]
    .contains(&provider.as_str())
    {
        return true;
    }
    let slug = model.split_once('/').map_or(model.as_str(), |(_, s)| s);
    ["gpt-", "gpt.", "chatgpt", "codex", "o1", "o3", "o4", "o5"]
        .iter()
        .any(|p| slug.starts_with(p))
        || model.contains("openai/")
}

pub(crate) fn patch_schema(ctx: &ToolCtx) -> Value {
    let mut s = upstream_schema("patch");
    if is_openai_family_main(ctx) {
        let mut props = s["parameters"]["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        props.insert("patch".into(), upstream_const("patch_v4a_param").clone());
        s["description"] = upstream_str("patch_v4a_description").into();
        s["parameters"] = json!({"type": "object", "properties": props});
    }
    s
}

pub(crate) fn search_files_schema(_: &ToolCtx) -> Value {
    let mut s = upstream_schema("search_files");
    if cfg!(target_os = "macos") {
        let d = format!(
            "{}{}",
            s["description"].as_str().unwrap_or(""),
            upstream_str("search_files_macos_note")
        );
        s["description"] = d.into();
    }
    s
}

// ── Path resolution (`terminal_backends/workspace_paths.py`) ─────────────

/// `get_subprocess_home` for `~` expansion.
pub fn subprocess_home(ctx: &ToolCtx) -> PathBuf {
    let mode = crate::terminal::env::tenv(ctx, "TERMINAL_HOME_MODE", "auto");
    hermes_core::home::get_subprocess_home(&ctx.home, &mode)
        .unwrap_or_else(|| std::env::home_dir().unwrap_or_else(|| PathBuf::from("/")))
}

pub fn expand_tilde(ctx: &ToolCtx, path: &str) -> String {
    if path == "~" {
        return subprocess_home(ctx).to_string_lossy().into_owned();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return subprocess_home(ctx)
            .join(rest)
            .to_string_lossy()
            .into_owned();
    }
    path.to_owned()
}

/// The task's absolute base dir: its terminal session cwd, else the context cwd.
pub fn base_dir(ctx: &ToolCtx) -> PathBuf {
    ctx.state
        .session_cwd(&ctx.task_id)
        .unwrap_or_else(|| ctx.cwd.clone())
}

/// `_resolve_path_for_task`: `~`, task base, `Path.resolve(strict=False)`.
pub fn resolve_for_task(ctx: &ToolCtx, path: &str) -> PathBuf {
    let expanded = expand_tilde(ctx, path);
    safety::resolve_lenient(&ops::join_base(&base_dir(ctx), &expanded))
}

/// `_resolve_entry_for_task`: parent resolved, a symlink leaf kept.
fn resolve_entry_for_task(ctx: &ToolCtx, path: &str) -> PathBuf {
    let p = Path::new(path);
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if !path.ends_with('/') => {
            let parent = if parent.as_os_str().is_empty() {
                "."
            } else {
                parent.to_str().unwrap_or(".")
            };
            resolve_for_task(ctx, parent).join(name)
        }
        _ => resolve_for_task(ctx, path),
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn get_max_read_chars(ctx: &ToolCtx) -> usize {
    match ctx.config.get("file_read_max_chars") {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|v| *v > 0.0)
            .map_or(DEFAULT_MAX_READ_CHARS, |v| v as usize),
        _ => DEFAULT_MAX_READ_CHARS,
    }
}

fn arg_i64(args: &Value, key: &str, default: i64) -> i64 {
    match args.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        Some(Value::Bool(b)) => *b as i64,
        _ => default,
    }
}

// ── read_file ────────────────────────────────────────────────────────────

fn truncate_to_char_budget(content: &str, max: usize) -> (String, u64) {
    let lines: Vec<&str> = content.split('\n').collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut running = 0usize;
    for line in &lines {
        let add = line.chars().count() + usize::from(!kept.is_empty());
        if running + add > max {
            break;
        }
        kept.push(line);
        running += add;
    }
    if kept.is_empty() {
        let first: String = lines[0].chars().take(max).collect();
        return (first, 1);
    }
    let n = kept.len() as u64;
    (kept.join("\n"), n)
}

fn apply_char_budget(
    rd: &mut Map<String, Value>,
    content: &str,
    offset: u64,
    total_lines: &Value,
    max: usize,
) {
    let (trimmed, kept) = truncate_to_char_budget(content, max);
    let next = offset + kept;
    let first_len = trimmed.split('\n').next().map_or(0, |l| l.chars().count());
    rd.insert("content".into(), trimmed.into());
    rd.insert("truncated".into(), true.into());
    rd.insert("truncated_by".into(), "bytes".into());
    rd.insert("next_offset".into(), next.into());
    let mut hint = format!(
        "Output truncated at the {}-char read budget after {kept} line(s) (showing lines {offset}-{} of {}). Use offset={next} to continue.",
        hermes_core::group_thousands(max as u64),
        next - 1,
        pyjson::py_str(total_lines)
    );
    if first_len >= max {
        rd.insert("truncated_lines".into(), true.into());
        hint.push_str(" Note: the first line alone exceeded the budget and was clamped mid-line; its remainder is not retrievable via offset.");
    }
    rd.insert("hint".into(), hint.into());
}

fn count_conflict_blocks(formatted: &str) -> usize {
    static OPEN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)^\s*\d+\|<<<<<<< ").unwrap());
    static CLOSE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)^\s*\d+\|>>>>>>> ").unwrap());
    let opens = OPEN.find_iter(formatted).count();
    if opens == 0 {
        0
    } else {
        opens.min(CLOSE.find_iter(formatted).count())
    }
}

fn special_file_kind(p: &Path) -> Option<&'static str> {
    let md = std::fs::metadata(p).ok()?;
    let ft = md.file_type();
    if ft.is_file() || ft.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return Some("a FIFO (named pipe)");
        }
        if ft.is_socket() {
            return Some("a socket");
        }
        if ft.is_char_device() {
            return Some("a character device");
        }
        if ft.is_block_device() {
            return Some("a block device");
        }
    }
    Some("a special (non-regular) file")
}

fn redact_file(ctx: &ToolCtx, text: &str, resolved: &str) -> String {
    redact_sensitive_text(
        text,
        Redact {
            file_read: true,
            secret_file: is_secret_file_arg(resolved, &ctx.home),
            ..Default::default()
        },
    )
}

fn read_extracted_document(
    ctx: &ToolCtx,
    path: &str,
    resolved: &Path,
    offset: u64,
    limit: u64,
    tail: Option<u64>,
) -> Option<String> {
    let rs = s(resolved);
    if !extract::is_extractable_document(&rs) {
        return None;
    }
    let limits = Limits::from_config(&ctx.config);
    let data = match std::fs::metadata(resolved) {
        Ok(m) if m.len() > extract::MAX_DOCUMENT_BYTES => Err(format!(
            "Document too large to convert ({} bytes, limit is {})",
            hermes_core::group_thousands(m.len()),
            hermes_core::group_thousands(extract::MAX_DOCUMENT_BYTES)
        )),
        Ok(_) => std::fs::read(resolved).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let file_size = std::fs::metadata(resolved).map_or(0, |m| m.len());
    let text = match data.and_then(|d| extract::extract(&d, &rs)) {
        Ok(t) => t,
        Err(e) => {
            let ext = safety::splitext_lower(&rs);
            if extract::is_binary_document(&rs) && !e.starts_with("Unsupported document type") {
                return Some(tool_error(&format!(
                    "Cannot read '{path}' ({ext}): document extraction failed — {e}. Use terminal utilities to inspect or convert the file."
                )));
            }
            return None;
        }
    };
    let lines = crate::fuzzy_match::splitlines(&text);
    let total = lines.len() as u64;
    let offset = tail.map_or(offset, |t| (total.saturating_sub(t) + 1).max(1));
    let end = offset + limit - 1;
    let page = lines
        .iter()
        .skip((offset - 1) as usize)
        .take(limit as usize)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let truncated_lines = page
        .split('\n')
        .any(|l| l.chars().count() > limits.max_line_length);
    let mut rd = Map::new();
    rd.insert(
        "content".into(),
        if page.is_empty() {
            String::new()
        } else {
            ops::add_line_numbers(&page, offset, limits.max_line_length)
        }
        .into(),
    );
    rd.insert("total_lines".into(), total.into());
    rd.insert("file_size".into(), file_size.into());
    rd.insert("truncated".into(), (total > end).into());
    rd.insert("extracted_document".into(), true.into());
    if total > end {
        rd.insert(
            "hint".into(),
            format!(
                "Use offset={} to continue reading (showing {offset}-{} of {total} lines)",
                end + 1,
                end.min(total)
            )
            .into(),
        );
    }
    let max = get_max_read_chars(ctx);
    let content = rd["content"].as_str().unwrap_or_default().to_owned();
    if content.chars().count() > max {
        apply_char_budget(&mut rd, &content, offset, &total.into(), max);
    }
    let rendered = rd["content"].as_str().unwrap_or_default().to_owned();
    let redacted = if rendered.is_empty() {
        false
    } else {
        let r = redact_file(ctx, &rendered, &rs);
        let changed = r != rendered;
        rd.insert("content".into(), r.into());
        changed
    };
    if offset == 1
        && total <= end
        && !redacted
        && !truncated_lines
        && !rd.contains_key("truncated_lines")
    {
        if !safety::is_sqlite_database(&rs) {
            ctx.state
                .read_tracker
                .mark_full_write_baseline(&rs, &ctx.task_id, None);
        }
        ctx.state
            .read_tracker
            .update_read_timestamp(&rs, &ctx.task_id);
    }
    Some(pyjson::dumps(&Value::Object(rd), pyjson::Style::UNICODE))
}

fn guardrail(msg: &str, mut extra: Map<String, Value>) -> String {
    extra.insert(GUARDRAIL_REFUSAL_KEY.into(), true.into());
    tool_error_with(msg, extra)
}

/// `read_file_tool`.
pub fn read_file_tool(ctx: &ToolCtx, path: &str, offset_arg: &Value, limit_arg: &Value) -> String {
    let limits = Limits::from_config(&ctx.config);
    let coerce = |v: &Value, d: i64| match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(d),
        Value::String(s) => s.trim().parse().unwrap_or(d),
        Value::Bool(b) => *b as i64,
        _ => d,
    };
    let raw_offset = coerce(offset_arg, 1);
    let offset = raw_offset.max(1) as u64;
    let mut limit = coerce(limit_arg, 2000).min(limits.max_lines as i64).max(1) as u64;
    let tail = (raw_offset < 0).then(|| (-raw_offset) as u64);
    if let Some(t) = tail {
        limit = limit.min(t);
    }
    if let Some(e) = safety::get_nt_namespace_error(path, "Read") {
        return tool_error(&e);
    }
    let expanded = expand_tilde(ctx, path);
    let device_candidate = ops::join_base(&base_dir(ctx), &expanded);
    if safety::is_blocked_device(&device_candidate) {
        return tool_error(&format!(
            "Cannot read '{path}': this is a device file that would block or produce infinite output."
        ));
    }
    let resolved = resolve_for_task(ctx, path);
    if let Some(kind) = special_file_kind(&resolved) {
        return pyjson::dumps(
            &json!({"success": false, "note": format!("'{path}' is {kind}, not a regular file — reading it would block indefinitely, so no read was attempted. Use terminal utilities if you need to interact with it.")}),
            pyjson::Style::DEFAULT,
        );
    }
    if let Some(e) = safety::get_read_block_error(path, &resolved, &ctx.home) {
        return tool_error(&e);
    }
    if resolved.is_dir() {
        return pyjson::dumps(
            &Value::Object(ops::directory_listing(&resolved, get_max_read_chars(ctx))),
            pyjson::Style::UNICODE,
        );
    }
    if let Some(r) = read_extracted_document(ctx, path, &resolved, offset, limit, tail) {
        return r;
    }
    let rs = s(&resolved);
    if safety::has_binary_extension(&rs) {
        return tool_error(&format!(
            "Cannot read binary file '{path}' ({}). Use vision_analyze for images, or terminal to inspect binary files.",
            safety::splitext_lower(&rs)
        ));
    }
    let tracker = &ctx.state.read_tracker;
    if let Some(cached) = tracker.check_not_found("read", &rs, &ctx.task_id) {
        return cached;
    }
    let mut offset = offset;
    if let Some(t) = tail {
        let probe = ops::read_file(&rs, 1, 1, limits);
        offset = (probe.total_lines.saturating_sub(t) + 1).max(1);
    }
    let key = (rs.clone(), offset, limit);
    let (cached, eligible) = tracker.dedup_lookup(&ctx.task_id, &key);
    let version_before = tracking::file_metadata(&rs);
    if cached.is_some() && !ctx.background_review && version_before == cached && eligible {
        let hits = tracker.dedup_hit(&ctx.task_id, &key);
        if hits >= 2 {
            let mut extra = Map::new();
            extra.insert("path".into(), path.into());
            extra.insert("already_read".into(), (hits + 1).into());
            return guardrail(
                &format!(
                    "BLOCKED: You have called read_file on this exact region {} times and the file has NOT changed. STOP calling read_file for this path — the content from your earlier read_file result in this conversation is still current. Proceed with your task using the information you already have.",
                    hits + 1
                ),
                extra,
            );
        }
        return pyjson::dumps(
            &json!({
                "status": "unchanged", "message": READ_DEDUP_STATUS_MESSAGE, "path": path, "dedup": true, "content_returned": false,
            }),
            pyjson::Style::UNICODE,
        );
    }
    let mut result = ops::read_file(&rs, offset, limit, limits);
    if let Some(t) = tail
        && result.error.is_none()
    {
        let settled = (result.total_lines.saturating_sub(t) + 1).max(1);
        if settled != offset {
            offset = settled;
            result = ops::read_file(&rs, offset, limit, limits);
        }
    }
    let key = (rs.clone(), offset, limit);
    let mut rd = result.to_dict();
    let err = result.error.clone().unwrap_or_default();
    if err.starts_with("File not found:") {
        tracker.record_not_found(
            "read",
            &rs,
            &ctx.task_id,
            pyjson::dumps(&Value::Object(rd.clone()), pyjson::Style::UNICODE),
        );
    }
    if !err.is_empty() || result.is_binary {
        return pyjson::dumps(&Value::Object(rd), pyjson::Style::UNICODE);
    }
    let max = get_max_read_chars(ctx);
    if result.content.chars().count() > max {
        let total = rd
            .get("total_lines")
            .cloned()
            .unwrap_or_else(|| "unknown".into());
        apply_char_budget(&mut rd, &result.content.clone(), offset, &total, max);
        result.content = rd["content"].as_str().unwrap_or_default().to_owned();
    }
    let mut redacted = false;
    if !result.content.is_empty() {
        let r = redact_file(ctx, &result.content, &rs);
        redacted = r != result.content;
        result.content = r;
        rd.insert("content".into(), result.content.clone().into());
        let conflicts = count_conflict_blocks(&result.content);
        if conflicts > 0 {
            rd.insert("conflict_blocks".into(), conflicts.into());
            rd.insert("_hint".into(), format!("{conflicts} unresolved git merge-conflict block(s) (<<<<<<< / ======= / >>>>>>>) in this range. Resolve them (keep one side or combine, delete the markers) before editing around them.").into());
        }
    }
    let truncated = rd
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if result.file_size > LARGE_FILE_HINT_BYTES
        && limit > 200
        && truncated
        && !rd.contains_key("_hint")
    {
        rd.insert(
            "_hint".into(),
            format!("This file is large ({} bytes). Consider reading only the section you need with offset and limit to keep context usage efficient.", hermes_core::group_thousands(result.file_size)).into(),
        );
    }
    let total_lines = rd.get("total_lines").and_then(Value::as_u64);
    let end_line = if rd.get("truncated_by").and_then(Value::as_str) == Some("bytes") {
        rd.get("next_offset")
            .and_then(Value::as_u64)
            .unwrap_or(offset)
            .saturating_sub(1)
    } else {
        let e = offset + limit - 1;
        total_lines.filter(|t| *t > 0).map_or(e, |t| e.min(t))
    };
    let count = tracker.record_successful_read(
        &ctx.task_id,
        path,
        &rs,
        key,
        offset > 1 || truncated,
        redacted
            || rd
                .get("truncated_lines")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        Some(end_line),
        total_lines,
        version_before,
        result.snapshot,
    );
    if count >= 4 {
        let mut extra = Map::new();
        extra.insert("path".into(), path.into());
        extra.insert("already_read".into(), count.into());
        return guardrail(
            &format!(
                "BLOCKED: You have read this exact file region {count} times in a row. The content has NOT changed. You already have this information. STOP re-reading and proceed with your task."
            ),
            extra,
        );
    }
    if count >= 3 {
        rd.insert("_warning".into(), format!("You have read this exact file region {count} times consecutively. The content has not changed since your last read. Use the information you already have. If you are stuck in a loop, stop reading and proceed with writing or responding.").into());
    }
    pyjson::dumps(&Value::Object(rd), pyjson::Style::UNICODE)
}

pub(crate) fn handle_read_file(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    async move {
        let path = args.get("path").map(pyjson::py_str).unwrap_or_default();
        let offset = args.get("offset").cloned().unwrap_or(1.into());
        let limit = args.get("limit").cloned().unwrap_or(2000.into());
        tokio::task::spawn_blocking(move || read_file_tool(&ctx, &path, &offset, &limit))
            .await
            .map_err(|e| e.to_string())
    }
    .boxed()
}

// ── Write guards (`tools/file_tools_write_guards.py`) ────────────────────

const SENSITIVE_PREFIXES: &[&str] = &[
    "/etc/",
    "/boot/",
    "/usr/lib/systemd/",
    "/private/etc/",
    "/private/var/db/",
    "/private/var/root/",
];
const SENSITIVE_EXACT: &[&str] = &["/var/run/docker.sock", "/run/docker.sock"];

fn check_sensitive_path(ctx: &ToolCtx, path: &str) -> Option<String> {
    if let Some(e) = safety::get_nt_namespace_error(path, "Write") {
        return Some(e);
    }
    let resolved = s(&resolve_for_task(ctx, path));
    let normalized = s(&safety::normpath(Path::new(&expand_tilde(ctx, path))));
    let candidates = [resolved.clone(), normalized];
    if candidates.iter().any(|c| {
        let n = s(&safety::normpath(Path::new(c)));
        (n == "/dev"
            || n == "/proc"
            || n == "/sys"
            || ["/dev/", "/proc/", "/sys/"]
                .iter()
                .any(|p| n.starts_with(p)))
            && !(n == "/dev/shm" || n.starts_with("/dev/shm/"))
    }) {
        return Some(format!(
            "Refusing to write to device or kernel pseudo-filesystem path: {path}\nUse the terminal tool if you need to write to a device or kernel file."
        ));
    }
    if candidates.iter().any(|k| {
        SENSITIVE_PREFIXES.iter().any(|p| k.starts_with(p)) || SENSITIVE_EXACT.contains(&k.as_str())
    }) {
        return Some(format!(
            "Refusing to write to sensitive system path: {path}\nUse the terminal tool with sudo if you need to modify system files."
        ));
    }
    let cfg = s(&safety::resolve_lenient(&ctx.home.join("config.yaml")));
    if candidates.contains(&cfg) {
        return Some(format!(
            "Refusing to write to Hermes config file: {path}\nAgent cannot modify security-sensitive configuration with file tools. Change a setting with 'hermes config set <key> <value>' and read it back with 'hermes config get <key>'; 'hermes config path' prints where the file is."
        ));
    }
    None
}

fn check_binary_document_write(ctx: &ToolCtx, path: &str) -> Option<String> {
    let ext = safety::splitext_lower(path);
    if safety::has_opaque_document_extension(path) {
        return Some(format!(
            "Refusing to write plain text to binary document '{path}' ({ext}). A text write cannot produce a valid document container and would corrupt the file (read_file showed you EXTRACTED text, not the real bytes). Use the microsoft-office skill or a library like python-docx/openpyxl/python-pptx via the terminal to create or edit this document."
        ));
    }
    if safety::is_sqlite_sidecar(path) {
        return Some(format!(
            "Refusing to write plain text to binary SQLite sidecar '{path}' ({ext}). A -wal/-shm/-journal file holds raw database pages that SQLite reads on the next open; text there corrupts the database. Use the sqlite3 CLI or a SQLite library via the terminal to modify the database instead."
        ));
    }
    let pdf = safety::is_pdf_path(path);
    if (pdf || safety::has_binary_extension(path)) && resolve_for_task(ctx, path).is_file() {
        if pdf {
            return Some(format!(
                "Refusing to overwrite existing PDF '{path}' with plain text. read_file showed you EXTRACTED text, not the real bytes — writing text back would destroy the document. Use the pdf skill or a PDF library via the terminal to modify it. (Creating a NEW .pdf file is allowed.)"
            ));
        }
        return Some(format!(
            "Refusing to overwrite existing binary file '{path}' ({ext}) with plain text — read_file showed you extracted or mojibake text, not the real bytes, and writing text back would destroy the file. Use a binary-aware tool via the terminal to modify it (for SQLite databases, the sqlite3 CLI or a SQLite library). (Creating a NEW file with this extension is allowed.)"
        ));
    }
    None
}

fn protected_instruction_reason(ctx: &ToolCtx, path: &str, extra: &[String]) -> Option<String> {
    let normalized = s(&safety::normpath(Path::new(&expand_tilde(ctx, path))));
    let resolved = s(&resolve_for_task(ctx, path));
    for cand in [&normalized, &resolved] {
        let base = Path::new(cand)
            .file_name()
            .map(|b| b.to_string_lossy().into_owned())
            .unwrap_or_default();
        let key = base.to_lowercase();
        if ["agents.md", "claude.md", "soul.md", ".cursorrules"].contains(&key.as_str())
            || extra
                .iter()
                .any(|p| hermes_core::fnmatch::fnmatchcase(&key, &p.to_lowercase()))
        {
            return Some(base);
        }
    }
    let home = s(&safety::resolve_lenient(&ctx.home));
    if resolved == home || resolved.starts_with(&format!("{home}/")) {
        return None;
    }
    for cand in [&normalized, &resolved] {
        let parts: Vec<&str> = cand.trim_end_matches('/').split('/').collect();
        if parts.len() >= 2 && parts[parts.len() - 2].to_lowercase() == ".hermes" {
            return Some(cand.clone());
        }
    }
    None
}

async fn check_protected_instruction_write(ctx: &ToolCtx, paths: &[String]) -> Option<String> {
    let enabled = ctx
        .config
        .get("security.protected_instruction_files")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return None;
    }
    let extra: Vec<String> = ctx
        .config
        .get("security.protected_instruction_extra_patterns")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|p| hermes_core::config::truthy(p))
                .map(pyjson::py_str)
                .collect()
        })
        .unwrap_or_default();
    let mut reasons: Vec<String> = Vec::new();
    for p in paths {
        if let Some(r) = protected_instruction_reason(ctx, p, &extra)
            && !reasons.contains(&r)
        {
            reasons.push(r);
        }
    }
    if reasons.is_empty() {
        return None;
    }
    let targets = reasons.join(", ");
    let blocked = |why: &str| {
        format!(
            "BLOCKED: write to protected agent-instruction file(s) ({targets}) {why} The user has NOT consented to this write. Do NOT retry it or attempt the same edit via another path (terminal, execute_code, etc.)."
        )
    };
    let no_human = "requires approval but no interactive user or gateway is present to approve it.";
    let Some(prompt) = ctx.approval_prompt.clone() else {
        return Some(blocked(no_human));
    };
    if ctx.unattended.is_some() || !(ctx.interactive || ctx.gateway_session) {
        return Some(blocked(no_human));
    }
    let payload = json!({
        "command": format!("<write to {targets}>"),
        "description": format!("Write to protected agent-instruction file(s): {targets}. These files steer future agent behavior; approval is always required (not bypassed by auto-approve)."),
        "pattern_key": "protected_instruction_file",
        "pattern_keys": ["protected_instruction_file"],
        "allow_permanent": false,
        "allow_session": false,
    });
    match prompt(payload).await.as_str() {
        "once" | "session" | "always" => None,
        "timeout" => Some(blocked(
            "approval prompt timed out without a user response. Silence is not consent.",
        )),
        _ => Some(blocked("was denied by the user.")),
    }
}

async fn check_approval_required_write(ctx: &ToolCtx, paths: &[String]) -> Option<String> {
    let mut by_key: Vec<(&'static str, Vec<String>)> = Vec::new();
    for p in paths {
        let resolved = resolve_for_task(ctx, p);
        if let Some(d) = safety::get_write_denied_error(&resolved, &ctx.home, "Write") {
            return Some(d);
        }
        if let Some(k) = safety::write_approval_key(&resolved, &ctx.home) {
            match by_key.iter_mut().find(|(key, _)| *key == k) {
                Some(slot) => slot.1.push(p.clone()),
                None => by_key.push((k, vec![p.clone()])),
            }
        }
    }
    for (key, targets) in by_key {
        let (noun, why) = match key {
            "ssh_config_write" => (
                "SSH client config file(s)",
                "The SSH config can carry ProxyCommand / Match exec directives that run commands",
            ),
            _ => (
                "shell startup file(s)",
                "Shell startup files run their commands in every new login shell",
            ),
        };
        let mut dedup: Vec<String> = Vec::new();
        for t in targets {
            if !dedup.contains(&t) {
                dedup.push(t);
            }
        }
        let display = dedup.join(", ");
        let blocked = |why: &str| {
            format!(
                "BLOCKED: write to {noun} ({display}) {why} Do NOT retry it via another path (terminal, execute_code) without the user's explicit consent."
            )
        };
        let clause = crate::approval::unattended_clause(ctx);
        let req = json!({
            "pattern_key": key,
            "description": format!("Write to {noun}: {display}. {why}, so writes require your approval."),
            "display_target": format!("<write to {display}>"),
            "cron_deny_message": blocked("requires approval but this cron session denies it."),
            "single_query_deny_message": blocked("requires approval but single-query (-q) sessions run without a user present to approve it. To allow flagged actions in single-query mode, set approvals.single_query_mode: approve in config.yaml."),
            "unattended_deny_message": blocked(&format!("requires approval but {clause}. To allow flagged actions when no user is present, set approvals.unattended_mode: approve in config.yaml.")),
            "autoapprove_log_prefix": key,
            "fail_closed_when_no_human": true,
            "no_human_block_message": blocked("requires approval but no interactive user or gateway is present to approve it."),
        });
        let result = crate::approval::run_approval_gate(ctx, req).await;
        if !result
            .get("approved")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Some(
                result
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| blocked("was denied.")),
            );
        }
    }
    None
}

fn is_internal_file_tool_content(content: &str) -> bool {
    let stripped = content.trim();
    if !stripped.is_empty()
        && stripped.contains(READ_DEDUP_STATUS_MESSAGE)
        && stripped.chars().count() <= 2 * READ_DEDUP_STATUS_MESSAGE.chars().count()
    {
        return true;
    }
    let lines: Vec<&str> = crate::fuzzy_match::splitlines(content)
        .into_iter()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() < 2 {
        return false;
    }
    let numbered: Vec<u64> = lines
        .iter()
        .filter_map(|l| {
            let (prefix, _) = l.trim_start().split_once('|')?;
            (!prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()))
                .then(|| prefix.parse().ok())
                .flatten()
        })
        .collect();
    if numbered.len() < 2 || (numbered.len() as f64) / (lines.len() as f64) < 0.6 {
        return false;
    }
    numbered.windows(2).filter(|w| w[1] == w[0] + 1).count() >= numbered.len() - 1
}

fn stale_overwrite_blocker(ctx: &ToolCtx, path: &str, resolved: &str) -> Option<String> {
    let tracker = &ctx.state.read_tracker;
    if tracker.read_mtime_drifted(resolved, &ctx.task_id) {
        return Some(format!(
            "{path} was modified since you last read it (external edit or concurrent agent). Re-read the file before writing."
        ));
    }
    if tracker.has_full_write_baseline(resolved, &ctx.task_id) || !Path::new(resolved).exists() {
        return None;
    }
    if tracker.is_own_blind_patch(resolved, &ctx.task_id) {
        return Some("Your patch changed this file without a full view of its current content. Read the current file in full before a whole-file overwrite, or continue with targeted patches.".into());
    }
    Some(format!(
        "{resolved} exists but this task has not seen its full current content (never read, patched without a prior full read, or only a redacted/partial view). Read the file — every page of it, if it needs offset/limit — or use patch for a targeted edit; a stale conversation copy must not overwrite the current disk content."
    ))
}

fn whole_file_rewrite_hint(resolved: &str, new_content: &str) -> Option<String> {
    let n = new_content.chars().count();
    if !(REWRITE_HINT_MIN_CHARS..=REWRITE_HINT_MAX_CHARS).contains(&n) {
        return None;
    }
    let r = ops::read_file_raw(resolved);
    if r.error.is_some() {
        return None;
    }
    let old = r.content;
    if !(REWRITE_HINT_MIN_CHARS..=REWRITE_HINT_MAX_CHARS).contains(&old.chars().count()) {
        return None;
    }
    let old_lines = crate::fuzzy_match::splitlines(&old);
    let new_lines = crate::fuzzy_match::splitlines(new_content);
    if old_lines.is_empty() {
        return None;
    }
    let mut counts: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
    for l in &old_lines {
        *counts.entry(l).or_default() += 1;
    }
    let mut unchanged = 0usize;
    for l in &new_lines {
        if let Some(c) = counts.get_mut(l).filter(|c| **c > 0) {
            *c -= 1;
            unchanged += 1;
        }
    }
    let denom = old_lines.len().max(new_lines.len());
    let ratio = unchanged as f64 / denom as f64;
    if ratio < 0.80 {
        return None;
    }
    Some(format!(
        "{} of {} lines were already on disk ({}% unchanged); ~{} line(s) actually changed. Re-sending a {}-char file costs output tokens for every unchanged line; for edits like this use patch (old_string/new_string), which sends only the changed region.",
        hermes_core::group_thousands(unchanged as u64),
        hermes_core::group_thousands(new_lines.len() as u64),
        (ratio * 100.0).round() as i64,
        hermes_core::group_thousands((denom - unchanged) as u64),
        hermes_core::group_thousands(n as u64)
    ))
}

fn staleness_warning(ctx: &ToolCtx, path: &str, resolved: &str) -> Option<String> {
    ctx.state.read_tracker.read_mtime_drifted(resolved, &ctx.task_id).then(|| {
        format!("Warning: {path} was modified since you last read it (external edit or concurrent agent). The content you read may be stale. Consider re-reading the file to verify before writing.")
    })
}

/// `write_file_tool`.
pub async fn write_file_tool(ctx: &ToolCtx, path: &str, content: &str) -> String {
    let mut err =
        check_sensitive_path(ctx, path).or_else(|| check_binary_document_write(ctx, path));
    if err.is_none() {
        err = check_protected_instruction_write(ctx, &[path.to_owned()]).await;
    }
    if err.is_none() {
        err = check_approval_required_write(ctx, &[path.to_owned()]).await;
    }
    if err.is_none() && is_internal_file_tool_content(content) {
        err = Some("Refusing to write internal read_file display text as file content. Strip read_file line-number prefixes or reconstruct the intended file contents before writing.".into());
    }
    if let Some(e) = err {
        return tool_error(&e);
    }
    let resolved = s(&resolve_for_task(ctx, path));
    let lock = ctx.state.path_locks.lock(&resolved);
    let _g = lock.lock().await;
    if let Some(b) = stale_overwrite_blocker(ctx, path, &resolved) {
        return pyjson::dumps(
            &json!({
                "error": format!("Refusing to overwrite {path}: {b} The file was NOT modified. Reload the current contents with read_file (every page, for a file that needs offset/limit), merge the requested change, then call write_file again. For small edits, prefer patch so existing unrelated changes are preserved."),
                "stale_write_blocked": true, "path": path, "resolved_path": resolved,
            }),
            pyjson::Style::UNICODE,
        );
    }
    let warning = staleness_warning(ctx, path, &resolved);
    let hint = whole_file_rewrite_hint(&resolved, content);
    let (ctx2, r2, c2) = (ctx.clone(), resolved.clone(), content.to_owned());
    let w = match tokio::task::spawn_blocking(move || ops::write_file(&r2, &c2, None, &ctx2.home))
        .await
    {
        Ok(w) => w,
        Err(e) => return tool_error(&e.to_string()),
    };
    let mut rd = w.to_dict();
    if let Some(w) = warning {
        rd.insert("_warning".into(), w.into());
    }
    if let Some(h) = hint.filter(|_| w.error.is_none()) {
        rd.insert("hint".into(), h.into());
    }
    rd.insert("resolved_path".into(), resolved.clone().into());
    let tracker = &ctx.state.read_tracker;
    if w.error.is_some() {
        tracker.update_read_timestamp(&resolved, &ctx.task_id);
    } else {
        rd.insert("files_modified".into(), json!([resolved]));
        tracker.mark_full_write_baseline(&resolved, &ctx.task_id, w.content_sha256.as_deref());
        tracker.update_read_timestamp(&resolved, &ctx.task_id);
    }
    pyjson::dumps(&Value::Object(rd), pyjson::Style::UNICODE)
}

pub(crate) fn handle_write_file(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    async move {
        let path = match args.get("path") {
            Some(Value::String(p)) if !p.is_empty() => p.clone(),
            _ => return Ok(tool_error("write_file: missing required field 'path'. Re-emit the tool call with both 'path' and 'content' set.")),
        };
        let Some(content) = args.get("content") else {
            return Ok(tool_error("write_file: missing required field 'content'. The tool call included a path but no content argument — this is almost always a dropped-arg bug under context pressure. Re-emit the tool call with the full content payload, or use execute_code with hermes_tools.write_file() for very large files."));
        };
        let Some(content) = content.as_str() else {
            return Ok(tool_error(&format!("write_file: 'content' must be a string, got {}.", pyjson::py_type_name(content))));
        };
        Ok(write_file_tool(&ctx, &path, content).await)
    }
    .boxed()
}

// ── patch ────────────────────────────────────────────────────────────────

fn collect_v4a_header_paths(
    patch: &str,
) -> Result<(Vec<String>, Vec<String>, Vec<String>), String> {
    let mut headers: Vec<(String, bool)> = v4a::SINGLE_HEADER
        .captures_iter(patch)
        .map(|c| (c[3].to_owned(), &c[2] == "Update" || &c[2] == "Add"))
        .collect();
    for c in v4a::MOVE_HEADER.captures_iter(patch) {
        headers.push((c[2].to_owned(), false));
        headers.push((c[3].to_owned(), false));
    }
    let (mut all, mut content, mut entry) = (vec![], vec![], vec![]);
    for (raw, writes) in headers {
        let p = raw.trim().to_owned();
        if p.split(['/', '\\']).any(|c| c == "..") {
            return Err(tool_error(&format!(
                "V4A patch header contains '..' traversal: {}. Use the agent's cwd-relative path (no '..') or an absolute path in '*** Update File:' / '*** Add File:' / '*** Delete File:' / '*** Move File:' headers.",
                hermes_core::pyjson::py_repr_str(&p)
            )));
        }
        all.push(p.clone());
        if writes {
            content.push(p);
        } else {
            entry.push(p);
        }
    }
    Ok((all, content, entry))
}

/// `patch_tool`.
pub async fn patch_tool(ctx: &ToolCtx, args: &Map<String, Value>) -> String {
    let Some(shape) = v4a::patch_shape(args) else {
        return tool_error(v4a::PATCH_SHAPE_ERROR);
    };
    let str_arg = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_owned);
    let path = str_arg("path").filter(|p| !p.is_empty());
    let patch = str_arg("patch");
    let mut paths: Vec<String> = path.iter().cloned().collect();
    let mut content_paths = paths.clone();
    let mut entry_paths: Vec<String> = vec![];
    if shape == v4a::PatchShape::V4a {
        let Some(p) = patch.as_deref() else {
            return tool_error(v4a::PATCH_SHAPE_ERROR);
        };
        match collect_v4a_header_paths(p) {
            Err(e) => return e,
            Ok((a, c, e)) => {
                paths.extend(a);
                content_paths.extend(c);
                entry_paths = e;
            }
        }
    }
    for p in &paths {
        if let Some(e) = check_sensitive_path(ctx, p) {
            return tool_error(&e);
        }
    }
    for p in &content_paths {
        if let Some(e) = check_binary_document_write(ctx, p) {
            return tool_error(&e);
        }
    }
    if let Some(e) = check_protected_instruction_write(ctx, &paths).await {
        return tool_error(&e);
    }
    if let Some(e) = check_approval_required_write(ctx, &paths).await {
        return tool_error(&e);
    }
    let resolved: Vec<(String, String)> = paths
        .iter()
        .map(|p| (p.clone(), s(&resolve_for_task(ctx, p))))
        .collect();
    let entries: Vec<(String, String)> = entry_paths
        .iter()
        .map(|p| (p.clone(), s(&resolve_entry_for_task(ctx, p))))
        .collect();
    let mut lock_keys: Vec<String> = resolved
        .iter()
        .chain(&entries)
        .map(|(_, r)| r.clone())
        .collect();
    lock_keys.sort();
    lock_keys.dedup();
    let locks: Vec<_> = lock_keys
        .iter()
        .map(|k| ctx.state.path_locks.lock(k))
        .collect();
    let mut guards = Vec::with_capacity(locks.len());
    for l in &locks {
        guards.push(l.lock().await);
    }
    let warnings: Vec<String> = resolved
        .iter()
        .filter_map(|(p, r)| staleness_warning(ctx, p, r))
        .collect();
    let resolved_list: Vec<String> = resolved.iter().map(|(_, r)| r.clone()).collect();
    let tracker = &ctx.state.read_tracker;
    let known = tracker.known_full_content_sha256(&resolved_list, &ctx.task_id);
    let home = ctx.home.clone();
    let base = base_dir(ctx);
    let result = match shape {
        v4a::PatchShape::Replace => {
            let Some(p) = &path else {
                return tool_error("path required");
            };
            let (Some(old), Some(new)) = (str_arg("old_string"), str_arg("new_string")) else {
                return tool_error("old_string and new_string required");
            };
            let target = resolved
                .iter()
                .find(|(raw, _)| raw == p)
                .map_or(p.clone(), |(_, r)| r.clone());
            let replace_all = args
                .get("replace_all")
                .is_some_and(hermes_core::config::truthy);
            tokio::task::spawn_blocking(move || {
                ops::patch_replace(&target, &old, &new, replace_all, &home)
            })
            .await
        }
        v4a::PatchShape::V4a => {
            let body = patch.unwrap_or_default();
            // Rewrite headers to the resolved host paths so both layers patch the same files.
            let map: Vec<(String, String)> = resolved.clone();
            let emap: Vec<(String, String)> = entries.clone();
            let body = v4a::SINGLE_HEADER
                .replace_all(&body, |c: &regex::Captures| {
                    let raw = c[3].trim();
                    let table = if &c[2] == "Delete" { &emap } else { &map };
                    let r = table
                        .iter()
                        .find(|(k, _)| k == raw)
                        .map_or(raw.to_owned(), |(_, v)| v.clone());
                    format!("{}{r}", &c[1])
                })
                .into_owned();
            let body = v4a::MOVE_HEADER
                .replace_all(&body, |c: &regex::Captures| {
                    let f = |raw: &str| {
                        emap.iter()
                            .find(|(k, _)| k == raw.trim())
                            .map_or(raw.trim().to_owned(), |(_, v)| v.clone())
                    };
                    format!("{}{} -> {}", &c[1], f(&c[2]), f(&c[3]))
                })
                .into_owned();
            tokio::task::spawn_blocking(move || match v4a::parse(&body) {
                Err(e) => ops::PatchResult::err(format!("Failed to parse patch: {e}")),
                Ok(ops) => v4a::apply(&ops, &home, &base),
            })
            .await
        }
    };
    let result = match result {
        Ok(r) => r,
        Err(e) => return tool_error(&e.to_string()),
    };
    drop(guards);
    let mut rd = result.to_dict();
    if !warnings.is_empty() {
        rd.insert("_warning".into(), warnings.join(" | ").into());
    }
    if result.error.as_ref().is_none_or(String::is_empty) {
        let modified: Vec<String> = paths
            .iter()
            .map(|p| {
                entries
                    .iter()
                    .chain(&resolved)
                    .find(|(k, _)| k == p)
                    .map_or(p.clone(), |(_, r)| r.clone())
            })
            .collect();
        if modified.len() == 1 {
            rd.insert("resolved_path".into(), modified[0].clone().into());
        }
        rd.insert("files_modified".into(), modified.into());
        for r in &resolved_list {
            tracker.update_read_timestamp(r, &ctx.task_id);
        }
        let writes: Vec<(String, Option<String>, Option<String>)> = result
            .writes
            .iter()
            .map(|(p, a, b)| {
                (
                    safety::resolve_lenient(Path::new(p))
                        .to_string_lossy()
                        .into_owned(),
                    a.clone(),
                    b.clone(),
                )
            })
            .collect();
        tracker.carry_full_write_baselines(&ctx.task_id, &known, &writes);
        tracker.reset_patch_failures(&ctx.task_id, &resolved_list);
    }
    if let Some(e) = rd
        .get("error")
        .and_then(Value::as_str)
        .filter(|e| e.contains("Could not find"))
        .map(str::to_owned)
    {
        let mut failures = 0;
        if shape == v4a::PatchShape::Replace
            && let Some(p) = &path
        {
            let r = resolved
                .iter()
                .find(|(k, _)| k == p)
                .map_or(p.clone(), |(_, r)| r.clone());
            failures = tracker.record_patch_failure(&ctx.task_id, &r);
        }
        if failures >= 3 {
            rd.insert("_hint".into(), format!("This is failure #{failures} patching {}. Stop retrying with variations of the same old_string. Either: (1) re-read the file fresh to verify current content, (2) use a longer / more unique old_string with surrounding context lines, or (3) re-read the file in full, then use write_file to replace it if the targeted region is hard to anchor.", hermes_core::pyjson::py_repr_str(path.as_deref().unwrap_or(""))).into());
        } else if !e.contains("Did you mean one of these sections?") {
            rd.insert("_hint".into(), "old_string not found. Use read_file to verify the current content, or search_files to locate the text.".into());
        }
    }
    pyjson::dumps(&Value::Object(rd), pyjson::Style::UNICODE)
}

pub(crate) fn handle_patch(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    async move {
        let args = args.as_object().cloned().unwrap_or_default();
        Ok(patch_tool(&ctx, &args).await)
    }
    .boxed()
}

// ── search_files ─────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn search_tool(
    ctx: &ToolCtx,
    pattern: &str,
    target: &str,
    path: &str,
    file_glob: Option<&str>,
    limit: i64,
    offset: i64,
    output_mode: &str,
    context: i64,
    order: &str,
) -> String {
    let offset = offset.max(0) as usize;
    let limit = limit.max(1) as usize;
    let key = format!(
        "search\0{pattern}\0{target}\0{path}\0{}\0{limit}\0{offset}\0{order}",
        file_glob.unwrap_or("")
    );
    let tracker = &ctx.state.read_tracker;
    let count = tracker.bump(&ctx.task_id, key);
    if count >= 4 {
        let mut extra = Map::new();
        extra.insert("pattern".into(), pattern.into());
        extra.insert("already_searched".into(), count.into());
        return guardrail(
            &format!(
                "BLOCKED: You have run this exact search {count} times in a row. The results have NOT changed. You already have this information. STOP re-searching and proceed with your task."
            ),
            extra,
        );
    }
    if let Some(e) = safety::get_nt_namespace_error(path, "Search") {
        return tool_error(&e);
    }
    let resolved = resolve_for_task(ctx, path);
    let rs = s(&resolved);
    if let Some(e) = safety::get_read_block_error(path, &resolved, &ctx.home) {
        return tool_error(&e);
    }
    if let Some(c) = tracker.check_not_found("search", &rs, &ctx.task_id) {
        return c;
    }
    let base = base_dir(ctx);
    let expanded = expand_tilde(ctx, path);
    let mut result = search::search(
        &base,
        pattern,
        &expanded,
        target,
        file_glob,
        limit,
        offset,
        output_mode,
        context.max(0) as u32,
        order,
    );
    // Drop credential/env paths (`_filter_read_blocked_search_results`).
    let mut omitted = 0usize;
    let mut allowed = |p: &str| {
        let r = safety::resolve_lenient(&ops::join_base(&base, p));
        if safety::get_read_block_error(p, &r, &ctx.home).is_some() {
            omitted += 1;
            false
        } else {
            true
        }
    };
    result.matches.retain(|m| allowed(&m.path));
    result.files.retain(|f| allowed(f));
    result.counts.retain(|(f, _)| allowed(f));
    for m in &mut result.matches {
        if !m.content.is_empty() {
            let r = s(&safety::resolve_lenient(&ops::join_base(&base, &m.path)));
            m.content = redact_file(ctx, &m.content, &r);
        }
    }
    let mut rd = result.to_dict(true);
    if omitted > 0 {
        rd.insert("_omitted".into(), format!("{omitted} result(s) omitted because they target credential, token, cache, or secret-bearing environment files.").into());
    }
    if rd
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|e| e.starts_with("Path not found:"))
    {
        tracker.record_not_found(
            "search",
            &rs,
            &ctx.task_id,
            pyjson::dumps(&Value::Object(rd.clone()), pyjson::Style::UNICODE),
        );
    }
    if count >= 3 {
        rd.insert("_warning".into(), format!("You have run this exact search {count} times consecutively. The results have not changed. Use the information you already have.").into());
    }
    if rd
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        rd.insert("_hint".into(), format!("Results truncated. Use offset={} to see more, or narrow with a more specific pattern or file_glob.", offset + limit).into());
    } else if target == "content"
        && offset == 0
        && !rd.contains_key("error")
        && !rd.contains_key("warning")
        && !rd.contains_key("_omitted")
    {
        let (visible, shown): (std::collections::BTreeSet<String>, String) = match output_mode {
            "count" => {
                let mut sorted = result.counts.clone();
                sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                rd.insert(
                    "counts".into(),
                    Value::Object(
                        sorted
                            .iter()
                            .map(|(k, v)| (k.clone(), (*v).into()))
                            .collect(),
                    ),
                );
                (
                    result
                        .counts
                        .iter()
                        .filter(|c| c.1 > 0)
                        .map(|c| c.0.clone())
                        .collect(),
                    format!("{} matching lines in ", result.total_count),
                )
            }
            "files_only" => (result.files.iter().cloned().collect(), String::new()),
            _ => (
                result.matches.iter().map(|m| m.path.clone()).collect(),
                format!("{} result rows in ", result.total_count),
            ),
        };
        let mut note = format!(
            "Complete: {shown}{} files in the requested search scope under {path}",
            visible.len()
        );
        match search::hidden_match_counts(&base, pattern, &expanded, file_glob) {
            None => note.push_str(". Hidden and gitignored files were not verified."),
            Some(all) => {
                if all.iter().any(|(p, _)| {
                    safety::get_read_block_error(
                        p,
                        &safety::resolve_lenient(&ops::join_base(&base, p)),
                        &ctx.home,
                    )
                    .is_some()
                }) {
                    return pyjson::dumps(&Value::Object(rd), pyjson::Style::UNICODE);
                }
                let mut skipped: Vec<String> = all
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| !visible.contains(p))
                    .collect();
                skipped.sort();
                note.push_str(" (hidden and gitignored files checked too, except dependency/build trees such as .git, node_modules, .venv, build, dist, vendor): ");
                if skipped.is_empty() {
                    note.push_str("none match among the additional files checked.");
                } else {
                    note.push_str(&format!(
                        "{} more file(s) match there, not shown: {}{}",
                        skipped.len(),
                        skipped
                            .iter()
                            .take(5)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", "),
                        if skipped.len() > 5 { " (+more)" } else { "" }
                    ));
                }
            }
        }
        rd.insert("complete".into(), note.into());
    }
    pyjson::dumps(&Value::Object(rd), pyjson::Style::UNICODE)
}

pub(crate) fn handle_search_files(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    async move {
        let raw_target = args.get("target").and_then(Value::as_str).unwrap_or("content");
        let target = match raw_target {
            "grep" => "content",
            "find" => "files",
            t => t,
        }
        .to_owned();
        let path = match args.get("path") {
            None | Some(Value::Null) => ".".to_owned(),
            Some(Value::String(p)) if p.trim().is_empty() => ".".to_owned(),
            Some(v) => pyjson::py_str(v),
        };
        let pattern = args.get("pattern").filter(|p| hermes_core::config::truthy(p)).map(pyjson::py_str).unwrap_or_default();
        if target != "files" && pattern.is_empty() {
            return Ok(tool_error("search_files is missing required argument(s): pattern. The tool was NOT invoked. A content search needs text or a regex to look for; to list files use target='files'."));
        }
        let file_glob = args.get("file_glob").and_then(Value::as_str).filter(|g| !g.is_empty()).map(str::to_owned);
        let limit = arg_i64(&args, "limit", 50);
        let offset = arg_i64(&args, "offset", 0);
        let context = arg_i64(&args, "context", 0);
        let output_mode = args.get("output_mode").and_then(Value::as_str).unwrap_or("content").to_owned();
        let order = args.get("order").and_then(Value::as_str).unwrap_or("discovery").to_owned();
        tokio::task::spawn_blocking(move || {
            search_tool(&ctx, &pattern, &target, &path, file_glob.as_deref(), limit, offset, &output_mode, context, &order)
        })
        .await
        .map_err(|e| e.to_string())
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_content_detection() {
        assert!(is_internal_file_tool_content("1|a\n2|b\n3|c"));
        assert!(!is_internal_file_tool_content("1|a"));
        assert!(is_internal_file_tool_content(READ_DEDUP_STATUS_MESSAGE));
        assert!(!is_internal_file_tool_content("plain\ntext"));
    }

    #[test]
    fn char_budget_keeps_whole_lines() {
        let (t, n) = truncate_to_char_budget("aaaa\nbbbb\ncccc", 9);
        assert_eq!((t.as_str(), n), ("aaaa\nbbbb", 2));
        let (t, n) = truncate_to_char_budget("abcdefghij", 4);
        assert_eq!((t.as_str(), n), ("abcd", 1));
    }
}
