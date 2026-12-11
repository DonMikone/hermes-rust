//! Multi-profile hosting (`gateway.multiplex_profiles`): which profiles one owner serves
//! (`hermes_cli/profiles.py::profiles_to_serve`), sender → profile routes
//! (`gateway/profile_routing.py`) and the per-profile homes a source resolves to
//! (`gateway/run_profile_home.py`).

use crate::session::SessionSource;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// `GATEWAY_MULTIPLEX_PROFILES` (recognized token) > `gateway.multiplex_profiles` > off.
pub fn multiplex_enabled(cfg: &hermes_core::Config) -> bool {
    let token = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "y" => Some(true),
        "0" | "false" | "no" | "off" | "n" => Some(false),
        _ => None,
    };
    if let Some(v) = std::env::var("GATEWAY_MULTIPLEX_PROFILES")
        .ok()
        .as_deref()
        .and_then(token)
    {
        return v;
    }
    match cfg.get("gateway.multiplex_profiles") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => token(s).unwrap_or(false),
        _ => false,
    }
}

/// `profile_is_standalone`: a named profile opted out with `gateway.standalone: true`.
pub fn profile_is_standalone(home: &Path) -> bool {
    hermes_core::Config::load(home)
        .ok()
        .is_some_and(|c| matches!(c.get("gateway.standalone"), Some(Value::Bool(true))))
}

/// `profile_is_parked`: `<home>/gateway.parked` exists (`hermes -p X gateway stop`).
pub fn profile_is_parked(home: &Path) -> bool {
    home.join("gateway.parked").exists()
}

/// `profiles_to_serve(multiplex)`: the launch profile alone, or default + every live named
/// profile that is neither standalone nor parked.
pub fn profiles_to_serve(
    launch_name: &str,
    launch_home: &Path,
    default_root: &Path,
    multiplex: bool,
) -> Vec<(String, PathBuf)> {
    if !multiplex {
        return vec![(launch_name.to_string(), launch_home.to_path_buf())];
    }
    let mut serve = vec![("default".to_string(), default_root.to_path_buf())];
    if let Ok(rd) = std::fs::read_dir(default_root.join("profiles")) {
        let mut named: Vec<(String, PathBuf)> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && hermes_core::home::named_profile_is_live(p))
            .filter(|p| !profile_is_standalone(p) && !profile_is_parked(p))
            .filter_map(|p| Some((p.file_name()?.to_str()?.to_string(), p)))
            .collect();
        named.sort();
        serve.extend(named);
    }
    serve
}

/// One `gateway.profile_routes` rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileRoute {
    pub name: String,
    pub platform: String,
    pub profile: String,
    pub guild_id: Option<String>,
    pub chat_id: Option<String>,
    pub thread_id: Option<String>,
    pub user_id: Option<String>,
    pub enabled: bool,
    /// `None` = the default profile's bot.
    pub bot_profile: Option<String>,
}

fn bot_profile_key(name: Option<&str>) -> Option<String> {
    let n = name.unwrap_or("").trim();
    (!n.is_empty() && n != "default").then(|| n.to_string())
}

impl ProfileRoute {
    /// user_id 16, thread_id 8, chat_id 4, guild_id 2.
    pub fn specificity(&self) -> u32 {
        2 * u32::from(self.guild_id.is_some())
            + 4 * u32::from(self.chat_id.is_some())
            + 8 * u32::from(self.thread_id.is_some())
            + 16 * u32::from(self.user_id.is_some())
    }

    /// Every declared discriminator holds; `chat_id` also matches a thread's parent.
    pub fn matches(&self, src: &SessionSource, adapter_profile: Option<&str>) -> bool {
        if !self.enabled
            || self.platform != src.platform
            || self.bot_profile != bot_profile_key(adapter_profile)
        {
            return false;
        }
        if let Some(u) = &self.user_id
            && (u.trim().is_empty() || src.user_id.as_deref() != Some(u.as_str()))
        {
            return false;
        }
        if self
            .thread_id
            .as_ref()
            .is_some_and(|t| src.thread_id.as_deref() != Some(t.as_str()))
        {
            return false;
        }
        if let Some(c) = &self.chat_id
            && src.chat_id != *c
            && src.parent_chat_id.as_deref() != Some(c.as_str())
        {
            return false;
        }
        !self
            .guild_id
            .as_ref()
            .is_some_and(|g| src.scope_id.as_deref() != Some(g.as_str()))
    }
}

fn route_id(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        other => {
            tracing::warn!(
                "Profile route discriminator {other} can never match an inbound id — quote it in config.yaml"
            );
            Some(other.to_string())
        }
    }
}

/// `parse_profile_routes`: valid entries, most specific first.
pub fn parse_profile_routes(raw: Option<&Value>) -> Vec<ProfileRoute> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let mut routes = Vec::new();
    for e in items.iter().filter_map(Value::as_object) {
        let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let (name, platform, profile) = (s("name"), s("platform"), s("profile"));
        if platform.is_empty() || profile.is_empty() {
            tracing::warn!("Skipping profile route {name}: missing platform or profile");
            continue;
        }
        let Some(profile) = hermes_core::home::normalize_profile_name(&profile)
            .ok()
            .filter(|p| hermes_core::home::validate_profile_name(p).is_ok())
        else {
            tracing::warn!("Skipping profile route {name}: invalid profile name {profile:?}");
            continue;
        };
        if matches!(e.get("user_id"), Some(Value::Null))
            || e.get("user_id")
                .and_then(Value::as_str)
                .is_some_and(|u| u.trim().is_empty())
        {
            tracing::warn!("Skipping profile route {name}: user_id cannot be null or empty");
            continue;
        }
        routes.push(ProfileRoute {
            name,
            platform,
            profile,
            guild_id: route_id(e.get("guild_id")),
            chat_id: route_id(e.get("chat_id")),
            thread_id: route_id(e.get("thread_id")),
            user_id: route_id(e.get("user_id")),
            enabled: e.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            bot_profile: bot_profile_key(e.get("bot_profile").and_then(Value::as_str)),
        });
    }
    routes.sort_by_key(|r| std::cmp::Reverse(r.specificity()));
    routes
}

/// `match_profile_route`: the first (most specific) match.
pub fn match_profile_route<'a>(
    routes: &'a [ProfileRoute],
    src: &SessionSource,
    adapter_profile: Option<&str>,
) -> Option<&'a ProfileRoute> {
    routes.iter().find(|r| r.matches(src, adapter_profile))
}

/// The served profile a source belongs to (`resolve_profile_home_for_source`):
/// `source.profile`, else a route, else the launch profile. `Err(profile)` when multiplexing
/// and the named profile is not served (`ProfileRouteRejected`).
pub fn profile_for_source(
    src: &SessionSource,
    routes: &[ProfileRoute],
    served: &[String],
    launch: &str,
    multiplexed: bool,
) -> Result<String, String> {
    let explicit = src
        .profile
        .clone()
        .filter(|p| !p.trim().is_empty())
        .or_else(|| match_profile_route(routes, src, None).map(|r| r.profile.clone()));
    match explicit {
        None => Ok(launch.to_string()),
        Some(p) if served.contains(&p) => Ok(p),
        Some(p) if multiplexed => Err(p),
        Some(_) => Ok(launch.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn src(chat: &str, user: &str) -> SessionSource {
        let mut s = SessionSource::new("discord", chat, "group");
        s.user_id = Some(user.into());
        s
    }

    #[test]
    fn routes_sort_by_specificity_and_match_conjunctively() {
        let raw = json!([
            {"name": "chan", "platform": "discord", "profile": "work", "chat_id": 42},
            {"name": "me", "platform": "discord", "profile": "Personal", "chat_id": "42", "user_id": "7"},
            {"name": "bad", "platform": "discord", "profile": "../x"},
            {"name": "empty", "platform": "discord", "profile": "x", "user_id": " "},
            {"name": "off", "platform": "discord", "profile": "y", "enabled": false}
        ]);
        let routes = parse_profile_routes(Some(&raw));
        assert_eq!(
            routes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["me", "chan", "off"]
        );
        assert_eq!(routes[0].profile, "personal");
        assert_eq!(routes[1].chat_id.as_deref(), Some("42"));
        assert_eq!(
            match_profile_route(&routes, &src("42", "7"), None)
                .unwrap()
                .name,
            "me"
        );
        assert_eq!(
            match_profile_route(&routes, &src("42", "8"), None)
                .unwrap()
                .name,
            "chan"
        );
        let mut thread = src("900", "8");
        thread.parent_chat_id = Some("42".into());
        assert_eq!(
            match_profile_route(&routes, &thread, None).unwrap().name,
            "chan"
        );
        // A route for the shared bot never re-homes messages to a secondary bot.
        assert!(match_profile_route(&routes, &src("42", "8"), Some("work")).is_none());
    }

    #[test]
    fn unserved_explicit_profile_is_rejected_only_when_multiplexed() {
        let routes = parse_profile_routes(Some(
            &json!([{"platform": "discord", "profile": "work", "chat_id": "1"}]),
        ));
        let served = vec!["default".to_string()];
        assert_eq!(
            profile_for_source(&src("1", "u"), &routes, &served, "default", true),
            Err("work".into())
        );
        assert_eq!(
            profile_for_source(&src("1", "u"), &routes, &served, "default", false),
            Ok("default".into())
        );
        assert_eq!(
            profile_for_source(&src("2", "u"), &routes, &served, "default", true),
            Ok("default".into())
        );
    }

    #[test]
    fn served_set_skips_parked_and_standalone_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for p in ["a", "b", "c"] {
            let d = root.join("profiles").join(p);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("config.yaml"), "model: {}\n").unwrap();
        }
        std::fs::write(root.join("profiles/b/gateway.parked"), "").unwrap();
        std::fs::write(
            root.join("profiles/c/config.yaml"),
            "gateway:\n  standalone: true\n",
        )
        .unwrap();
        let served = profiles_to_serve("default", root, root, true);
        let names: Vec<&str> = served.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["default", "a"]);
        assert_eq!(
            profiles_to_serve("a", &root.join("profiles/a"), root, false).len(),
            1
        );
    }
}
