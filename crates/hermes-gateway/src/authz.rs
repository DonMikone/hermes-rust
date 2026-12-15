//! Who may use the bot (upstream `gateway/authz_mixin.py::_is_user_authorized` and
//! `_get_unauthorized_dm_behavior`).

use crate::config::GatewayConfig;
use crate::pairing::PairingStore;
use crate::session::SessionSource;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

fn platform_env(platform: &str, suffix: &str) -> String {
    format!("{}_{suffix}", platform.to_uppercase())
}

fn group_user_env(platform: &str) -> Option<&'static str> {
    (platform == "telegram").then_some("TELEGRAM_GROUP_ALLOWED_USERS")
}

fn group_chat_env(platform: &str) -> Option<&'static str> {
    (platform == "telegram").then_some("TELEGRAM_GROUP_ALLOWED_CHATS")
}

fn truthy(gw: &GatewayConfig, key: &str) -> bool {
    gw.env_var(key)
        .is_some_and(|v| matches!(v.trim().to_lowercase().as_str(), "true" | "1" | "yes"))
}

/// Allowlist from a YAML list, a JSON list literal string or a comma-separated scalar.
pub fn coerce_allow_set(raw: &str) -> HashSet<String> {
    let t = raw.trim();
    if t.starts_with('[')
        && let Ok(Value::Array(a)) = serde_json::from_str::<Value>(t)
    {
        return a
            .iter()
            .map(|v| match v {
                Value::String(s) => s.trim().to_string(),
                other => other.to_string(),
            })
            .filter(|s| !s.is_empty())
            .collect();
    }
    t.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn value_allow_set(v: &Value) -> HashSet<String> {
    match v {
        Value::Array(a) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| x.to_string())
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Value::String(s) => coerce_allow_set(s),
        Value::Number(n) => HashSet::from([n.to_string()]),
        _ => HashSet::new(),
    }
}

fn allows(set: &HashSet<String>, id: &str) -> bool {
    set.contains("*") || set.contains(id)
}

/// Whether `src`'s sender may use the bot.
pub fn is_user_authorized(home: &Path, gw: &GatewayConfig, src: &SessionSource) -> bool {
    if src.platform == "webhook" || src.platform == "local" {
        return true;
    }
    let ct = src.chat_type.trim().to_lowercase();
    let is_group = matches!(ct.as_str(), "group" | "forum" | "channel");
    let is_group_or_forum = matches!(ct.as_str(), "group" | "forum");
    let extra = gw.platforms.get(&src.platform).map(|p| &p.extra);
    if is_group && !src.chat_id.is_empty() {
        if let Some(env) = group_chat_env(&src.platform)
            && gw
                .env_var(env)
                .is_some_and(|v| allows(&coerce_allow_set(&v), &src.chat_id))
        {
            return true;
        }
        if let Some(v) = extra.and_then(|e| e.get("group_allowed_chats"))
            && allows(&value_allow_set(v), &src.chat_id)
        {
            return true;
        }
    }
    if src.is_bot {
        let mode = gw
            .env_var(&platform_env(&src.platform, "ALLOW_BOTS"))
            .or_else(|| {
                extra
                    .and_then(|e| e.get("allow_bots"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "none".into());
        if matches!(mode.trim().to_lowercase().as_str(), "mentions" | "all") {
            return true;
        }
    }
    let Some(user_id) = src.user_id.as_deref().filter(|u| !u.is_empty()) else {
        return false;
    };
    if truthy(gw, &platform_env(&src.platform, "ALLOW_ALL_USERS")) {
        return true;
    }
    if src.role_authorized {
        return true;
    }
    if let Ok(store) = PairingStore::open(home)
        && store.is_approved(&src.platform, user_id)
    {
        return true;
    }
    let platform_list = gw
        .env_var(&platform_env(&src.platform, "ALLOWED_USERS"))
        .unwrap_or_default();
    let group_env = |env: Option<&str>| {
        env.filter(|_| is_group_or_forum)
            .and_then(|e| gw.env_var(e))
            .unwrap_or_default()
    };
    let group_users = group_env(group_user_env(&src.platform));
    let group_chats = group_env(group_chat_env(&src.platform));
    let global = gw.env_var("GATEWAY_ALLOWED_USERS").unwrap_or_default();
    if platform_list.is_empty()
        && group_users.is_empty()
        && group_chats.is_empty()
        && global.is_empty()
    {
        if let Some(v) = extra.and_then(|e| e.get("allow_from").or_else(|| e.get("allowed_users")))
            && allows(&value_allow_set(v), user_id)
        {
            return true;
        }
        return truthy(gw, "GATEWAY_ALLOW_ALL_USERS");
    }
    if is_group_or_forum && !src.chat_id.is_empty() {
        if !group_chats.is_empty() && allows(&coerce_allow_set(&group_chats), &src.chat_id) {
            return true;
        }
        // Legacy: "-"-prefixed TELEGRAM_GROUP_ALLOWED_USERS values are chat ids.
        if src.platform == "telegram"
            && group_users
                .split(',')
                .map(str::trim)
                .any(|v| v.starts_with('-') && v == src.chat_id)
        {
            return true;
        }
    }
    let mut ids = coerce_allow_set(&platform_list);
    ids.extend(coerce_allow_set(&group_users));
    ids.extend(coerce_allow_set(&global));
    ids.contains("*")
        || ids.contains(user_id)
        || src.user_id_alt.as_deref().is_some_and(|a| ids.contains(a))
}

/// `pair` | `ignore` | `decline` for unauthorized DMs on `platform`.
pub fn unauthorized_dm_behavior(gw: &GatewayConfig, platform: &str) -> String {
    let extra = gw.platforms.get(platform).map(|p| &p.extra);
    if let Some(b) = extra
        .and_then(|e| e.get("unauthorized_dm_behavior"))
        .and_then(Value::as_str)
    {
        let b = b.trim().to_lowercase();
        if crate::config::UNAUTHORIZED_DM_BEHAVIORS.contains(&b.as_str()) {
            return b;
        }
    }
    if platform == "email" {
        return "ignore".into();
    }
    if gw.unauthorized_dm_behavior != "pair" {
        return gw.unauthorized_dm_behavior.clone();
    }
    match extra
        .and_then(|e| e.get("dm_policy"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .as_deref()
    {
        Some("pairing") => return "pair".into(),
        Some("allowlist" | "disabled") => return "ignore".into(),
        _ => {}
    }
    let mut keys = vec!["GATEWAY_ALLOWED_USERS".to_string()];
    if matches!(platform, "telegram" | "discord" | "mattermost" | "slack") {
        keys.push(platform_env(platform, "ALLOWED_USERS"));
        keys.extend(group_user_env(platform).map(String::from));
        keys.extend(group_chat_env(platform).map(String::from));
    }
    if keys
        .iter()
        .any(|k| gw.env_var(k).is_some_and(|v| !v.trim().is_empty()))
    {
        return "ignore".into();
    }
    "pair".into()
}

/// An unauthorized DM must still reach the gateway (pairing code or one-time decline).
pub fn should_pass_unauthorized_dm_for_pairing(gw: &GatewayConfig, src: &SessionSource) -> bool {
    src.chat_type == "dm" && unauthorized_dm_behavior(gw, &src.platform) != "ignore"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gw(env: &[(&str, &str)]) -> GatewayConfig {
        let mut g = GatewayConfig::new(Path::new("/nonexistent"));
        for (k, v) in env {
            g.env.insert((*k).into(), (*v).into());
        }
        g
    }

    fn dm(user: &str) -> SessionSource {
        SessionSource {
            platform: "telegram".into(),
            chat_id: user.into(),
            chat_type: "dm".into(),
            user_id: Some(user.into()),
            ..Default::default()
        }
    }

    // upstream tests/gateway/test_unauthorized_dm*.py, test_pairing_authz
    #[test]
    fn allowlist_order() {
        let tmp = tempfile::tempdir().unwrap();
        let h = tmp.path();
        assert!(!is_user_authorized(h, &gw(&[]), &dm("1")), "default deny");
        assert!(is_user_authorized(
            h,
            &gw(&[("GATEWAY_ALLOW_ALL_USERS", "true")]),
            &dm("1")
        ));
        assert!(is_user_authorized(
            h,
            &gw(&[("TELEGRAM_ALLOWED_USERS", "1, 2")]),
            &dm("2")
        ));
        assert!(!is_user_authorized(
            h,
            &gw(&[("TELEGRAM_ALLOWED_USERS", "1")]),
            &dm("3")
        ));
        assert!(is_user_authorized(
            h,
            &gw(&[("GATEWAY_ALLOWED_USERS", "*")]),
            &dm("3")
        ));
        assert!(is_user_authorized(
            h,
            &gw(&[("TELEGRAM_ALLOW_ALL_USERS", "yes")]),
            &dm("3")
        ));
        let mut grp = dm("9");
        grp.chat_type = "group".into();
        grp.chat_id = "-100".into();
        assert!(is_user_authorized(
            h,
            &gw(&[("TELEGRAM_GROUP_ALLOWED_CHATS", "-100")]),
            &grp
        ));
        assert!(
            !is_user_authorized(h, &gw(&[("TELEGRAM_GROUP_ALLOWED_USERS", "9")]), &dm("9")),
            "group list is group-scoped"
        );
        assert!(is_user_authorized(
            h,
            &gw(&[("TELEGRAM_GROUP_ALLOWED_USERS", "9")]),
            &grp
        ));
        let store = PairingStore::open(h).unwrap();
        let code = store.generate_code("telegram", "77", "x").unwrap().unwrap();
        store.approve_code("telegram", &code).unwrap();
        assert!(
            is_user_authorized(h, &gw(&[("TELEGRAM_ALLOWED_USERS", "1")]), &dm("77")),
            "pairing is a union"
        );
    }

    #[test]
    fn dm_behavior_defaults_to_ignore_once_an_allowlist_exists() {
        assert_eq!(unauthorized_dm_behavior(&gw(&[]), "telegram"), "pair");
        assert_eq!(
            unauthorized_dm_behavior(&gw(&[("TELEGRAM_ALLOWED_USERS", "1")]), "telegram"),
            "ignore"
        );
        assert_eq!(
            unauthorized_dm_behavior(&gw(&[("MATTERMOST_ALLOWED_USERS", "u1")]), "mattermost"),
            "ignore"
        );
        assert_eq!(
            unauthorized_dm_behavior(&gw(&[("SLACK_ALLOWED_USERS", "U1")]), "slack"),
            "ignore"
        );
        let mut g = gw(&[("TELEGRAM_ALLOWED_USERS", "1")]);
        g.platforms
            .entry("telegram".into())
            .or_default()
            .extra
            .insert("unauthorized_dm_behavior".into(), "decline".into());
        assert_eq!(unauthorized_dm_behavior(&g, "telegram"), "decline");
        assert!(should_pass_unauthorized_dm_for_pairing(&g, &dm("5")));
        assert!(!should_pass_unauthorized_dm_for_pairing(
            &gw(&[("GATEWAY_ALLOWED_USERS", "1")]),
            &dm("5")
        ));
    }
}
