//! System prompt assembly (`agent/system_prompt.py::build_system_prompt_parts` + `prompt_builder.py`).
//!
//! Three tiers joined with `\n\n`: **stable** (identity, guidance, platform/env-independent
//! briefs), **context** (caller `system_message`, project context files) and **volatile** (skills
//! index, memory, profile line, timestamp, runtime environment). Built once per session and
//! rebuilt only after compression so the provider prefix cache stays warm.

pub mod context_files;

use crate::strings::{list, s, value};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};
use hermes_core::Config;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Kurz-Modus block (`hermes_rs.agent.concise`), placed right after the SOUL/identity section.
pub const CONCISE_BLOCK: &str = "## Response style\nAnswer as briefly and precisely as possible without omitting relevant information.\nContent over grammar: fragments and bullet points are fine.\nUse as few words as possible. Be exact. No filler, no preamble, no rambling, no repetition.\nAlways reply in the language the user writes in.";

/// `RUNTIME_ENVIRONMENT_HEADING`.
pub const RUNTIME_ENVIRONMENT_HEADING: &str = "# Hermes runtime environment";
/// `RUNTIME_ENVIRONMENT_END`.
pub const RUNTIME_ENVIRONMENT_END: &str = "<!-- End Hermes runtime environment -->";

const REMOTE_BACKENDS: &[&str] = &[
    "docker",
    "modal",
    "daytona",
    "ssh",
    "vercel_sandbox",
    "managed_modal",
];
const TUI_EMBEDDED_PANE_CLARIFIER: &str = " You're in its embedded terminal pane, beside the GUI chat — the user can select your output (Option-drag on macOS, Shift-drag elsewhere) and press Cmd/Ctrl+L to send it to the chat composer.";

/// The current time plus the zone bits of the timestamp line (`_zone_bits`).
#[derive(Debug, Clone)]
pub struct Clock {
    pub now: DateTime<FixedOffset>,
    /// IANA key (configured zone only), abbreviation (when it differs), `UTC±HH:MM`.
    pub zone_bits: Vec<String>,
}

impl Clock {
    /// `hermes_time.now()`: configured `timezone` (`HERMES_TIMEZONE` first), else server-local.
    pub fn current(config: &Config, env: &dyn Fn(&str) -> Option<String>) -> Clock {
        let name = env("HERMES_TIMEZONE")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| config.get_str("timezone").map(str::to_owned))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(tz) = name
            .as_deref()
            .and_then(|n| n.parse::<chrono_tz::Tz>().ok())
        {
            let now = Utc::now().with_timezone(&tz);
            let abbrev = now.format("%Z").to_string();
            let fixed = now.fixed_offset();
            let mut bits = vec![tz.name().to_string()];
            if !abbrev.is_empty() && abbrev != tz.name() {
                bits.push(abbrev);
            }
            bits.push(utc_offset(fixed.offset()));
            return Clock {
                now: fixed,
                zone_bits: bits,
            };
        }
        let now = Local::now().fixed_offset();
        let mut bits = Vec::new();
        if let Some(a) = local_abbrev() {
            bits.push(a);
        }
        bits.push(utc_offset(now.offset()));
        Clock {
            now,
            zone_bits: bits,
        }
    }
}

fn utc_offset(o: &FixedOffset) -> String {
    let secs = o.local_minus_utc();
    let sign = if secs < 0 { '-' } else { '+' };
    let a = secs.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", a / 3600, a % 3600 / 60)
}

#[cfg(unix)]
fn local_abbrev() -> Option<String> {
    // SAFETY: localtime_r writes into the provided tm; tm_zone points at static tzname storage.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() || tm.tm_zone.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr(tm.tm_zone)
            .to_string_lossy()
            .into_owned();
        (!s.is_empty()).then_some(s)
    }
}

#[cfg(not(unix))]
fn local_abbrev() -> Option<String> {
    // ponytail: Windows `%Z` is the long display name ("W. Europe Standard Time"); omitted here,
    // the offset still pins the zone. Use GetTimeZoneInformation if parity matters.
    None
}

/// Everything the prompt depends on. Gathered by the agent; pure inputs make the build testable.
pub struct PromptInputs<'a> {
    pub config: &'a Config,
    pub home: &'a Path,
    /// Project-context discovery dir (`None` = launch dir missing → skipped).
    pub context_cwd: Option<&'a Path>,
    /// `Current working directory` of the runtime block.
    pub runtime_cwd: &'a Path,
    pub platform: &'a str,
    pub model: &'a str,
    pub provider: &'a str,
    pub session_id: &'a str,
    /// Compression-lineage root of `session_id` (start-date source).
    pub root_session_id: Option<&'a str>,
    pub pass_session_id: bool,
    /// Names of the tools this session advertises (`valid_tool_names`).
    pub tools: &'a BTreeSet<String>,
    pub system_message: Option<&'a str>,
    pub skip_context_files: bool,
    pub load_soul_identity: bool,
    /// `chat -q` one-shot.
    pub oneshot: bool,
    pub context_length: Option<u64>,
    /// Frozen memory prompt blocks (MEMORY first, then USER).
    pub memory_blocks: &'a [String],
    pub memory_enabled: bool,
    pub user_profile_enabled: bool,
    /// Rendered skills index (`""` without skill tools).
    pub skills_index: &'a str,
    pub clock: &'a Clock,
    /// Session creation time (fallback start date when the id carries no stamp).
    pub session_start: Option<DateTime<FixedOffset>>,
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

/// The three tiers plus chat warnings (context-file truncation).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SystemPrompt {
    pub stable: String,
    pub context: String,
    pub volatile: String,
    pub warnings: Vec<String>,
}

impl std::fmt::Display for SystemPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parts: Vec<&str> = [&self.stable, &self.context, &self.volatile]
            .into_iter()
            .map(String::as_str)
            .filter(|p| !p.is_empty())
            .collect();
        f.write_str(&parts.join("\n\n"))
    }
}

/// `_join_tier`: non-blank parts, stripped, joined with `\n\n`.
fn join_tier(parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `_model_gate`: bool / gate word / list of model substrings / "auto" → default list.
pub fn model_gate(setting: Option<&Value>, model: &str, defaults: &[&str]) -> bool {
    let m = model.to_lowercase();
    match setting {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(w)) => match w.to_lowercase().as_str() {
            "true" | "always" | "yes" | "on" => true,
            "false" | "never" | "no" | "off" => false,
            _ => defaults.iter().any(|p| m.contains(p)),
        },
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(Value::as_str)
            .any(|p| m.contains(&p.to_lowercase())),
        _ => defaults.iter().any(|p| m.contains(p)),
    }
}

/// `build_memory_guidance(memory_enabled, profile_enabled, skill_manage_available)`.
pub fn memory_guidance(memory: bool, user: bool, skill_manage: bool) -> &'static str {
    let key = format!("{}{}{}", memory as u8, user as u8, skill_manage as u8);
    value("MEMORY_GUIDANCE")[key.as_str()]
        .as_str()
        .unwrap_or("")
}

/// `execution_guidance_text(valid_tool_names)`: drop lines naming absent tools.
pub fn execution_guidance_text(tools: &BTreeSet<String>) -> String {
    let mut text = s("OPENAI_MODEL_EXECUTION_GUIDANCE").to_string();
    for entry in value("EXECUTION_GUIDANCE_LINE_TOOLS")
        .as_array()
        .into_iter()
        .flatten()
    {
        let line = entry[0].as_str().unwrap_or_default();
        let needs = entry[1]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        if !needs.clone().any(|t| tools.contains(t)) {
            text = text.replace(line, "");
        }
    }
    text
}

fn tool_guidance_block(i: &PromptInputs) -> String {
    let t = i.tools;
    let mut parts: Vec<&str> = Vec::new();
    if t.contains("memory") {
        parts.push(memory_guidance(
            i.memory_enabled,
            i.user_profile_enabled,
            t.contains("skill_manage"),
        ));
    }
    if t.contains("session_search") {
        parts.push(s("SESSION_SEARCH_GUIDANCE"));
    }
    if t.contains("skill_manage") {
        parts.push(s("SKILLS_GUIDANCE"));
    }
    // ponytail: no kanban worker guidance — kanban is out of scope.
    parts.retain(|p| !p.is_empty());
    parts.join(" ")
}

fn guidance_parts(i: &PromptInputs) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let on = |k: &str| {
        i.config
            .get(k)
            .map(hermes_core::config::truthy)
            .unwrap_or(true)
    };
    if !i.tools.is_empty() {
        if on("agent.task_completion_guidance") {
            parts.push(s("TASK_COMPLETION_GUIDANCE").into());
        }
        if on("agent.parallel_tool_call_guidance") {
            parts.push(s("PARALLEL_TOOL_CALL_GUIDANCE").into());
        }
    }
    parts.push(tool_guidance_block(i));
    if i.tools.is_empty() {
        return parts;
    }
    if i.platform != "cron" && !i.oneshot {
        parts.push(s("STEER_CHANNEL_NOTE").into());
    }
    let enforce = list("TOOL_USE_ENFORCEMENT_MODELS");
    if model_gate(
        i.config.get("agent.tool_use_enforcement"),
        i.model,
        &enforce,
    ) {
        parts.push(s("TOOL_USE_ENFORCEMENT_GUIDANCE").into());
        let m = i.model.to_lowercase();
        if m.contains("gemini") || m.contains("gemma") {
            parts.push(s("GOOGLE_MODEL_OPERATIONAL_GUIDANCE").into());
        }
    }
    let exec = list("EXECUTION_GUIDANCE_MODELS");
    if model_gate(i.config.get("agent.execution_guidance"), i.model, &exec) {
        parts.push(execution_guidance_text(i.tools));
    }
    parts
}

/// `_resolve_platform_hint`: `platform_hints.<p>.{replace|append}`; a bare string appends.
fn resolve_platform_hint(config: &Config, platform: &str, default: &str) -> String {
    let spec = config.get("platform_hints").and_then(|o| o.get(platform));
    let (replace, append) = match spec {
        Some(Value::String(a)) => (String::new(), a.trim().to_string()),
        Some(Value::Object(o)) => {
            let f = |k: &str| {
                o.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string()
            };
            (f("replace"), f("append"))
        }
        _ => return default.to_string(),
    };
    let base = if replace.is_empty() {
        default.to_string()
    } else {
        replace
    };
    if append.is_empty() {
        base
    } else {
        format!("{base}\n\n{append}").trim().to_string()
    }
}

/// `_telegram_rich_messages_enabled`.
fn telegram_rich_messages(config: &Config) -> bool {
    let mut merged = serde_json::Map::new();
    for path in [
        "gateway.platforms.telegram.extra",
        "platforms.telegram.extra",
    ] {
        if let Some(Value::Object(o)) = config.get(path) {
            merged.extend(o.clone());
        }
    }
    merged
        .get("rich_messages")
        .is_some_and(hermes_core::config::truthy)
}

/// `_default_platform_hint`: built-in, else the adapter's hint plus its tool notes.
fn default_platform_hint(config: &Config, platform: &str, tools: &BTreeSet<String>) -> String {
    let mut hint = value("PLATFORM_HINTS")
        .get(platform)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if hint.is_empty()
        && let Some(h) = value("PLUGIN_PLATFORM_HINTS")
            .get(platform)
            .and_then(Value::as_str)
    {
        hint = h.to_string();
        let notes: Vec<&str> = value("PLUGIN_PLATFORM_HINT_TOOL_NOTES")
            .get(platform)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(t, _)| tools.contains(t.as_str()))
            .filter_map(|(_, n)| n.as_str())
            .collect();
        if !notes.is_empty() {
            hint = std::iter::once(hint.trim_end())
                .chain(notes)
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    if platform == "telegram" && !hint.is_empty() && telegram_rich_messages(config) {
        hint = format!("{} {}", hint.trim_end(), s("TELEGRAM_RICH_MESSAGES_HINT"));
    }
    hint
}

/// `platform_hint(agent)`.
pub fn platform_hint(
    config: &Config,
    platform: &str,
    tools: &BTreeSet<String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    let key = platform.trim().to_lowercase();
    let mut hint = resolve_platform_hint(config, &key, &default_platform_hint(config, &key, tools));
    let truthy_env = |k: &str| {
        env(k).is_some_and(|v| {
            matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    };
    if key == "tui"
        && !hint.is_empty()
        && truthy_env("HERMES_DESKTOP_TERMINAL")
        && !hint.contains(TUI_EMBEDDED_PANE_CLARIFIER)
    {
        hint.push_str(TUI_EMBEDDED_PANE_CLARIFIER);
    }
    if key == "cron" {
        let deliver = env("HERMES_CRON_AUTO_DELIVER_PLATFORM")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if !deliver.is_empty() && deliver != "cron" {
            let dh = resolve_platform_hint(
                config,
                &deliver,
                &default_platform_hint(config, &deliver, tools),
            );
            if !dh.is_empty() {
                hint = format!("{hint}\n\nDelivery destination ({deliver}): {dh}")
                    .trim()
                    .to_string();
            }
        }
    }
    hint
}

fn is_wsl() -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/version")
            .is_ok_and(|v| v.to_lowercase().contains("microsoft"))
}

#[cfg(target_os = "macos")]
fn host_label() -> String {
    let plist = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist")
        .unwrap_or_default();
    let ver = plist
        .split("<key>ProductVersion</key>")
        .nth(1)
        .and_then(|r| r.split("<string>").nth(1))
        .and_then(|r| r.split("</string>").next())
        .map(str::to_owned)
        .unwrap_or_else(uname_release);
    format!("macOS ({ver})")
}

#[cfg(windows)]
fn host_label() -> String {
    // ponytail: no build-number probe (Windows 11 = build ≥ 22000); reports the major version.
    "Windows (10)".to_string()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn host_label() -> String {
    if is_wsl() {
        return "WSL (Windows Subsystem for Linux)".into();
    }
    let sys = if cfg!(target_os = "linux") {
        "Linux"
    } else {
        std::env::consts::OS
    };
    format!("{sys} ({})", uname_release())
}

#[cfg(unix)]
fn uname_release() -> String {
    // SAFETY: uname fills the struct; release is NUL-terminated.
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) != 0 {
            return String::new();
        }
        std::ffi::CStr::from_ptr(u.release.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(not(unix))]
fn uname_release() -> String {
    String::new()
}

fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// The terminal backend (`TERMINAL_ENV`, bridged from `terminal.backend`).
pub fn terminal_backend(config: &Config, env: &dyn Fn(&str) -> Option<String>) -> String {
    env("TERMINAL_ENV")
        .or_else(|| config.get_str("terminal.backend").map(str::to_owned))
        .unwrap_or_else(|| "local".into())
        .trim()
        .to_lowercase()
}

/// `build_environment_hints`.
pub fn environment_hints(
    config: &Config,
    home: &Path,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    let backend = terminal_backend(config, env);
    let mut hints: Vec<String> = Vec::new();
    if REMOTE_BACKENDS.contains(&backend.as_str()) {
        // ponytail: no live backend probe (`_probe_remote_backend`); the fallback description is
        // what upstream shows when the probe does not answer at prompt-build time.
        let desc = value("BACKEND_FALLBACK_DESCRIPTIONS")
            .get(&backend)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("a {backend} environment (likely Linux)"));
        hints.push(format!(
            "Terminal backend: {backend}. Your `terminal`, `read_file`, `write_file`, `patch`, and `search_files` tools all operate inside {desc} — NOT on the machine where Hermes itself runs. The backend probe didn't respond at prompt-build time, so the sandbox's OS, current user, $HOME, and working directory are unknown from here. If you need them, probe directly with a terminal call like `uname -a && whoami && pwd`."
        ));
    } else {
        let scratch = home.join("cache").join("scratch");
        let lines = [
            format!("Host: {}", host_label()),
            format!("User home directory: {}", user_home().display()),
            format!("Current working directory: {}", cwd.display()),
            format!(
                "Scratch directory: {} (TMPDIR points here; write temporary files and probes there, never under the system temp dir; entries idle for 24h are pruned)",
                scratch.display()
            ),
        ];
        hints.push(lines.join("\n"));
        if cfg!(windows) {
            let last = hints.last_mut().unwrap();
            last.push_str("\nNote: on Windows, the machine hostname (e.g. from `hostname` or uname) is NOT the username. Use the 'User home directory' above to construct paths under C:\\Users\\<user>\\, never the hostname.");
            hints.push(s("WINDOWS_BASH_SHELL_HINT").into());
        }
    }
    if is_wsl() {
        hints.push(s("WSL_ENVIRONMENT_HINT").into());
    }
    let embedder = env("HERMES_ENVIRONMENT_HINT")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            config
                .get_str("agent.environment_hint")
                .map(|v| v.trim().to_string())
        });
    hints.extend(embedder);
    hints.retain(|h| !h.is_empty());
    hints.join("\n\n")
}

/// `_session_start_like`: lineage-root stamp, then the session id's, then `session_start`, then now.
fn session_start(i: &PromptInputs) -> DateTime<FixedOffset> {
    let now = i.clock.now;
    for cand in [i.root_session_id, Some(i.session_id)]
        .into_iter()
        .flatten()
    {
        if cand.len() >= 15
            && cand.as_bytes()[8] == b'_'
            && let Ok(naive) = NaiveDateTime::parse_from_str(&cand[..15], "%Y%m%d_%H%M%S")
            && let Some(local) = Local.from_local_datetime(&naive).earliest()
        {
            return local.with_timezone(now.offset());
        }
    }
    i.session_start
        .map(|s| s.with_timezone(now.offset()))
        .unwrap_or(now)
}

/// `_timestamp_line` (+ Session ID / Model / Provider / Platform trailer).
pub fn timestamp_line(i: &PromptInputs) -> String {
    let now = i.clock.now;
    let start = session_start(i);
    let zone = if i.clock.zone_bits.is_empty() {
        String::new()
    } else {
        format!(" ({})", i.clock.zone_bits.join(", "))
    };
    let mut line = format!(
        "Conversation started: {}{zone}",
        start.format("%A, %B %d, %Y")
    );
    if now.format("%Y%m%d").to_string() != start.format("%Y%m%d").to_string() {
        line.push_str(&format!(
            "\nToday's date (as of the last context rebuild): {} — trust this over the start date for what day it is now; query tools for exact time.",
            now.format("%A, %B %d, %Y")
        ));
    }
    let sid = i.pass_session_id.then_some(i.session_id);
    for (label, v) in [
        ("Session ID", sid),
        ("Model", Some(i.model)),
        ("Provider", Some(i.provider)),
        ("Platform", Some(i.platform)),
    ] {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            line.push_str(&format!("\n{label}: {v}"));
        }
    }
    line
}

/// `get_default_hermes_root` (the parent of `profiles/<name>` homes).
fn default_root(home: &Path) -> PathBuf {
    match home.parent() {
        Some(p) if p.file_name().is_some_and(|n| n == "profiles") => p
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.to_path_buf()),
        _ => home.to_path_buf(),
    }
}

/// `_active_profile_line`.
pub fn active_profile_line(home: &Path) -> String {
    let root = default_root(home);
    let profile = home
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "profiles"))
        .and_then(|_| home.file_name())
        .map(|n| n.to_string_lossy().into_owned());
    match profile {
        None => format!(
            "Active Hermes profile: default. Other profiles (if any) live under {}/profiles/<name>/. Each profile has its own skills/, plugins/, cron/, and memories/ that affect a different session than this one. Do not modify another profile's skills/plugins/cron/memories unless the user explicitly directs you to.",
            root.display()
        ),
        Some(name) => {
            let r = root.display();
            format!(
                "Active Hermes profile: {name}. This session reads and writes {}/. The default profile's data lives at {r}/skills/, {r}/plugins/, {r}/cron/, {r}/memories/ — those belong to a different session run from a different shell. Do NOT modify another profile's skills/plugins/cron/memories unless the user explicitly directs you to.",
                home.display()
            )
        }
    }
}

/// `build_system_prompt_parts`.
pub fn build(i: &PromptInputs) -> SystemPrompt {
    let limits = context_files::Limits::from_config(i.config, i.context_length);
    let mut cx = context_files::Ctx {
        limits: &limits,
        warnings: Vec::new(),
    };

    // ── stable ──
    let wants_soul = i.load_soul_identity || !i.skip_context_files;
    let soul = if wants_soul {
        context_files::load_soul_md(i.home, &mut cx)
    } else {
        None
    };
    let mut stable: Vec<String> = vec![soul.unwrap_or_else(|| s("DEFAULT_AGENT_IDENTITY").into())];
    if i.config.concise() {
        stable.push(CONCISE_BLOCK.into());
    }
    let help_slot = stable.len();
    stable.push(s("HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS").into());
    stable.extend(guidance_parts(i));
    if i.tools.contains("skill_view") && i.skills_index.contains("- hermes-agent:") {
        stable[help_slot] = s("HERMES_AGENT_HELP_GUIDANCE").into();
    }
    if i.provider == "alibaba" {
        let short = i.model.rsplit('/').next().unwrap_or(i.model);
        stable.push(format!(
            "You are powered by the model named {short}. The exact model ID is {}. When asked what model you are, always answer based on this information, not on any model name returned by the API.",
            i.model
        ));
    }
    // ponytail: no `skills.auto_load` pinned skill blocks and no coding-posture brief / workspace
    // snapshot (`agent.coding_context`); both need hermes-tools skill-command and git-probe ports.
    let env_hints = environment_hints(i.config, i.home, i.runtime_cwd, i.env);
    // ponytail: no host toolchain probe line (`environment_probe`): it reports the Python
    // toolchain of the Hermes host, which hermes-rs does not ship.
    stable.push(platform_hint(i.config, i.platform, i.tools, i.env));

    // ── context ──
    let mut context: Vec<String> = Vec::new();
    if let Some(m) = i.system_message {
        context.push(m.to_string());
    }
    if !i.skip_context_files {
        context.push(context_files::build_context_files_prompt(
            i.context_cwd,
            &mut cx,
        ));
    }

    // ── volatile ──
    let mut volatile: Vec<String> = vec![i.skills_index.to_string()];
    volatile.extend(i.memory_blocks.iter().cloned());
    volatile.push(active_profile_line(i.home));
    volatile.push(timestamp_line(i));
    if !env_hints.is_empty() {
        let hints = env_hints.replace(
            RUNTIME_ENVIRONMENT_HEADING,
            &format!("> {RUNTIME_ENVIRONMENT_HEADING}"),
        );
        volatile.push(format!(
            "{RUNTIME_ENVIRONMENT_HEADING}\n\n{hints}\n\n{RUNTIME_ENVIRONMENT_END}"
        ));
    }

    SystemPrompt {
        stable: join_tier(&stable),
        context: join_tier(&context),
        volatile: join_tier(&volatile),
        warnings: cx.warnings,
    }
}

/// `Current working directory: …` of a stored prompt's runtime block (`runtime_host_value`).
pub fn runtime_host_value(prompt: &str, label: &str) -> Option<String> {
    let start = prompt.rfind(RUNTIME_ENVIRONMENT_HEADING)?;
    let block = &prompt[start..];
    let end = block.find(RUNTIME_ENVIRONMENT_END).unwrap_or(block.len());
    let prefix = format!("{label}: ");
    block[..end]
        .lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .map(|v| v.trim().to_string())
}

#[cfg(test)]
mod tests;
