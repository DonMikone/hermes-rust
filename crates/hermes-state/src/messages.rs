//! Transcript rows: the append path with upstream's exact column encoding (content codec, display identity,
//! message/tool-call uids), write guards, transcript reads, windows, rewind and fork
//! (`conversation/_store/messages.py`, `messages_sql.py`, `identity.py`).

use crate::lineage::{resume_lineage_ids_on, turn_lease_key};
use crate::pyfmt::{self, PyVal};
use crate::sessions::{json_param, truthy};
use crate::store::Patience;
use crate::upstream_sql as sql;
use crate::{Error, Record, Result, Store, now, placeholders, query_records, rec_str};
use regex::Regex;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// Prefix of structured (list/dict) content stored as JSON text.
pub const CONTENT_JSON_PREFIX: &str = "\x00json:";
/// Live key of the per-call uid map on an assistant message.
pub const TOOL_CALL_UIDS: &str = "_tool_call_uids";
/// Live key of a tool result's call-occurrence uid.
pub const TOOL_CALL_UID: &str = "_tool_call_uid";
/// Live key of the uids a merged message absorbed.
pub const ABSORBED_MESSAGE_UIDS: &str = "_absorbed_message_uids";
/// Marker stamped on every message materialized from a durable row.
pub const DB_PERSISTED_MARKER: &str = "_db_persisted";
const EPOCH_MAX: f64 = 4_200_000_000.0;
const CONVERSATION_ROW_COLUMNS: &str = "id, role, content, tool_call_id, tool_calls, tool_name, effect_disposition, \
    finish_reason, reasoning, reasoning_content, reasoning_details, codex_reasoning_items, codex_message_items, \
    platform_message_id, observed, _compressed_summary, timestamp, token_count, active, api_content, display_kind, \
    display_metadata, message_uid, absorbed_message_uids, tool_call_uids, tool_call_uid";

static FENCE_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</?\s*memory-context\s*>").unwrap());
static INTERNAL_CONTEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<\s*memory-context\s*>[\s\S]*?</\s*memory-context\s*>").unwrap()
});
static INTERNAL_NOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\[System note:\s*The following is recalled memory context,\s*NOT new user input\.\s*Treat as (?:informational background data|authoritative reference data[^\]]*)\.\]\s*").unwrap()
});
static STALE_MARKER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[[A-Za-z_][A-Za-z0-9_.-]*\]$").unwrap());

/// A window of messages around an anchor (`get_messages_around`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageWindow {
    /// Messages in id order, anchor included.
    pub window: Vec<Record>,
    /// Messages strictly before the anchor in the window.
    pub messages_before: usize,
    /// Messages after the anchor in the window.
    pub messages_after: usize,
}

/// `get_anchored_view`: the window (filtered to `keep_roles`, anchor kept) plus session bookends.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnchoredView {
    /// Filtered window.
    pub window: Vec<Record>,
    /// Messages strictly before the anchor.
    pub messages_before: usize,
    /// Messages after the anchor.
    pub messages_after: usize,
    /// First non-empty messages before the window.
    pub bookend_start: Vec<Record>,
    /// Last non-empty messages after the window.
    pub bookend_end: Vec<Record>,
}

/// `get_messages` options (upstream keyword names).
#[derive(Clone, Debug, Default)]
pub struct GetMessages {
    /// Rewound rows too.
    pub include_inactive: bool,
    /// Compaction-archived display history (one row per display slot).
    pub include_compacted: bool,
    /// Page size.
    pub limit: Option<i64>,
    /// Page offset.
    pub offset: i64,
    /// Page from the newest end (result stays chronological).
    pub latest: bool,
    /// Keyset paging: ids after this one.
    pub after_id: Option<i64>,
    /// Also load the compression ancestors (root → tip).
    pub include_ancestors: bool,
}

// ---- encoding ----------------------------------------------------------------------------------------

/// `_encode_content`: strings verbatim (a literal carrying the JSON prefix is wrapped), structures as prefixed JSON.
pub fn encode_content(content: Option<&Value>) -> Sql {
    match content {
        None | Some(Value::Null) => Sql::Null,
        Some(Value::String(s)) if !s.starts_with(CONTENT_JSON_PREFIX) => Sql::Text(s.clone()),
        Some(Value::Bool(b)) => Sql::Integer(i64::from(*b)),
        Some(Value::Number(n)) => n
            .as_i64()
            .map_or_else(|| Sql::Real(n.as_f64().unwrap_or(0.0)), Sql::Integer),
        Some(v) => Sql::Text(format!(
            "{CONTENT_JSON_PREFIX}{}",
            pyfmt::json_dumps(v, false)
        )),
    }
}

/// `_decode_content`: reverse [`encode_content`]; a malformed prefixed string stays raw.
pub fn decode_content(raw: &Value) -> Value {
    match raw {
        Value::String(s) => match s.strip_prefix(CONTENT_JSON_PREFIX) {
            Some(rest) => serde_json::from_str(rest).unwrap_or_else(|_| raw.clone()),
            None => raw.clone(),
        },
        other => other.clone(),
    }
}

fn json_or(raw: &Value, fallback: Value) -> Value {
    match raw {
        Value::String(s) => serde_json::from_str(s).unwrap_or(fallback),
        _ => fallback,
    }
}

/// `_parse_tool_calls`: a JSON string is parsed (invalid → `[]`), anything else passes through.
fn parse_tool_calls(v: Option<&Value>) -> Option<Value> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(serde_json::from_str(s).unwrap_or(Value::Array(Vec::new()))),
        Some(v) => Some(v.clone()),
    }
}

/// `_tool_calls_count`.
fn tool_calls_count(tc: &Option<Value>) -> i64 {
    match tc {
        None => 0,
        Some(Value::Array(a)) => a.len() as i64,
        Some(_) => 1,
    }
}

/// `_tool_calls_len` of a stored column (`scalar` for a truthy non-list).
fn tool_calls_len(raw: Option<&str>, scalar: i64) -> i64 {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return 0;
    };
    match serde_json::from_str::<Value>(raw).unwrap_or(Value::Array(Vec::new())) {
        Value::Array(a) => a.len() as i64,
        v if truthy(&v) => scalar,
        _ => 0,
    }
}

fn coerce_epoch(v: Option<&Value>) -> Option<f64> {
    let ts = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::String(s) if !s.is_empty() => s.trim().parse().ok()?,
        _ => return None,
    };
    (0.0..=EPOCH_MAX)
        .contains(&ts)
        .then_some(if ts == 0.0 { 0.0 } else { ts })
}

fn str_field<'a>(msg: &'a Record, key: &str) -> Option<&'a str> {
    msg.get(key).and_then(Value::as_str)
}

/// `coalesce_tool_call_id`: effective call id (`call_id`, then `id`; the part before a `|`).
pub fn coalesce_tool_call_id(tc: &Value) -> String {
    for key in ["call_id", "id"] {
        if let Some(v) = tc
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let head = v.split('|').next().unwrap_or("").trim();
            return if head.is_empty() { v } else { head }.to_string();
        }
    }
    String::new()
}

fn id_variants(values: &[Option<&Value>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values
        .iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        for s in std::iter::once(v).chain(v.split('|').map(str::trim).filter(|p| !p.is_empty())) {
            if !out.iter().any(|o| o == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

fn live_or_column<'a>(msg: &'a Record, live: &str, column: &str) -> Option<&'a Value> {
    if msg.contains_key(live) {
        msg.get(live)
    } else {
        msg.get(column)
    }
}

/// A JSON-text value parsed (invalid → null); any other value as is.
fn parsed_json(v: &Value) -> std::borrow::Cow<'_, Value> {
    match v {
        Value::String(s) => std::borrow::Cow::Owned(serde_json::from_str(s).unwrap_or(Value::Null)),
        v => std::borrow::Cow::Borrowed(v),
    }
}

/// `_uid_map`: `{call id: uid | [uid, ...]}` with invalid entries dropped.
fn uid_map(v: Option<&Value>) -> Map<String, Value> {
    let Some(v) = v.map(parsed_json) else {
        return Map::new();
    };
    let Value::Object(m) = &*v else {
        return Map::new();
    };
    m.iter()
        .filter(|(k, v)| {
            !k.is_empty()
                && match v {
                    Value::String(s) => !s.is_empty(),
                    Value::Array(a) => {
                        !a.is_empty() && a.iter().all(|u| u.as_str().is_some_and(|s| !s.is_empty()))
                    }
                    _ => false,
                }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// `_uid_list`: unique non-empty string uids in order.
fn uid_list(v: Option<&Value>) -> Vec<String> {
    let Some(v) = v.map(parsed_json) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for u in v
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if !out.iter().any(|o| o == u) {
            out.push(u.to_string());
        }
    }
    out
}

fn mint_uid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Register an assistant message's tool-call uids under every id variant (`index_tool_call_uids`).
fn index_tool_call_uids(index: &mut Vec<(String, String)>, assistant: &Record) {
    let calls: Vec<&Value> = assistant
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    for tc in &calls {
        for variant in id_variants(&[tc.get("call_id"), tc.get("id"), tc.get("response_item_id")]) {
            index.retain(|(k, _)| *k != variant);
        }
    }
    let Some(Value::Object(uids)) = assistant.get(TOOL_CALL_UIDS) else {
        return;
    };
    let mut occurrence: Vec<(String, usize)> = Vec::new();
    for tc in calls {
        let call_id = coalesce_tool_call_id(tc);
        let uid = match uids.get(&call_id) {
            Some(Value::Array(list)) => {
                let nth = match occurrence.iter_mut().find(|(k, _)| *k == call_id) {
                    Some((_, n)) => {
                        *n += 1;
                        *n
                    }
                    None => {
                        occurrence.push((call_id.clone(), 0));
                        0
                    }
                };
                list.get(nth).and_then(Value::as_str)
            }
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        };
        if let Some(uid) = uid.filter(|u| !u.is_empty()) {
            for variant in
                id_variants(&[tc.get("call_id"), tc.get("id"), tc.get("response_item_id")])
            {
                index.retain(|(k, _)| *k != variant);
                index.push((variant, uid.to_string()));
            }
        }
    }
}

fn resolve_tool_call_uid(
    index: &[(String, String)],
    tool_call_id: Option<&Value>,
) -> Option<String> {
    for variant in id_variants(&[tool_call_id]) {
        if let Some((_, uid)) = index.iter().find(|(k, u)| *k == variant && !u.is_empty()) {
            return Some(uid.clone());
        }
    }
    None
}

/// `_stamp_tool_call_uids`: mint per-occurrence uids on assistant rows; pair results through `index`.
fn stamp_tool_call_uids(
    msg: &mut Record,
    tool_calls: &Option<Value>,
    index: &mut Vec<(String, String)>,
) {
    match str_field(msg, "role") {
        Some("assistant") if tool_calls.as_ref().is_some_and(truthy) => {
            let mut uids = uid_map(live_or_column(msg, TOOL_CALL_UIDS, "tool_call_uids"));
            for tc in tool_calls
                .as_ref()
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let call_id = coalesce_tool_call_id(tc);
                if !call_id.is_empty() && !uids.contains_key(&call_id) {
                    uids.insert(call_id, mint_uid().into());
                }
            }
            if !uids.is_empty() {
                msg.insert(TOOL_CALL_UIDS.into(), Value::Object(uids));
            }
            index_tool_call_uids(index, msg);
        }
        Some("user") => index.clear(),
        Some("tool") if tool_call_uid_or_none(msg).is_none() => {
            if let Some(uid) = resolve_tool_call_uid(index, msg.get("tool_call_id")) {
                msg.insert(TOOL_CALL_UID.into(), uid.into());
            }
        }
        _ => {}
    }
}

fn tool_call_uid_or_none(msg: &Record) -> Option<String> {
    live_or_column(msg, TOOL_CALL_UID, "tool_call_uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `stamp_message_uid`: the message's uid, minting one when it carries none.
fn stamp_message_uid(msg: &mut Record) -> String {
    match str_field(msg, "message_uid").filter(|s| !s.is_empty()) {
        Some(uid) => uid.to_string(),
        None => {
            let uid = mint_uid();
            msg.insert("message_uid".into(), uid.clone().into());
            uid
        }
    }
}

/// `_encode_display_metadata`: an object as JSON text; anything else is dropped.
fn encode_display_metadata(v: Option<&Value>) -> Option<String> {
    let v = v.filter(|v| truthy(v))?;
    let obj = match v {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(o)) => o,
            _ => return None,
        },
        Value::Object(o) => o.clone(),
        _ => return None,
    };
    Some(pyfmt::json_dumps(&Value::Object(obj), false))
}

/// `_decode_display_metadata`: one or two string layers to an object; anything else is None.
fn decode_display_metadata(raw: &Value) -> Option<Map<String, Value>> {
    let mut meta = raw.clone();
    for _ in 0..2 {
        if let Value::String(s) = &meta {
            meta = serde_json::from_str(s).ok()?;
        }
    }
    match meta {
        Value::Object(o) => Some(o),
        _ => None,
    }
}

fn reasoning_json_text(v: Option<&Value>) -> Sql {
    match v.filter(|v| truthy(v)) {
        None => Sql::Null,
        Some(Value::String(s)) => Sql::Text(s.clone()),
        Some(v) => Sql::Text(pyfmt::json_dumps(v, false)),
    }
}

fn opt_str(v: Option<&Value>) -> Sql {
    v.and_then(Value::as_str)
        .map_or(Sql::Null, |s| Sql::Text(s.to_string()))
}

fn scalar(v: Option<&Value>) -> Sql {
    v.map_or(Sql::Null, json_param)
}

/// `_display_identity` of a fresh row; None (NULL, backfilled by upstream's display read) for compaction
/// carriers and steer rows, whose key upstream derives from their live view.
// ponytail: carrier/steer keys need the session_rules turn split; upstream recomputes NULL identities.
fn display_identity(
    role: &str,
    content: &Sql,
    ts: f64,
    tool_call_id: &Sql,
    tool_calls: &Sql,
    tool_name: &Sql,
    msg: &Record,
) -> Option<Vec<u8>> {
    if role == "user" {
        let carrier = msg.get("_compressed_summary").is_some_and(truthy)
            || str_field(msg, "display_kind") == Some("steer")
            || matches!(content, Sql::Text(t) if ["[CONTEXT COMPACTION", "[CONTEXT SUMMARY]:", "[END OF PRIOR CONTEXT"]
                .iter().any(|m| t.contains(m)));
        if carrier {
            return None;
        }
    }
    fn py(v: &Sql) -> PyVal<'_> {
        match v {
            Sql::Null | Sql::Blob(_) => PyVal::None,
            Sql::Integer(i) => PyVal::Int(*i),
            Sql::Real(f) => PyVal::Float(*f),
            Sql::Text(s) => PyVal::Str(s),
        }
    }
    // `_stable_tool_key`: a tool-calling assistant row keys on its call ids, not the (prunable) arguments.
    let call_ids: Option<Vec<String>> = (role == "assistant")
        .then(|| {
            let raw = match tool_calls {
                Sql::Text(t) => t.as_str(),
                _ => "[]",
            };
            let calls = serde_json::from_str::<Value>(raw).unwrap_or(Value::Array(Vec::new()));
            calls
                .as_array()
                .map(|a| a.iter().map(coalesce_tool_call_id).collect::<Vec<_>>())
        })
        .flatten()
        .filter(|ids| !ids.is_empty() && ids.iter().all(|i| !i.is_empty()));
    let key = match &call_ids {
        Some(ids) => PyVal::Tuple(vec![
            PyVal::Str("assistant"),
            PyVal::None,
            PyVal::Float(ts),
            py(tool_call_id),
            PyVal::Tuple(ids.iter().map(|s| PyVal::Str(s)).collect()),
            py(tool_name),
        ]),
        None => PyVal::Tuple(vec![
            PyVal::Str(role),
            py(content),
            PyVal::Float(ts),
            py(tool_call_id),
            py(tool_calls),
            py(tool_name),
        ]),
    };
    let mut text = String::new();
    pyfmt::repr(&key, &mut text);
    Some(Sha256::digest(text.as_bytes()).to_vec())
}

/// Bind values for the 27 columns of upstream's `_INSERT_MESSAGE_SQL`.
fn message_row_params(
    session_id: &str,
    msg: &Record,
    tool_calls: &Option<Value>,
    ts: f64,
    keep_reasoning: bool,
) -> Vec<Sql> {
    let role = str_field(msg, "role").unwrap_or("unknown").to_string();
    let content = encode_content(msg.get("content"));
    let tool_calls_sql = tool_calls
        .as_ref()
        .filter(|t| truthy(t))
        .map_or(Sql::Null, |t| Sql::Text(pyfmt::json_dumps(t, false)));
    let tool_name = scalar(msg.get("tool_name"));
    let tool_call_id = scalar(msg.get("tool_call_id"));
    let mut display_metadata = msg.get("display_metadata").cloned();
    if let Some(data_use) = msg.get("data_use").filter(|d| truthy(d))
        && matches!(
            display_metadata,
            None | Some(Value::Null) | Some(Value::Object(_))
        )
    {
        let mut meta = display_metadata
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        meta.insert(
            "data_use".into(),
            Value::Array(data_use.as_array().cloned().unwrap_or_default()),
        );
        display_metadata = Some(Value::Object(meta));
    }
    let display_metadata = encode_display_metadata(display_metadata.as_ref());
    let identity = display_identity(
        &role,
        &content,
        ts,
        &tool_call_id,
        &tool_calls_sql,
        &tool_name,
        msg,
    );
    let reasoning = |k: &str| if keep_reasoning { msg.get(k) } else { None };
    let platform_id = msg
        .get("platform_message_id")
        .filter(|v| truthy(v))
        .or_else(|| msg.get("message_id"));
    let absorbed = uid_list(live_or_column(
        msg,
        ABSORBED_MESSAGE_UIDS,
        "absorbed_message_uids",
    ));
    let call_uids = uid_map(live_or_column(msg, TOOL_CALL_UIDS, "tool_call_uids"));
    vec![
        Sql::Text(session_id.to_string()),
        Sql::Text(role),
        content,
        tool_call_id,
        tool_calls_sql,
        tool_name,
        scalar(msg.get("effect_disposition")),
        Sql::Real(ts),
        scalar(msg.get("token_count")),
        scalar(msg.get("finish_reason")),
        scalar(reasoning("reasoning")),
        scalar(reasoning("reasoning_content")),
        reasoning_json_text(reasoning("reasoning_details")),
        reasoning_json_text(reasoning("codex_reasoning_items")),
        reasoning_json_text(reasoning("codex_message_items")),
        platform_id.map_or(Sql::Null, json_param),
        Sql::Integer(i64::from(msg.get("observed").is_some_and(truthy))),
        Sql::Integer(i64::from(
            msg.get("_compressed_summary").is_some_and(truthy),
        )),
        Sql::Integer(1),
        opt_str(msg.get("api_content")),
        opt_str(msg.get("display_kind")),
        display_metadata.map_or(Sql::Null, Sql::Text),
        identity.map_or(Sql::Null, Sql::Blob),
        str_field(msg, "message_uid")
            .filter(|s| !s.is_empty())
            .map_or(Sql::Null, |s| Sql::Text(s.into())),
        if absorbed.is_empty() {
            Sql::Null
        } else {
            Sql::Text(pyfmt::json_dumps(&Value::from(absorbed), false))
        },
        if call_uids.is_empty() {
            Sql::Null
        } else {
            Sql::Text(pyfmt::json_dumps(&Value::Object(call_uids), true))
        },
        tool_call_uid_or_none(msg).map_or(Sql::Null, Sql::Text),
    ]
}

fn bump_counters(c: &Connection, session_id: &str, inserted: i64, tool_calls: i64) -> Result<()> {
    if tool_calls > 0 {
        c.execute(
            "UPDATE sessions SET message_count = message_count + ?, tool_call_count = tool_call_count + ? WHERE id = ?",
            params![inserted, tool_calls, session_id],
        )?;
    } else if inserted > 0 {
        c.execute(
            "UPDATE sessions SET message_count = message_count + ? WHERE id = ?",
            params![inserted, session_id],
        )?;
    }
    Ok(())
}

/// Bound rows of a message batch (`_insert_message_rows` before the INSERTs).
pub(crate) struct Prepared {
    rows: Vec<(Vec<Sql>, f64)>,
    pub(crate) tool_calls: i64,
}

/// Stamp identity onto `msgs` and bind their rows (reasoning kept for assistant rows only).
pub(crate) fn prepare_rows(session_id: &str, msgs: &mut [Record]) -> Prepared {
    let mut index = Vec::new();
    let mut rows = Vec::with_capacity(msgs.len());
    let mut tool_calls = 0;
    let mut now_ts = now();
    for msg in msgs.iter_mut() {
        let tc = parse_tool_calls(msg.get("tool_calls"));
        let ts = coerce_epoch(msg.get("timestamp")).unwrap_or(now_ts);
        stamp_message_uid(msg);
        stamp_tool_call_uids(msg, &tc, &mut index);
        let keep = str_field(msg, "role") == Some("assistant");
        rows.push((message_row_params(session_id, msg, &tc, ts, keep), ts));
        tool_calls += tool_calls_count(&tc);
        now_ts = now_ts.max(ts) + 1e-6;
    }
    Prepared { rows, tool_calls }
}

/// INSERT prepared rows; returns their ids.
pub(crate) fn insert_prepared(c: &Connection, p: &Prepared) -> Result<Vec<i64>> {
    let mut stmt = c.prepare_cached(sql::INSERT_MESSAGE)?;
    let mut ids = Vec::with_capacity(p.rows.len());
    for (params, _) in &p.rows {
        stmt.execute(params_from_iter(params.iter()))?;
        ids.push(c.last_insert_rowid());
    }
    Ok(ids)
}

/// Keep the caller's live dicts aligned with the durable rows: `timestamp` and `_row_id`.
pub(crate) fn finish_rows(msgs: &mut [Record], p: &Prepared, ids: &[i64]) {
    for ((msg, id), (_, ts)) in msgs.iter_mut().zip(ids).zip(&p.rows) {
        msg.insert("timestamp".into(), (*ts).into());
        msg.insert("_row_id".into(), (*id).into());
    }
}

/// `_tail_rows_after_watermark` + `_clone_message_rows`: column-clone `ids` as fresh live rows (into
/// `session_id` when given); returns the tool calls they carry.
pub(crate) fn clone_message_rows(
    c: &Connection,
    ids: &[i64],
    session_id: Option<&str>,
) -> Result<i64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut skip = vec!["id", "active", "compacted", "display_order"];
    if session_id.is_some() {
        skip.push("session_id");
    }
    let cols: Vec<String> = {
        let mut stmt = c.prepare("SELECT name FROM pragma_table_info('messages')")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|n| !skip.contains(&n.as_str()))
            .collect()
    };
    let cols = cols.join(", ");
    let (target_col, target_val) = if session_id.is_some() {
        ("session_id, ", "?, ")
    } else {
        ("", "")
    };
    let q = format!(
        "INSERT INTO messages ({cols}, {target_col}active, compacted) SELECT {cols}, {target_val}1, 0 FROM messages \
         WHERE id IN ({}) ORDER BY id",
        placeholders(ids.len())
    );
    let mut p: Vec<Sql> = session_id
        .map(|s| Sql::Text(s.into()))
        .into_iter()
        .collect();
    p.extend(ids.iter().map(|i| Sql::Integer(*i)));
    c.execute(&q, params_from_iter(p.iter()))?;
    let q = format!(
        "SELECT tool_calls FROM messages WHERE id IN ({})",
        placeholders(ids.len())
    );
    let mut stmt = c.prepare(&q)?;
    let calls: Vec<Option<String>> = stmt
        .query_map(params_from_iter(ids.iter()), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(calls.iter().map(|r| tool_calls_len(r.as_deref(), 0)).sum())
}

// ---- guards ------------------------------------------------------------------------------------------

/// Append admission (`_check_transcript_write_guards` for ordinary appends): a named turn-lease holder must
/// still own the lease (an expired one is renewed); a session closed by compression refuses appends.
fn check_append_guards(
    c: &Connection,
    session_id: &str,
    lease_holder: Option<&str>,
    lease_ttl: f64,
) -> Result<()> {
    if let Some(holder) = lease_holder.filter(|h| !h.is_empty()) {
        let key = turn_lease_key(c, session_id)?;
        let lease: Option<(String, f64)> = c
            .query_row(
                "SELECT holder, expires_at FROM session_turn_leases WHERE conversation_id = ?",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match lease {
            Some((h, expires)) if h == holder => {
                let t = now();
                if expires <= t {
                    c.execute(
                        "UPDATE session_turn_leases SET expires_at = ? WHERE conversation_id = ? AND holder = ?",
                        params![t + lease_ttl.max(0.1), key, holder],
                    )?;
                }
            }
            _ => {
                return Err(Error::TurnLease(format!(
                    "Session turn lease lost; refusing transcript write for '{session_id}'"
                )));
            }
        }
    }
    let ended: Option<(Option<f64>, Option<String>)> = c
        .query_row(
            "SELECT ended_at, end_reason FROM sessions WHERE id = ?",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((Some(_), Some(reason))) = ended
        && reason == "compression"
    {
        return Err(Error::CompressionClosed(session_id.to_string()));
    }
    Ok(())
}

/// Destructive-mutation admission: refuse a live compression lock or turn lease; reclaim expired ones.
// ponytail: a lease is stale only by expiry (upstream also reclaims provably dead local holders).
pub(crate) fn check_mutation_guards(c: &Connection, session_id: &str) -> Result<()> {
    let t = now();
    let lock: Option<(String, f64)> = c
        .query_row(
            "SELECT holder, expires_at FROM compression_locks WHERE session_id = ?",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((holder, expires)) = lock {
        if expires <= t {
            c.execute(
                "DELETE FROM compression_locks WHERE session_id = ? AND holder = ?",
                params![session_id, holder],
            )?;
        } else {
            return Err(Error::CompressionInProgress(session_id.to_string()));
        }
    }
    let key = turn_lease_key(c, session_id)?;
    let lease: Option<(String, f64)> = c
        .query_row(
            "SELECT holder, expires_at FROM session_turn_leases WHERE conversation_id = ?",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((holder, expires)) = lease {
        if expires > t {
            return Err(Error::TurnLease(format!(
                "Session has an active turn lease; refusing transcript mutation for '{session_id}'"
            )));
        }
        c.execute(
            "DELETE FROM session_turn_leases WHERE conversation_id = ? AND holder = ?",
            params![key, holder],
        )?;
    }
    Ok(())
}

/// Whether a live turn lease / compression lock protects `session_id` (`_write_guards_reject`).
pub(crate) fn write_guards_reject(c: &Connection, session_id: &str) -> Result<bool> {
    match check_mutation_guards(c, session_id) {
        Ok(()) => Ok(false),
        Err(Error::TurnLease(_) | Error::CompressionInProgress(_)) => Ok(true),
        Err(e) => Err(e),
    }
}

// ---- reads -------------------------------------------------------------------------------------------

/// `_row_to_message_dict`: `SELECT *` row with content, tool_calls and display_metadata decoded.
pub(crate) fn row_to_message_dict(mut rec: Record, summary_flag: bool) -> Record {
    rec.shift_remove("display_identity");
    rec.shift_remove("display_order");
    let summary = rec.shift_remove("_compressed_summary");
    if summary_flag && summary.as_ref().is_some_and(truthy) {
        rec.insert("_compressed_summary".into(), true.into());
    }
    if let Some(content) = rec.get("content") {
        let decoded = decode_content(content);
        rec.insert("content".into(), decoded);
    }
    if let Some(tc) = rec.get("tool_calls").filter(|v| truthy(v)) {
        let decoded = json_or(tc, Value::Array(Vec::new()));
        rec.insert("tool_calls".into(), decoded);
    }
    if let Some(meta) = rec.get("display_metadata").filter(|v| !v.is_null()) {
        let decoded = decode_display_metadata(meta).map_or(Value::Null, Value::Object);
        rec.insert("display_metadata".into(), decoded);
    }
    rec
}

/// `sanitize_context`: strip memory-context fences, injected blocks and recall notes.
pub fn sanitize_context(text: &str) -> String {
    let t = INTERNAL_CONTEXT_RE.replace_all(text, "");
    let t = INTERNAL_NOTE_RE.replace_all(&t, "");
    FENCE_TAG_RE.replace_all(&t, "").into_owned()
}

fn is_review_harness(msg: &Record) -> bool {
    matches!(str_field(msg, "role"), Some("user" | "system"))
        && str_field(msg, "content").is_some_and(|c| {
            let c = c.trim_start();
            c.starts_with("Review the conversation above and update the skill library")
                || c.starts_with("Review the conversation above and consider saving to memory")
        })
}

/// `_strip_background_review_harness` then `_strip_stale_tool_call_markers`.
fn strip_harness_and_markers(messages: Vec<Record>) -> Vec<Record> {
    let mut out: Vec<Record> = Vec::with_capacity(messages.len());
    let (mut skip_next_assistant, mut previous_was_harness) = (false, false);
    for msg in messages {
        if is_review_harness(&msg) {
            skip_next_assistant = !previous_was_harness;
            previous_was_harness = true;
            continue;
        }
        if skip_next_assistant {
            skip_next_assistant = false;
            if str_field(&msg, "role") == Some("assistant") {
                previous_was_harness = false;
                continue;
            }
        }
        previous_was_harness = false;
        out.push(msg);
    }
    for msg in &mut out {
        if str_field(msg, "role") == Some("assistant")
            && msg.get("tool_calls").is_some_and(truthy)
            && str_field(msg, "content").is_some_and(|c| STALE_MARKER_RE.is_match(c.trim()))
        {
            msg.insert("content".into(), "".into());
        }
    }
    out
}

/// `_rows_to_conversation` (no replayed-user dedupe, no alternation repair): OpenAI-format messages.
fn rows_to_conversation(rows: Vec<Record>, include_row_ids: bool) -> Vec<Record> {
    let mut messages = Vec::with_capacity(rows.len());
    let mut uid_index: Vec<(String, String)> = Vec::new();
    let mut unindexed: Vec<Record> = Vec::new();
    for row in rows {
        let role = rec_str(&row, "role").unwrap_or("").to_string();
        let mut content = decode_content(row.get("content").unwrap_or(&Value::Null));
        if (role == "user" || role == "assistant")
            && let Value::String(s) = &content
        {
            content = Value::String(sanitize_context(s).trim().to_string());
        }
        let mut msg = Record::new();
        msg.insert("role".into(), role.clone().into());
        msg.insert("content".into(), content);
        msg.insert(DB_PERSISTED_MARKER.into(), true.into());
        if include_row_ids && let Some(id) = row.get("id").filter(|v| !v.is_null()) {
            msg.insert("_row_id".into(), id.clone());
        }
        // _restore_identity_columns
        if let Some(uid) = rec_str(&row, "message_uid").filter(|s| !s.is_empty()) {
            msg.insert("message_uid".into(), uid.into());
        }
        let stored = uid_map(row.get("tool_call_uids"));
        if !stored.is_empty() {
            msg.insert(TOOL_CALL_UIDS.into(), Value::Object(stored));
        }
        if let Some(uid) = rec_str(&row, "tool_call_uid").filter(|s| !s.is_empty()) {
            msg.insert(TOOL_CALL_UID.into(), uid.into());
        }
        let absorbed = uid_list(row.get("absorbed_message_uids"));
        if !absorbed.is_empty() {
            msg.insert(ABSORBED_MESSAGE_UIDS.into(), absorbed.into());
        }
        for col in ["api_content", "display_kind"] {
            if let Some(v) = row.get(col).filter(|v| truthy(v)) {
                msg.insert(col.into(), v.clone());
            }
        }
        if let Some(meta) = row
            .get("display_metadata")
            .filter(|v| truthy(v))
            .and_then(decode_display_metadata)
        {
            if let Some(data_use) = meta.get("data_use").filter(|d| truthy(d)) {
                msg.insert(
                    "data_use".into(),
                    Value::Array(data_use.as_array().cloned().unwrap_or_default()),
                );
            }
            msg.insert("display_metadata".into(), Value::Object(meta));
        }
        for col in [
            "timestamp",
            "tool_call_id",
            "tool_name",
            "effect_disposition",
        ] {
            if let Some(v) = row.get(col).filter(|v| truthy(v)) {
                msg.insert(col.into(), v.clone());
            }
        }
        if let Some(tc) = row.get("tool_calls").filter(|v| truthy(v)) {
            msg.insert("tool_calls".into(), json_or(tc, Value::Array(Vec::new())));
        }
        if let Some(pid) = row.get("platform_message_id").filter(|v| truthy(v)) {
            msg.insert("message_id".into(), pid.clone());
        }
        if row.get("observed").is_some_and(truthy) {
            msg.insert("observed".into(), true.into());
        }
        match role.as_str() {
            "assistant" => {
                for col in ["finish_reason", "reasoning"] {
                    if let Some(v) = row.get(col).filter(|v| truthy(v)) {
                        msg.insert(col.into(), v.clone());
                    }
                }
                if let Some(v) = row.get("reasoning_content").filter(|v| !v.is_null()) {
                    msg.insert("reasoning_content".into(), v.clone());
                }
                for col in [
                    "reasoning_details",
                    "codex_reasoning_items",
                    "codex_message_items",
                ] {
                    if let Some(v) = row.get(col).filter(|v| truthy(v)) {
                        msg.insert(col.into(), json_or(v, Value::Null));
                    }
                }
                if msg.get("tool_calls").is_some_and(truthy) {
                    unindexed.push(msg.clone());
                }
            }
            "user" => {
                uid_index.clear();
                unindexed.clear();
            }
            "tool"
                if rec_str(&row, "tool_call_uid").is_none_or(str::is_empty)
                    && row.get("tool_call_id").is_some_and(truthy) =>
            {
                for owner in unindexed.drain(..) {
                    index_tool_call_uids(&mut uid_index, &owner);
                }
                if let Some(uid) = resolve_tool_call_uid(&uid_index, row.get("tool_call_id")) {
                    msg.insert(TOOL_CALL_UID.into(), uid.into());
                }
            }
            _ => {}
        }
        messages.push(msg);
    }
    strip_harness_and_markers(messages)
}

fn active_clause(include_inactive: bool, include_compacted: bool) -> &'static str {
    if include_inactive {
        ""
    } else if include_compacted {
        " AND (active = 1 OR compacted = 1)"
    } else {
        " AND active = 1"
    }
}

/// `_display_rows_from_conn`: one row per display slot (the live copy, else the newest), slot order.
fn display_rows(c: &Connection, session_id: &str) -> Result<Vec<Record>> {
    let q = format!(
        "WITH page AS (SELECT display_order FROM messages WHERE session_id = ? AND (active = 1 OR compacted = 1){vis}{later_m} \
         GROUP BY display_order ORDER BY display_order ASC LIMIT -1 OFFSET 0) \
         SELECT chosen.* FROM page JOIN messages AS chosen ON chosen.id = (SELECT candidate.id FROM messages AS candidate \
         WHERE candidate.session_id = ? AND candidate.display_order = page.display_order \
         AND (candidate.active = 1 OR candidate.compacted = 1){vis_c}{later_c} ORDER BY {order} LIMIT 1) \
         ORDER BY page.display_order ASC",
        vis = sql::DISPLAY_VISIBLE,
        later_m = sql::NOT_LATER_TOOL_COPY_MESSAGES,
        vis_c = sql::DISPLAY_VISIBLE,
        later_c = sql::NOT_LATER_TOOL_COPY_CANDIDATE,
        order = sql::DISPLAY_COPY_ORDER_CANDIDATE,
    );
    query_records(c, &q, [session_id, session_id])
}

fn slice_page(mut rows: Vec<Record>, limit: Option<i64>, offset: i64, latest: bool) -> Vec<Record> {
    if latest {
        rows.reverse();
    }
    let start = (offset.max(0) as usize).min(rows.len());
    let mut page: Vec<Record> = rows.into_iter().skip(start).collect();
    if let Some(l) = limit.filter(|l| *l >= 0) {
        page.truncate(l as usize);
    }
    if latest {
        page.reverse();
    }
    page
}

impl Store {
    /// Append one message (upstream message-dict keys); returns the row id. Stamps `message_uid`,
    /// `_tool_call_uids`, `timestamp` and `_row_id` onto `msg`.
    pub fn append_message(&self, session_id: &str, msg: &mut Record) -> Result<i64> {
        self.append_message_leased(session_id, msg, None, 300.0)
    }

    /// [`Store::append_message`] under a turn lease held by `lease_holder`.
    pub fn append_message_leased(
        &self,
        session_id: &str,
        msg: &mut Record,
        lease_holder: Option<&str>,
        lease_ttl_seconds: f64,
    ) -> Result<i64> {
        let tool_calls = parse_tool_calls(msg.get("tool_calls"));
        let ts = coerce_epoch(msg.get("timestamp")).unwrap_or_else(now);
        stamp_message_uid(msg);
        stamp_tool_call_uids(msg, &tool_calls, &mut Vec::new());
        let params = message_row_params(session_id, msg, &tool_calls, ts, true);
        let id = self.write_with(Patience::Transcript, |c| {
            check_append_guards(c, session_id, lease_holder, lease_ttl_seconds)?;
            c.execute(sql::INSERT_MESSAGE, params_from_iter(params.iter()))?;
            let id = c.last_insert_rowid();
            bump_counters(c, session_id, 1, tool_calls_count(&tool_calls))?;
            Ok(id)
        })?;
        msg.insert("timestamp".into(), ts.into());
        msg.insert("_row_id".into(), id.into());
        Ok(id)
    }

    /// Append `messages` in one transaction (all or none); messages that already carry `_row_id` are durable
    /// and skipped. Stamps identity, `timestamp` and `_row_id` onto each inserted message; returns the count.
    // ponytail: no row-addressed rewrite/CAS repair of re-flushed durable messages (transcript_repair.py).
    pub fn append_messages_batch(
        &self,
        session_id: &str,
        messages: &mut [Record],
        lease_holder: Option<&str>,
    ) -> Result<usize> {
        let fresh: Vec<usize> = (0..messages.len())
            .filter(|i| !messages[*i].contains_key("_row_id"))
            .collect();
        if fresh.is_empty() {
            return Ok(0);
        }
        let mut batch: Vec<Record> = fresh
            .iter()
            .map(|&i| std::mem::take(&mut messages[i]))
            .collect();
        let prepared = prepare_rows(session_id, &mut batch);
        let ids = self.write_with(Patience::Transcript, |c| {
            check_append_guards(c, session_id, lease_holder, 300.0)?;
            let ids = insert_prepared(c, &prepared)?;
            bump_counters(c, session_id, ids.len() as i64, prepared.tool_calls)?;
            Ok(ids)
        });
        if let Ok(ids) = &ids {
            finish_rows(&mut batch, &prepared, ids);
        }
        for (&i, msg) in fresh.iter().zip(batch) {
            messages[i] = msg;
        }
        Ok(ids?.len())
    }

    /// Load messages in insertion order as decoded rows (`get_messages`).
    // ponytail: ancestor reads concatenate segments without the compaction-generation dedupe.
    pub fn get_messages(&self, session_id: &str, o: &GetMessages) -> Result<Vec<Record>> {
        self.read(|c| {
            let ids = if o.include_ancestors {
                resume_lineage_ids_on(c, session_id)?
            } else {
                vec![session_id.to_string()]
            };
            let display = o.include_compacted && !o.include_inactive;
            let rows = if display {
                let mut rows = Vec::new();
                for id in &ids {
                    rows.extend(display_rows(c, id)?);
                }
                slice_page(rows, o.limit, o.offset, o.latest)
            } else if ids.len() == 1 {
                let mut q = format!(
                    "SELECT * FROM messages WHERE session_id = ?{}",
                    active_clause(o.include_inactive, o.include_compacted)
                );
                let mut p: Vec<Sql> = vec![Sql::Text(session_id.to_string())];
                if let Some(after) = o.after_id {
                    q.push_str(" AND id > ?");
                    p.push(Sql::Integer(after));
                }
                q.push_str(if o.latest {
                    " ORDER BY id DESC"
                } else {
                    " ORDER BY id ASC"
                });
                if o.limit.is_some() || o.offset != 0 {
                    q.push_str(" LIMIT ? OFFSET ?");
                    p.extend([Sql::Integer(o.limit.unwrap_or(-1)), Sql::Integer(o.offset)]);
                }
                let mut rows = query_records(c, &q, params_from_iter(p.iter()))?;
                if o.latest {
                    rows.reverse();
                }
                rows
            } else {
                let q = format!(
                    "SELECT * FROM messages WHERE session_id IN ({}){} ORDER BY id",
                    placeholders(ids.len()),
                    active_clause(o.include_inactive, o.include_compacted)
                );
                slice_page(
                    query_records(c, &q, params_from_iter(ids.iter()))?,
                    o.limit,
                    o.offset,
                    o.latest,
                )
            };
            Ok(rows
                .into_iter()
                .map(|r| row_to_message_dict(r, true))
                .collect())
        })
    }

    /// Messages in OpenAI format for replay (`get_messages_as_conversation`); `include_row_ids` adds `_row_id`.
    pub fn get_messages_as_conversation(
        &self,
        session_id: &str,
        include_ancestors: bool,
        include_inactive: bool,
        include_row_ids: bool,
    ) -> Result<Vec<Record>> {
        let rows = self.read(|c| {
            let ids = if include_ancestors { resume_lineage_ids_on(c, session_id)? } else { vec![session_id.to_string()] };
            let q = format!(
                "SELECT {CONVERSATION_ROW_COLUMNS} FROM messages WHERE id IN (SELECT id FROM messages WHERE session_id IN ({}){}) ORDER BY id",
                placeholders(ids.len()),
                active_clause(include_inactive, false)
            );
            query_records(c, &q, params_from_iter(ids.iter()))
        })?;
        Ok(rows_to_conversation(rows, include_row_ids))
    }

    /// Up to `window` messages either side of an anchor id; empty for a foreign anchor.
    pub fn get_messages_around(
        &self,
        session_id: &str,
        anchor: i64,
        window: i64,
    ) -> Result<MessageWindow> {
        let window = window.max(0);
        self.read(|c| {
            if c.query_row(
                "SELECT 1 FROM messages WHERE id = ? AND session_id = ? LIMIT 1",
                params![anchor, session_id],
                |_| Ok(()),
            )
            .optional()?
            .is_none()
            {
                return Ok(MessageWindow::default());
            }
            let mut before = query_records(
                c,
                "SELECT * FROM messages WHERE session_id = ? AND id <= ? ORDER BY id DESC LIMIT ?",
                params![session_id, anchor, window + 1],
            )?;
            let after = query_records(
                c,
                "SELECT * FROM messages WHERE session_id = ? AND id > ? ORDER BY id ASC LIMIT ?",
                params![session_id, anchor, window],
            )?;
            let messages_before = before.len().saturating_sub(1);
            let messages_after = after.len();
            before.reverse();
            let window = before
                .into_iter()
                .chain(after)
                .map(|r| row_to_message_dict(r, false))
                .collect();
            Ok(MessageWindow {
                window,
                messages_before,
                messages_after,
            })
        })
    }

    /// The anchored window plus session bookends (`get_anchored_view`); `keep_roles` None keeps every role.
    pub fn get_anchored_view(
        &self,
        session_id: &str,
        anchor: i64,
        window: i64,
        bookend: i64,
        keep_roles: Option<&[&str]>,
    ) -> Result<AnchoredView> {
        let bookend = bookend.max(0);
        let prim = self.get_messages_around(session_id, anchor, window)?;
        let (Some(first), Some(last)) = (prim.window.first(), prim.window.last()) else {
            return Ok(AnchoredView::default());
        };
        let id_of = |r: &Record| r.get("id").and_then(Value::as_i64).unwrap_or(0);
        let (first_id, last_id) = (id_of(first), id_of(last));
        let filtered: Vec<Record> = match keep_roles {
            Some(roles) => prim
                .window
                .iter()
                .filter(|m| {
                    id_of(m) == anchor || rec_str(m, "role").is_some_and(|r| roles.contains(&r))
                })
                .cloned()
                .collect(),
            None => prim.window.clone(),
        };
        let (mut start, mut end) = (Vec::new(), Vec::new());
        if bookend > 0 {
            let role_clause = keep_roles.map_or(String::new(), |r| {
                format!(" AND role IN ({})", placeholders(r.len()))
            });
            let bookend_rows = |op: &str, boundary: i64, order: &str| {
                let q = format!(
                    "SELECT * FROM messages WHERE session_id = ? AND id {op} ?{role_clause} AND length(content) > 0 ORDER BY id {order} LIMIT ?"
                );
                let mut p: Vec<Sql> = vec![Sql::Text(session_id.into()), Sql::Integer(boundary)];
                p.extend(
                    keep_roles
                        .into_iter()
                        .flatten()
                        .map(|r| Sql::Text((*r).into())),
                );
                p.push(Sql::Integer(bookend));
                self.read(|c| query_records(c, &q, params_from_iter(p.iter())))
            };
            start = bookend_rows("<", first_id, "ASC")?;
            end = bookend_rows(">", last_id, "DESC")?;
            end.reverse();
        }
        Ok(AnchoredView {
            window: filtered,
            messages_before: prim.messages_before,
            messages_after: prim.messages_after,
            bookend_start: start
                .into_iter()
                .map(|r| row_to_message_dict(r, false))
                .collect(),
            bookend_end: end
                .into_iter()
                .map(|r| row_to_message_dict(r, false))
                .collect(),
        })
    }

    /// Ordered ids of the session's active rows.
    pub fn get_active_message_ids(&self, session_id: &str) -> Result<Vec<i64>> {
        self.read(|c| {
            let mut stmt = c.prepare(
                "SELECT id FROM messages WHERE session_id = ? AND active = 1 ORDER BY id",
            )?;
            Ok(stmt
                .query_map([session_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Message rows in a session (or the whole store with None).
    pub fn message_count(&self, session_id: Option<&str>) -> Result<i64> {
        self.read(|c| {
            Ok(match session_id {
                Some(id) => c.query_row(
                    "SELECT COUNT(*) FROM messages WHERE session_id = ?",
                    [id],
                    |r| r.get(0),
                )?,
                None => c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?,
            })
        })
    }

    /// Soft-archive the last `n` user turns (`/undo n`): every active row from the n-th-from-last user
    /// message on gets `active = 0`, `rewind_count` goes up and the counters are recomputed. Returns the
    /// archived row count; [`Error::NotFound`] when no user turn is active.
    pub fn rewind_user_turns(&self, session_id: &str, n: usize) -> Result<usize> {
        let n = n.max(1);
        self.write(|c| {
            check_mutation_guards(c, session_id)?;
            let users: Vec<i64> = {
                let mut stmt =
                    c.prepare("SELECT id FROM messages WHERE session_id = ? AND active = 1 AND role = 'user' ORDER BY id")?;
                stmt.query_map([session_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
            };
            let Some(&cut) = users.get(users.len().saturating_sub(n)) else { return Err(Error::NotFound) };
            let archived = c.execute(
                "UPDATE messages SET active = 0 WHERE session_id = ? AND id >= ? AND active = 1",
                params![session_id, cut],
            )?;
            let (msgs, calls) = active_transcript_counts(c, session_id)?;
            c.execute(
                "UPDATE sessions SET rewind_count = COALESCE(rewind_count, 0) + 1, message_count = ?, tool_call_count = ? WHERE id = ?",
                params![msgs, calls, session_id],
            )?;
            Ok(archived)
        })
    }

    /// API fork: a child of `src` (source `api_server`, `_branched_from` marker) holding a copy of its active
    /// messages; `src` then ends `branched`. Fails with `session_exists` for a taken id, [`Error::NotFound`]
    /// for a missing source.
    pub fn fork_session(&self, src: &str, fork_id: &str) -> Result<()> {
        self.write(|c| {
            if c.query_row("SELECT 1 FROM sessions WHERE id = ?", [fork_id], |_| Ok(())).optional()?.is_some() {
                return Err(Error::Refused("session_exists"));
            }
            let created = c.execute(
                "INSERT INTO sessions (id, source, created_source, model, system_prompt_hash, parent_session_id, \
                 model_config, started_at, cwd, profile_name) \
                 SELECT ?, 'api_server', 'api_server', model, system_prompt_hash, id, json_object('_branched_from', id), ?, \
                 cwd, profile_name FROM sessions WHERE id = ?",
                params![fork_id, now(), src],
            )?;
            if created == 0 {
                return Err(Error::NotFound);
            }
            c.execute(
                "UPDATE sessions SET ended_at = ?, end_reason = 'branched' WHERE id = ? AND ended_at IS NULL",
                params![now(), src],
            )?;
            c.execute(
                "INSERT INTO messages (session_id, role, content, tool_call_id, tool_calls, tool_name, effect_disposition, \
                 timestamp, token_count, finish_reason, reasoning, reasoning_content, reasoning_details, \
                 codex_reasoning_items, codex_message_items, observed, _compressed_summary, active, api_content, \
                 display_kind, display_metadata, tool_call_uids, tool_call_uid) \
                 SELECT ?, role, content, tool_call_id, tool_calls, tool_name, effect_disposition, timestamp, token_count, \
                 finish_reason, reasoning, reasoning_content, reasoning_details, codex_reasoning_items, codex_message_items, \
                 observed, _compressed_summary, 1, api_content, display_kind, display_metadata, tool_call_uids, tool_call_uid \
                 FROM messages WHERE session_id = ? AND active = 1 ORDER BY id",
                params![fork_id, src],
            )?;
            let (msgs, calls) = active_transcript_counts(c, fork_id)?;
            c.execute(
                "UPDATE sessions SET message_count = ?, tool_call_count = ? WHERE id = ?",
                params![msgs, calls, fork_id],
            )?;
            Ok(())
        })
    }
}

/// One `/branch` (`session.branch`): the child row and its copied transcript.
#[derive(Clone, Debug, Default)]
pub struct BranchSpec {
    /// Stored parent session.
    pub parent: String,
    /// New child id.
    pub child: String,
    /// Child title.
    pub title: String,
    /// `user` (explicit name) or `derived` (next title in the lineage).
    pub title_source: String,
    /// Surface of the child row.
    pub source: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    /// Keep only the first N visible rows.
    pub count: Option<usize>,
}

/// `_BRANCH_COPY_FIELDS`: reasoning and timeline-marker tags plus the parent's timestamps.
const BRANCH_COPY_FIELDS: &[&str] = &[
    "reasoning",
    "reasoning_content",
    "reasoning_details",
    "codex_reasoning_items",
    "codex_message_items",
    "display_kind",
    "display_metadata",
    "timestamp",
];

/// `_coerce_message_text`: a string, or the joined text parts.
fn visible_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

impl Store {
    /// `_persist_branch` over `_visible_branch_history`: a child row (`_branched_from`, the parent's
    /// system prompt, `_fork_after_row_id`) holding copies of the parent's visible user/assistant rows
    /// (compression ancestors included). Returns the copied row count; [`Error::NotFound`] when the
    /// parent has nothing to branch. A child whose transcript or title failed is deleted again.
    // ponytail: reads the durable display projection only (no live-history reconcile); the
    // owner flushes every turn before it ends, so an idle session's rows are complete.
    pub fn branch_session(&self, spec: &BranchSpec) -> Result<usize> {
        let rows = self.get_messages(
            &spec.parent,
            &GetMessages {
                include_ancestors: true,
                ..Default::default()
            },
        )?;
        let mut history: Vec<Record> = rows
            .iter()
            .filter(|m| {
                matches!(rec_str(m, "role"), Some("user" | "assistant"))
                    && !visible_text(m.get("content")).trim().is_empty()
            })
            .map(|m| {
                let mut row = Record::new();
                row.insert("role".into(), m.get("role").cloned().unwrap_or_default());
                row.insert(
                    "content".into(),
                    m.get("content").cloned().unwrap_or_default(),
                );
                for f in BRANCH_COPY_FIELDS {
                    if let Some(v) = m.get(*f).filter(|v| !v.is_null()) {
                        row.insert((*f).into(), v.clone());
                    }
                }
                row
            })
            .collect();
        if let Some(n) = spec.count.filter(|n| *n > 0) {
            history.truncate(n);
        }
        if history.is_empty() {
            return Err(Error::NotFound);
        }
        let prompt = self
            .get_session(&spec.parent)?
            .and_then(|p| {
                p.get("system_prompt")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|p| !p.is_empty());
        let mut cfg = Record::new();
        cfg.insert("_branched_from".into(), spec.parent.clone().into());
        self.create_session(&crate::NewSession {
            id: spec.child.clone(),
            source: spec.source.clone(),
            model: spec.model.clone(),
            model_config: Some(cfg),
            system_prompt: prompt,
            parent_session_id: Some(spec.parent.clone()),
            cwd: spec.cwd.clone(),
            ..Default::default()
        })?;
        let copied = (|| {
            self.append_messages_batch(&spec.child, &mut history, None)?;
            let last = history
                .iter()
                .filter_map(|m| m.get("_row_id").and_then(Value::as_i64))
                .max()
                .unwrap_or(0);
            let mut patch = Record::new();
            patch.insert("_fork_after_row_id".into(), last.into());
            self.patch_session_model_config(&spec.child, &patch)?;
            if spec.title_source == crate::titles::TITLE_SOURCE_USER {
                self.set_session_title(&spec.child, Some(&spec.title))?;
            } else {
                self.set_auto_title(&spec.child, &spec.title, &spec.title_source)?;
            }
            Ok(history.len())
        })();
        if copied.is_err() {
            let _ = self.delete_session(&spec.child, true);
        }
        copied
    }

    /// Compare-and-set a `state_meta` row: writes `new` only while the stored value is still `old`.
    pub fn replace_meta(&self, key: &str, old: &str, new: &str) -> Result<bool> {
        self.write(|c| {
            Ok(c.execute(
                "UPDATE state_meta SET value = ? WHERE key = ? AND value = ?",
                [new, key, old],
            )? > 0)
        })
    }
}

/// `_active_transcript_counts`: active rows and their tool calls (list length, 1 for another truthy value).
pub(crate) fn active_transcript_counts(c: &Connection, session_id: &str) -> Result<(i64, i64)> {
    let mut stmt =
        c.prepare("SELECT tool_calls FROM messages WHERE session_id = ? AND active = 1")?;
    let rows: Vec<Option<String>> = stmt
        .query_map([session_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((
        rows.len() as i64,
        rows.iter().map(|r| tool_calls_len(r.as_deref(), 1)).sum(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn content_codec_round_trips_and_escapes_the_reserved_prefix() {
        let parts = json!([{"type": "text", "text": "hi"}]);
        let Sql::Text(enc) = encode_content(Some(&parts)) else {
            panic!()
        };
        assert_eq!(enc, "\u{0}json:[{\"type\": \"text\", \"text\": \"hi\"}]");
        assert_eq!(decode_content(&Value::String(enc)), parts);
        let smuggled = Value::String("\u{0}json:{\"x\": 1}".into());
        let Sql::Text(enc) = encode_content(Some(&smuggled)) else {
            panic!()
        };
        assert_eq!(decode_content(&Value::String(enc)), smuggled);
        assert_eq!(
            decode_content(&json!("\u{0}json:{broken")),
            json!("\u{0}json:{broken")
        );
    }

    #[test]
    fn tool_calls_len_matches_upstream() {
        for (raw, want) in [
            ("", 0),
            ("[]", 0),
            ("[1,2]", 2),
            ("null", 0),
            ("\"x\"", 1),
            ("\"\"", 0),
            ("{}", 0),
            ("nope", 0),
            ("true", 1),
        ] {
            assert_eq!(tool_calls_len(Some(raw), 1), want, "{raw}");
        }
    }

    #[test]
    fn coalesce_tool_call_id_prefers_call_id_and_splits_bridge_ids() {
        assert_eq!(
            coalesce_tool_call_id(&json!({"call_id": " c1|item ", "id": "x"})),
            "c1"
        );
        assert_eq!(coalesce_tool_call_id(&json!({"id": "x"})), "x");
        assert_eq!(coalesce_tool_call_id(&json!({"id": "|"})), "|");
        assert_eq!(coalesce_tool_call_id(&json!({})), "");
    }

    #[test]
    fn sanitize_context_strips_memory_fences() {
        let text = "a <memory-context>secret</memory-context> b </MEMORY-CONTEXT>";
        assert_eq!(sanitize_context(text), "a  b ");
    }
}
