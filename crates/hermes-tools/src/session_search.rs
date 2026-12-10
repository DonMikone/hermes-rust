//! `session_search` tool (`tools/session_search_tool.py`): five shapes over `state.db` —
//! discover (FTS5, lineage-deduped, adaptive hydration), search-in-session, scroll, read, browse.
//! No LLM involved.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use hermes_state::{ListOptions, OpenOptions, SearchQuery, Store};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::pyjson;
use crate::redact::redact_derived_text;
use crate::registry::tool_error_with;
use crate::spec::{ToolCtx, ToolResult};

type Rec = Map<String, Value>;

const HIDDEN_SOURCES: [&str; 3] = ["kanban", "subagent", "tool"];
const DEMOTED_SOURCES: [&str; 1] = ["cron"];
const READ_MAX_CONTENT: usize = 2000;
const SCROLL_TOOL_ROW_MAX: usize = 1500;
const SCROLL_TEXT_MAX: usize = 8000;
const TOOL_ARGS_PREVIEW: usize = 200;
const ANCHOR_TOOL_ARGS_MAX: usize = 2000;
const DISCOVER_SCAN_LIMIT: i64 = 300;
const EXCLUDE_CAP: usize = 20;
const RESUME_HINT: &str = "To resume one: `hermes --resume <session_id>`; it opens the latest continuation, so any session_id from its lineage works.";
const BOUNDARY_END_REASONS: [&str; 7] = [
    "session_reset",
    "session_switch",
    "idle",
    "daily",
    "suspended",
    "resume_pending_expired",
    "new_session",
];
const COMPACTION_PREFIXES: [&str; 2] = ["[CONTEXT COMPACTION", "[CONTEXT SUMMARY]:"];

fn fail(msg: &str) -> String {
    let mut m = Map::new();
    m.insert("success".into(), false.into());
    tool_error_with(msg, m)
}

fn ok(payload: Vec<(&str, Value)>) -> String {
    let mut m = Map::new();
    m.insert("success".into(), true.into());
    for (k, v) in payload {
        m.insert(k.into(), v);
    }
    pyjson::to_string(&Value::Object(m))
}

/// `check_session_search_requirements`: the profile directory exists (not cached).
pub fn check(ctx: &ToolCtx) -> bool {
    ctx.home.exists()
}

fn s<'a>(r: &'a Rec, k: &str) -> Option<&'a str> {
    r.get(k).and_then(Value::as_str)
}

fn format_ts(ts: Option<&Value>) -> String {
    match ts {
        None | Some(Value::Null) => "unknown".into(),
        Some(Value::String(t))
            if !t
                .replace(['.', '-'], "")
                .chars()
                .all(|c| c.is_ascii_digit()) =>
        {
            t.clone()
        }
        Some(v) => {
            let f = v
                .as_f64()
                .or_else(|| v.as_str().and_then(|t| t.parse().ok()));
            match f.and_then(|f| chrono::DateTime::from_timestamp(f as i64, 0)) {
                Some(d) => d
                    .with_timezone(&chrono::Local)
                    .format("%B %d, %Y at %I:%M %p")
                    .to_string(),
                None => pyjson::py_str(v),
            }
        }
    }
}

struct Db<'a> {
    store: &'a Store,
}

impl Db<'_> {
    fn meta(&self, id: &str) -> Option<Rec> {
        self.store.get_session(id).ok().flatten()
    }

    fn meta_block(m: &Rec) -> Value {
        json!({"when": format_ts(m.get("started_at")), "source": m.get("source"), "model": m.get("model"),
               "title": redact_derived_text(&s(m, "title").map(str::to_owned).unwrap_or_default())})
    }

    /// `_resolve_to_parent` → (root, has_compression_hop).
    fn resolve_to_parent(&self, id: &str) -> (String, bool) {
        let mut seen = HashSet::new();
        let (mut cur, mut comp) = (id.to_owned(), false);
        while !cur.is_empty() && seen.insert(cur.clone()) {
            let Some(m) = self.meta(&cur) else { break };
            comp |= s(&m, "end_reason") == Some("compression");
            match s(&m, "parent_session_id").filter(|p| !p.is_empty()) {
                Some(p) => cur = p.to_owned(),
                None => break,
            }
        }
        (cur, comp)
    }

    fn lineage(&self, id: &str) -> String {
        self.resolve_to_parent(id).0
    }

    fn same_lineage(&self, a: &str, b: &str) -> bool {
        let r = self.lineage(a);
        !r.is_empty() && r == self.lineage(b)
    }

    fn left_live_context(&self, id: &str) -> bool {
        let er = self
            .meta(id)
            .and_then(|m| s(&m, "end_reason").map(str::to_owned));
        er.as_deref()
            .is_some_and(|e| e == "compression" || BOUNDARY_END_REASONS.contains(&e))
    }

    /// (owning session, active, compacted) of a message.
    fn storage_state(&self, mid: i64) -> Option<(String, bool, bool)> {
        self.store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT session_id, active, compacted FROM messages WHERE id = ?",
                    [mid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)? != 0,
                            r.get::<_, i64>(2)? != 0,
                        ))
                    },
                )
                .ok())
            })
            .ok()
            .flatten()
    }

    fn is_compacted(&self, mid: i64) -> bool {
        self.storage_state(mid)
            .is_some_and(|(_, active, compacted)| !active && compacted)
    }

    /// `_anchor_in_live_context`.
    fn anchor_in_live(
        &self,
        state: Option<&(String, bool, bool)>,
        anchor_sid: &str,
        current: &str,
    ) -> bool {
        if !self.same_lineage(anchor_sid, current) || state.is_some_and(|(_, a, c)| !a && *c) {
            return false;
        }
        state.is_some_and(|(_, active, _)| !active) || !self.left_live_context(anchor_sid)
    }
}

static DATA_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^data:[^\s,]*;base64,").unwrap());

fn redact_value(v: &Value) -> Value {
    match v {
        Value::String(t) => {
            if DATA_URL.is_match(t) {
                "[inline data omitted]".into()
            } else {
                redact_derived_text(t).into()
            }
        }
        Value::Array(a) => Value::Array(a.iter().map(redact_value).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), redact_value(x)))
                .collect(),
        ),
        o => o.clone(),
    }
}

fn redact_tool_calls(tc: &Value) -> Value {
    let Some(list) = tc.as_array() else {
        return redact_value(tc);
    };
    Value::Array(
        list.iter()
            .map(|c| {
                let mut c = c.clone();
                if let Some(args) = c
                    .pointer("/function/arguments")
                    .filter(|a| !a.is_null())
                    .cloned()
                {
                    c["function"]["arguments"] = redact_value(&args);
                }
                c
            })
            .collect(),
    )
}

fn slim_tool_calls(tc: &Value, cap: usize) -> Value {
    let Some(list) = tc.as_array() else {
        return tc.clone();
    };
    Value::Array(
        list.iter()
            .map(|c| {
                let mut c = c.clone();
                if let Some(a) = c
                    .pointer("/function/arguments")
                    .filter(|a| !a.is_null())
                    .cloned()
                {
                    let text = a
                        .as_str()
                        .map_or_else(|| pyjson::to_string(&a), str::to_owned);
                    if text.chars().count() > cap {
                        c["function"]["arguments"] =
                            format!("{}…", text.chars().take(cap).collect::<String>()).into();
                    }
                }
                c
            })
            .collect(),
    )
}

fn content_text(c: &Value) -> String {
    match c {
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        o => pyjson::py_str(o),
    }
}

/// `_shape_message`.
fn shape(
    m: &Rec,
    anchor: Option<i64>,
    max_len: Option<usize>,
    derived: bool,
    anchor_args_max: Option<usize>,
) -> Value {
    let mut content = m.get("content").cloned().unwrap_or(Value::Null);
    if let Value::String(t) = &content
        && t.contains('\x1b')
    {
        content = crate::terminal::strip_ansi(t).into();
    }
    if derived {
        content = redact_value(&content);
    }
    let id = m.get("id").and_then(Value::as_i64);
    let mut e = Map::new();
    e.insert("id".into(), m.get("id").cloned().unwrap_or(Value::Null));
    e.insert("role".into(), m.get("role").cloned().unwrap_or(Value::Null));
    e.insert("content".into(), content.clone());
    e.insert(
        "timestamp".into(),
        m.get("timestamp").cloned().unwrap_or(Value::Null),
    );
    for k in ["tool_name", "tool_calls", "tool_call_id"] {
        if let Some(v) = m.get(k).filter(|v| pyjson::truthy(Some(v))) {
            e.insert(k.into(), v.clone());
        }
    }
    let is_anchor = anchor.is_some() && id == anchor;
    if let Some(tc) = e.get("tool_calls").cloned() {
        let tc = if derived { redact_tool_calls(&tc) } else { tc };
        let cap = if is_anchor {
            anchor_args_max
        } else {
            Some(TOOL_ARGS_PREVIEW)
        };
        e.insert(
            "tool_calls".into(),
            cap.map_or(tc.clone(), |c| slim_tool_calls(&tc, c)),
        );
    }
    if is_anchor {
        e.insert("anchor".into(), true.into());
    }
    if let (Some(max), Value::String(t)) = (max_len, &content) {
        let n = t.chars().count();
        if max > 0 && n > max {
            e.insert(
                "content".into(),
                format!("{}…", t.chars().take(max).collect::<String>()).into(),
            );
            e.insert("content_truncated".into(), true.into());
            e.insert("original_content_chars".into(), n.into());
        }
    }
    e.retain(|k, v| !v.is_null() || k == "content");
    Value::Object(e)
}

fn profile_root(home: &Path) -> PathBuf {
    match home.parent() {
        Some(p) if p.file_name().is_some_and(|n| n == "profiles") => p
            .parent()
            .map_or_else(|| home.to_path_buf(), Path::to_path_buf),
        _ => home.to_path_buf(),
    }
}

fn active_profile_name(home: &Path) -> String {
    match home.parent() {
        Some(p) if p.file_name().is_some_and(|n| n == "profiles") => home
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        _ => "default".into(),
    }
}

/// `_session_link`.
fn link(ctx_home: &Path, sid: &str, profile: Option<&str>) -> String {
    let name = profile
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map_or_else(|| active_profile_name(ctx_home), str::to_owned);
    if name.is_empty() {
        format!("@session:{sid}")
    } else {
        format!("@session:{name}/{sid}")
    }
}

fn clamp(v: Option<&Value>, default: i64, lo: i64, hi: i64) -> i64 {
    let n = v
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(default);
    n.clamp(lo, hi)
}

/// `_parse_iso_bound`.
fn parse_bound(v: Option<&Value>) -> Result<Option<i64>, String> {
    let Some(raw) = v.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let text = pyjson::py_str(raw).trim().to_owned();
    if text.is_empty() {
        return Ok(None);
    }
    static REL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(\d+)\s*(h|d|w)$").unwrap());
    if let Some(c) = REL.captures(&text) {
        let unit = match c[2].to_lowercase().as_str() {
            "h" => 3600,
            "d" => 86400,
            _ => 604800,
        };
        return Ok(Some(
            chrono::Utc::now().timestamp() - c[1].parse::<i64>().unwrap_or(0) * unit,
        ));
    }
    let err = || {
        format!(
            "invalid time bound: {} (expected ISO date/datetime like 2026-07-01, or a relative duration like 7d, 24h, 2w)",
            crate::files::v4a::py_repr(&text)
        )
    };
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&text) {
        return Ok(Some(d.timestamp()));
    }
    for f in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(&text, f) {
            return Ok(Some(d.and_utc().timestamp()));
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d") {
        return Ok(Some(
            d.and_hms_opt(0, 0, 0)
                .map_or(0, |x| x.and_utc().timestamp()),
        ));
    }
    Err(err())
}

fn started_ts(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_f64().map(|f| f as i64),
        Value::String(t) => t
            .trim()
            .parse::<f64>()
            .ok()
            .map(|f| f as i64)
            .or_else(|| parse_bound(Some(&Value::String(t.clone()))).ok().flatten()),
        _ => None,
    }
}

fn in_window(started: Option<i64>, after: Option<i64>, before: Option<i64>) -> bool {
    if after.is_none() && before.is_none() {
        return true;
    }
    let Some(t) = started else { return false };
    after.is_none_or(|a| t >= a) && before.is_none_or(|b| t < b)
}

struct Args<'a> {
    home: &'a Path,
    current: Option<String>,
    profile: Option<String>,
}

// ------------------------------------------------------------------ shapes

fn read_session(db: &Db, a: &Args, sid: &str) -> String {
    let Some(meta) = db.meta(sid) else {
        return fail(&format!("session_id not found: {sid}"));
    };
    let rows = match db.store.get_messages(sid, &Default::default()) {
        Ok(r) => r,
        Err(e) => return fail(&format!("failed to load session: {e}")),
    };
    let shaped: Vec<Value> = rows
        .iter()
        .map(|m| {
            shape(
                m,
                None,
                Some(READ_MAX_CONTENT),
                false,
                Some(ANCHOR_TOOL_ARGS_MAX),
            )
        })
        .collect();
    let (head, tail) = (20, 10);
    let total = shaped.len();
    let truncated = total > head + tail;
    let msgs: Vec<Value> = if truncated {
        shaped[..head]
            .iter()
            .chain(&shaped[total - tail..])
            .cloned()
            .collect()
    } else {
        shaped
    };
    let mut p = vec![
        ("mode", "read".into()),
        ("session_id", sid.into()),
        ("link", link(a.home, sid, a.profile.as_deref()).into()),
        ("session_meta", Db::meta_block(&meta)),
        ("message_count", total.into()),
        ("truncated", truncated.into()),
        ("messages", msgs.into()),
    ];
    if truncated {
        p.push(("message", format!("Session has {total} messages; showing first {head} + last {tail}. Pass around_message_id (any id above) to scroll the middle.").into()));
    }
    ok(p)
}

fn read_scoped(db: &Db, a: &Args, sid: &str) -> String {
    let r = read_session(db, a, sid);
    if !r.contains("\"success\": false") || a.profile.is_some() {
        return r;
    }
    fail(&format!(
        "session_id not found in this profile: {sid}. If it belongs to another profile, pass profile=<name> (or the @session:<profile>/<id> link)."
    ))
}

fn browse(db: &Db, a: &Args, limit: i64) -> String {
    let opts = ListOptions {
        limit: limit + 15,
        exclude_sources: HIDDEN_SOURCES.iter().map(|s| s.to_string()).collect(),
        include_preview: true,
        ..Default::default()
    };
    let sessions = match db.store.list_sessions_rich(&opts) {
        Ok(s) => s,
        Err(e) => return fail(&format!("Failed to list recent sessions: {e}")),
    };
    let mut hidden: HashSet<String> = HashSet::new();
    if let Some(cur) = &a.current {
        hidden.insert(cur.clone());
        let (root, comp) = db.resolve_to_parent(cur);
        if comp {
            hidden.insert(root);
        }
    }
    let results: Vec<Value> = sessions
        .iter()
        .filter(|x| s(x, "id").is_some_and(|id| !hidden.contains(id)))
        .take(limit as usize)
        .map(|x| {
            let sid = s(x, "id").unwrap_or_default();
            let title = redact_derived_text(s(x, "title").unwrap_or_default());
            json!({
                "session_id": sid, "link": link(a.home, sid, a.profile.as_deref()),
                "title": if title.is_empty() { Value::Null } else { title.into() },
                "source": x.get("source"), "started_at": x.get("started_at"), "last_active": x.get("last_active"),
                "message_count": x.get("message_count"),
                "preview": redact_derived_text(s(x, "preview").unwrap_or_default()),
            })
        })
        .collect();
    let n = results.len();
    ok(vec![
        ("mode", "browse".into()),
        ("results", results.into()),
        ("count", n.into()),
        ("message", format!("Showing {n} most recent sessions. Pass a query= to search, or session_id+around_message_id to scroll. {RESUME_HINT}").into()),
    ])
}

fn scroll(db: &Db, a: &Args, sid: &str, around: &Value, window: Option<&Value>) -> String {
    let Some(mut anchor) = around
        .as_i64()
        .or_else(|| around.as_str().and_then(|t| t.trim().parse().ok()))
    else {
        return fail("scroll requires integer around_message_id");
    };
    let window = clamp(window, 5, 1, 20);
    let state = db.storage_state(anchor);
    let owning = state.as_ref().map(|s| s.0.clone());
    if let Some(cur) = &a.current
        && db.anchor_in_live(state.as_ref(), owning.as_deref().unwrap_or(sid), cur)
    {
        return fail(
            "scroll rejected: anchor lives in the current session lineage (already in your active context)",
        );
    }
    let Some(mut meta) = db.meta(sid) else {
        return fail(&format!("session_id not found: {sid}"));
    };
    let mut sid = sid.to_owned();
    let mut view = match db.store.get_messages_around(&sid, anchor, window) {
        Ok(v) => v,
        Err(e) => return fail(&format!("failed to load messages: {e}")),
    };
    let mut warning = None;
    if view.window.is_empty()
        && let Some(own) = owning
            .as_deref()
            .filter(|o| *o != sid && db.same_lineage(&sid, o))
        && let Ok(v) = db
            .store
            .get_messages_around(own, anchor, window)
            .ok()
            .filter(|v| !v.window.is_empty())
            .ok_or(())
    {
        warning = Some(format!(
            "around_message_id {anchor} lives in {own} (child of {sid}); rebound transparently"
        ));
        view = v;
        sid = own.to_owned();
        meta = db.meta(own).unwrap_or(meta);
    }
    if view.window.is_empty() {
        // Snap to the nearest message id in this session.
        let nearest = db
            .store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT id FROM messages WHERE session_id = ?1 ORDER BY CASE WHEN id > ?2 THEN 0 ELSE 1 END, CASE WHEN id > ?2 THEN id ELSE -id END LIMIT 1",
                    rusqlite::params![sid, anchor],
                    |r| r.get::<_, i64>(0),
                )
                .ok())
            })
            .ok()
            .flatten();
        if let Some(n) = nearest {
            let live = a
                .current
                .as_ref()
                .is_some_and(|cur| db.anchor_in_live(db.storage_state(n).as_ref(), &sid, cur));
            if !live
                && let Ok(v) = db
                    .store
                    .get_messages_around(&sid, n, window)
                    .ok()
                    .filter(|v| !v.window.is_empty())
                    .ok_or(())
            {
                warning = Some(format!(
                    "around_message_id {anchor} is not in {sid}; scrolled to its nearest message, {n}"
                ));
                anchor = n;
                view = v;
            }
        }
    }
    if view.window.is_empty() {
        return fail(&format!(
            "around_message_id {anchor} not in session_id {sid}"
        ));
    }
    let msgs: Vec<Value> = view
        .window
        .iter()
        .map(|m| {
            let is_anchor = m.get("id").and_then(Value::as_i64) == Some(anchor);
            let max = if is_anchor {
                None
            } else if s(m, "role") == Some("tool") {
                Some(SCROLL_TOOL_ROW_MAX)
            } else {
                Some(SCROLL_TEXT_MAX)
            };
            shape(m, Some(anchor), max, false, None)
        })
        .collect();
    let mut p = vec![
        ("mode", "scroll".into()),
        ("session_id", sid.clone().into()),
        ("around_message_id", anchor.into()),
        ("session_meta", Db::meta_block(&meta)),
        ("window", window.into()),
        ("messages", msgs.into()),
        ("messages_before", view.messages_before.into()),
        ("messages_after", view.messages_after.into()),
        ("hint", "Scroll forward: re-call with around_message_id = the LAST message's id; backward: the FIRST message's id (the boundary message repeats as an orientation marker). messages_before/messages_after < window means you've hit that end of the session.".into()),
    ];
    if let Some(w) = warning {
        p.push(("warning", w.into()));
    }
    ok(p)
}

static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)>>>(.*?)<<<").unwrap());

/// `_derived_snippet`: re-window the hit on the strictly redacted anchor body.
fn derived_snippet(fts: Option<&Value>, anchor: Option<&Rec>) -> String {
    let Some(anchor) = anchor else {
        return String::new();
    };
    let fts = fts.map(pyjson::py_str).unwrap_or_default();
    let mut terms: Vec<String> = Vec::new();
    for c in MARK.captures_iter(&fts) {
        let t = c[1].to_owned();
        if !t.trim().is_empty() && !terms.contains(&t) {
            terms.push(t);
        }
    }
    let mut sources = vec![content_text(&redact_value(
        anchor.get("content").unwrap_or(&Value::Null),
    ))];
    if let Some(tc) = anchor.get("tool_calls").filter(|v| pyjson::truthy(Some(v))) {
        let r = redact_tool_calls(tc);
        sources.push(
            r.as_str()
                .map_or_else(|| pyjson::to_string(&r), str::to_owned),
        );
    }
    let probes: Vec<String> = if terms.is_empty() {
        vec![fts.trim_matches(['.', ' ']).chars().take(20).collect()]
    } else {
        terms.clone()
    };
    let (mut text, mut pos): (Vec<char>, isize) = (sources[0].chars().collect(), -1);
    for cand in &sources {
        let low = cand.to_lowercase();
        let found = probes
            .iter()
            .filter(|t| !t.is_empty())
            .filter_map(|t| low.find(&t.to_lowercase()))
            .map(|b| low[..b].chars().count())
            .min();
        if let Some(p) = found {
            text = cand.chars().collect();
            pos = p as isize;
            break;
        }
    }
    let start = if pos >= 0 {
        (pos - 100).max(0) as usize
    } else {
        0
    };
    let end = text.len().min(pos.max(0) as usize + 200);
    let mut window: String = text[start.min(end)..end].iter().collect();
    if !terms.is_empty() {
        let mut sorted = terms.clone();
        sorted.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
        let pat = sorted
            .iter()
            .map(|t| regex::escape(t))
            .collect::<Vec<_>>()
            .join("|");
        if let Ok(re) = Regex::new(&format!("(?i){pat}")) {
            window = re.replace_all(&window, ">>>$0<<<").into_owned();
        }
    }
    format!(
        "{}{window}{}",
        if start > 0 { "..." } else { "" },
        if end < text.len() { "..." } else { "" }
    )
}

fn bookend(rows: &[Rec]) -> Vec<Value> {
    rows.iter()
        .filter(|m| {
            !s(m, "content").is_some_and(|c| {
                COMPACTION_PREFIXES
                    .iter()
                    .any(|p| c.trim_start().starts_with(p))
            })
        })
        .map(|m| shape(m, None, Some(1200), true, Some(ANCHOR_TOOL_ARGS_MAX)))
        .collect()
}

/// `_discovery_entry` key order.
fn discovery_entry(root: &str, f: Vec<(&str, Value)>) -> Rec {
    let mut e: Rec = f.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    let sid = e
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !root.is_empty() && root != sid {
        e.insert("parent_session_id".into(), root.into());
    }
    e
}

fn hydrate(db: &Db, root: &str, hit: &Rec, detail: &str) -> Option<Rec> {
    let sid = s(hit, "session_id")
        .filter(|x| !x.is_empty())
        .unwrap_or(root)
        .to_owned();
    let mid = hit.get("id").and_then(Value::as_i64)?;
    let view = db.store.get_anchored_view(&sid, mid, 5, 3, None).ok()?;
    let meta = db.meta(&sid).or_else(|| db.meta(root));
    let full = detail == "full";
    let anchor = view
        .window
        .iter()
        .find(|m| m.get("id").and_then(Value::as_i64) == Some(mid));
    let mv = |k: &str| {
        meta.as_ref()
            .and_then(|m| m.get(k))
            .filter(|v| pyjson::truthy(Some(v)))
            .cloned()
    };
    let title = redact_derived_text(
        meta.as_ref()
            .and_then(|m| s(m, "title"))
            .unwrap_or_default(),
    );
    Some(discovery_entry(
        root,
        vec![
            ("session_id", sid.clone().into()),
            (
                "when",
                format_ts(mv("started_at").as_ref().or(hit.get("session_started"))).into(),
            ),
            (
                "source",
                mv("source")
                    .or_else(|| hit.get("source").cloned())
                    .unwrap_or(Value::Null),
            ),
            (
                "model",
                mv("model")
                    .or_else(|| {
                        hit.get("model")
                            .filter(|v| pyjson::truthy(Some(v)))
                            .cloned()
                    })
                    .unwrap_or_else(|| "unknown".into()),
            ),
            (
                "title",
                if title.is_empty() {
                    Value::Null
                } else {
                    title.into()
                },
            ),
            (
                "matched_role",
                hit.get("role").cloned().unwrap_or(Value::Null),
            ),
            ("match_message_id", mid.into()),
            (
                "snippet",
                derived_snippet(hit.get("snippet"), anchor).into(),
            ),
            (
                "bookend_start",
                if full {
                    bookend(&view.bookend_start)
                } else {
                    vec![]
                }
                .into(),
            ),
            (
                "messages",
                view.window
                    .iter()
                    .filter(|m| full || m.get("id").and_then(Value::as_i64) == Some(mid))
                    .map(|m| shape(m, Some(mid), Some(4000), true, Some(ANCHOR_TOOL_ARGS_MAX)))
                    .collect::<Vec<_>>()
                    .into(),
            ),
            (
                "bookend_end",
                if full {
                    bookend(&view.bookend_end)
                } else {
                    vec![]
                }
                .into(),
            ),
            ("messages_before", view.messages_before.into()),
            ("messages_after", view.messages_after.into()),
            ("detail", detail.into()),
        ],
    ))
}

#[allow(clippy::too_many_arguments)]
fn search_rows(
    db: &Db,
    query: &str,
    roles: Option<&[String]>,
    scan: i64,
    sort: Option<&str>,
    after: Option<i64>,
    before: Option<i64>,
    narrow: impl Fn(&mut SearchQuery),
) -> Result<Vec<Rec>, String> {
    let roles: Vec<String> = roles.map_or_else(
        || vec!["user".into(), "assistant".into()],
        <[String]>::to_vec,
    );
    let conv: Vec<String> = roles.iter().filter(|r| *r != "tool").cloned().collect();
    let tool: Vec<String> = roles.iter().filter(|r| *r == "tool").cloned().collect();
    let mut legs: Vec<Vec<Rec>> = Vec::new();
    for g in [conv, tool].into_iter().filter(|g| !g.is_empty()) {
        let mut q = SearchQuery {
            query: query.into(),
            role_filter: Some(g),
            limit: scan,
            offset: 0,
            sort: sort.map(str::to_owned),
            after_ts: after,
            before_ts: before,
            ..Default::default()
        };
        narrow(&mut q);
        legs.push(db.store.search_messages(&q).map_err(|e| e.to_string())?);
    }
    let mut out: Vec<Rec> = Vec::new();
    match sort {
        None => {
            let n = legs.iter().map(Vec::len).max().unwrap_or(0);
            for i in 0..n {
                for l in &legs {
                    if let Some(h) = l.get(i) {
                        out.push(h.clone());
                    }
                }
            }
        }
        Some(o) => {
            out = legs.into_iter().flatten().collect();
            let key = |h: &Rec| {
                (
                    h.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
                    h.get("id").and_then(Value::as_i64).unwrap_or(0),
                )
            };
            out.sort_by(|a, b| {
                key(a)
                    .partial_cmp(&key(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            if o == "newest" {
                out.reverse();
            }
        }
    }
    out.truncate(scan as usize);
    Ok(out)
}

/// `_is_search_echo`: a text-less assistant row whose tool calls only searched.
fn is_search_echo(db: &Db, hit: &Rec) -> bool {
    if s(hit, "role") != Some("assistant") {
        return false;
    }
    let (Some(sid), Some(mid)) = (s(hit, "session_id"), hit.get("id").and_then(Value::as_i64))
    else {
        return false;
    };
    let Ok(view) = db.store.get_messages_around(sid, mid, 0) else {
        return false;
    };
    let Some(row) = view
        .window
        .iter()
        .find(|m| m.get("id").and_then(Value::as_i64) == Some(mid))
    else {
        return false;
    };
    let calls = row.get("tool_calls").and_then(Value::as_array);
    if !content_text(row.get("content").unwrap_or(&Value::Null))
        .trim()
        .is_empty()
        || calls.is_none_or(Vec::is_empty)
    {
        return false;
    }
    calls.into_iter().flatten().all(|c| {
        matches!(
            c.pointer("/function/name").and_then(Value::as_str),
            Some("session_search" | "tool_search")
        )
    })
}

fn discover_payload(
    query: &str,
    detail: &str,
    results: Vec<Value>,
    extra: Vec<(&str, Value)>,
) -> String {
    let n = results.len();
    let mut p = vec![
        ("mode", "discover".into()),
        ("query", query.into()),
        ("detail", detail.into()),
        ("results", results.into()),
        ("count", n.into()),
    ];
    p.extend(extra);
    ok(p)
}

#[allow(clippy::too_many_arguments)]
fn discover(
    db: &Db,
    a: &Args,
    query: &str,
    roles: Option<&[String]>,
    limit: i64,
    sort: Option<&str>,
    detail: &str,
    after: Option<i64>,
    before: Option<i64>,
    exclude: &[String],
    relaxed_from: Option<&str>,
) -> String {
    let current_root = a.current.as_deref().map(|c| db.lineage(c));
    let mut excluded: HashSet<String> = HashSet::new();
    for x in exclude {
        excluded.insert(x.clone());
        excluded.insert(db.lineage(x));
    }
    // Title match.
    let mut title_result: Option<(Rec, String)> = None;
    let tq = query.trim().trim_matches(['`', '\'', '"']);
    if let Some(tsid) = (!tq.is_empty())
        .then(|| db.store.resolve_session_by_title(tq).ok().flatten())
        .flatten()
    {
        let root = db.lineage(&tsid);
        let same_live =
            current_root.as_deref() == Some(root.as_str()) && !db.left_live_context(&tsid);
        let meta = db.meta(&tsid).or_else(|| db.meta(&root));
        let hidden = meta
            .as_ref()
            .and_then(|m| s(m, "source"))
            .is_some_and(|x| HIDDEN_SOURCES.contains(&x));
        let started = started_ts(
            db.meta(&root)
                .or_else(|| db.meta(&tsid))
                .as_ref()
                .and_then(|m| m.get("started_at")),
        );
        if !same_live
            && !hidden
            && !excluded.contains(&tsid)
            && !excluded.contains(&root)
            && in_window(started, after, before)
        {
            let msgs = db
                .store
                .get_messages(&tsid, &Default::default())
                .unwrap_or_default();
            let anchor = msgs
                .first()
                .and_then(|m| m.get("id").and_then(Value::as_i64));
            let view =
                anchor.and_then(|aid| db.store.get_anchored_view(&tsid, aid, 5, 3, None).ok());
            let title =
                redact_derived_text(meta.as_ref().and_then(|m| s(m, "title")).unwrap_or(tq));
            let shp = |rows: &[Rec], anchor: Option<i64>, max: usize| {
                rows.iter()
                    .map(|m| shape(m, anchor, Some(max), true, Some(ANCHOR_TOOL_ARGS_MAX)))
                    .collect::<Vec<_>>()
            };
            let (bs, w, be) = match &view {
                Some(v) if !v.window.is_empty() => (
                    shp(&v.bookend_start, None, 1200),
                    shp(&v.window, anchor, 4000),
                    shp(&v.bookend_end, None, 1200),
                ),
                _ => (
                    shp(&msgs[..msgs.len().min(3)], None, 1200),
                    shp(&msgs[..msgs.len().min(5)], anchor, 4000),
                    shp(&msgs[msgs.len().saturating_sub(3)..], None, 1200),
                ),
            };
            let entry = discovery_entry(
                &root,
                vec![
                    ("session_id", tsid.clone().into()),
                    (
                        "when",
                        format_ts(meta.as_ref().and_then(|m| m.get("started_at"))).into(),
                    ),
                    (
                        "source",
                        meta.as_ref()
                            .and_then(|m| m.get("source"))
                            .cloned()
                            .unwrap_or_else(|| "unknown".into()),
                    ),
                    (
                        "model",
                        meta.as_ref()
                            .and_then(|m| m.get("model"))
                            .filter(|v| pyjson::truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| "unknown".into()),
                    ),
                    ("title", title.clone().into()),
                    ("matched_role", "session_title".into()),
                    ("match_message_id", anchor.map_or(Value::Null, Value::from)),
                    ("snippet", format!("Session title matched: {title}").into()),
                    ("bookend_start", bs.into()),
                    ("messages", w.into()),
                    ("bookend_end", be.into()),
                    (
                        "messages_before",
                        view.as_ref().map_or(0, |v| v.messages_before).into(),
                    ),
                    (
                        "messages_after",
                        view.as_ref()
                            .map_or_else(|| msgs.len().saturating_sub(5), |v| v.messages_after)
                            .into(),
                    ),
                    ("detail", "full".into()),
                ],
            );
            title_result = Some((entry, root));
        }
    }
    let raw = match search_rows(
        db,
        query,
        roles,
        DISCOVER_SCAN_LIMIT,
        sort,
        after,
        before,
        |q| q.exclude_sources = Some(HIDDEN_SOURCES.iter().map(|s| s.to_string()).collect()),
    ) {
        Ok(r) => r,
        Err(_) => return fail("Search failed"),
    };
    let mut raw = raw;
    raw.sort_by_key(|r| s(r, "source").is_some_and(|x| DEMOTED_SOURCES.contains(&x)));
    let relaxed_extra = |v: &mut Vec<(&str, Value)>| {
        if let Some(r) = relaxed_from {
            v.push(("relaxed_from", r.into()));
        }
    };
    if raw.is_empty() && title_result.is_none() {
        let mut extra = vec![("message", "No matching sessions found. FTS5 ANDs all terms by default — broaden with OR (`alpha OR beta`), exact-match with quoted phrases, exclude with NOT, or prefix-match with `deploy*`.".into())];
        relaxed_extra(&mut extra);
        return discover_payload(query, detail, vec![], extra);
    }
    let mut seen: Vec<(String, Option<Rec>)> = Vec::new();
    if let Some((_, root)) = &title_result {
        seen.push((root.clone(), None));
    }
    let mut hidden_rows = 0usize;
    let mut hidden_sessions: BTreeMap<String, Value> = BTreeMap::new();
    let mut hidden_order: Vec<String> = Vec::new();
    for r in &raw {
        if seen.len() as i64 >= limit {
            break;
        }
        let raw_sid = s(r, "session_id").unwrap_or_default().to_owned();
        let resolved = db.lineage(&raw_sid);
        if excluded.contains(&raw_sid) || excluded.contains(&resolved) {
            continue;
        }
        let compacted_hit = r
            .get("id")
            .and_then(Value::as_i64)
            .is_some_and(|m| db.is_compacted(m));
        if current_root.as_deref() == Some(resolved.as_str())
            && !(db.left_live_context(&raw_sid) || compacted_hit)
        {
            if a.current.as_deref() != Some(raw_sid.as_str()) && !is_search_echo(db, r) {
                hidden_rows += 1;
                if !hidden_sessions.contains_key(&raw_sid) {
                    let m = db.meta(&raw_sid);
                    hidden_sessions.insert(
                        raw_sid.clone(),
                        json!({"session_id": raw_sid, "end_reason": m.as_ref().and_then(|m| m.get("end_reason")).cloned().unwrap_or(Value::Null),
                               "last_activity": format_ts(m.as_ref().and_then(|m| m.get("last_activity_at")))}),
                    );
                    hidden_order.push(raw_sid.clone());
                }
            }
            continue;
        }
        if a.current.as_deref() == Some(raw_sid.as_str()) && !compacted_hit {
            continue;
        }
        if !seen.iter().any(|(k, _)| *k == resolved) {
            if is_search_echo(db, r) {
                continue;
            }
            seen.push((resolved, Some(r.clone())));
        }
    }
    if seen.is_empty()
        && title_result.is_none()
        && hidden_rows == 0
        && relaxed_from.is_none()
        && let Some(any) = hermes_state::search::or_relaxed_query(query)
    {
        return discover(
            db,
            a,
            &any,
            roles,
            limit,
            sort,
            detail,
            after,
            before,
            exclude,
            Some(query),
        );
    }
    let mut results: Vec<Rec> = title_result.map(|t| vec![t.0]).unwrap_or_default();
    for (root, hit) in &seen {
        let Some(hit) = hit else { continue };
        let d = if detail == "full" || results.is_empty() {
            "full"
        } else {
            "compact"
        };
        if let Some(e) = hydrate(db, root, hit, d) {
            results.push(e);
        }
    }
    for e in &mut results {
        let sid = e
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        e.insert(
            "link".into(),
            link(a.home, &sid, a.profile.as_deref()).into(),
        );
    }
    let mut extra = vec![("sessions_searched", seen.len().into())];
    if let Some(r) = relaxed_from {
        extra.push(("relaxed_from", r.into()));
        extra.push((
            "message",
            "No other session matched every term; showing sessions that match any term.".into(),
        ));
    }
    if hidden_rows > 0 {
        let sess: Vec<Value> = hidden_order
            .iter()
            .filter_map(|k| hidden_sessions.get(k).cloned())
            .collect();
        let n = sess.len();
        extra.push((
            "hidden_same_lineage",
            json!({"count": hidden_rows, "sessions": sess, "note": format!("{hidden_rows} matching message(s) in {n} same-lineage session(s) were hidden because they are still treated as live context (unended). This can be a gateway session whose end-write was lost. To read one anyway, pass only its session_id: session_search(session_id=...).")}),
        ));
    }
    extra.push(("link_hint", format!("When referring the user to a session, write its `link` value verbatim inline mid-sentence (it renders as a titled link) — never as markdown, in backticks, on its own line, or next to the title/id/date. To read more around a compact result, scroll: session_search(session_id=..., around_message_id=match_message_id). {RESUME_HINT}").into()));
    discover_payload(
        query,
        detail,
        results.into_iter().map(Value::Object).collect(),
        extra,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_session(
    db: &Db,
    a: &Args,
    sid: &str,
    query: &str,
    roles: Option<&[String]>,
    limit: i64,
    sort: Option<&str>,
    detail: &str,
    after: Option<i64>,
    before: Option<i64>,
) -> String {
    if db.meta(sid).is_none() {
        return read_scoped(db, a, sid);
    }
    let scope = db
        .store
        .get_compression_lineage(sid)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![sid.to_owned()]);
    let own_sid = a.current.clone().filter(|c| scope.contains(c));
    let mut hits: Vec<Rec> = Vec::new();
    if let Some(own) = &own_sid {
        match search_rows(db, query, roles, limit, sort, after, before, |q| {
            q.compacted_in_session = Some(own.clone())
        }) {
            Ok(r) => hits = r,
            Err(_) => return fail("Search failed"),
        }
    }
    let others: Vec<String> = scope
        .iter()
        .filter(|x| Some(*x) != own_sid.as_ref())
        .cloned()
        .collect();
    let mut raw: Vec<Rec> = Vec::new();
    if !others.is_empty() && (hits.len() as i64) < limit {
        match search_rows(
            db,
            query,
            roles,
            DISCOVER_SCAN_LIMIT,
            sort,
            after,
            before,
            |q| q.session_ids = Some(others.clone()),
        ) {
            Ok(r) => raw = r,
            Err(_) => return fail("Search failed"),
        }
        let mut seen: HashSet<i64> = hits
            .iter()
            .chain(&raw)
            .filter_map(|r| r.get("id").and_then(Value::as_i64))
            .collect();
        for o in &others {
            for r in search_rows(db, query, roles, limit, sort, after, before, |q| {
                q.compacted_in_session = Some(o.clone())
            })
            .unwrap_or_default()
            {
                if let Some(id) = r.get("id").and_then(Value::as_i64)
                    && seen.insert(id)
                {
                    raw.push(r);
                }
            }
        }
        if let Some(o) = sort {
            let key = |h: &Rec| {
                (
                    h.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
                    h.get("id").and_then(Value::as_i64).unwrap_or(0),
                )
            };
            raw.sort_by(|x, y| {
                key(x)
                    .partial_cmp(&key(y))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            if o == "newest" {
                raw.reverse();
            }
        }
    }
    let mut live_skipped = 0;
    for r in raw {
        if hits.len() as i64 >= limit {
            break;
        }
        if let Some(cur) = &a.current {
            let st = r
                .get("id")
                .and_then(Value::as_i64)
                .and_then(|m| db.storage_state(m));
            if db.anchor_in_live(st.as_ref(), s(&r, "session_id").unwrap_or_default(), cur) {
                live_skipped += 1;
                continue;
            }
        }
        hits.push(r);
    }
    let mut results: Vec<Value> = Vec::new();
    for (i, r) in hits.iter().enumerate() {
        if let Some(mut e) = hydrate(
            db,
            &scope[0],
            r,
            if detail == "full" || i == 0 {
                "full"
            } else {
                "compact"
            },
        ) {
            let esid = e
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            e.insert(
                "link".into(),
                link(a.home, &esid, a.profile.as_deref()).into(),
            );
            results.push(Value::Object(e));
        }
    }
    let mut extra: Vec<(&str, Value)> = vec![("session_id", sid.into())];
    if results.is_empty() {
        extra.push((
            "message",
            if live_skipped > 0 {
                "Matches exist only in your active context; nothing earlier in this session matched."
            } else {
                "No matching messages in this session. FTS5 ANDs all terms by default — broaden with OR (`alpha OR beta`) or prefix-match with `deploy*`."
            }
            .into(),
        ));
    }
    extra.push(("link_hint", "Results are matching messages inside this session. To read around one, scroll: session_search(session_id=<result session_id>, around_message_id=match_message_id).".into()));
    discover_payload(query, detail, results, extra)
}

/// Another profile's store, read-only (`_resolve_profile_db`).
fn open_profile(home: &Path, profile: &str) -> Result<Option<(Store, PathBuf)>, String> {
    let name = profile.trim().to_lowercase();
    if name.is_empty() {
        return Ok(None);
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("invalid profile name '{name}'"));
    }
    let root = profile_root(home);
    let dir = if name == "default" {
        root
    } else {
        root.join("profiles").join(&name)
    };
    if dir == home {
        return Ok(None);
    }
    if !dir.is_dir() {
        return Err(format!("profile '{name}' does not exist"));
    }
    let store = Store::open(
        dir.join("state.db"),
        OpenOptions {
            read_only: true,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(Some((store, dir)))
}

fn run(ctx: &ToolCtx, store: &Store, args: &Map<String, Value>) -> String {
    let mut session_id = args
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut profile = args
        .get("profile")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|p| !p.trim().is_empty());
    if let Some(sid) = session_id.clone()
        && let Some((p, id)) = sid.split_once('/')
        && !id.is_empty()
    {
        session_id = Some(id.to_owned());
        if !p.is_empty() && profile.is_none() {
            profile = Some(p.to_owned());
        }
    }
    let mut current = (!ctx.session_id.is_empty()).then(|| ctx.session_id.clone());
    let other = match profile.as_deref().map(|p| open_profile(&ctx.home, p)) {
        Some(Err(e)) => {
            return fail(&format!(
                "profile '{}': {e}",
                profile.as_deref().unwrap_or_default()
            ));
        }
        Some(Ok(o)) => o,
        None => None,
    };
    if other.is_some() {
        current = None;
    }
    let db = Db {
        store: other.as_ref().map_or(store, |o| &o.0),
    };
    let a = Args {
        home: &ctx.home,
        current,
        profile,
    };
    let sid = session_id
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let has_query = !query.trim().is_empty();
    if !sid.is_empty() {
        if let Some(around) = args.get("around_message_id").filter(|v| !v.is_null()) {
            return scroll(&db, &a, &sid, around, args.get("window"));
        }
        if !has_query {
            return read_scoped(&db, &a, &sid);
        }
    }
    let limit = clamp(
        args.get("limit").filter(|v| !v.is_null()),
        if has_query { 3 } else { 10 },
        1,
        10,
    );
    if !has_query {
        return browse(&db, &a, limit);
    }
    let (after, before) = match (
        parse_bound(args.get("after")),
        parse_bound(args.get("before")),
    ) {
        (Ok(x), Ok(y)) => (x, y),
        (Err(e), _) | (_, Err(e)) => return fail(&e),
    };
    let sort = args
        .get("sort")
        .and_then(Value::as_str)
        .map(|x| x.trim().to_lowercase())
        .filter(|x| x == "newest" || x == "oldest");
    let roles: Option<Vec<String>> = args
        .get("role_filter")
        .and_then(Value::as_str)
        .map(|r| {
            r.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());
    let detail = if args
        .get("detail")
        .and_then(Value::as_str)
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("full"))
    {
        "full"
    } else {
        "adaptive"
    };
    if !sid.is_empty() {
        return search_session(
            &db,
            &a,
            &sid,
            query.trim(),
            roles.as_deref(),
            limit,
            sort.as_deref(),
            detail,
            after,
            before,
        );
    }
    let exclude: Vec<String> = {
        let items: Vec<Value> = match args.get("exclude_session_ids") {
            Some(Value::String(x)) => vec![x.clone().into()],
            Some(Value::Array(l)) => l.clone(),
            _ => vec![],
        };
        let mut out: Vec<String> = Vec::new();
        for i in items {
            let x = i.as_str().map(str::trim).unwrap_or_default().to_owned();
            if !x.is_empty() && !out.contains(&x) {
                out.push(x);
            }
            if out.len() >= EXCLUDE_CAP {
                break;
            }
        }
        out
    };
    discover(
        &db,
        &a,
        query.trim(),
        roles.as_deref(),
        limit,
        sort.as_deref(),
        detail,
        after,
        before,
        &exclude,
        None,
    )
}

pub fn handle(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move {
        let args = args.as_object().cloned().unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            let store: Arc<Store> = match ctx.store.clone() {
                Some(s) => s,
                None => match Store::open(
                    ctx.home.join("state.db"),
                    OpenOptions {
                        read_only: true,
                        ..Default::default()
                    },
                ) {
                    Ok(s) => Arc::new(s),
                    Err(_) => return fail("Session database is not available."),
                },
            };
            run(&ctx, &store, &args)
        })
        .await
        .map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_bounds() {
        assert_eq!(
            parse_bound(Some(&json!("2026-07-01"))).unwrap(),
            Some(1_782_864_000)
        );
        assert!(parse_bound(Some(&json!("7d"))).unwrap().unwrap() < chrono::Utc::now().timestamp());
        assert!(
            parse_bound(Some(&json!("yesterday")))
                .unwrap_err()
                .starts_with("invalid time bound: 'yesterday'")
        );
        assert!(
            in_window(Some(10), Some(5), Some(11))
                && !in_window(None, Some(1), None)
                && in_window(None, None, None)
        );
    }

    #[test]
    fn shape_caps_and_redacts() {
        let mut m = Map::new();
        m.insert("id".into(), 7.into());
        m.insert("role".into(), "tool".into());
        m.insert("content".into(), "x".repeat(30).into());
        m.insert("timestamp".into(), 1.0.into());
        let v = shape(&m, None, Some(10), true, None);
        assert_eq!(v["content_truncated"], true);
        assert_eq!(v["original_content_chars"], 30);
        assert!(v["content"].as_str().unwrap().ends_with('…'));
        assert_eq!(
            redact_value(&json!("data:image/png;base64,AAAA")),
            json!("[inline data omitted]")
        );
    }

    #[test]
    fn links() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("profiles").join("work");
        assert_eq!(link(&p, "abc", None), "@session:work/abc");
        assert_eq!(link(d.path(), "abc", Some("x")), "@session:x/abc");
    }
}
