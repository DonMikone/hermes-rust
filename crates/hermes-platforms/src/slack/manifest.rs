//! Slack app manifest: native slash list (upstream `hermes_cli/commands_platforms.py`
//! `slack_native_slashes` / `slack_app_manifest`) and the full manifest
//! (`hermes_cli/slack_cli.py::_build_full_manifest`).

use serde_json::{Value, json};
use std::path::PathBuf;

/// An app manifest accepts up to 50 slash commands.
const MAX_SLASH_COMMANDS: usize = 50;
const NAME_LIMIT: usize = 32;
/// Slack built-ins apps cannot register.
const RESERVED: &[&str] = &[
    "me",
    "status",
    "away",
    "dnd",
    "shrug",
    "remind",
    "msg",
    "feed",
    "who",
    "collapse",
    "expand",
    "leave",
    "join",
    "open",
    "search",
    "topic",
    "mute",
    "pro",
    "shortcuts",
];
/// Commands reachable on Slack only as `/hermes <command>` (upstream `_SLACK_VIA_HERMES_ONLY`).
const VIA_HERMES_ONLY: &[&str] = &[
    "billing",
    "moa",
    "debug",
    "init",
    "version",
    "diff",
    "update",
    "refine",
    "review",
    "pause",
    "whoami",
    "platforms",
    "insights",
    "login",
    "discard",
    "autoprune",
];
/// `request_url` is schema-required but ignored in Socket Mode.
const REQUEST_URL: &str = "https://hermes-agent.local/slack/commands";

/// Upstream `_sanitize_slack_name`: lowercase, keep `[a-z0-9_-]`, strip edge `-_`, clamp to 32.
fn sanitize_name(raw: &str) -> String {
    let s: String = raw
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .collect();
    s.trim_matches(|c| c == '-' || c == '_')
        .chars()
        .take(NAME_LIMIT)
        .collect()
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Upstream `slack_native_slashes`: `(name, description, usage)` triples, `/hermes` first, then
/// `cmds` in order, skipping reserved/`/hermes`-only/duplicate names, capped at 50.
pub fn native_slashes(
    cmds: &[(&str, &str, &str)],
    hermes_desc: &str,
) -> Vec<(String, String, String)> {
    let mut entries = vec![(
        "hermes".to_string(),
        hermes_desc.to_string(),
        "[subcommand] [args]".to_string(),
    )];
    for (name, desc, hint) in cmds {
        let n = sanitize_name(name);
        if n.is_empty()
            || entries.iter().any(|(e, _, _)| *e == n)
            || RESERVED.contains(&n.as_str())
            || VIA_HERMES_ONLY.contains(&n.as_str())
            || entries.len() >= MAX_SLASH_COMMANDS
        {
            continue;
        }
        entries.push((n, clip(desc, 140), clip(hint, 100)));
    }
    entries
}

/// Messaging experience of the manifest (`--no-assistant` / `--agent-view`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Assistant,
    Agent,
    None,
}

/// Inputs of [`build_manifest`]; `home`/`lang` select the locale for slash descriptions.
#[derive(Debug, Clone)]
pub struct ManifestOpts {
    pub home: PathBuf,
    pub lang: String,
    pub name: String,
    pub description: String,
    pub mode: Mode,
    pub long_description: Option<String>,
}

impl Default for ManifestOpts {
    fn default() -> Self {
        Self {
            home: PathBuf::new(),
            lang: "en".into(),
            name: "Hermes".into(),
            description: "Your Hermes agent on Slack".into(),
            mode: Mode::Assistant,
            long_description: None,
        }
    }
}

/// Upstream `slack_app_manifest()["features"]["slash_commands"]` over the gateway commands.
pub fn slash_commands(home: &std::path::Path, lang: &str) -> Value {
    let t = |k: &str, a: &[(&str, &str)]| hermes_core::i18n::t(home, lang, k, a);
    let slashes = native_slashes(
        hermes_gateway::runner::GATEWAY_COMMANDS,
        &t("slash.hermes.description", &[]),
    );
    Value::Array(
        slashes
            .into_iter()
            .map(|(name, desc, usage)| {
                let desc = if desc.is_empty() {
                    t("slash.shared.plugin_default_desc", &[("name", &name)])
                } else {
                    desc
                };
                let mut e = json!({"command": format!("/{name}"), "description": desc,
                    "should_escape": false, "url": REQUEST_URL});
                if !usage.is_empty() {
                    e["usage_hint"] = json!(usage);
                }
                e
            })
            .collect(),
    )
}

/// Upstream `_build_full_manifest`.
pub fn build_manifest(o: &ManifestOpts) -> Value {
    let mut features = json!({
        "app_home": {
            "home_tab_enabled": false,
            "messages_tab_enabled": true,
            "messages_tab_read_only_enabled": false},
        "bot_user": {"display_name": clip(&o.name, 80), "always_online": true},
        "slash_commands": slash_commands(&o.home, &o.lang)});
    let mut scopes = vec![
        "app_mentions:read",
        "channels:history",
        "channels:read",
        "chat:write",
        "commands",
        "files:read",
        "files:write",
        "groups:history",
        "groups:read",
        "im:history",
        "im:read",
        "im:write",
        "mpim:history",
        "mpim:read",
        "reactions:read",
        "users:read",
    ];
    let mut events = vec![
        "app_mention",
        "message.channels",
        "message.groups",
        "message.im",
        "message.mpim",
        "reaction_added",
        "reaction_removed",
    ];
    match o.mode {
        Mode::Assistant => {
            features["assistant_view"] =
                json!({"assistant_description": "Chat with Hermes in threads and DMs."});
            scopes.push("assistant:write");
            events.extend([
                "assistant_thread_context_changed",
                "assistant_thread_started",
            ]);
        }
        Mode::Agent => {
            features["agent_view"] =
                json!({"agent_description": "Chat with Hermes in Slack Messages."});
            scopes.push("assistant:write");
            events.extend(["app_context_changed", "app_home_opened"]);
        }
        Mode::None => {}
    }
    scopes.sort_unstable();
    events.sort_unstable();
    let desc = if o.description.is_empty() {
        "Your Hermes agent on Slack"
    } else {
        &o.description
    };
    let mut display = json!({
        "name": clip(&o.name, 35),
        "description": clip(desc, 140),
        "background_color": "#1a1a2e"});
    if let Some(l) = &o.long_description {
        display["long_description"] = json!(l);
    }
    json!({
        "_metadata": {"major_version": 1, "minor_version": 1},
        "display_information": display,
        "features": features,
        "oauth_config": {"scopes": {"bot": scopes}},
        "settings": {
            "event_subscriptions": {"bot_events": events},
            "interactivity": {"is_enabled": true},
            "org_deploy_enabled": false,
            "socket_mode_enabled": true,
            "token_rotation_enabled": false}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slashes_skip_reserved_and_hermes_only_and_cap() {
        let s = native_slashes(hermes_gateway::runner::GATEWAY_COMMANDS, "d");
        assert_eq!(s[0].0, "hermes");
        assert!(s.len() <= MAX_SLASH_COMMANDS);
        for bad in ["status", "version", "whoami", "insights"] {
            assert!(s.iter().all(|(n, _, _)| n != bad), "{bad}");
        }
        let many: Vec<(String, String, String)> = (0..80)
            .map(|i| (format!("--Cmd_{i}!"), "x".repeat(200), "y".repeat(200)))
            .collect();
        let refs: Vec<(&str, &str, &str)> = many
            .iter()
            .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
            .collect();
        let s = native_slashes(&refs, "d");
        assert_eq!(s.len(), 50);
        assert_eq!(s[1], ("cmd_0".into(), "x".repeat(140), "y".repeat(100)));
    }

    #[test]
    fn modes_shape_scopes_and_events() {
        let m = |mode| {
            build_manifest(&ManifestOpts {
                mode,
                ..Default::default()
            })
        };
        let has = |v: &Value, ptr: &str, s: &str| {
            v.pointer(ptr)
                .unwrap()
                .as_array()
                .unwrap()
                .contains(&json!(s))
        };
        let agent = m(Mode::Agent);
        assert!(agent["features"]["agent_view"].is_object());
        assert!(has(
            &agent,
            "/settings/event_subscriptions/bot_events",
            "app_context_changed"
        ));
        assert!(has(
            &agent,
            "/settings/event_subscriptions/bot_events",
            "app_home_opened"
        ));
        let none = m(Mode::None);
        assert!(!has(&none, "/oauth_config/scopes/bot", "assistant:write"));
        assert!(none["features"].get("assistant_view").is_none());
        let def = m(Mode::Assistant);
        assert!(has(&def, "/oauth_config/scopes/bot", "assistant:write"));
        assert_eq!(def["features"]["slash_commands"][0]["command"], "/hermes");
        assert_eq!(def["settings"]["socket_mode_enabled"], true);
    }
}
