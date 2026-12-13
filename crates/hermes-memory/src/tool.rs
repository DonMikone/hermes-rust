//! `memory` tool for the builtin backend: dispatcher, write gates, staged-write replay and
//! schema. Port of upstream `tools/memory_tool.py`.

use serde_json::{Map, Value, json};

use crate::builtin::{MemoryStore, PATCH_DROP_HINT, obj};
use crate::{GateDecision, Target, WriteGate};
use hermes_core::config::truthy;
use hermes_core::pyjson::{Style, dumps, py_str};

const MAX_TOOL_ERROR_CHARS: usize = 2048;

/// Upstream `tools.registry._bound_error_text`.
pub fn bound_error_text(text: &str) -> String {
    if text.chars().count() <= MAX_TOOL_ERROR_CHARS {
        return text.to_owned();
    }
    format!(
        "{}… [truncated]",
        text.chars().take(MAX_TOOL_ERROR_CHARS).collect::<String>()
    )
}

/// Upstream `tool_error(message, success=False)`.
pub fn tool_error(message: &str) -> String {
    dumps(
        &json!({"error": bound_error_text(message), "success": false}),
        Style::UNICODE,
    )
}

const REPLACE_REMOVED: &str = "'replace' is not available; use 'patch'. old_text is the exact span to change and content is its new text; the rest of the entry is kept. To rewrite a whole entry, set old_text to the whole entry. Nothing was written.";
const DESTRUCTIVE: [&str; 3] = ["replace", "remove", "patch"];

pub(crate) fn label(target: Target) -> &'static str {
    match target {
        Target::User => "user profile",
        Target::Memory => "memory",
    }
}

/// Validate one explicit store before writing, staging or replaying.
pub(crate) fn target_error(
    store: &mut MemoryStore,
    target: Option<&Value>,
    operations: Option<&Value>,
) -> Option<Map<String, Value>> {
    let fail = |store: &mut MemoryStore, v: Value| {
        store.failure_class = "invalid_args";
        Some(obj(v))
    };
    let Some(target) = target.filter(|t| !t.is_null()) else {
        return fail(
            store,
            json!({"success": false, "error": "Missing required target. Retry with target='memory' or target='user' at the top level. For a batch, remove target from every operation; use separate calls for different stores. Nothing was written or staged."}),
        );
    };
    let Some(t) = target.as_str().and_then(Target::parse) else {
        return fail(
            store,
            json!({"success": false, "error": bound_error_text(&format!("Invalid memory target '{}'. Use 'memory' or 'user'.", py_str(target)))}),
        );
    };
    if let Some(Value::Array(ops)) = operations {
        for (index, op) in ops.iter().enumerate() {
            if let Some(nested) = op.as_object().and_then(|o| o.get("target"))
                && !nested.is_null()
                && nested.as_str() != Some(t.as_str())
            {
                return fail(
                    store,
                    json!({"success": false, "error": format!("Operation {} names a different target than the one at the top level. One call writes one store: retry with separate calls for different stores. Nothing was written or staged.", index + 1)}),
                );
            }
        }
    }
    if store.target_enabled(t) {
        return None;
    }
    store.failure_class = "disabled";
    let file = crate::builtin::file_name(t);
    Some(obj(
        json!({"success": false, "error": format!("Built-in {file} writes are disabled in memory config."), "target": t.as_str()}),
    ))
}

fn batch_op_line(op: &Value) -> String {
    let empty = Map::new();
    let op = op.as_object().unwrap_or(&empty);
    let act = op.get("action").map_or("?".into(), py_str);
    let text = |k: &str| op.get(k).filter(|v| truthy(v)).map(py_str);
    let content = text("content")
        .or_else(|| text("new_text"))
        .unwrap_or_default();
    let old = op.get("old_text").map_or(String::new(), py_str);
    match act.as_str() {
        "remove" => format!("- remove: {old}"),
        "patch" => format!("- patch span '{old}' -> '{content}' (rest of the entry is kept)"),
        _ => format!("- {act}: {content}"),
    }
}

/// Destructive (replace/remove/patch) ops of a staged payload, single-op or batch shape.
pub fn destructive_ops(payload: &Value) -> Vec<&Value> {
    let ops: Vec<&Value> = if payload.get("action").and_then(Value::as_str) == Some("batch") {
        payload
            .get("operations")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default()
    } else {
        vec![payload]
    };
    ops.into_iter()
        .filter(|op| {
            op.get("action")
                .and_then(Value::as_str)
                .is_some_and(|a| DESTRUCTIVE.contains(&a))
        })
        .collect()
}

/// Pin each staged replace/patch/remove to the FULL entry its `old_text` selects now; the JSON
/// error when that search fails now, as the direct write would.
fn pin_matched_entries(store: &mut MemoryStore, payload: &mut Value) -> Option<String> {
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .and_then(Target::parse)
        .unwrap_or(Target::Memory);
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let result = if action == "batch" {
        let ops = payload
            .get("operations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let r = store.resolve_batch_entries(target, &ops);
        if r.get("success") == Some(&Value::Bool(true)) {
            let matched = r
                .get("matched_entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let pinned: Vec<Value> = ops
                .into_iter()
                .zip(matched)
                .map(|(mut op, entry)| {
                    if !entry.is_null()
                        && let Some(o) = op.as_object_mut()
                    {
                        o.insert("matched_entry".into(), entry);
                    }
                    op
                })
                .collect();
            payload["operations"] = pinned.into();
        }
        r
    } else if DESTRUCTIVE.contains(&action.as_str()) {
        let old_text = payload
            .get("old_text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let r = store.resolve_entry(target, &old_text, &action);
        if let Some(entry) = r
            .get("matched_entry")
            .filter(|_| r.get("success") == Some(&Value::Bool(true)))
        {
            payload["matched_entry"] = entry.clone();
        }
        r
    } else {
        return None;
    };
    (result.get("success") != Some(&Value::Bool(true)))
        .then(|| dumps(&Value::Object(result), Style::UNICODE))
}

fn gate_or_stage(
    store: &mut MemoryStore,
    gate: &mut dyn WriteGate,
    summary: &str,
    detail: &str,
    mut payload: Value,
) -> Option<String> {
    match gate.evaluate(summary, detail) {
        GateDecision::Allow => None,
        GateDecision::Blocked(message) => {
            store.failure_class = "gate_refused";
            Some(tool_error(&message))
        }
        GateDecision::Staged(message) => {
            if let Some(unmatched) = pin_matched_entries(store, &mut payload) {
                return Some(unmatched);
            }
            store.failure_class = "staged";
            let short: String = detail.chars().take(120).collect();
            Some(match gate.stage(&payload, &format!("{summary}: {short}")) {
                Ok(id) => dumps(
                    &json!({"success": true, "staged": true, "pending_id": id, "message": message}),
                    Style::UNICODE,
                ),
                Err(e) => tool_error(&e),
            })
        }
    }
}

fn single_gate_text(
    action: &str,
    target: Target,
    content: &str,
    old_text: &str,
) -> (String, String) {
    let label = label(target);
    match action {
        "add" => (format!("add to {label}"), content.to_owned()),
        "replace" => (
            format!("replace in {label}"),
            format!("entry matching: {old_text}\nwhole entry becomes: {content}"),
        ),
        "remove" => (format!("remove from {label}"), old_text.to_owned()),
        _ => (
            format!("patch in {label}"),
            format!(
                "entry matching: {old_text}\nspan '{old_text}' becomes: {content} (rest of the entry is kept)"
            ),
        ),
    }
}

fn single_payload(
    action: &str,
    target: Target,
    content: Option<&str>,
    old_text: Option<&str>,
) -> Value {
    json!({"action": action, "target": target.as_str(), "content": content, "old_text": old_text})
}

/// Fail-closed gate for unattended background-review forks (#105921): destructive ops are staged
/// for approval instead of applied.
fn background_delete_gate(
    store: &mut MemoryStore,
    gate: &mut dyn WriteGate,
    action: &str,
    operations: Option<&[Value]>,
    target: Target,
    content: Option<&str>,
    old_text: Option<&str>,
) -> Option<String> {
    if !gate.unattended_review() {
        return None;
    }
    let mut payload = match operations {
        Some(ops) => json!({"action": "batch", "target": target.as_str(), "operations": ops}),
        None => single_payload(action, target, content, old_text),
    };
    if destructive_ops(&payload).is_empty() {
        return None;
    }
    let detail = match operations {
        Some(ops) => ops.iter().map(batch_op_line).collect::<Vec<_>>().join("; "),
        None => batch_op_line(&json!({"action": action, "content": content, "old_text": old_text})),
    };
    if let Some(unmatched) = pin_matched_entries(store, &mut payload) {
        return Some(unmatched);
    }
    let kind = if operations.is_some() {
        "batch"
    } else {
        action
    };
    let summary: String = format!(
        "background review consolidation ({kind} on {}): {detail}",
        target.as_str()
    )
    .chars()
    .take(200)
    .collect();
    match gate.stage(&payload, &summary) {
        Ok(id) => {
            store.failure_class = "staged";
            Some(dumps(
                &json!({
                    "success": true, "staged": true, "proposal_staged": true, "pending_id": id,
                    "message": format!("Background review may not delete memory entries unattended. The proposed {kind} was staged for your approval — review it with /memory pending (approve to apply, discard to drop)."),
                }),
                Style::UNICODE,
            ))
        }
        Err(e) => {
            tracing::warn!("Failed to stage background-review consolidation; denying: {e}");
            store.failure_class = "gate_refused";
            Some(tool_error(
                "Background review may not delete memory entries ('patch'/'remove', including in a batch); 'add' is still available.",
            ))
        }
    }
}

fn invalid(store: &mut MemoryStore, message: &str) -> String {
    store.failure_class = "invalid_args";
    tool_error(message)
}

fn arg_str(args: &Value, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) if truthy(v) => Some(py_str(v)),
        _ => None,
    }
}

/// The registered tool handler: `args` is the model's JSON arguments (an omitted `target` is
/// an error); returns the JSON result string.
pub fn handle(store: Option<&mut MemoryStore>, args: &Value, gate: &mut dyn WriteGate) -> String {
    run(store, args, gate, None)
}

/// Upstream `memory_tool(...)` called as a function, where an omitted `target` defaults to
/// `"memory"` (the shape `tools/fixtures/dump_memory.py` records). Single op (`action` +
/// `content`/`old_text`) or batch (`operations`); `new_text` aliases `content`.
pub fn memory_tool(
    store: Option<&mut MemoryStore>,
    args: &Value,
    gate: &mut dyn WriteGate,
) -> String {
    run(store, args, gate, Some(&Value::String("memory".into())))
}

fn run(
    store: Option<&mut MemoryStore>,
    args: &Value,
    gate: &mut dyn WriteGate,
    default_target: Option<&Value>,
) -> String {
    let Some(store) = store else {
        return tool_error(
            "Memory is not available. It may be disabled in config or this environment.",
        );
    };
    // Only a truthy action counts (`None` and the registry's `""` default alike).
    let action = args.get("action").filter(|v| truthy(v)).map(py_str);
    let mut content = arg_str(args, "content");
    let new_text = arg_str(args, "new_text");
    if content.as_deref().is_none_or(str::is_empty)
        && new_text.as_deref().is_some_and(|t| !t.is_empty())
    {
        content = new_text;
    }
    let old_text = arg_str(args, "old_text");
    let operations = args.get("operations");
    let target_arg = args.get("target").or(default_target);
    if let Some(e) = target_error(store, target_arg, operations) {
        return dumps(&Value::Object(e), Style::DEFAULT);
    }
    let target = target_arg
        .and_then(Value::as_str)
        .and_then(Target::parse)
        .unwrap_or(Target::Memory);
    if operations.is_some_and(truthy) {
        let Some(ops) = operations.and_then(Value::as_array) else {
            return invalid(
                store,
                "operations must be a list of {action, content?, old_text?} objects.",
            );
        };
        if ops
            .iter()
            .any(|op| op.get("action").and_then(Value::as_str) == Some("replace"))
        {
            return invalid(store, REPLACE_REMOVED);
        }
        if let Some(r) = background_delete_gate(
            store,
            gate,
            action.as_deref().unwrap_or(""),
            Some(ops),
            target,
            None,
            None,
        ) {
            return r;
        }
        let summary = format!("apply {} op(s) to {}", ops.len(), label(target));
        let detail = ops.iter().map(batch_op_line).collect::<Vec<_>>().join("\n");
        let payload = json!({"action": "batch", "target": target.as_str(), "operations": ops});
        if let Some(r) = gate_or_stage(store, gate, &summary, &detail, payload) {
            return r;
        }
        return dumps(
            &Value::Object(store.apply_batch(target, ops)),
            Style::UNICODE,
        );
    }
    let action = action.unwrap_or_default();
    if action.is_empty() {
        return invalid(
            store,
            "Missing required parameter: 'operations', a list of {action: add/patch/remove, content?, old_text?} changes; a single change is a one-item list.",
        );
    }
    if action == "replace" {
        return invalid(store, REPLACE_REMOVED);
    }
    if !matches!(action.as_str(), "add" | "remove" | "patch") {
        return invalid(
            store,
            &format!("Unknown action '{action}'. Use: add, patch, remove"),
        );
    }
    let (c, o) = (
        content.as_deref().unwrap_or(""),
        old_text.as_deref().unwrap_or(""),
    );
    if let Some(r) = validate_single_op(store, &action, target, c, o) {
        return r;
    }
    if let Some(r) = background_delete_gate(
        store,
        gate,
        &action,
        None,
        target,
        content.as_deref(),
        old_text.as_deref(),
    ) {
        return r;
    }
    let (summary, detail) = single_gate_text(&action, target, c, o);
    if let Some(r) = gate_or_stage(
        store,
        gate,
        &summary,
        &detail,
        single_payload(&action, target, content.as_deref(), old_text.as_deref()),
    ) {
        return r;
    }
    let result = match action.as_str() {
        "add" => store.add(target, c),
        "remove" => store.remove(target, o, None),
        _ => store.patch(target, o, Some(c), None),
    };
    dumps(&Value::Object(result), Style::UNICODE)
}

fn validate_single_op(
    store: &mut MemoryStore,
    action: &str,
    target: Target,
    content: &str,
    old_text: &str,
) -> Option<String> {
    if action == "add" && content.is_empty() {
        store.failure_class = "missing_content";
        return Some(tool_error("Content is required for 'add' action."));
    }
    if matches!(action, "remove" | "patch") && old_text.is_empty() {
        store.failure_class = "missing_old_text";
        return Some(dumps(
            &json!({
            "success": false,
            "error": format!("'{action}' needs old_text -- a short unique substring of the entry to {action}. None was provided. Reissue the {action} with old_text set to part of one of the current_entries below."),
            "current_entries": store.entries(target), "usage": store.usage(target)}),
            Style::UNICODE,
        ));
    }
    if action == "patch" && content.is_empty() {
        store.failure_class = "missing_content";
        return Some(tool_error(&format!(
            "content (the new text for the old_text span) is required for 'patch' action. {PATCH_DROP_HINT}"
        )));
    }
    None
}

/// Replay a staged write (`/memory approve`), bypassing the gate. Destructive ops apply only to
/// their pinned `matched_entry`.
pub fn apply_memory_pending(payload: &Value, store: &mut MemoryStore) -> Map<String, Value> {
    if let Some(e) = target_error(store, payload.get("target"), payload.get("operations")) {
        return e;
    }
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .and_then(Target::parse)
        .unwrap_or(Target::Memory);
    if destructive_ops(payload)
        .iter()
        .any(|op| !op.get("matched_entry").is_some_and(truthy))
    {
        return obj(
            json!({"success": false, "error": "This destructive pending write predates entry pinning and cannot be verified; nothing was applied. Reject it and recreate the change."}),
        );
    }
    let s = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
    let entry = payload.get("matched_entry").and_then(Value::as_str);
    match s("action") {
        "batch" => {
            let ops = payload
                .get("operations")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            store.apply_batch(target, &ops)
        }
        "add" => store.add(target, s("content")),
        "replace" => store.replace(target, s("old_text"), s("content"), entry),
        "remove" => store.remove(target, s("old_text"), entry),
        "patch" => store.patch(target, s("old_text"), Some(s("content")), entry),
        _ => obj(
            json!({"success": false, "error": format!("Unknown staged action '{}'.", payload.get("action").map_or("None".into(), py_str))}),
        ),
    }
}

const DESCRIPTION: &str = "Save durable facts to persistent memory that survive across sessions. Memory is injected into every future turn, so keep entries compact and high-signal.\n\nHOW: make ALL your changes to one target in ONE call via an 'operations' array (each item: {action, content?, old_text?}). The batch applies atomically and the char limit is checked only on the FINAL result — so a single call can remove/patch stale entries to free room AND add new ones, even when an add alone would overflow. The response reports current/limit chars and confirms completion; one batch call finishes the update, so don't repeat it.\n\nWHEN: only for facts that apply to EVERY session regardless of task: who the user is, stable environment facts, standing conventions with no task home. Anything learned while doing a task (procedures, pitfalls, and the user's preferences and corrections for that kind of work) belongs in the task's skill via skill_manage, where it loads only when relevant; memory is injected into every turn and must stay small.\n\nIF FULL: an add is rejected with the current entries shown. Reissue as ONE batch that removes or shortens enough stale entries and adds the new one together.\n\nTARGETS: 'user' = who the user is (name, role, preferences, style). 'memory' = your notes (environment, conventions, tool quirks, lessons).\n\nSKIP: trivial/obvious info, easily re-discovered facts, raw data dumps, task progress, completed-work logs, temporary TODO state (use session_search for those). Reusable procedures belong in a skill, not memory.";
const TARGETS_TEXT: &str = "TARGETS: 'user' = who the user is (name, role, preferences, style). 'memory' = your notes (environment, conventions, tool quirks, lessons).";

/// Upstream `MEMORY_SCHEMA` with `_build_memory_schema_overrides` applied for the enabled stores
/// (`{name, description, parameters}`).
pub fn builtin_schema(memory_enabled: bool, user_enabled: bool) -> Value {
    let targets: Vec<&str> = [("memory", memory_enabled), ("user", user_enabled)]
        .iter()
        .filter(|(_, on)| *on)
        .map(|(t, _)| *t)
        .collect();
    let (mut target_desc, mut description) = (
        "Which memory store: 'memory' for personal notes, 'user' for user profile.".to_owned(),
        DESCRIPTION.to_owned(),
    );
    let narrowed = match targets.as_slice() {
        ["memory"] => Some((
            "The enabled built-in store: 'memory' for personal notes.",
            "TARGET: only 'memory' is enabled for personal notes (environment, conventions, tool quirks, lessons).",
        )),
        ["user"] => Some((
            "The enabled built-in store: 'user' for user profile.",
            "TARGET: only 'user' is enabled for user profile facts (name, role, preferences, style).",
        )),
        _ => None,
    };
    if let Some((t, replacement)) = narrowed {
        target_desc = t.to_owned();
        description = description.replace(TARGETS_TEXT, replacement);
    }
    json!({
        "name": "memory",
        "description": description,
        "parameters": {
            "type": "object",
            "properties": {
                "target": {"type": "string", "enum": targets, "description": target_desc},
                "operations": {
                    "type": "array",
                    "description": "Changes applied atomically in one call against the final char budget; a single change is a one-item list.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": {"type": "string", "enum": ["add", "patch", "remove"]},
                            "content": {"type": "string", "description": "Required for 'add' and 'patch'. For 'add', the new entry. For 'patch', the text that replaces old_text; the rest of the entry is kept."},
                            "old_text": {"type": "string", "description": "REQUIRED for 'patch' and 'remove': text from one entry. 'patch' replaces exactly this span (it must occur once in the entry); 'remove' deletes the whole entry. Omit for 'add'."},
                        },
                        "required": ["action"],
                        "additionalProperties": false,
                    },
                },
            },
            "required": ["target", "operations"],
        },
    })
}
