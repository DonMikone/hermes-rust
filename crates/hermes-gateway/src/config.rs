//! Gateway configuration (upstream `gateway/config.py`, `config_loader.py`, `config_env.py`):
//! legacy `gateway.json` base layer, `config.yaml` (top-level and `gateway.*` keys, platform blocks
//! in `platforms.*`, `gateway.platforms.*`, `gateway.<platform>`), per-platform YAML bridges and
//! env overrides (env wins).
//!
//! Upstream bridges YAML settings into `os.environ`; a multi-threaded Rust owner cannot mutate its
//! environment safely, so bridged values land in [`GatewayConfig::env`] and adapters read through
//! [`GatewayConfig::env_var`] (process env first).

use hermes_core::Config;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Default `unauthorized_dm_behavior: decline` reply.
pub const DEFAULT_UNAUTHORIZED_DM_DECLINE_MESSAGE: &str = "Hi! I'm a personal assistant and can only chat with my owner, so I can't help you directly. Sorry!";
/// `UNAUTHORIZED_DM_BEHAVIORS`.
pub const UNAUTHORIZED_DM_BEHAVIORS: &[&str] = &["pair", "ignore", "decline"];

/// Platform default destination (upstream `HomeChannel`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HomeChannel {
    pub platform: String,
    pub chat_id: String,
    pub name: String,
    pub thread_id: Option<String>,
    pub user_id: Option<String>,
    pub scope_id: Option<String>,
}

fn str_of(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(_) => None,
        other => Some(other.to_string()),
    }
}

fn truthy_str(v: Option<&Value>) -> Option<String> {
    str_of(v).filter(|s| !s.is_empty())
}

/// Discord "Copy Link" URL → channel id.
pub fn discord_channel_id_from_link(raw: &str) -> Option<String> {
    let rest = raw.split("/channels/").nth(1)?;
    let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
    let id = if parts.len() >= 2 { parts[1] } else { parts[0] };
    (id.chars().all(|c| c.is_ascii_digit()) && !id.is_empty()).then(|| id.to_string())
}

impl HomeChannel {
    /// `to_dict` (truthy optionals only).
    pub fn to_dict(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("platform".into(), json!(self.platform));
        m.insert("chat_id".into(), json!(self.chat_id));
        m.insert("name".into(), json!(self.name));
        for (k, v) in [
            ("thread_id", &self.thread_id),
            ("user_id", &self.user_id),
            ("scope_id", &self.scope_id),
        ] {
            if let Some(v) = v.as_ref().filter(|s| !s.is_empty()) {
                m.insert(k.into(), json!(v));
            }
        }
        m
    }

    /// `from_dict` (Discord links normalized to ids).
    pub fn from_dict(m: &Map<String, Value>) -> Option<Self> {
        let platform = str_of(m.get("platform"))?;
        let mut chat_id = str_of(m.get("chat_id"))?;
        if platform == "discord"
            && let Some(id) = discord_channel_id_from_link(chat_id.trim())
        {
            chat_id = id;
        }
        Some(HomeChannel {
            platform,
            chat_id,
            name: str_of(m.get("name")).unwrap_or_else(|| "Home".into()),
            thread_id: truthy_str(m.get("thread_id")),
            user_id: truthy_str(m.get("user_id")),
            scope_id: truthy_str(m.get("scope_id")),
        })
    }
}

/// Per-channel override (`platforms.<p>.channel_overrides[id]`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelOverride {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub system_prompt: Option<String>,
    pub allow_silence: Option<bool>,
    pub idle_compact_after_seconds: Option<i64>,
}

impl ChannelOverride {
    fn from_dict(m: &Map<String, Value>) -> Self {
        let idle = match m.get("idle_compact_after_seconds") {
            Some(Value::Number(n)) => n.as_f64().map(|f| (f as i64).max(0)),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok().map(|n| n.max(0)),
            _ => None,
        };
        ChannelOverride {
            model: str_of(m.get("model")),
            provider: str_of(m.get("provider")),
            system_prompt: str_of(m.get("system_prompt")),
            allow_silence: m.get("allow_silence").and_then(Value::as_bool),
            idle_compact_after_seconds: idle,
        }
    }
}

/// One platform's configuration (upstream `PlatformConfig`).
#[derive(Clone, Debug, PartialEq)]
pub struct PlatformConfig {
    pub enabled: bool,
    pub token: Option<String>,
    pub api_key: Option<String>,
    pub home_channel: Option<HomeChannel>,
    /// `off` | `first` | `all`.
    pub reply_to_mode: String,
    pub gateway_restart_notification: bool,
    pub typing_indicator: bool,
    pub typing_status_text: Option<String>,
    pub channel_overrides: BTreeMap<String, ChannelOverride>,
    pub extra: Map<String, Value>,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        PlatformConfig {
            enabled: false,
            token: None,
            api_key: None,
            home_channel: None,
            reply_to_mode: "first".into(),
            gateway_restart_notification: true,
            typing_indicator: true,
            typing_status_text: None,
            channel_overrides: BTreeMap::new(),
            extra: Map::new(),
        }
    }
}

const TYPED_KEYS: &[&str] = &[
    "enabled",
    "token",
    "api_key",
    "home_channel",
    "reply_to_mode",
    "channel_overrides",
    "extra",
    "gateway_restart_notification",
    "typing_indicator",
    "typing_status_text",
];

/// Python-style bool coercion (`_coerce_bool`).
pub fn coerce_bool(v: Option<&Value>, default: bool) -> bool {
    match v {
        None | Some(Value::Null) => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "y" => true,
            "0" | "false" | "no" | "off" | "n" | "" => false,
            _ => default,
        },
        Some(_) => default,
    }
}

fn reply_to_mode_choice(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "first".into(),
        Some(Value::Bool(false)) => "off".into(),
        Some(Value::String(s))
            if matches!(s.trim().to_lowercase().as_str(), "off" | "first" | "all") =>
        {
            s.trim().to_lowercase()
        }
        Some(other) => {
            tracing::warn!(
                "Ignoring invalid reply_to_mode {other} (expected one of: off, first, all); using 'first'"
            );
            "first".into()
        }
    }
}

impl PlatformConfig {
    /// `from_dict`: non-typed keys promote into `extra`; an explicit `extra:` wins on a clash.
    pub fn from_dict(data: &Map<String, Value>) -> Self {
        let mut extra: Map<String, Value> = data
            .iter()
            .filter(|(k, _)| !TYPED_KEYS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(Value::Object(e)) = data.get("extra") {
            for (k, v) in e {
                extra.insert(k.clone(), v.clone());
            }
        }
        let tl = |k: &str| match data.get(k) {
            None | Some(Value::Null) => extra.get(k).cloned(),
            Some(v) => Some(v.clone()),
        };
        let channel_overrides = data
            .get("channel_overrides")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| {
                        v.as_object()
                            .map(|o| (k.clone(), ChannelOverride::from_dict(o)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        PlatformConfig {
            enabled: coerce_bool(data.get("enabled"), false),
            token: str_of(data.get("token")),
            api_key: str_of(data.get("api_key")),
            home_channel: data
                .get("home_channel")
                .and_then(Value::as_object)
                .and_then(HomeChannel::from_dict),
            reply_to_mode: reply_to_mode_choice(data.get("reply_to_mode")),
            gateway_restart_notification: coerce_bool(
                tl("gateway_restart_notification").as_ref(),
                true,
            ),
            typing_indicator: coerce_bool(tl("typing_indicator").as_ref(), true),
            typing_status_text: str_of(tl("typing_status_text").as_ref()),
            channel_overrides,
            extra,
        }
    }

    /// `to_dict` layout.
    pub fn to_dict(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("enabled".into(), json!(self.enabled));
        m.insert("extra".into(), Value::Object(self.extra.clone()));
        m.insert("reply_to_mode".into(), json!(self.reply_to_mode));
        m.insert(
            "gateway_restart_notification".into(),
            json!(self.gateway_restart_notification),
        );
        m.insert("typing_indicator".into(), json!(self.typing_indicator));
        if let Some(t) = &self.typing_status_text {
            m.insert("typing_status_text".into(), json!(t));
        }
        for (k, v) in [("token", &self.token), ("api_key", &self.api_key)] {
            if let Some(v) = v.as_ref().filter(|s| !s.is_empty()) {
                m.insert(k.into(), json!(v));
            }
        }
        if let Some(h) = &self.home_channel {
            m.insert("home_channel".into(), Value::Object(h.to_dict()));
        }
        m
    }
}

/// `streaming.*` (upstream `StreamingConfig`).
#[derive(Clone, Debug, PartialEq)]
pub struct StreamingConfig {
    pub enabled: bool,
    /// `auto` | `draft` | `edit` | `off`.
    pub transport: String,
    pub edit_interval: f64,
    pub buffer_threshold: usize,
    pub cursor: String,
    pub fresh_final_after_seconds: f64,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        StreamingConfig {
            enabled: false,
            transport: "auto".into(),
            edit_interval: 0.8,
            buffer_threshold: 24,
            cursor: " ▉".into(),
            fresh_final_after_seconds: 0.0,
        }
    }
}

fn transport_token(v: Option<&Value>) -> String {
    match v {
        Some(Value::Bool(false)) => "off".into(),
        Some(Value::String(s))
            if matches!(
                s.trim().to_lowercase().as_str(),
                "auto" | "draft" | "edit" | "off"
            ) =>
        {
            s.trim().to_lowercase()
        }
        _ => "auto".into(),
    }
}

fn f64_of(v: Option<&Value>, d: f64) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(d),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(d),
        _ => d,
    }
}

impl StreamingConfig {
    /// `from_dict` (`mode` alias implies enabled unless `off`; explicit `enabled` wins).
    pub fn from_dict(m: &Map<String, Value>) -> Self {
        if m.is_empty() {
            return Self::default();
        }
        let raw_transport = m
            .get("transport")
            .filter(|v| !v.is_null())
            .or(m.get("mode"));
        let enabled = if m.contains_key("enabled") {
            coerce_bool(m.get("enabled"), false)
        } else {
            m.get("mode").is_some_and(|v| !v.is_null()) && transport_token(m.get("mode")) != "off"
        };
        StreamingConfig {
            enabled,
            transport: transport_token(raw_transport),
            edit_interval: f64_of(m.get("edit_interval"), 0.8),
            buffer_threshold: f64_of(m.get("buffer_threshold"), 24.0) as usize,
            cursor: str_of(m.get("cursor")).unwrap_or_else(|| " ▉".into()),
            fresh_final_after_seconds: f64_of(m.get("fresh_final_after_seconds"), 0.0),
        }
    }

    /// `streaming.enabled` and not `transport: off`.
    pub fn globally_enabled(&self) -> bool {
        self.enabled && self.transport != "off"
    }

    /// Per-platform override can only narrow the global switch.
    pub fn enabled_for(&self, platform_override: Option<bool>) -> bool {
        self.globally_enabled() && platform_override.unwrap_or(true)
    }
}

/// Result of a platform's YAML bridge.
#[derive(Clone, Debug, Default)]
pub struct Bridged {
    pub extra: Map<String, Value>,
    pub env: Vec<(String, String)>,
}

/// Platform-owned YAML → env/extra bridge (upstream `apply_yaml_config_fn`).
pub type YamlBridge =
    fn(yaml_cfg: &Map<String, Value>, platform_cfg: &Map<String, Value>) -> Bridged;

/// Main gateway configuration (upstream `GatewayConfig`).
#[derive(Clone, Debug, PartialEq)]
pub struct GatewayConfig {
    pub platforms: BTreeMap<String, PlatformConfig>,
    pub reset_triggers: Vec<String>,
    pub quick_commands: Map<String, Value>,
    pub sessions_dir: PathBuf,
    pub write_sessions_json: bool,
    pub always_log_local: bool,
    pub filter_silence_narration: bool,
    pub stt_enabled: bool,
    pub stt_echo_transcripts: bool,
    pub group_sessions_per_user: bool,
    pub thread_sessions_per_user: bool,
    pub max_concurrent_sessions: Option<usize>,
    pub multiplex_profiles: Option<bool>,
    pub on_all_adapters_down: String,
    pub unauthorized_dm_behavior: String,
    pub unauthorized_dm_decline_message: String,
    pub streaming: StreamingConfig,
    pub session_store_max_age_days: i64,
    /// YAML-bridged env values + the home `.env` (process env wins in [`Self::env_var`]).
    pub env: BTreeMap<String, String>,
}

impl GatewayConfig {
    /// Defaults for `home`.
    pub fn new(home: &Path) -> Self {
        GatewayConfig {
            platforms: BTreeMap::new(),
            reset_triggers: vec!["/new".into(), "/reset".into()],
            quick_commands: Map::new(),
            sessions_dir: home.join("sessions"),
            write_sessions_json: true,
            always_log_local: true,
            filter_silence_narration: true,
            stt_enabled: true,
            stt_echo_transcripts: true,
            group_sessions_per_user: true,
            thread_sessions_per_user: false,
            max_concurrent_sessions: None,
            multiplex_profiles: None,
            on_all_adapters_down: "exit".into(),
            unauthorized_dm_behavior: "pair".into(),
            unauthorized_dm_decline_message: String::new(),
            streaming: StreamingConfig::default(),
            session_store_max_age_days: 90,
            env: BTreeMap::new(),
        }
    }

    /// Process env (non-empty) first, then the bridged / `.env` overlay.
    pub fn env_var(&self, key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| self.env.get(key).filter(|v| !v.is_empty()).cloned())
    }

    fn setdefault_env(&mut self, k: &str, v: String) {
        self.env.entry(k.to_string()).or_insert(v);
    }

    /// Enabled platforms, sorted by name.
    pub fn enabled_platforms(&self) -> Vec<&str> {
        self.platforms
            .iter()
            .filter(|(_, c)| c.enabled)
            .map(|(k, _)| k.as_str())
            .collect()
    }

    /// Decline text for `unauthorized_dm_behavior: decline`.
    pub fn decline_message(&self) -> &str {
        if self.unauthorized_dm_decline_message.trim().is_empty() {
            DEFAULT_UNAUTHORIZED_DM_DECLINE_MESSAGE
        } else {
            &self.unauthorized_dm_decline_message
        }
    }

    /// `load_gateway_config`: `gateway.json` < `config.yaml` (+bridges) < env.
    pub fn load(home: &Path, cfg: &Config, bridges: &[(&'static str, YamlBridge)]) -> Self {
        let mut gw = GatewayConfig::new(home);
        if let Ok(rows) = hermes_core::dotenv::read_file_raw(&hermes_core::config::env_path(home)) {
            for (k, v) in rows {
                if let Some(v) = v {
                    gw.env.insert(k, v);
                }
            }
        }
        let mut data: Map<String, Value> = std::fs::read_to_string(home.join("gateway.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let yaml = cfg.tree.as_object().cloned().unwrap_or_default();
        let gsec = yaml
            .get("gateway")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        bridge_toplevel(&yaml, &gsec, &mut data);
        let mut platforms = data
            .get("platforms")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut merge = |src: Option<&Map<String, Value>>| {
            for (name, block) in src.into_iter().flatten() {
                let Some(block) = block.as_object() else {
                    continue;
                };
                let existing = platforms
                    .get(name)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut extra = existing
                    .get("extra")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if block.contains_key("enabled") {
                    extra.insert("_enabled_explicit".into(), json!(true));
                }
                if let Some(e) = block.get("extra").and_then(Value::as_object) {
                    extra.extend(e.clone());
                }
                let mut merged = existing;
                merged.extend(block.clone());
                if !extra.is_empty() {
                    merged.insert("extra".into(), Value::Object(extra));
                }
                platforms.insert(name.clone(), Value::Object(merged));
            }
        };
        merge(gsec.get("platforms").and_then(Value::as_object));
        merge(yaml.get("platforms").and_then(Value::as_object));
        let nested: Map<String, Value> = gsec
            .iter()
            .filter(|(k, v)| {
                v.is_object()
                    && matches!(
                        k.as_str(),
                        "telegram"
                            | "discord"
                            | "mattermost"
                            | "slack"
                            | "email"
                            | "webhook"
                            | "api_server"
                    )
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        merge(Some(&nested));
        // Shared-key bridge from root-level `<platform>:` blocks.
        for name in [
            "telegram",
            "discord",
            "mattermost",
            "slack",
            "email",
            "webhook",
            "api_server",
        ] {
            let Some(section) = yaml.get(name).and_then(Value::as_object) else {
                continue;
            };
            let slot = platforms
                .entry(name.to_string())
                .or_insert_with(|| json!({}));
            let Some(slot) = slot.as_object_mut() else {
                continue;
            };
            let extra = slot.entry("extra").or_insert_with(|| json!({}));
            if let Some(extra) = extra.as_object_mut() {
                for (k, v) in section {
                    if !TYPED_KEYS.contains(&k.as_str()) && k != "channel_overrides" {
                        extra.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                if let Some(Value::Object(e)) = section.get("extra") {
                    for (k, v) in e {
                        extra.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
            }
        }
        for (name, bridge) in bridges {
            let section = yaml
                .get(*name)
                .and_then(Value::as_object)
                .or_else(|| {
                    gsec.get("platforms")
                        .and_then(|p| p.get(*name))
                        .and_then(Value::as_object)
                })
                .or_else(|| {
                    yaml.get("platforms")
                        .and_then(|p| p.get(*name))
                        .and_then(Value::as_object)
                });
            let Some(section) = section else { continue };
            let out = bridge(&yaml, section);
            for (k, v) in out.env {
                gw.setdefault_env(&k, v);
            }
            if !out.extra.is_empty() {
                let slot = platforms
                    .entry(name.to_string())
                    .or_insert_with(|| json!({}));
                if let Some(slot) = slot.as_object_mut() {
                    let extra = slot.entry("extra").or_insert_with(|| json!({}));
                    if let Some(extra) = extra.as_object_mut() {
                        extra.extend(out.extra);
                    }
                }
            }
        }
        // Top-level require_mention → Telegram when its section has none (`bridge_core_env_settings`).
        if let Some(rm) = yaml.get("require_mention")
            && yaml
                .get("telegram")
                .and_then(|t| t.get("require_mention"))
                .is_none()
        {
            gw.setdefault_env(
                "TELEGRAM_REQUIRE_MENTION",
                hermes_core::pyjson::py_str(rm).to_lowercase(),
            );
        }
        data.insert("platforms".into(), Value::Object(platforms));
        gw.apply_dict(&data);
        gw.apply_env_overrides();
        gw.validate();
        gw
    }

    fn apply_dict(&mut self, d: &Map<String, Value>) {
        if let Some(p) = d.get("platforms").and_then(Value::as_object) {
            for (k, v) in p {
                if let Some(o) = v.as_object() {
                    self.platforms
                        .insert(k.clone(), PlatformConfig::from_dict(o));
                }
            }
        }
        if let Some(Value::Array(a)) = d.get("reset_triggers") {
            self.reset_triggers = a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(Value::Object(q)) = d.get("quick_commands") {
            self.quick_commands = q.clone();
        }
        let b = |k: &str, cur: bool| coerce_bool(d.get(k), cur);
        self.write_sessions_json = b("write_sessions_json", self.write_sessions_json);
        self.always_log_local = b("always_log_local", self.always_log_local);
        self.filter_silence_narration =
            b("filter_silence_narration", self.filter_silence_narration);
        self.group_sessions_per_user = b("group_sessions_per_user", self.group_sessions_per_user);
        self.thread_sessions_per_user =
            b("thread_sessions_per_user", self.thread_sessions_per_user);
        self.stt_echo_transcripts = b("stt_echo_transcripts", self.stt_echo_transcripts);
        if let Some(Value::Object(stt)) = d.get("stt") {
            self.stt_enabled = coerce_bool(stt.get("enabled"), true);
            if let Some(e) = stt.get("echo_transcripts") {
                self.stt_echo_transcripts = coerce_bool(Some(e), true);
            }
        }
        self.max_concurrent_sessions = d
            .get("max_concurrent_sessions")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .map(|n| n as usize);
        self.multiplex_profiles = d.get("multiplex_profiles").and_then(|v| match v {
            Value::Null => None,
            v => Some(coerce_bool(Some(v), false)),
        });
        if let Some(s) = d.get("on_all_adapters_down").and_then(Value::as_str) {
            self.on_all_adapters_down = s.to_string();
        }
        if let Some(s) = d.get("unauthorized_dm_behavior").and_then(Value::as_str) {
            let s = s.trim().to_lowercase();
            if UNAUTHORIZED_DM_BEHAVIORS.contains(&s.as_str()) {
                self.unauthorized_dm_behavior = s;
            }
        }
        if let Some(s) = d
            .get("unauthorized_dm_decline_message")
            .and_then(Value::as_str)
        {
            self.unauthorized_dm_decline_message = s.to_string();
        }
        if let Some(Value::Object(s)) = d.get("streaming") {
            self.streaming = StreamingConfig::from_dict(s);
        }
        if let Some(n) = d.get("session_store_max_age_days").and_then(Value::as_i64) {
            self.session_store_max_age_days = n;
        }
    }

    fn enable_from_env(&mut self, platform: &str) -> &mut PlatformConfig {
        let pc = self.platforms.entry(platform.to_string()).or_default();
        let explicit = pc.extra.contains_key("_enabled_explicit");
        if !pc.enabled && !explicit {
            pc.enabled = true;
        } else if !pc.enabled {
            tracing::warn!(
                "Platform '{platform}' is explicitly disabled by platforms.{platform}.enabled: false in config.yaml, so the credentials found in the environment will NOT start its adapter. Environment credentials no longer override an explicit disable. Remove the key or set platforms.{platform}.enabled: true to turn it back on."
            );
        }
        pc
    }

    fn home_from_env(&mut self, platform: &str, base: &str) {
        let Some(chat_id) = self.env_var(base) else {
            return;
        };
        let name = self
            .env_var(&format!("{base}_NAME"))
            .unwrap_or_else(|| "Home".into());
        let thread_id = self.env_var(&format!("{base}_THREAD_ID"));
        if let Some(pc) = self.platforms.get_mut(platform) {
            let mut chat_id = chat_id;
            if platform == "discord"
                && let Some(id) = discord_channel_id_from_link(chat_id.trim())
            {
                chat_id = id;
            }
            pc.home_channel = Some(HomeChannel {
                platform: platform.into(),
                chat_id,
                name,
                thread_id,
                ..Default::default()
            });
        }
    }

    fn reply_mode_from_env(&mut self, platform: &str, env: &str) {
        if let Some(mode) = self.env_var(env).map(|m| m.to_lowercase())
            && matches!(mode.as_str(), "off" | "first" | "all")
        {
            self.platforms
                .entry(platform.to_string())
                .or_default()
                .reply_to_mode = mode;
        }
    }

    fn apply_env_overrides(&mut self) {
        if let Some(tok) = self.env_var("TELEGRAM_BOT_TOKEN") {
            self.enable_from_env("telegram").token = Some(tok);
        }
        self.reply_mode_from_env("telegram", "TELEGRAM_REPLY_TO_MODE");
        if let Some(ips) = self.env_var("TELEGRAM_FALLBACK_IPS") {
            self.platforms
                .entry("telegram".into())
                .or_default()
                .extra
                .insert("fallback_ips".into(), csv_list(&ips));
        }
        self.home_from_env("telegram", "TELEGRAM_HOME_CHANNEL");
        if let Some(tok) = self.env_var("DISCORD_BOT_TOKEN") {
            self.enable_from_env("discord").token = Some(tok);
        }
        self.home_from_env("discord", "DISCORD_HOME_CHANNEL");
        self.reply_mode_from_env("discord", "DISCORD_REPLY_TO_MODE");
        if let Some(tok) = self.env_var("MATTERMOST_TOKEN") {
            let url = self.env_var("MATTERMOST_URL");
            if url.is_none() {
                tracing::warn!("MATTERMOST_TOKEN set but MATTERMOST_URL is missing");
            }
            let pc = self.enable_from_env("mattermost");
            pc.token = Some(tok);
            pc.extra
                .insert("url".into(), json!(url.unwrap_or_default()));
        }
        self.home_from_env("mattermost", "MATTERMOST_HOME_CHANNEL");
        // Slack `gateway_env.py`: only the bot token is bridged (the adapter reads
        // SLACK_APP_TOKEN itself); SLACK_HOME_CHANNEL creates a disabled entry if needed.
        if let Some(tok) = self.env_var("SLACK_BOT_TOKEN") {
            self.enable_from_env("slack").token = Some(tok);
        }
        if self.env_var("SLACK_HOME_CHANNEL").is_some() {
            self.platforms.entry("slack".into()).or_default();
        }
        self.home_from_env("slack", "SLACK_HOME_CHANNEL");
        // Email `email_env.py`: enabled only when all four credentials are non-blank.
        let email = [
            "EMAIL_ADDRESS",
            "EMAIL_PASSWORD",
            "EMAIL_IMAP_HOST",
            "EMAIL_SMTP_HOST",
        ]
        .map(|k| self.env_var(k).filter(|v| !v.trim().is_empty()));
        if let [Some(addr), Some(_), Some(imap), Some(smtp)] = email {
            let extra = &mut self.enable_from_env("email").extra;
            extra.insert("address".into(), json!(addr.trim()));
            extra.insert("imap_host".into(), json!(imap.trim()));
            extra.insert("smtp_host".into(), json!(smtp.trim()));
        }
        self.home_from_env("email", "EMAIL_HOME_ADDRESS");
        if let Some(key) = self
            .env_var("API_SERVER_KEY")
            .filter(|k| k.trim().len() >= 16)
        {
            let cors = self.env_var("API_SERVER_CORS_ORIGINS");
            let port = self
                .env_var("API_SERVER_PORT")
                .and_then(|p| p.trim().parse::<i64>().ok());
            let host = self.env_var("API_SERVER_HOST");
            let model = self.env_var("API_SERVER_MODEL_NAME");
            let extra = &mut self.enable_from_env("api_server").extra;
            extra.remove("_enabled_explicit");
            extra.insert("key".into(), json!(key));
            if let Some(list) = cors
                .map(|c| csv_list(&c))
                .filter(|l| l.as_array().is_some_and(|a| !a.is_empty()))
            {
                extra.insert("cors_origins".into(), list);
            }
            if let Some(p) = port {
                extra.insert("port".into(), json!(p));
            }
            if let Some(h) = host {
                extra.insert("host".into(), json!(h));
            }
            if let Some(m) = model {
                extra.insert("model_name".into(), json!(m));
            }
        }
        let webhook_on = self
            .env_var("WEBHOOK_ENABLED")
            .is_some_and(|v| coerce_bool(Some(&json!(v)), false));
        if webhook_on || self.platforms.contains_key("webhook") {
            let port = self
                .env_var("WEBHOOK_PORT")
                .and_then(|p| p.trim().parse::<i64>().ok());
            let secret = self.env_var("WEBHOOK_SECRET");
            let pc = if webhook_on {
                self.enable_from_env("webhook")
            } else {
                self.platforms.entry("webhook".into()).or_default()
            };
            pc.extra.remove("_enabled_explicit");
            if let Some(p) = port {
                pc.extra.insert("port".into(), json!(p));
            }
            if let Some(s) = secret {
                pc.extra.insert("secret".into(), json!(s));
            }
        }
        if let Some(v) = self.env_var("GATEWAY_ON_ALL_ADAPTERS_DOWN") {
            self.on_all_adapters_down = v.trim().to_lowercase();
        }
        if let Some(v) = self.env_var("GATEWAY_MULTIPLEX_PROFILES") {
            self.multiplex_profiles = Some(coerce_bool(Some(&json!(v)), false));
        }
        for pc in self.platforms.values_mut() {
            pc.extra.remove("_enabled_explicit");
        }
    }

    fn validate(&mut self) {
        for (name, env) in [
            ("telegram", "TELEGRAM_BOT_TOKEN"),
            ("discord", "DISCORD_BOT_TOKEN"),
            ("mattermost", "MATTERMOST_TOKEN"),
            ("slack", "SLACK_BOT_TOKEN"),
        ] {
            let Some(pc) = self.platforms.get_mut(name) else {
                continue;
            };
            let Some(tok) = pc.token.clone().filter(|_| pc.enabled) else {
                continue;
            };
            if tok.trim().is_empty() {
                tracing::warn!(
                    "{name} is enabled but {env} is empty. The adapter will likely fail to connect."
                );
            } else if is_placeholder_secret(&tok) {
                tracing::error!(
                    "{name} is enabled but {env} is set to a placeholder value ('{}...'). Set a real bot token before starting the gateway. The adapter will NOT be started.",
                    tok.trim().chars().take(6).collect::<String>()
                );
                pc.enabled = false;
            }
        }
    }
}

/// Upstream `has_usable_secret(min_length=4)` placeholder check.
fn is_placeholder_secret(v: &str) -> bool {
    let t = v.trim().to_lowercase();
    t.len() < 4
        || matches!(
            t.as_str(),
            "your_token_here"
                | "changeme"
                | "change_me"
                | "placeholder"
                | "xxx"
                | "token"
                | "your-token"
        )
        || t.starts_with("your_")
        || t.starts_with("<")
}

/// `a, b,,c` → `["a", "b", "c"]`.
fn csv_list(raw: &str) -> Value {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| json!(s))
        .collect()
}

const PRESENCE_KEYS: &[&str] = &[
    "stt_echo_transcripts",
    "group_sessions_per_user",
    "thread_sessions_per_user",
    "room_link_url",
    "max_concurrent_sessions",
    "reset_triggers",
    "always_log_local",
    "write_sessions_json",
    "loop_watchdog",
    "filter_silence_narration",
    "session_store_max_age_days",
    "unauthorized_dm_behavior",
    "unauthorized_dm_decline_message",
];

fn bridge_toplevel(
    yaml: &Map<String, Value>,
    gsec: &Map<String, Value>,
    gw: &mut Map<String, Value>,
) {
    for k in PRESENCE_KEYS.iter().chain(&["stt"]) {
        if let Some(v) = yaml.get(*k).or_else(|| gsec.get(*k)) {
            if *k == "stt" && !v.is_object() {
                continue;
            }
            gw.insert((*k).into(), v.clone());
        }
    }
    if let Some(v) = yaml.get("multiplex_profiles").or_else(|| {
        if gw.contains_key("multiplex_profiles") {
            None
        } else {
            gsec.get("multiplex_profiles")
        }
    }) {
        gw.insert("multiplex_profiles".into(), v.clone());
    }
    if let Some(v) = yaml
        .get("quick_commands")
        .filter(|v| !v.is_null())
        .or_else(|| gsec.get("quick_commands"))
        .filter(|v| v.is_object())
    {
        gw.insert("quick_commands".into(), v.clone());
    }
    let streaming = yaml
        .get("streaming")
        .filter(|v| v.is_object())
        .or_else(|| gsec.get("streaming").filter(|v| v.is_object()));
    if let Some(s) = streaming {
        gw.insert("streaming".into(), s.clone());
    }
}

/// Persist a home channel (`persist_home_channel`) into `config.yaml` (comment-preserving).
pub fn persist_home_channel(home: &Path, hc: &HomeChannel) -> Result<(), String> {
    hermes_core::config::write_config_key(
        home,
        &format!("platforms.{}.home_channel", hc.platform),
        Some(Value::Object(hc.to_dict())),
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(yaml: Value) -> Config {
        Config { tree: yaml }
    }

    #[test]
    fn platform_blocks_merge_and_promote_extra() {
        let tmp = tempfile::tempdir().unwrap();
        let c = cfg(json!({
            "gateway": {"platforms": {"telegram": {"enabled": true, "port": 1}}, "discord": {"extra": {"a": 1}}},
            "platforms": {"telegram": {"reply_to_mode": false, "extra": {"port": 2}}},
            "group_sessions_per_user": false,
            "streaming": {"mode": "edit"},
        }));
        let gw = GatewayConfig::load(tmp.path(), &c, &[]);
        let tg = &gw.platforms["telegram"];
        assert!(tg.enabled);
        assert_eq!(tg.reply_to_mode, "off");
        assert_eq!(tg.extra["port"], 2, "explicit extra wins over promoted key");
        assert_eq!(gw.platforms["discord"].extra["a"], 1);
        assert!(!gw.group_sessions_per_user);
        assert!(gw.streaming.enabled && gw.streaming.transport == "edit");
    }

    #[test]
    fn bridges_feed_env_overlay_without_overriding_dotenv() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"), "TELEGRAM_REACTIONS=false\n").unwrap();
        fn bridge(_y: &Map<String, Value>, p: &Map<String, Value>) -> Bridged {
            let mut b = Bridged::default();
            if let Some(v) = p.get("reactions") {
                b.env.push(("TELEGRAM_REACTIONS".into(), v.to_string()));
                b.env.push(("TELEGRAM_X".into(), "1".into()));
            }
            b.extra.insert("bridged".into(), json!(true));
            b
        }
        let c = cfg(json!({"telegram": {"reactions": true}}));
        let gw = GatewayConfig::load(tmp.path(), &c, &[("telegram", bridge)]);
        assert_eq!(gw.env_var("TELEGRAM_REACTIONS").as_deref(), Some("false"));
        assert_eq!(gw.env_var("TELEGRAM_X").as_deref(), Some("1"));
        assert_eq!(gw.platforms["telegram"].extra["bridged"], true);
    }

    #[test]
    fn env_token_enables_unless_explicitly_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"), "DISCORD_BOT_TOKEN=abcd.efgh.ijkl\nDISCORD_HOME_CHANNEL=https://discord.com/channels/1/22\n").unwrap();
        let gw = GatewayConfig::load(tmp.path(), &cfg(json!({})), &[]);
        let d = &gw.platforms["discord"];
        assert!(d.enabled);
        assert_eq!(d.home_channel.as_ref().unwrap().chat_id, "22");
        let gw = GatewayConfig::load(
            tmp.path(),
            &cfg(json!({"platforms": {"discord": {"enabled": false}}})),
            &[],
        );
        assert!(!gw.platforms["discord"].enabled);
        assert!(
            !gw.platforms["discord"]
                .extra
                .contains_key("_enabled_explicit")
        );
    }

    #[test]
    fn mattermost_env_enables_with_url_and_home() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".env"),
            "MATTERMOST_TOKEN=tok-abcd\nMATTERMOST_URL=https://mm.example.com\nMATTERMOST_HOME_CHANNEL=chan1\n",
        )
        .unwrap();
        let gw = GatewayConfig::load(tmp.path(), &cfg(json!({})), &[]);
        let m = &gw.platforms["mattermost"];
        assert!(m.enabled);
        assert_eq!(m.token.as_deref(), Some("tok-abcd"));
        assert_eq!(m.extra["url"], "https://mm.example.com");
        assert_eq!(m.home_channel.as_ref().unwrap().chat_id, "chan1");
    }

    #[test]
    fn email_env_enables_only_with_all_four_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let env = "EMAIL_ADDRESS=a@x.test\nEMAIL_PASSWORD=pw\nEMAIL_IMAP_HOST=imap.x.test\nEMAIL_HOME_ADDRESS=me@x.test\n";
        std::fs::write(
            tmp.path().join(".env"),
            format!("{env}EMAIL_SMTP_HOST=  \n"),
        )
        .unwrap();
        let gw = GatewayConfig::load(tmp.path(), &cfg(json!({})), &[]);
        assert!(!gw.platforms.get("email").is_some_and(|p| p.enabled));
        std::fs::write(
            tmp.path().join(".env"),
            format!("{env}EMAIL_SMTP_HOST=smtp.x.test\n"),
        )
        .unwrap();
        let gw = GatewayConfig::load(tmp.path(), &cfg(json!({})), &[]);
        let e = &gw.platforms["email"];
        assert!(e.enabled);
        assert_eq!(e.extra["smtp_host"], "smtp.x.test");
        assert_eq!(e.home_channel.as_ref().unwrap().chat_id, "me@x.test");
    }

    #[test]
    fn slack_env_enables_bot_token_and_home_thread() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".env"),
            "SLACK_BOT_TOKEN=xoxb-abcd\nSLACK_APP_TOKEN=xapp-abcd\nSLACK_HOME_CHANNEL=C0123\nSLACK_HOME_CHANNEL_THREAD_ID=171.0001\n",
        )
        .unwrap();
        let gw = GatewayConfig::load(tmp.path(), &cfg(json!({})), &[]);
        let s = &gw.platforms["slack"];
        assert!(s.enabled);
        assert_eq!(s.token.as_deref(), Some("xoxb-abcd"));
        assert!(!s.extra.contains_key("app_token"));
        let home = s.home_channel.as_ref().unwrap();
        assert_eq!(
            (home.chat_id.as_str(), home.thread_id.as_deref()),
            ("C0123", Some("171.0001"))
        );

        // Home channel alone creates a disabled entry (upstream `_home`).
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"), "SLACK_HOME_CHANNEL=C0123\n").unwrap();
        let gw = GatewayConfig::load(tmp.path(), &cfg(json!({})), &[]);
        let s = &gw.platforms["slack"];
        assert!(!s.enabled);
        assert_eq!(s.home_channel.as_ref().unwrap().chat_id, "C0123");
    }
}
