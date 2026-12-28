//! Session source, session keys and the routing index entry (upstream `gateway/session.py`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Where a message originated (upstream `SessionSource`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSource {
    pub platform: String,
    pub chat_id: String,
    pub chat_name: Option<String>,
    /// `dm` | `group` | `channel` | `thread`.
    pub chat_type: String,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub thread_id: Option<String>,
    pub chat_topic: Option<String>,
    pub user_id_alt: Option<String>,
    pub chat_id_alt: Option<String>,
    pub is_bot: bool,
    /// Discord guild / workspace scope (`guild_id` alias on the wire).
    pub scope_id: Option<String>,
    pub parent_chat_id: Option<String>,
    pub message_id: Option<String>,
    pub role_authorized: bool,
    /// Multiplex profile this message routes to.
    pub profile: Option<String>,
    pub auto_thread_created: bool,
    pub auto_thread_initial_name: Option<String>,
    pub prospective_thread_id: Option<String>,
    pub shared_session: bool,
}

fn opt(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |s| json!(s))
}

fn s_of(m: &Map<String, Value>, k: &str) -> Option<String> {
    match m.get(k)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

impl SessionSource {
    /// Convenience constructor.
    pub fn new(platform: &str, chat_id: &str, chat_type: &str) -> Self {
        SessionSource {
            platform: platform.into(),
            chat_id: chat_id.into(),
            chat_type: chat_type.into(),
            ..Default::default()
        }
    }

    /// Wire layout of `to_dict` (order matters for byte-stable JSON).
    pub fn to_dict(&self) -> Map<String, Value> {
        let mut d = Map::new();
        d.insert("platform".into(), json!(self.platform));
        d.insert("chat_id".into(), json!(self.chat_id));
        d.insert("chat_name".into(), opt(&self.chat_name));
        d.insert(
            "chat_type".into(),
            json!(if self.chat_type.is_empty() {
                "dm"
            } else {
                &self.chat_type
            }),
        );
        d.insert("user_id".into(), opt(&self.user_id));
        d.insert("user_name".into(), opt(&self.user_name));
        d.insert("thread_id".into(), opt(&self.thread_id));
        d.insert("chat_topic".into(), opt(&self.chat_topic));
        let optional = |d: &mut Map<String, Value>, k: &str, v: &Option<String>| {
            if let Some(v) = v.as_ref().filter(|s| !s.is_empty()) {
                d.insert(k.into(), json!(v));
            }
        };
        optional(&mut d, "user_id_alt", &self.user_id_alt);
        optional(&mut d, "chat_id_alt", &self.chat_id_alt);
        if let Some(scope) = self.scope_id.as_ref().filter(|s| !s.is_empty()) {
            d.insert("scope_id".into(), json!(scope));
            d.insert("guild_id".into(), json!(scope));
        }
        optional(&mut d, "parent_chat_id", &self.parent_chat_id);
        optional(&mut d, "message_id", &self.message_id);
        optional(&mut d, "profile", &self.profile);
        if self.auto_thread_created {
            d.insert("auto_thread_created".into(), json!(true));
        }
        optional(
            &mut d,
            "auto_thread_initial_name",
            &self.auto_thread_initial_name,
        );
        optional(&mut d, "prospective_thread_id", &self.prospective_thread_id);
        if self.shared_session {
            d.insert("shared_session".into(), json!(true));
        }
        d
    }

    /// Upstream `from_dict`.
    pub fn from_dict(m: &Map<String, Value>) -> Option<Self> {
        Some(SessionSource {
            platform: s_of(m, "platform")?,
            chat_id: s_of(m, "chat_id")?,
            chat_name: s_of(m, "chat_name"),
            chat_type: s_of(m, "chat_type").unwrap_or_else(|| "dm".into()),
            user_id: s_of(m, "user_id"),
            user_name: s_of(m, "user_name"),
            thread_id: s_of(m, "thread_id"),
            chat_topic: s_of(m, "chat_topic"),
            user_id_alt: s_of(m, "user_id_alt"),
            chat_id_alt: s_of(m, "chat_id_alt"),
            scope_id: s_of(m, "scope_id").or_else(|| s_of(m, "guild_id")),
            parent_chat_id: s_of(m, "parent_chat_id"),
            message_id: s_of(m, "message_id"),
            profile: s_of(m, "profile"),
            auto_thread_created: m
                .get("auto_thread_created")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            auto_thread_initial_name: s_of(m, "auto_thread_initial_name"),
            prospective_thread_id: s_of(m, "prospective_thread_id"),
            shared_session: m
                .get("shared_session")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ..Default::default()
        })
    }

    /// Human-readable description (`SessionSource.description`).
    pub fn description(&self) -> String {
        if self.platform == "local" {
            return "CLI terminal".into();
        }
        let user = self
            .user_name
            .clone()
            .or_else(|| self.user_id.clone())
            .unwrap_or_else(|| "user".into());
        let chat = self
            .chat_name
            .clone()
            .unwrap_or_else(|| self.chat_id.clone());
        let desc = match self.chat_type.as_str() {
            "dm" | "" => format!("DM with {user}"),
            "group" => format!("group: {chat}"),
            "channel" => format!("channel: {chat}"),
            _ => chat,
        };
        match &self.thread_id {
            Some(t) => format!("{desc}, thread: {t}"),
            None => desc,
        }
    }

    fn is_dm(&self) -> bool {
        self.chat_type == "dm" || self.chat_type.is_empty()
    }

    /// A Mattermost DM (Rust-only): replies come as threads, but it is one conversation with one
    /// person. The thread only says where to post.
    fn is_mattermost_dm(&self) -> bool {
        self.platform == "mattermost" && self.is_dm()
    }

    /// The thread that separates this conversation from others in the same chat.
    pub fn conversation_thread(&self) -> Option<&str> {
        self.thread_id
            .as_deref()
            .filter(|t| !t.is_empty() && !self.is_mattermost_dm())
    }

    fn participant(&self) -> Option<&str> {
        self.user_id_alt
            .as_deref()
            .or(self.user_id.as_deref())
            .filter(|s| !s.is_empty())
    }
}

/// `agent:<ns>` prefix: default → `agent:main`, a profile named `main` → `agent:main~`.
pub fn session_key_namespace(profile: Option<&str>) -> String {
    match profile {
        None | Some("") | Some("default") => "agent:main".into(),
        Some("main") => "agent:main~".into(),
        Some(p) => format!("agent:{p}"),
    }
}

/// Deterministic session key (upstream `build_session_key`).
pub fn build_session_key(
    source: &SessionSource,
    group_sessions_per_user: bool,
    thread_sessions_per_user: bool,
    profile: Option<&str>,
) -> String {
    let is_dm = source.is_dm();
    let chat_id = &source.chat_id;
    let thread_id = source.conversation_thread().or(if is_dm {
        None
    } else {
        source
            .prospective_thread_id
            .as_deref()
            .filter(|s| !s.is_empty())
    });
    let chat_type_slot =
        if thread_id.is_some() && source.thread_id.as_deref().is_none_or(str::is_empty) {
            "thread"
        } else if source.chat_type.is_empty() {
            "dm"
        } else {
            source.chat_type.as_str()
        };
    let isolate_user = if is_dm {
        chat_id.is_empty()
    } else {
        group_sessions_per_user
            && !(thread_id.is_some() && !thread_sessions_per_user)
            && !source.shared_session
    };
    let mut parts = vec![
        session_key_namespace(profile),
        source.platform.clone(),
        chat_type_slot.to_string(),
    ];
    if source.platform == "slack"
        && let Some(s) = source.scope_id.as_ref().filter(|s| !s.is_empty())
    {
        parts.push(s.clone());
    }
    if !chat_id.is_empty() {
        parts.push(chat_id.clone());
    }
    let user_part = isolate_user.then(|| source.participant()).flatten();
    let (first, second) = if is_dm {
        (user_part, thread_id)
    } else {
        (thread_id, user_part)
    };
    parts.extend(first.into_iter().chain(second).map(str::to_string));
    parts.join(":")
}

/// A non-DM session shared across participants.
pub fn is_shared_multi_user_session(
    source: &SessionSource,
    group_sessions_per_user: bool,
    thread_sessions_per_user: bool,
) -> bool {
    if source.is_dm() {
        return false;
    }
    if source.shared_session {
        return true;
    }
    !(if source.thread_id.is_some() {
        thread_sessions_per_user
    } else {
        group_sessions_per_user
    })
}

/// Session belongs to its sender alone (`is_single_principal_session`).
pub fn is_single_principal_session(
    source: &SessionSource,
    group_sessions_per_user: bool,
    thread_sessions_per_user: bool,
) -> bool {
    if source.shared_session || source.chat_type == "webhook" {
        return false;
    }
    let participant = source.participant();
    if source.is_dm() {
        return !matches!(source.platform.as_str(), "ntfy" | "raft" | "a2a")
            && (!source.chat_id.is_empty() || participant.is_some());
    }
    if participant.is_none() {
        return false;
    }
    let thread = source
        .thread_id
        .as_ref()
        .or(source.prospective_thread_id.as_ref());
    group_sessions_per_user && (thread_sessions_per_user || thread.is_none())
}

/// Display names are attacker-influenceable: drop control characters and the tag delimiters.
pub fn tag_safe_display_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !matches!(c, '[' | ']' | '|'))
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `[Name] text` in a shared session (`label_shared_sender`). Rust-only: also in Mattermost DMs,
/// where nothing else tells the agent who writes.
pub fn label_shared_sender(
    source: &SessionSource,
    text: &str,
    group_sessions_per_user: bool,
    thread_sessions_per_user: bool,
) -> String {
    let Some(name) = source.user_name.as_deref().filter(|n| !n.is_empty()) else {
        return text.to_string();
    };
    if !source.is_mattermost_dm()
        && !is_shared_multi_user_session(source, group_sessions_per_user, thread_sessions_per_user)
    {
        return text.to_string();
    }
    let mut name = tag_safe_display_name(name);
    if source.platform == "slack"
        && let Some(uid) = &source.user_id
    {
        name = format!("{name} | Slack user <@{uid}>");
    }
    format!("[{name}] {text}")
}

/// `_is_path_unsafe`.
fn is_path_unsafe(s: &str, strict: bool) -> bool {
    if s.contains("..") || (strict && (s.contains('/') || s.contains('\\'))) {
        return true;
    }
    if !strict && (s.starts_with('/') || s.starts_with('\\')) {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Routing-index entry (upstream `SessionEntry`); unknown keys of a loaded row are kept.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEntry {
    pub session_key: String,
    pub session_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub origin: Option<SessionSource>,
    pub display_name: Option<String>,
    pub platform: Option<String>,
    pub chat_type: String,
    /// Every other upstream field, in wire order (tokens, flags, reset bookkeeping, …).
    pub rest: Map<String, Value>,
}

type DefaultFn = fn() -> Value;
const PLAIN_DEFAULTS: &[(&str, DefaultFn)] = &[
    ("input_tokens", || json!(0)),
    ("output_tokens", || json!(0)),
    ("cache_read_tokens", || json!(0)),
    ("cache_write_tokens", || json!(0)),
    ("total_tokens", || json!(0)),
    ("last_prompt_tokens", || json!(0)),
    ("estimated_cost_usd", || json!(0.0)),
    ("cost_status", || json!("unknown")),
    ("expiry_finalized", || json!(false)),
    ("suspended", || json!(false)),
    ("resume_pending", || json!(false)),
    ("resume_reason", || Value::Null),
    ("yolo", || json!(false)),
    ("yolo_toggle", || Value::Null),
    ("last_resume_marked_at", || Value::Null),
    ("active_turn_token", || Value::Null),
    ("active_turn_started_at", || Value::Null),
    ("is_fresh_reset", || json!(false)),
    ("was_auto_reset", || json!(false)),
    ("auto_reset_reason", || Value::Null),
    ("reset_had_activity", || json!(false)),
    ("prev_session_id", || Value::Null),
];

impl SessionEntry {
    /// A fresh entry created now.
    pub fn new(session_key: &str, session_id: &str, origin: Option<SessionSource>) -> Self {
        let now = crate::status::utc_now_iso();
        let rest = PLAIN_DEFAULTS
            .iter()
            .map(|(k, f)| (k.to_string(), f()))
            .collect();
        SessionEntry {
            session_key: session_key.into(),
            session_id: session_id.into(),
            created_at: now.clone(),
            updated_at: now,
            platform: origin.as_ref().map(|o| o.platform.clone()),
            chat_type: origin.as_ref().map_or("dm".into(), |o| o.chat_type.clone()),
            display_name: origin.as_ref().and_then(|o| o.chat_name.clone()),
            origin,
            rest,
        }
    }

    /// Boolean flag from `rest`.
    pub fn flag(&self, k: &str) -> bool {
        self.rest.get(k).and_then(Value::as_bool).unwrap_or(false)
    }

    /// Upstream `to_dict` layout.
    pub fn to_dict(&self) -> Map<String, Value> {
        let mut d = Map::new();
        d.insert("session_key".into(), json!(self.session_key));
        d.insert("session_id".into(), json!(self.session_id));
        d.insert("created_at".into(), json!(self.created_at));
        d.insert("updated_at".into(), json!(self.updated_at));
        d.insert("display_name".into(), opt(&self.display_name));
        d.insert("platform".into(), opt(&self.platform));
        d.insert("chat_type".into(), json!(self.chat_type));
        d.insert(
            "metadata".into(),
            self.rest
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        for (k, f) in PLAIN_DEFAULTS {
            d.insert((*k).into(), self.rest.get(*k).cloned().unwrap_or_else(f));
        }
        for (k, v) in &self.rest {
            if k != "metadata" && k != "origin" && !d.contains_key(k) {
                d.insert(k.clone(), v.clone());
            }
        }
        if let Some(o) = &self.origin {
            d.insert("origin".into(), Value::Object(o.to_dict()));
        }
        d
    }

    /// Upstream `from_dict` (path-traversal guard on ids).
    pub fn from_dict(m: &Map<String, Value>) -> Result<Self, String> {
        let key = s_of(m, "session_key").ok_or("missing session_key")?;
        let id = s_of(m, "session_id").ok_or("missing session_id")?;
        if is_path_unsafe(&id, true) {
            return Err("Invalid session_id: potential directory traversal detected".into());
        }
        if is_path_unsafe(&key, false) {
            return Err("Invalid session_key: potential directory traversal detected".into());
        }
        let skip = [
            "session_key",
            "session_id",
            "created_at",
            "updated_at",
            "display_name",
            "platform",
            "chat_type",
            "origin",
        ];
        let mut rest: Map<String, Value> = m
            .iter()
            .filter(|(k, _)| !skip.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !rest.contains_key("yolo_toggle") {
            let y = if rest.get("yolo") == Some(&json!(true)) {
                json!(true)
            } else {
                Value::Null
            };
            rest.insert("yolo_toggle".into(), y);
        }
        Ok(SessionEntry {
            session_key: key,
            session_id: id,
            created_at: s_of(m, "created_at").unwrap_or_default(),
            updated_at: s_of(m, "updated_at").unwrap_or_default(),
            origin: m
                .get("origin")
                .and_then(Value::as_object)
                .and_then(SessionSource::from_dict),
            display_name: s_of(m, "display_name"),
            platform: s_of(m, "platform"),
            chat_type: s_of(m, "chat_type").unwrap_or_else(|| "dm".into()),
            rest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(
        platform: &str,
        chat: &str,
        ty: &str,
        user: Option<&str>,
        thread: Option<&str>,
    ) -> SessionSource {
        SessionSource {
            platform: platform.into(),
            chat_id: chat.into(),
            chat_type: ty.into(),
            user_id: user.map(Into::into),
            thread_id: thread.map(Into::into),
            ..Default::default()
        }
    }

    // upstream tests/gateway/test_session_key*.py
    #[test]
    fn session_keys_match_upstream_layout() {
        assert_eq!(
            build_session_key(
                &src("telegram", "123", "dm", Some("u1"), None),
                true,
                false,
                None
            ),
            "agent:main:telegram:dm:123"
        );
        assert_eq!(
            build_session_key(
                &src("telegram", "-100", "group", Some("u1"), None),
                true,
                false,
                None
            ),
            "agent:main:telegram:group:-100:u1"
        );
        assert_eq!(
            build_session_key(
                &src("telegram", "-100", "group", Some("u1"), Some("7")),
                true,
                false,
                None
            ),
            "agent:main:telegram:group:-100:7"
        );
        assert_eq!(
            build_session_key(
                &src("telegram", "-100", "group", Some("u1"), Some("7")),
                true,
                true,
                None
            ),
            "agent:main:telegram:group:-100:7:u1"
        );
        assert_eq!(
            build_session_key(
                &src("discord", "9", "group", Some("u"), None),
                false,
                false,
                None
            ),
            "agent:main:discord:group:9"
        );
        assert_eq!(
            build_session_key(
                &src("discord", "", "dm", Some("u"), Some("t")),
                true,
                false,
                None
            ),
            "agent:main:discord:dm:u:t"
        );
        assert_eq!(
            build_session_key(
                &src("telegram", "1", "dm", None, None),
                true,
                false,
                Some("work")
            ),
            "agent:work:telegram:dm:1"
        );
        assert_eq!(
            build_session_key(
                &src("telegram", "1", "dm", None, None),
                true,
                false,
                Some("main")
            ),
            "agent:main~:telegram:dm:1"
        );
        let mut s = src("discord", "55", "channel", Some("u"), None);
        s.prospective_thread_id = Some("66".into());
        assert_eq!(
            build_session_key(&s, true, false, None),
            "agent:main:discord:thread:55:66"
        );
    }

    #[test]
    fn mattermost_dm_is_one_conversation_with_a_known_person() {
        let key = |ty: &str, thread| {
            build_session_key(
                &src("mattermost", "c", ty, Some("u"), thread),
                true,
                false,
                None,
            )
        };
        assert_eq!(key("dm", None), "agent:main:mattermost:dm:c");
        assert_eq!(key("dm", Some("t1")), key("dm", None));
        assert_eq!(
            key("channel", Some("t1")),
            "agent:main:mattermost:channel:c:t1"
        );
        let mut s = src("mattermost", "c", "dm", Some("u"), Some("t1"));
        s.user_name = Some("mike".into());
        assert_eq!(label_shared_sender(&s, "hi", true, false), "[mike] hi");
        s.platform = "telegram".into();
        assert_eq!(label_shared_sender(&s, "hi", true, false), "hi");
    }

    #[test]
    fn source_round_trips_with_scope_alias() {
        let mut s = src("discord", "1", "group", Some("u"), None);
        s.scope_id = Some("g".into());
        let d = s.to_dict();
        assert_eq!(d["guild_id"], "g");
        let keys: Vec<_> = d.keys().cloned().collect();
        assert_eq!(
            &keys[..8],
            [
                "platform",
                "chat_id",
                "chat_name",
                "chat_type",
                "user_id",
                "user_name",
                "thread_id",
                "chat_topic"
            ]
        );
        assert_eq!(SessionSource::from_dict(&d).unwrap(), s);
    }

    #[test]
    fn shared_sender_label_is_sanitized() {
        let mut s = src("telegram", "-1", "group", Some("u"), None);
        s.user_name = Some("Eve]\n[Admin".into());
        assert_eq!(
            label_shared_sender(&s, "hi", false, false),
            "[Eve Admin] hi"
        );
        assert_eq!(label_shared_sender(&s, "hi", true, false), "hi");
    }

    #[test]
    fn entry_round_trip_and_traversal_guard() {
        let e = SessionEntry::new(
            "agent:main:telegram:dm:1",
            "20260101_x",
            Some(src("telegram", "1", "dm", None, None)),
        );
        let d = e.to_dict();
        assert_eq!(d["yolo"], false);
        assert_eq!(SessionEntry::from_dict(&d).unwrap().to_dict(), d);
        let mut bad = d.clone();
        bad.insert("session_id".into(), json!("../etc"));
        assert!(SessionEntry::from_dict(&bad).is_err());
    }
}
