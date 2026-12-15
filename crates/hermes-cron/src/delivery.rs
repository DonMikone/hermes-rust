//! Delivery target resolution (`cron/scheduler_delivery.py`): the `deliver` / `failure_deliver`
//! token grammar — `local`, `origin`, `all`, a bare platform (its home channel),
//! `platform:chat[:thread]`, `room:<id>[@profile]`, `bot-chat[:<profile>]` — resolved to concrete
//! `{platform, chat_id, thread_id, _resolved_from}` targets. Sending is the caller's hook.

use hermes_core::config::truthy;
use hermes_core::pyjson::py_str;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::jobs::text;
use crate::store::Job;

/// Home-target platforms in upstream priority order (`_HOME_TARGET_PRIORITY`).
pub const HOME_TARGET_PRIORITY: [&str; 16] = [
    "matrix",
    "telegram",
    "discord",
    "slack",
    "signal",
    "mattermost",
    "sms",
    "email",
    "dingtalk",
    "feishu",
    "wecom",
    "weixin",
    "bluebubbles",
    "qqbot",
    "whatsapp",
    "whatsapp_cloud",
];
/// Platforms a cron delivery can address in this port (`webhook` has no home channel).
pub const DELIVERY_PLATFORMS: [&str; 5] = ["telegram", "discord", "mattermost", "slack", "webhook"];
pub const BOT_CHAT_PLATFORM: &str = "bot-chat";
pub const ROOM_PLATFORM: &str = "room";
pub const INBOX_PLATFORM: &str = "inbox";
const NON_PUSH_ORIGIN_PLATFORMS: [&str; 1] = ["api_server"];

/// Where home channels come from: `<PLATFORM>_HOME_CHANNEL[_THREAD_ID]` env (operator
/// override wins), then `platforms.<p>.home_channel` in config.yaml.
pub trait HomeChannels: Send + Sync {
    /// Home chat id of `platform`, if configured.
    fn home_chat(&self, platform: &str) -> Option<String>;
    /// Home thread/topic id of `platform`, if any.
    fn home_thread(&self, platform: &str) -> Option<String>;
    /// Whether a local profile named `name` exists (bot-chat targets).
    fn profile_exists(&self, _name: &str) -> bool {
        false
    }
}

/// Env lookup used by [`ConfigHomes`].
pub type EnvLookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// [`HomeChannels`] from an env lookup and the effective config tree.
pub struct ConfigHomes {
    pub env: EnvLookup,
    pub config: Value,
    pub profiles: Vec<String>,
}

impl ConfigHomes {
    /// Process env + `<home>/config.yaml` + local profile names.
    pub fn load(home: &std::path::Path) -> Self {
        let config = hermes_core::config::Config::load(home)
            .map(|c| c.tree)
            .unwrap_or(Value::Null);
        let profiles = hermes_core::home::Resolver::process().list_profile_names();
        ConfigHomes {
            env: Box::new(|k| std::env::var(k).ok()),
            config,
            profiles,
        }
    }

    fn env_var(platform: &str) -> Option<&'static str> {
        match platform {
            "telegram" => Some("TELEGRAM_HOME_CHANNEL"),
            "discord" => Some("DISCORD_HOME_CHANNEL"),
            "mattermost" => Some("MATTERMOST_HOME_CHANNEL"),
            "slack" => Some("SLACK_HOME_CHANNEL"),
            _ => None,
        }
    }

    fn env(&self, k: &str, strip: bool) -> Option<String> {
        (self.env)(k)
            .map(|v| if strip { v.trim().to_owned() } else { v })
            .filter(|v| !v.is_empty())
    }

    fn config_home(&self, platform: &str, key: &str) -> Option<String> {
        let v = self
            .config
            .get("platforms")?
            .get(platform)?
            .get("home_channel")?
            .get(key)?;
        Some(py_str(v)).filter(|s| !s.is_empty() && s != "None")
    }
}

impl HomeChannels for ConfigHomes {
    fn home_chat(&self, platform: &str) -> Option<String> {
        Self::env_var(platform)
            .and_then(|v| self.env(v, false))
            .or_else(|| self.config_home(platform, "chat_id"))
    }

    fn home_thread(&self, platform: &str) -> Option<String> {
        if platform == "telegram"
            && let Some(t) = self.env("TELEGRAM_CRON_THREAD_ID", true)
        {
            return Some(t);
        }
        let var = Self::env_var(platform);
        if let Some(t) = var.and_then(|v| self.env(&format!("{v}_THREAD_ID"), true)) {
            return Some(t);
        }
        // Config thread only when the chat id also came from config.
        if var.and_then(|v| self.env(v, false)).is_none() {
            return self.config_home(platform, "thread_id");
        }
        None
    }

    fn profile_exists(&self, name: &str) -> bool {
        self.profiles.iter().any(|p| p == name)
    }
}

/// `_normalize_deliver_value`: canonical comma string, `local` when empty.
pub fn normalize_deliver_value(deliver: Option<&Value>) -> String {
    match deliver {
        None | Some(Value::Null) => "local".into(),
        Some(Value::String(s)) if s.is_empty() => "local".into(),
        Some(Value::Array(a)) => {
            let parts: Vec<String> = a
                .iter()
                .map(py_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                "local".into()
            } else {
                parts.join(",")
            }
        }
        Some(v) => py_str(v),
    }
}

/// `_delivery_lane_value`: `failure_deliver` for failure notices when set, else `deliver`.
pub fn delivery_lane_value(job: &Job, for_failure: bool) -> Option<&Value> {
    if for_failure
        && let Some(fd) = job
            .get("failure_deliver")
            .filter(|v| !py_str(v).trim().is_empty() && !v.is_null())
    {
        return Some(fd);
    }
    job.get("deliver")
}

/// `_resolve_origin`: a dict origin with platform + chat_id (non-push platforms excluded).
pub fn resolve_origin(job: &Job) -> Option<&Map<String, Value>> {
    let o = job.get("origin")?.as_object()?;
    if !o.get("platform").is_some_and(truthy) || !o.get("chat_id").is_some_and(truthy) {
        return None;
    }
    let p = py_str(&o["platform"]).to_lowercase();
    (!NON_PUSH_ORIGIN_PLATFORMS.contains(&p.as_str())).then_some(o)
}

fn target(
    platform: &str,
    chat: &str,
    thread: Option<String>,
    from: Option<&str>,
) -> Map<String, Value> {
    let mut t = Map::new();
    t.insert("platform".into(), json!(platform));
    t.insert("chat_id".into(), json!(chat));
    t.insert(
        "thread_id".into(),
        thread.map_or(Value::Null, Value::String),
    );
    if let Some(f) = from {
        t.insert("_resolved_from".into(), json!(f));
    }
    t
}

fn home_target(
    homes: &dyn HomeChannels,
    platform: &str,
    chat: &str,
    from: Option<&str>,
) -> Map<String, Value> {
    target(platform, chat, homes.home_thread(platform), from)
}

/// `_iter_home_target_platforms` restricted to this port's platforms.
fn home_platforms() -> impl Iterator<Item = &'static str> {
    HOME_TARGET_PRIORITY
        .into_iter()
        .filter(|p| DELIVERY_PLATFORMS.contains(p))
}

static NUMERIC_TARGET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(-?\d+)(?::(\d+))?\s*$").unwrap());
static NAMED_DM_TOPIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(\d+):([^:\s][^:]*?)\s*$").unwrap());
static TG_USERNAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@[A-Za-z0-9_]{4,32}$").unwrap());
static ROOM_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:-]*(?:@[A-Za-z0-9_-]+)?$").unwrap());
// Slack `send_targets.py`: thread form before bare conversation id; U ids and `<@U…>` mentions
// become `user:U…` (the adapter opens the DM); `@handle` needs `users.list` (not ported).
static SLACK_THREAD_TARGET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([CGD][A-Z0-9]{8,}):([^\s:]+)\s*$").unwrap());
static SLACK_TARGET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([CGD][A-Z0-9]{8,})\s*$").unwrap());
static SLACK_USER_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(U[A-Z0-9]{8,})\s*$").unwrap());
static SLACK_MENTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*<@(U[A-Z0-9]{8,})(?:\|[^>]+)?>\s*$").unwrap());
static SLACK_USER_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*@([A-Za-z0-9._-]{1,80})\s*$").unwrap());

/// `resolve_send_target(pass_unresolved_references=True)` for this port's platforms:
/// `(chat_id, thread_id)` or an error.
pub fn resolve_send_target(platform: &str, rest: &str) -> Result<(String, Option<String>), String> {
    let caps = |re: &Regex| {
        re.captures(rest)
            .map(|c| (c[1].to_owned(), c.get(2).map(|m| m.as_str().to_owned())))
    };
    match platform {
        "telegram" => Ok(caps(&NUMERIC_TARGET)
            .or_else(|| caps(&NAMED_DM_TOPIC))
            .or_else(|| {
                TG_USERNAME
                    .is_match(rest.trim())
                    .then(|| (rest.trim().to_owned(), None))
            })
            .unwrap_or_else(|| (rest.to_owned(), None))),
        "discord" => Ok(caps(&NUMERIC_TARGET).unwrap_or_else(|| (rest.to_owned(), None))),
        "slack" if SLACK_USER_NAME.is_match(rest) => Err(
            "Slack @handle targets are not supported in hermes-rs; use a user or channel ID".into(),
        ),
        "slack" => Ok(caps(&SLACK_THREAD_TARGET)
            .or_else(|| caps(&SLACK_TARGET))
            .or_else(|| {
                caps(&SLACK_USER_ID)
                    .or_else(|| caps(&SLACK_MENTION))
                    .map(|(u, _)| (format!("user:{u}"), None))
            })
            .unwrap_or_else(|| (rest.to_owned(), None))),
        // No target parser upstream: the raw reference goes to the adapter unchanged.
        "mattermost" | "webhook" => Ok((rest.to_owned(), None)),
        other => Err(format!("Unknown or unregistered plugin platform: {other}")),
    }
}

/// `_origin_thread_is_stale`: a Slack origin thread on the home chat is a creation artifact.
fn origin_thread_is_stale(origin: &Map<String, Value>, homes: &dyn HomeChannels) -> bool {
    if py_str(origin.get("platform").unwrap_or(&Value::Null)).to_lowercase() != "slack"
        || !origin.get("thread_id").is_some_and(truthy)
    {
        return false;
    }
    homes
        .home_chat("slack")
        .is_some_and(|h| py_str(&origin["chat_id"]) == h)
}

fn opt_text(v: Option<&Value>) -> Option<String> {
    v.filter(|v| !v.is_null()).map(py_str)
}

/// `_resolve_single_delivery_target`. `skipped` collects reportable resolution errors.
pub fn resolve_single(
    job: &Job,
    value: &str,
    from_broadcast: bool,
    homes: &dyn HomeChannels,
    skipped: &mut Vec<String>,
) -> Option<Map<String, Value>> {
    let origin = resolve_origin(job);
    if value == "local" {
        return None;
    }
    let lower = value.trim().to_lowercase();
    if lower == INBOX_PLATFORM {
        // ponytail: no Desktop Inbox surface in this port; `inbox` resolves like `origin`.
        return resolve_single(job, "origin", false, homes, skipped);
    }
    if lower.starts_with("room:") {
        let rest = value.trim()[5..].trim();
        if !ROOM_TOKEN.is_match(rest) {
            tracing::warn!(
                "Job '{}': malformed room delivery target (expected room:<room_id>[@<profile>])",
                text(job, "id")
            );
            return None;
        }
        return Some(target(ROOM_PLATFORM, rest, None, None));
    }
    if lower == BOT_CHAT_PLATFORM || lower.starts_with("bot-chat:") {
        let name = value
            .trim()
            .get(BOT_CHAT_PLATFORM.len() + 1..)
            .unwrap_or("")
            .trim();
        if name.is_empty() {
            return Some(target(BOT_CHAT_PLATFORM, "", None, None));
        }
        let canon = name.to_lowercase();
        if !homes.profile_exists(&canon) {
            tracing::warn!(
                "Job '{}': bot-chat delivery profile '{name}' not found on this machine — skipping target",
                text(job, "id")
            );
            return None;
        }
        return Some(target(BOT_CHAT_PLATFORM, &canon, None, None));
    }
    if value == "origin" {
        if let Some(o) = origin {
            let thread = if origin_thread_is_stale(o, homes) {
                homes.home_thread("slack")
            } else {
                opt_text(o.get("thread_id"))
            };
            return Some(target(
                &py_str(&o["platform"]),
                &py_str(&o["chat_id"]),
                thread,
                Some("origin"),
            ));
        }
        for p in home_platforms() {
            if let Some(chat) = homes.home_chat(p) {
                tracing::info!(
                    "Job '{}' has deliver=origin but no origin; falling back to {p} home channel",
                    crate::jobs::label(job)
                );
                return Some(home_target(homes, p, &chat, Some("origin_fallback")));
            }
        }
        return None;
    }
    if let Some((platform, rest)) = value.split_once(':') {
        let key = platform.to_lowercase();
        let (chat, mut thread) = match resolve_send_target(&key, rest) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("Invalid cron delivery target '{value}': {e}");
                skipped.push(format!("delivery target '{value}' skipped: {e}"));
                return None;
            }
        };
        if thread.is_none()
            && matches!(key.as_str(), "telegram" | "slack")
            && let Some(o) = origin
            && py_str(&o["platform"]).to_lowercase() == key
            && py_str(&o["chat_id"]) == chat
            && o.get("thread_id").is_some_and(truthy)
            && !origin_thread_is_stale(o, homes)
        {
            thread = opt_text(o.get("thread_id"));
        }
        return Some(target(platform, &chat, thread, Some("explicit")));
    }
    let provenance = (!from_broadcast).then_some("home");
    if let Some(o) = origin.filter(|o| py_str(&o["platform"]) == value) {
        if let Some(chat) = homes.home_chat(value) {
            return Some(home_target(homes, value, &chat, provenance));
        }
        return Some(target(
            value,
            &py_str(&o["chat_id"]),
            opt_text(o.get("thread_id")),
            None,
        ));
    }
    if !DELIVERY_PLATFORMS.contains(&lower.as_str()) {
        return None;
    }
    homes
        .home_chat(value)
        .map(|chat| home_target(homes, value, &chat, provenance))
}

fn rank(t: &Map<String, Value>) -> u8 {
    match t.get("_resolved_from").and_then(Value::as_str) {
        Some("origin") => 3,
        Some("origin_fallback" | "home") => 2,
        Some("explicit") => 1,
        _ => 0,
    }
}

/// `_resolve_delivery_targets`: every concrete target of the lane, deduplicated by
/// `(platform, chat_id, thread_id)` keeping the strongest mirror provenance.
pub fn resolve_targets(
    job: &Job,
    for_failure: bool,
    homes: &dyn HomeChannels,
    skipped: &mut Vec<String>,
) -> Vec<Map<String, Value>> {
    let deliver = normalize_deliver_value(delivery_lane_value(job, for_failure));
    if deliver == "local" {
        return Vec::new();
    }
    let mut out: Vec<Map<String, Value>> = Vec::new();
    for raw in deliver.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let broadcast = raw.eq_ignore_ascii_case("all");
        let parts: Vec<String> = if broadcast {
            home_platforms()
                .filter(|p| homes.home_chat(p).is_some())
                .map(str::to_owned)
                .collect()
        } else {
            vec![raw.to_owned()]
        };
        for part in parts {
            let Some(t) = resolve_single(job, &part, broadcast, homes, skipped) else {
                continue;
            };
            let key = |t: &Map<String, Value>| {
                (
                    py_str(&t["platform"]).to_lowercase(),
                    py_str(&t["chat_id"]),
                    t.get("thread_id").cloned().unwrap_or(Value::Null),
                )
            };
            match out.iter_mut().find(|k| key(k) == key(&t)) {
                None => out.push(t),
                Some(kept) => {
                    if rank(&t) > rank(kept) {
                        kept.insert("_resolved_from".into(), t["_resolved_from"].clone());
                    }
                }
            }
        }
    }
    out
}

/// `_origin_unresolved`: `deliver: origin` with nothing to deliver to (not a failure).
pub fn origin_unresolved(job: &Job, for_failure: bool, homes: &dyn HomeChannels) -> bool {
    let mut skipped = Vec::new();
    normalize_deliver_value(delivery_lane_value(job, for_failure)) == "origin"
        && resolve_targets(job, for_failure, homes, &mut skipped).is_empty()
        && skipped.is_empty()
}

/// `_cron_mirror_delivery_enabled`: per-job `attach_to_session`, else `cron.mirror_delivery`.
pub fn mirror_delivery_enabled(job: &Job, global: bool) -> bool {
    match job.get("attach_to_session") {
        Some(Value::Bool(b)) => *b,
        _ => global,
    }
}

/// `_target_mirror_eligible`: origin targets always; origin fallbacks and user-written bare
/// platforms (home) when mirroring is on; explicit targets only under `attach_to_session`.
pub fn target_mirror_eligible(job: &Job, t: &Map<String, Value>, global_mirror: bool) -> bool {
    let origin_match = resolve_origin(job).is_some_and(|o| {
        py_str(&o["platform"]).to_lowercase() == py_str(&t["platform"]).to_lowercase()
            && py_str(&o["chat_id"]) == py_str(&t["chat_id"])
            && o.get("thread_id")
                .filter(|v| !v.is_null())
                .is_none_or(|th| Some(py_str(th)) == opt_text(t.get("thread_id")))
    });
    if !mirror_delivery_enabled(job, global_mirror) {
        return false;
    }
    match t.get("_resolved_from").and_then(Value::as_str) {
        Some("origin" | "origin_fallback" | "home") => true,
        Some("explicit") => matches!(job.get("attach_to_session"), Some(Value::Bool(true))),
        _ => origin_match,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Homes(Vec<(&'static str, &'static str, Option<&'static str>)>);
    impl HomeChannels for Homes {
        fn home_chat(&self, p: &str) -> Option<String> {
            self.0.iter().find(|h| h.0 == p).map(|h| h.1.to_owned())
        }
        fn home_thread(&self, p: &str) -> Option<String> {
            self.0
                .iter()
                .find(|h| h.0 == p)
                .and_then(|h| h.2.map(str::to_owned))
        }
    }

    fn job(v: Value) -> Job {
        crate::schedule::obj(v)
    }

    #[test]
    fn origin_explicit_and_all() {
        let homes = Homes(vec![
            ("telegram", "100", Some("7")),
            ("discord", "200", None),
        ]);
        let mut sk = Vec::new();
        let j = job(
            json!({"id": "a", "deliver": "origin, all, telegram:-55:9, discord:200",
                           "origin": {"platform": "telegram", "chat_id": "-55", "thread_id": "3"}}),
        );
        let t = resolve_targets(&j, false, &homes, &mut sk);
        let got: Vec<(String, String, Value, Value)> = t
            .iter()
            .map(|t| {
                (
                    py_str(&t["platform"]),
                    py_str(&t["chat_id"]),
                    t["thread_id"].clone(),
                    t.get("_resolved_from").cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("telegram".into(), "-55".into(), json!("3"), json!("origin")),
                ("telegram".into(), "100".into(), json!("7"), Value::Null),
                (
                    "discord".into(),
                    "200".into(),
                    Value::Null,
                    json!("explicit")
                ),
                (
                    "telegram".into(),
                    "-55".into(),
                    json!("9"),
                    json!("explicit")
                ),
            ]
        );
        assert!(sk.is_empty());
    }

    #[test]
    fn explicit_chat_adopts_origin_topic_and_failure_lane() {
        let homes = Homes(vec![]);
        let mut sk = Vec::new();
        let j = job(
            json!({"id": "a", "deliver": "telegram:-55", "failure_deliver": "local",
                           "origin": {"platform": "telegram", "chat_id": "-55", "thread_id": "3"}}),
        );
        let t = resolve_targets(&j, false, &homes, &mut sk);
        assert_eq!(t[0]["thread_id"], json!("3"));
        assert!(resolve_targets(&j, true, &homes, &mut sk).is_empty());
        let none = job(json!({"id": "b", "deliver": "origin"}));
        assert!(origin_unresolved(&none, false, &homes));
        let bad = job(json!({"id": "c", "deliver": "matrix:!room"}));
        assert!(resolve_targets(&bad, false, &homes, &mut sk).is_empty());
        assert_eq!(
            sk,
            vec![
                "delivery target 'matrix:!room' skipped: Unknown or unregistered plugin platform: matrix"
            ]
        );
    }

    #[test]
    fn mattermost_home_and_raw_channel_target() {
        let homes = Homes(vec![("mattermost", "chanhome", None)]);
        let mut sk = Vec::new();
        let j = job(json!({"id": "m", "deliver": "mattermost, mattermost:abc123def"}));
        let t = resolve_targets(&j, false, &homes, &mut sk);
        let got: Vec<String> = t.iter().map(|t| py_str(&t["chat_id"])).collect();
        assert_eq!(got, ["chanhome", "abc123def"]);
        assert!(t.iter().all(|t| t["thread_id"].is_null()));
        assert!(sk.is_empty());
    }

    #[test]
    fn slack_send_target_forms() {
        let r = |s| resolve_send_target("slack", s);
        assert_eq!(r("C0123456789"), Ok(("C0123456789".into(), None)));
        assert_eq!(
            r(" C0123456789:1712345678.000100 "),
            Ok(("C0123456789".into(), Some("1712345678.000100".into())))
        );
        assert_eq!(r("U0123456789"), Ok(("user:U0123456789".into(), None)));
        assert_eq!(
            r("<@U0123456789|mike>"),
            Ok(("user:U0123456789".into(), None))
        );
        assert!(r("@mike").unwrap_err().contains("@handle"));
        assert_eq!(r("general"), Ok(("general".into(), None)));
    }

    #[test]
    fn deliver_value_normalization() {
        assert_eq!(
            normalize_deliver_value(Some(&json!(["telegram", " discord "]))),
            "telegram,discord"
        );
        assert_eq!(normalize_deliver_value(Some(&json!([]))), "local");
        assert_eq!(normalize_deliver_value(None), "local");
    }
}
