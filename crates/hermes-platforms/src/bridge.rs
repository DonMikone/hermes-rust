//! `apply_yaml_config_fn` hooks: translate top-level `telegram:` / `discord:` / `mattermost:` /
//! `slack:` config keys into the env overlay (`TELEGRAM_*` / `DISCORD_*` / …) and seeded `extra` (telegram `adapter.py:6575`,
//! discord `adapter.py:6914`). Env entries are setdefault on the gateway side.

use hermes_gateway::config::{Bridged, YamlBridge};
use serde_json::{Map, Value};

/// Python `str(value)` with lists comma-joined (`yaml_env_setter`).
fn bridged(v: &Value) -> String {
    match v {
        Value::Array(a) => a
            .iter()
            .map(hermes_core::pyjson::py_str)
            .collect::<Vec<_>>()
            .join(","),
        other => hermes_core::pyjson::py_str(other),
    }
}

fn set_env(out: &mut Bridged, name: &str, v: &Value) {
    if !v.is_null() {
        out.env.push((name.to_string(), bridged(v)));
    }
}

fn set_env_str(out: &mut Bridged, name: &str, v: String) {
    out.env.push((name.to_string(), v));
}

fn lower(v: &Value) -> String {
    hermes_core::pyjson::py_str(v).to_lowercase()
}

/// Telegram bridge (`_apply_yaml_config`).
pub fn telegram(yaml: &Map<String, Value>, tg: &Map<String, Value>) -> Bridged {
    let mut out = Bridged::default();
    let seed = |out: &mut Bridged, k: &str, v: &Value| {
        out.extra.entry(k.to_string()).or_insert_with(|| v.clone());
    };
    for k in ["disable_topic_auto_rename", "dm_topic_auto_transfer"] {
        if let Some(v) = tg.get(k) {
            seed(&mut out, k, v);
        }
    }
    if let Some(rm) = tg
        .get("require_mention")
        .or_else(|| yaml.get("require_mention"))
        .filter(|v| !v.is_null())
    {
        set_env_str(&mut out, "TELEGRAM_REQUIRE_MENTION", lower(rm));
    }
    if let Some(p) = tg.get("mention_patterns") {
        set_env_str(
            &mut out,
            "TELEGRAM_MENTION_PATTERNS",
            hermes_core::pyjson::dumps(p, hermes_core::pyjson::Style::DEFAULT),
        );
    }
    for (k, env) in [
        ("exclusive_bot_mentions", "TELEGRAM_EXCLUSIVE_BOT_MENTIONS"),
        ("allow_bots", "TELEGRAM_ALLOW_BOTS"),
        ("bots_require_mention", "TELEGRAM_BOTS_REQUIRE_MENTION"),
        ("guest_mode", "TELEGRAM_GUEST_MODE"),
        (
            "observe_unmentioned_group_messages",
            "TELEGRAM_OBSERVE_UNMENTIONED_GROUP_MESSAGES",
        ),
    ] {
        if let Some(v) = tg.get(k) {
            seed(&mut out, k, v);
            set_env_str(&mut out, env, lower(v));
        }
    }
    for (k, env, seed_extra) in [
        ("free_response_chats", "TELEGRAM_FREE_RESPONSE_CHATS", true),
        (
            "free_response_topics",
            "TELEGRAM_FREE_RESPONSE_TOPICS",
            false,
        ),
        ("allowed_chats", "TELEGRAM_ALLOWED_CHATS", false),
        ("allowed_topics", "TELEGRAM_ALLOWED_TOPICS", false),
        ("ignored_threads", "TELEGRAM_IGNORED_THREADS", true),
    ] {
        if let Some(v) = tg.get(k).filter(|v| !v.is_null()) {
            if seed_extra {
                seed(&mut out, k, v);
            }
            set_env(&mut out, env, v);
        }
    }
    if let Some(v) = tg.get("reactions") {
        seed(&mut out, "reactions", v);
        set_env_str(&mut out, "TELEGRAM_REACTIONS", lower(v));
    }
    if let Some(v) = tg.get("proxy_url") {
        let s = hermes_core::pyjson::py_str(v).trim().to_string();
        seed(&mut out, "proxy_url", &Value::String(s.clone()));
        set_env_str(&mut out, "TELEGRAM_PROXY", s);
    }
    let extra = tg
        .get("extra")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let rtm = if tg.contains_key("reply_to_mode") {
        tg.get("reply_to_mode")
    } else {
        extra.get("reply_to_mode")
    };
    if let Some(r) = rtm.filter(|v| !v.is_null()) {
        set_env_str(
            &mut out,
            "TELEGRAM_REPLY_TO_MODE",
            if *r == Value::Bool(false) {
                "off".into()
            } else {
                lower(r)
            },
        );
    }
    if let Some(v) = tg.get("allow_from") {
        set_env(&mut out, "TELEGRAM_ALLOWED_USERS", v);
    }
    let truthy = |v: Option<&Value>| v.filter(|v| hermes_core::config::truthy(v)).cloned();
    if let Some(v) =
        truthy(tg.get("group_allow_from")).or_else(|| extra.get("group_allow_from").cloned())
    {
        set_env(&mut out, "TELEGRAM_GROUP_ALLOWED_USERS", &v);
    }
    if let Some(v) =
        truthy(tg.get("group_allowed_chats")).or_else(|| extra.get("group_allowed_chats").cloned())
    {
        set_env(&mut out, "TELEGRAM_GROUP_ALLOWED_CHATS", &v);
    }
    for k in [
        "guest_mode",
        "disable_link_previews",
        "observe_unmentioned_group_messages",
        "free_response_topics",
    ] {
        if let Some(v) = tg.get(k) {
            seed(&mut out, k, v);
        }
    }
    const GENERIC: &[&str] = &[
        "reply_prefix",
        "reply_in_thread",
        "reply_to_mode",
        "unauthorized_dm_behavior",
        "notice_delivery",
        "require_mention",
        "channel_skill_bindings",
        "channel_prompts",
        "gateway_restart_notification",
        "allow_from",
        "allow_admin_from",
        "dm_policy",
        "group_policy",
    ];
    for (k, v) in &extra {
        if !GENERIC.contains(&k.as_str()) {
            seed(&mut out, k, v);
        }
    }
    out
}

/// Discord bridge (`_apply_yaml_config`).
pub fn discord(yaml: &Map<String, Value>, dc: &Map<String, Value>) -> Bridged {
    let mut out = Bridged::default();
    for (k, env) in [
        ("require_mention", "DISCORD_REQUIRE_MENTION"),
        ("thread_require_mention", "DISCORD_THREAD_REQUIRE_MENTION"),
        (
            "bots_require_inline_mention",
            "DISCORD_BOTS_REQUIRE_INLINE_MENTION",
        ),
    ] {
        if let Some(v) = dc.get(k) {
            out.extra.insert(k.into(), v.clone());
            set_env_str(&mut out, env, lower(v));
        }
    }
    let platform_extra = yaml
        .get("platforms")
        .and_then(|p| p.get("discord"))
        .and_then(|d| d.get("extra"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let gate = |out: &mut Bridged, k: &str, env: &str, from_extra: bool, lower_: bool| {
        let v = if dc.contains_key(k) {
            dc.get(k)
        } else if from_extra {
            platform_extra.get(k)
        } else {
            None
        };
        let Some(v) = v.filter(|v| !v.is_null()) else {
            return;
        };
        let text = if lower_ { lower(v) } else { bridged(v) };
        out.extra.insert(k.into(), Value::String(text.clone()));
        set_env_str(out, env, text);
    };
    gate(&mut out, "allow_from", "DISCORD_ALLOWED_USERS", true, false);
    gate(
        &mut out,
        "allowed_roles",
        "DISCORD_ALLOWED_ROLES",
        true,
        false,
    );
    gate(
        &mut out,
        "allow_all_users",
        "DISCORD_ALLOW_ALL_USERS",
        true,
        true,
    );
    gate(&mut out, "allow_bots", "DISCORD_ALLOW_BOTS", true, true);
    let am = if dc.contains_key("approval_mentions") {
        dc.get("approval_mentions")
    } else {
        platform_extra.get("approval_mentions")
    };
    if let Some(v) = am.filter(|v| !v.is_null()) {
        out.extra.insert("approval_mentions".into(), v.clone());
        set_env_str(&mut out, "DISCORD_APPROVAL_MENTIONS", lower(v));
    }
    gate(
        &mut out,
        "free_response_channels",
        "DISCORD_FREE_RESPONSE_CHANNELS",
        false,
        false,
    );
    for (k, env) in [
        ("auto_thread", "DISCORD_AUTO_THREAD"),
        (
            "free_response_auto_thread",
            "DISCORD_FREE_RESPONSE_AUTO_THREAD",
        ),
        ("reactions", "DISCORD_REACTIONS"),
    ] {
        if let Some(v) = dc.get(k) {
            out.extra.insert(k.into(), v.clone());
            set_env_str(&mut out, env, lower(v));
        }
    }
    if let Some(Value::Object(b)) = dc.get("missed_message_backfill") {
        out.extra
            .insert("missed_message_backfill".into(), Value::Object(b.clone()));
    }
    gate(
        &mut out,
        "ignored_channels",
        "DISCORD_IGNORED_CHANNELS",
        false,
        false,
    );
    gate(
        &mut out,
        "allowed_channels",
        "DISCORD_ALLOWED_CHANNELS",
        false,
        false,
    );
    gate(
        &mut out,
        "no_thread_channels",
        "DISCORD_NO_THREAD_CHANNELS",
        false,
        false,
    );
    if let Some(v) = dc.get("history_backfill") {
        out.extra.insert("history_backfill".into(), v.clone());
        set_env_str(&mut out, "DISCORD_HISTORY_BACKFILL", lower(v));
    }
    if let Some(v) = dc.get("history_backfill_limit").filter(|v| !v.is_null()) {
        out.extra.insert("history_backfill_limit".into(), v.clone());
        set_env_str(
            &mut out,
            "DISCORD_HISTORY_BACKFILL_LIMIT",
            hermes_core::pyjson::py_str(v),
        );
    }
    if let Some(Value::Object(am)) = dc.get("allow_mentions") {
        out.extra
            .insert("allow_mentions".into(), Value::Object(am.clone()));
        for k in ["everyone", "roles", "users", "replied_user"] {
            if let Some(v) = am.get(k) {
                set_env_str(
                    &mut out,
                    &format!("DISCORD_ALLOW_MENTION_{}", k.to_uppercase()),
                    lower(v),
                );
            }
        }
    }
    let extra = dc
        .get("extra")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let rtm = if dc.contains_key("reply_to_mode") {
        dc.get("reply_to_mode")
    } else {
        extra.get("reply_to_mode")
    };
    if let Some(r) = rtm.filter(|v| !v.is_null()) {
        set_env_str(
            &mut out,
            "DISCORD_REPLY_TO_MODE",
            if *r == Value::Bool(false) {
                "off".into()
            } else {
                lower(r)
            },
        );
    }
    let mut liveness = extra.clone();
    for (k, v) in dc {
        liveness.insert(k.clone(), v.clone());
    }
    for (primary, legacy, env) in [
        (
            "websocket_liveness_interval_seconds",
            Some("liveness_interval_seconds"),
            Some("HERMES_DISCORD_LIVENESS_INTERVAL_SECONDS"),
        ),
        (
            "websocket_liveness_failure_threshold",
            Some("liveness_failure_threshold"),
            Some("HERMES_DISCORD_LIVENESS_FAILURE_THRESHOLD"),
        ),
        ("websocket_heartbeat_ack_max_age_seconds", None, None),
        ("websocket_max_latency_seconds", None, None),
        ("websocket_event_max_silence_seconds", None, None),
    ] {
        let v = liveness.get(primary).filter(|v| !v.is_null()).or_else(|| {
            legacy
                .and_then(|l| liveness.get(l))
                .filter(|v| !v.is_null())
        });
        if let Some(v) = v.cloned() {
            if let Some(env) = env {
                set_env_str(&mut out, env, hermes_core::pyjson::py_str(&v));
            }
            out.extra.insert(primary.into(), v);
        }
    }
    out
}

/// Mattermost bridge (`_YAML_BRIDGE` via `apply_yaml_bridge`): `lower` applies when the key is
/// present, `csv` when it is not null; the original value is seeded into `extra`.
pub fn mattermost(_yaml: &Map<String, Value>, mm: &Map<String, Value>) -> Bridged {
    let mut out = Bridged::default();
    if let Some(v) = mm.get("require_mention") {
        out.extra.insert("require_mention".into(), v.clone());
        set_env_str(&mut out, "MATTERMOST_REQUIRE_MENTION", lower(v));
    }
    if let Some(v) = mm.get("thread_require_mention") {
        out.extra.insert("thread_require_mention".into(), v.clone());
        set_env_str(&mut out, "MATTERMOST_THREAD_REQUIRE_MENTION", lower(v));
    }
    for (k, env) in [
        (
            "free_response_channels",
            "MATTERMOST_FREE_RESPONSE_CHANNELS",
        ),
        ("allowed_channels", "MATTERMOST_ALLOWED_CHANNELS"),
    ] {
        if let Some(v) = mm.get(k).filter(|v| !v.is_null()) {
            out.extra.insert(k.into(), v.clone());
            set_env(&mut out, env, v);
        }
    }
    out
}

/// Slack bridge (`_YAML_BRIDGE` via `apply_yaml_bridge`, `adapter.py:7018`): `lower` applies when
/// the key is present, `csv` when it is not null, `str` when it is neither null nor empty; the
/// original value is seeded into `extra`. `reaction_triggers` / `reaction_trigger_target` are
/// bridged but unused (reaction triggers are not ported).
pub fn slack(_yaml: &Map<String, Value>, sl: &Map<String, Value>) -> Bridged {
    const SPEC: [(&str, &str, &str); 14] = [
        ("require_mention", "SLACK_REQUIRE_MENTION", "lower"),
        ("strict_mention", "SLACK_STRICT_MENTION", "lower"),
        (
            "ignore_other_user_mentions",
            "SLACK_IGNORE_OTHER_USER_MENTIONS",
            "lower",
        ),
        (
            "thread_require_mention",
            "SLACK_THREAD_REQUIRE_MENTION",
            "lower",
        ),
        ("allow_bots", "SLACK_ALLOW_BOTS", "lower"),
        (
            "thread_followup_silence",
            "SLACK_THREAD_FOLLOWUP_SILENCE",
            "lower",
        ),
        ("reactions", "SLACK_REACTIONS", "lower"),
        ("disable_dms", "SLACK_DISABLE_DMS", "lower"),
        (
            "free_response_channels",
            "SLACK_FREE_RESPONSE_CHANNELS",
            "csv",
        ),
        (
            "require_mention_channels",
            "SLACK_REQUIRE_MENTION_CHANNELS",
            "csv",
        ),
        ("reaction_triggers", "SLACK_REACTION_TRIGGERS", "csv"),
        (
            "reaction_trigger_target",
            "SLACK_REACTION_TRIGGER_TARGET",
            "str",
        ),
        ("allowed_channels", "SLACK_ALLOWED_CHANNELS", "csv"),
        ("ignored_channels", "SLACK_IGNORED_CHANNELS", "csv"),
    ];
    let mut out = Bridged::default();
    for (k, env, kind) in SPEC {
        let Some(v) = sl.get(k) else { continue };
        match kind {
            "lower" => set_env_str(&mut out, env, lower(v)),
            "str" if v.is_null() || v.as_str() == Some("") => continue,
            _ if v.is_null() => continue,
            _ => set_env(&mut out, env, v),
        }
        out.extra.insert(k.into(), v.clone());
    }
    out
}

/// Every platform's bridge, for `GatewayConfig::load`.
pub fn yaml_bridges() -> Vec<(&'static str, YamlBridge)> {
    vec![
        ("telegram", telegram as YamlBridge),
        ("discord", discord as YamlBridge),
        ("mattermost", mattermost as YamlBridge),
        ("slack", slack as YamlBridge),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn telegram_reply_to_mode_false_means_off_and_lists_join() {
        let b = telegram(
            &Map::new(),
            &obj(
                json!({"reply_to_mode": false, "allow_from": [1, "2"], "free_response_chats": ["-100"]}),
            ),
        );
        assert!(
            b.env
                .contains(&("TELEGRAM_REPLY_TO_MODE".into(), "off".into()))
        );
        assert!(
            b.env
                .contains(&("TELEGRAM_ALLOWED_USERS".into(), "1,2".into()))
        );
        assert_eq!(b.extra["free_response_chats"], json!(["-100"]));
    }

    #[test]
    fn discord_gates_read_platform_extra_and_lowercase_bools() {
        let yaml = obj(json!({"platforms": {"discord": {"extra": {"allow_bots": "Mentions"}}}}));
        let b = discord(
            &yaml,
            &obj(json!({"require_mention": false, "allowed_channels": [1, 2]})),
        );
        assert!(
            b.env
                .contains(&("DISCORD_REQUIRE_MENTION".into(), "false".into()))
        );
        assert!(
            b.env
                .contains(&("DISCORD_ALLOW_BOTS".into(), "mentions".into()))
        );
        assert!(
            b.env
                .contains(&("DISCORD_ALLOWED_CHANNELS".into(), "1,2".into()))
        );
        assert_eq!(b.extra["allowed_channels"], json!("1,2"));
    }

    #[test]
    fn mattermost_lowers_mention_joins_lists_and_skips_null() {
        let b = mattermost(
            &Map::new(),
            &obj(
                json!({"require_mention": false, "free_response_channels": ["a", "b"], "allowed_channels": null}),
            ),
        );
        assert_eq!(
            b.env,
            vec![
                ("MATTERMOST_REQUIRE_MENTION".into(), "false".into()),
                ("MATTERMOST_FREE_RESPONSE_CHANNELS".into(), "a,b".into()),
            ]
        );
        assert_eq!(b.extra["free_response_channels"], json!(["a", "b"]));
        assert!(!b.extra.contains_key("allowed_channels"));
    }

    #[test]
    fn slack_bridges_every_kind_and_skips_null_or_blank() {
        let b = slack(
            &Map::new(),
            &obj(json!({
                "require_mention": "False",
                "allow_bots": null,
                "free_response_channels": ["C1", "C2"],
                "ignored_channels": "*",
                "allowed_channels": null,
                "reaction_trigger_target": "",
                "reaction_triggers": ["eyes"],
            })),
        );
        assert_eq!(
            b.env,
            vec![
                ("SLACK_REQUIRE_MENTION".into(), "false".into()),
                ("SLACK_ALLOW_BOTS".into(), "none".into()),
                ("SLACK_FREE_RESPONSE_CHANNELS".into(), "C1,C2".into()),
                ("SLACK_REACTION_TRIGGERS".into(), "eyes".into()),
                ("SLACK_IGNORED_CHANNELS".into(), "*".into()),
            ]
        );
        assert_eq!(b.extra["free_response_channels"], json!(["C1", "C2"]));
        assert!(b.extra.contains_key("allow_bots"));
        assert!(!b.extra.contains_key("allowed_channels"));
        assert!(!b.extra.contains_key("reaction_trigger_target"));
    }
}
