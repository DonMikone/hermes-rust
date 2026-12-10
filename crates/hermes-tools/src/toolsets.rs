//! Toolsets (`tools/toolsets.py`): the static `TOOLSETS` table, resolution (with runtime MCP
//! toolsets and aliases), session selection (`_select_tool_names`) and the platform resolver
//! (`_get_platform_tools`). Out-of-scope tools stay listed (names only) and simply resolve to
//! nothing at schema time because they are never registered.

use std::collections::{BTreeSet, HashSet};
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use crate::registry::Registry;

/// `_HERMES_CORE_TOOLS`.
pub const HERMES_CORE_TOOLS: &[&str] = &[
    "web_search",
    "web_extract",
    "terminal",
    "process_manage",
    "read_file",
    "write_file",
    "patch",
    "search_files",
    "vision_analyze",
    "image_generate",
    "skills_list",
    "skill_view",
    "skill_manage",
    "browser_exec",
    "browser_cdp",
    "browser_dialog",
    "browser_vault",
    "text_to_speech",
    "todo_list",
    "memory",
    "session_search",
    "clarify",
    "execute_code",
    "delegate_task",
    "cronjob_manage",
    "kanban_show",
    "kanban_list",
    "kanban_complete",
    "kanban_block",
    "kanban_request_review",
    "kanban_request_changes",
    "kanban_heartbeat",
    "kanban_comment",
    "kanban_create",
    "kanban_link",
    "kanban_unblock",
    "kanban_attach",
    "kanban_attach_url",
    "kanban_attachments",
    "computer_use",
    "manage_connections",
];

const WEBHOOK_SAFE_TOOLS: &[&str] = &["web_search", "web_extract", "vision_analyze", "clarify"];

/// Toolsets a client adds to its own sessions, never config.
pub const CLIENT_SURFACE_TOOLSETS: [&str; 3] = ["project", "desktop_ui", "catalog"];

/// One toolset definition.
#[derive(Debug, Clone)]
pub struct Toolset {
    pub description: String,
    pub tools: Vec<String>,
    pub includes: Vec<String>,
    pub posture: bool,
    /// Session platforms this toolset exists for (`platforms`).
    pub platforms: Option<Vec<&'static str>>,
}

fn ts(description: &str, tools: &[&str], includes: &[&str]) -> Toolset {
    Toolset {
        description: description.into(),
        tools: tools.iter().map(|s| (*s).to_owned()).collect(),
        includes: includes.iter().map(|s| (*s).to_owned()).collect(),
        posture: false,
        platforms: None,
    }
}

fn core_without(excluded: &[&str], kanban: bool) -> Vec<&'static str> {
    HERMES_CORE_TOOLS
        .iter()
        .copied()
        .filter(|t| !excluded.contains(t) && (kanban || !t.starts_with("kanban_")))
        .collect()
}

fn bundle(description: &str, extras: &[&str]) -> Toolset {
    let mut tools: Vec<&str> = HERMES_CORE_TOOLS.to_vec();
    tools.extend_from_slice(extras);
    ts(description, &tools, &[])
}

/// `TOOLSETS` (insertion order kept).
pub static TOOLSETS: LazyLock<Vec<(&'static str, Toolset)>> = LazyLock::new(|| {
    let coding = core_without(
        &[
            "image_generate",
            "text_to_speech",
            "cronjob_manage",
            "computer_use",
        ],
        false,
    );
    let browser: Vec<&str> = HERMES_CORE_TOOLS
        .iter()
        .copied()
        .filter(|t| t.starts_with("browser_"))
        .collect();
    let kanban: Vec<&str> = HERMES_CORE_TOOLS
        .iter()
        .copied()
        .filter(|t| t.starts_with("kanban_"))
        .collect();
    let acp: Vec<&str> = coding.iter().copied().filter(|t| *t != "clarify").collect();
    let mut v = vec![
        (
            "web",
            ts(
                "Web research and content extraction tools",
                &["web_search", "web_extract"],
                &[],
            ),
        ),
        (
            "search",
            ts(
                "Web search only (no content extraction/scraping)",
                &["web_search"],
                &[],
            ),
        ),
        (
            "x_search",
            ts(
                "Search X (Twitter) posts and threads via xAI's built-in x_search Responses tool. Read-only public X discovery; use the xurl skill for authenticated X API reads and account actions. Available when xAI credentials are configured (SuperGrok OAuth or XAI_API_KEY). Off by default; enable in `hermes tools` → X (Twitter) Search.",
                &["x_search"],
                &[],
            ),
        ),
        (
            "vision",
            ts("Image analysis and vision tools", &["vision_analyze"], &[]),
        ),
        (
            "video",
            ts(
                "Video analysis and understanding tools (opt-in, not in default toolset)",
                &["video_analyze"],
                &[],
            ),
        ),
        (
            "image_gen",
            ts(
                "Creative generation tools (images)",
                &["image_generate"],
                &[],
            ),
        ),
        (
            "video_gen",
            ts(
                "Video generation tools. Single ``video_generate`` tool covers text-to-video (prompt only) and image-to-video (prompt + image_url), plus reference-to-video. Provider-specific edit/extend workflows may appear as separate tools. Configure via ``hermes tools`` → Video Generation.",
                &["video_generate", "xai_video_edit", "xai_video_extend"],
                &[],
            ),
        ),
        (
            "computer_use",
            ts(
                "Background desktop control via cua-driver (macOS/Windows/Linux) — screenshots, mouse, keyboard, scroll, drag. Does NOT steal the user's cursor or keyboard focus. Works with any tool-capable model.",
                &["computer_use"],
                &[],
            ),
        ),
        (
            "terminal",
            ts(
                "Terminal/command execution and process management tools",
                &["terminal", "process_manage"],
                &[],
            ),
        ),
        (
            "skills",
            ts(
                "Access, create, edit, and manage skill documents with specialized instructions and knowledge",
                &["skills_list", "skill_view", "skill_manage"],
                &[],
            ),
        ),
        (
            "browser",
            ts(
                "Browser automation: drive a real browser with Python over CDP (navigate, click, type, extract, screenshots), raw CDP, dialogs and vault logins",
                &browser,
                &[],
            ),
        ),
        (
            "cronjob",
            ts(
                "Cronjob management tool - create, list, update, pause, resume, remove, and trigger scheduled tasks",
                &["cronjob_manage"],
                &[],
            ),
        ),
        (
            "file",
            ts(
                "File manipulation tools: read, write, patch (with fuzzy matching), and search (content + files)",
                &["read_file", "write_file", "patch", "search_files"],
                &[],
            ),
        ),
        (
            "tts",
            ts(
                "Text-to-speech: convert text to audio with Edge TTS (free), ElevenLabs, OpenAI, or xAI",
                &["text_to_speech"],
                &[],
            ),
        ),
        (
            "todo",
            ts(
                "Task planning and tracking for multi-step work",
                &["todo_list"],
                &[],
            ),
        ),
        (
            "memory",
            ts(
                "Persistent memory across sessions (personal notes + user profile)",
                &["memory"],
                &[],
            ),
        ),
        (
            "context_engine",
            ts(
                "Runtime tools exposed by the active context engine",
                &[],
                &[],
            ),
        ),
        (
            "session_search",
            ts(
                "Search and recall past conversations with summarization",
                &["session_search"],
                &[],
            ),
        ),
        (
            "connections",
            ts(
                "Remote connector discovery, execution, and account authorization",
                &["manage_connections"],
                &[],
            ),
        ),
        (
            "project",
            ts(
                "Desktop Projects — create/switch named workspaces (GUI sessions only)",
                &["desktop_project"],
                &[],
            ),
        ),
        (
            "bot_room",
            ts("Verified text-only Group Chat turn capabilities", &[], &[]),
        ),
        (
            "desktop_ui",
            ts(
                "Desktop GUI affordances — in-app terminal/browser panes, pane focus, reactions, appearance (GUI sessions only)",
                &[
                    "read_terminal",
                    "close_terminal",
                    "desktop_preview",
                    "drive_preview",
                    "annotate_preview",
                    "read_window_below",
                    "focus_pane",
                    "react_to_message",
                    "gui_tour",
                    "show_tip",
                    "set_theme",
                ],
                &[],
            ),
        ),
        (
            "onboarding",
            Toolset {
                platforms: Some(vec!["desktop"]),
                ..ts(
                    "First-run onboarding cards; folded in only for the onboarding chat (tui_gateway/methods_onboarding.py)",
                    &["setup_beat"],
                    &[],
                )
            },
        ),
        (
            "catalog",
            Toolset {
                platforms: Some(vec!["desktop"]),
                ..ts(
                    "Desktop catalog plugin/skill install requests through the approval card (GUI sessions only)",
                    &["manage_catalog"],
                    &[],
                )
            },
        ),
        (
            "clarify",
            ts(
                "Ask the user clarifying questions (multiple-choice or open-ended)",
                &["clarify"],
                &[],
            ),
        ),
        (
            "code_execution",
            ts(
                "Run Python scripts that call tools programmatically (reduces LLM round trips)",
                &["execute_code"],
                &[],
            ),
        ),
        (
            "delegation",
            ts(
                "Spawn subagents with isolated context for complex subtasks",
                &["delegate_task"],
                &[],
            ),
        ),
        (
            "kanban",
            ts(
                "Kanban multi-agent coordination — only active when the agent is spawned by the kanban dispatcher (HERMES_KANBAN_TASK env set). The dispatcher runs inside the gateway by default; see `kanban.dispatch_in_gateway` in config.yaml. Lets workers mark tasks done with structured handoffs, enter first-class review (request_review — not a block), return review changes, block for human input, heartbeat during long ops, comment on threads, attach files, and (for orchestrators) list, unblock, and fan out tasks.",
                &kanban,
                &[],
            ),
        ),
        (
            "discord",
            ts(
                "Discord read and participate tools (fetch messages, search members, create threads)",
                &["discord"],
                &[],
            ),
        ),
        (
            "discord_admin",
            ts(
                "Discord server management (list channels/roles, pin messages, assign roles)",
                &["discord_admin"],
                &[],
            ),
        ),
        (
            "debugging",
            ts(
                "Debugging and troubleshooting toolkit",
                &["terminal", "process_manage"],
                &["web", "file"],
            ),
        ),
        (
            "safe",
            ts(
                "Safe toolkit without terminal access",
                &[],
                &["web", "vision", "image_gen"],
            ),
        ),
        (
            "coding",
            Toolset {
                posture: true,
                ..ts(
                    "Coding-focused toolset: files, terminal, search, web docs, skills, todo, delegate, vision, browser",
                    &coding,
                    &[],
                )
            },
        ),
        (
            "hermes-acp",
            ts(
                "Editor integration (VS Code, Zed, JetBrains) — coding-focused tools without messaging, audio, or clarify UI",
                &acp,
                &[],
            ),
        ),
        (
            "hermes-api-server",
            ts(
                "OpenAI-compatible API server — full agent tools accessible via HTTP (no interactive UI tools like clarify or send_message)",
                &core_without(&["text_to_speech", "clarify", "computer_use"], false),
                &[],
            ),
        ),
        (
            "hermes-cli",
            bundle(
                "Full interactive CLI toolset - all default tools plus cronjob management",
                &[],
            ),
        ),
        (
            "hermes-cron",
            bundle(
                "Default cron toolset - same core tools as hermes-cli; gated by `hermes tools`",
                &[],
            ),
        ),
        (
            "hermes-telegram",
            bundle(
                "Telegram bot toolset - full access for personal use (terminal has safety checks)",
                &[],
            ),
        ),
        (
            "hermes-discord",
            bundle(
                "Discord bot toolset - full access (terminal has safety checks via dangerous command approval)",
                &["discord", "discord_admin"],
            ),
        ),
        (
            "hermes-whatsapp",
            bundle(
                "WhatsApp bot toolset - similar to Telegram (personal messaging, more trusted)",
                &[],
            ),
        ),
        (
            "hermes-slack",
            bundle(
                "Slack bot toolset - full access for workspace use (terminal has safety checks)",
                &[],
            ),
        ),
        (
            "hermes-signal",
            bundle(
                "Signal bot toolset - encrypted messaging platform (full access)",
                &[],
            ),
        ),
        (
            "hermes-bluebubbles",
            bundle(
                "BlueBubbles iMessage bot toolset - Apple iMessage via local BlueBubbles server",
                &[],
            ),
        ),
        (
            "hermes-email",
            bundle(
                "Email bot toolset - interact with Hermes via email (IMAP/SMTP)",
                &[],
            ),
        ),
        (
            "hermes-mattermost",
            bundle(
                "Mattermost bot toolset - self-hosted team messaging (full access)",
                &[],
            ),
        ),
        (
            "hermes-matrix",
            bundle(
                "Matrix bot toolset - decentralized encrypted messaging (full access)",
                &[],
            ),
        ),
        (
            "hermes-sms",
            bundle(
                "SMS bot toolset - interact with Hermes via SMS (Twilio)",
                &[],
            ),
        ),
        (
            "hermes-webhook",
            ts(
                "Webhook toolset - receive and process external webhook events",
                WEBHOOK_SAFE_TOOLS,
                &[],
            ),
        ),
        (
            "hermes-gateway",
            ts(
                "Gateway toolset - union of all messaging platform tools",
                &[],
                &[
                    "hermes-telegram",
                    "hermes-discord",
                    "hermes-whatsapp",
                    "hermes-slack",
                    "hermes-signal",
                    "hermes-bluebubbles",
                    "hermes-email",
                    "hermes-sms",
                    "hermes-mattermost",
                    "hermes-matrix",
                    "hermes-webhook",
                ],
            ),
        ),
    ];
    v.shrink_to_fit();
    v
});

/// `RETIRED_CORE_BUNDLES`.
pub static RETIRED_CORE_BUNDLES: LazyLock<Vec<(&'static str, Toolset)>> = LazyLock::new(|| {
    vec![
        (
            "hermes-weixin",
            bundle("Weixin toolset (retired; Weixin is the weixin plugin)", &[]),
        ),
        (
            "hermes-qqbot",
            bundle("QQ Bot toolset (retired; QQ Bot is the qqbot plugin)", &[]),
        ),
    ]
});

/// `_LEGACY_TOOLSET_MAP`.
pub const LEGACY_TOOLSET_MAP: &[(&str, &[&str])] = &[
    ("web_tools", &["web_search", "web_extract"]),
    ("terminal_tools", &["terminal"]),
    ("vision_tools", &["vision_analyze"]),
    ("image_tools", &["image_generate"]),
    (
        "skills_tools",
        &["skills_list", "skill_view", "skill_manage"],
    ),
    ("cronjob_tools", &["cronjob_manage"]),
    (
        "file_tools",
        &["read_file", "write_file", "patch", "search_files"],
    ),
    ("tts_tools", &["text_to_speech"]),
];

/// `CONFIGURABLE_TOOLSETS` (key, label, description).
pub const CONFIGURABLE_TOOLSETS: &[(&str, &str, &str)] = &[
    ("web", "🔍 Web Search & Scraping", "web_search, web_extract"),
    (
        "browser",
        "🌐 Browser Automation",
        "navigate, click, type, scroll",
    ),
    ("terminal", "💻 Terminal & Processes", "terminal, process"),
    ("file", "📁 File Operations", "read, write, patch, search"),
    ("code_execution", "⚡ Code Execution", "execute_code"),
    ("vision", "👁️  Vision / Image Analysis", "vision_analyze"),
    (
        "video",
        "🎬 Video Analysis",
        "video_analyze (requires video-capable model)",
    ),
    ("image_gen", "🎨 Image Generation", "image_generate"),
    (
        "video_gen",
        "🎬 Video Generation",
        "video_generate (text/image/reference)",
    ),
    (
        "x_search",
        "🐦 X (Twitter) Search",
        "x_search (requires xAI OAuth or XAI_API_KEY)",
    ),
    ("tts", "🔊 Text-to-Speech", "text_to_speech"),
    (
        "stt",
        "🎙️ Speech-to-Text",
        "voice transcription (gateway voice messages + voice mode)",
    ),
    ("skills", "📚 Skills", "list, view, manage"),
    ("todo", "📋 Task Planning", "todo_list"),
    (
        "kanban",
        "📌 Kanban",
        "opt-in task board tools for this platform",
    ),
    ("memory", "💾 Memory", "persistent memory across sessions"),
    (
        "context_engine",
        "🧩 Context Engine",
        "runtime tools from the active context engine",
    ),
    (
        "session_search",
        "🔎 Session Search",
        "search past conversations",
    ),
    (
        "connections",
        "🔌 Connections",
        "remote connector tools and account authorization",
    ),
    ("clarify", "❓ Clarifying Questions", "clarify"),
    ("delegation", "👥 Task Delegation", "delegate_task"),
    (
        "cronjob",
        "⏰ Cron Jobs",
        "create/list/update/pause/resume/run, with optional attached skills",
    ),
    (
        "discord",
        "💬 Discord (read/participate)",
        "fetch messages, search members, create thread",
    ),
    (
        "discord_admin",
        "🛡️  Discord Server Admin",
        "list channels/roles, pin, assign roles",
    ),
    (
        "computer_use",
        "🖱️  Computer Use (macOS/Windows/Linux)",
        "background desktop control via cua-driver",
    ),
];

/// `_DEFAULT_OFF_TOOLSETS`.
pub const DEFAULT_OFF_TOOLSETS: [&str; 8] = [
    "spotify",
    "discord",
    "discord_admin",
    "video",
    "video_gen",
    "x_search",
    "a2a",
    "kanban",
];

/// `_TOOLSET_PLATFORM_RESTRICTIONS`.
const TOOLSET_PLATFORM_RESTRICTIONS: [(&str, &str); 2] =
    [("discord", "discord"), ("discord_admin", "discord")];

/// `hermes_cli.platforms.PLATFORMS` (key, label, default toolset).
pub const PLATFORMS: &[(&str, &str, &str)] = &[
    ("cli", "🖥️  CLI", "hermes-cli"),
    ("telegram", "📱 Telegram", "hermes-telegram"),
    ("discord", "💬 Discord", "hermes-discord"),
    ("slack", "💼 Slack", "hermes-slack"),
    ("whatsapp", "📱 WhatsApp", "hermes-whatsapp"),
    (
        "whatsapp_cloud",
        "📱 WhatsApp Business (Cloud)",
        "hermes-whatsapp",
    ),
    ("signal", "📡 Signal", "hermes-signal"),
    ("bluebubbles", "💙 BlueBubbles", "hermes-bluebubbles"),
    ("email", "📧 Email", "hermes-email"),
    ("mattermost", "💬 Mattermost", "hermes-mattermost"),
    ("matrix", "💬 Matrix", "hermes-matrix"),
    ("webhook", "🔗 Webhook", "hermes-webhook"),
    ("api_server", "🌐 API Server", "hermes-api-server"),
    ("cron", "⏰ Cron", "hermes-cron"),
];

fn static_toolset(name: &str) -> Option<&'static Toolset> {
    TOOLSETS
        .iter()
        .chain(RETIRED_CORE_BUNDLES.iter())
        .find(|(n, _)| *n == name)
        .map(|(_, t)| t)
}

fn is_static(name: &str) -> bool {
    TOOLSETS.iter().any(|(n, _)| *n == name)
}

fn session_platform_gated(name: &str) -> bool {
    static_toolset(name).is_some_and(|t| t.platforms.is_some())
}

/// Toolset names registered only at runtime (MCP servers), shown as `mcp-<server>`.
fn plugin_toolset_names(reg: &Registry) -> BTreeSet<String> {
    reg.registered_toolset_names()
        .into_iter()
        .filter(|n| !is_static(n))
        .collect()
}

/// `get_toolset(name)` with registry merge (`include_registry`).
pub fn get_toolset(reg: &Registry, name: &str, include_registry: bool) -> Option<Toolset> {
    let st = static_toolset(name);
    if !include_registry {
        return st.cloned();
    }
    let aliases = reg.toolset_aliases();
    if let Some(t) = st {
        let mut tools: BTreeSet<String> = t.tools.iter().cloned().collect();
        tools.extend(reg.tool_names_for_toolset(name));
        if let Some(target) = aliases.get(name).filter(|a| *a != name) {
            tools.extend(reg.tool_names_for_toolset(target));
        }
        return Some(Toolset {
            tools: tools.into_iter().collect(),
            ..t.clone()
        });
    }
    let (registry_toolset, description) = if plugin_toolset_names(reg).contains(name) {
        let alias = aliases
            .iter()
            .find(|(a, c)| *c == name && !is_static(a) && *a != "all" && *a != "*")
            .map(|(a, _)| a);
        let d = match alias {
            Some(a) => format!("MCP server '{a}' tools"),
            None => format!("Plugin toolset: {name}"),
        };
        (name.to_owned(), d)
    } else {
        let target = aliases.get(name)?.clone();
        (target, format!("MCP server '{name}' tools"))
    };
    Some(Toolset {
        description,
        tools: reg.tool_names_for_toolset(&registry_toolset),
        includes: vec![],
        posture: false,
        platforms: None,
    })
}

/// Sorted names of all toolsets (static + runtime display names).
pub fn get_toolset_names(reg: &Registry) -> Vec<String> {
    let aliases = reg.toolset_aliases();
    let mut s: BTreeSet<String> = TOOLSETS.iter().map(|(n, _)| (*n).to_owned()).collect();
    for n in plugin_toolset_names(reg) {
        let display = aliases
            .iter()
            .find(|(a, c)| **c == n && !is_static(a) && *a != "all" && *a != "*")
            .map(|(a, _)| a.clone());
        s.insert(display.unwrap_or(n));
    }
    s.into_iter().collect()
}

pub fn validate_toolset(reg: &Registry, name: &str) -> bool {
    matches!(name, "all" | "*")
        || static_toolset(name).is_some()
        || plugin_toolset_names(reg).contains(name)
        || reg.toolset_aliases().contains_key(name)
}

/// `resolve_toolset`: sorted tool names of a toolset and its includes.
pub fn resolve_toolset(reg: &Registry, name: &str, include_registry: bool) -> Vec<String> {
    let mut visited = HashSet::new();
    resolve_inner(reg, name, &mut visited, include_registry)
}

fn resolve_inner(
    reg: &Registry,
    name: &str,
    visited: &mut HashSet<String>,
    include_registry: bool,
) -> Vec<String> {
    if name == "all" || name == "*" {
        let mut all = BTreeSet::new();
        for ts in get_toolset_names(reg) {
            if !session_platform_gated(&ts) {
                all.extend(resolve_inner(
                    reg,
                    &ts,
                    &mut visited.clone(),
                    include_registry,
                ));
            }
        }
        return all.into_iter().collect();
    }
    if !visited.insert(name.to_owned()) {
        return vec![];
    }
    let Some(t) = get_toolset(reg, name, include_registry) else {
        return if include_registry {
            plugin_platform_bundle(name)
        } else {
            vec![]
        };
    };
    let mut tools: BTreeSet<String> = t.tools.into_iter().collect();
    for inc in &t.includes {
        tools.extend(resolve_inner(reg, inc, visited, include_registry));
    }
    tools.into_iter().collect()
}

/// `_plugin_platform_bundle`: no plugin platforms in the Rust port.
fn plugin_platform_bundle(_name: &str) -> Vec<String> {
    vec![]
}

/// `bundle_non_core_tools`.
pub fn bundle_non_core_tools(reg: &Registry, name: &str) -> BTreeSet<String> {
    let core: HashSet<&str> = HERMES_CORE_TOOLS.iter().copied().collect();
    let Some(def) = get_toolset(reg, name, true) else {
        return resolve_toolset(reg, name, true)
            .into_iter()
            .filter(|t| !core.contains(t.as_str()))
            .collect();
    };
    let mut remove: BTreeSet<String> = def.tools.into_iter().collect();
    for inc in &def.includes {
        if let Some(d) = get_toolset(reg, inc, true) {
            remove.extend(d.tools);
        }
    }
    remove
        .into_iter()
        .filter(|t| !core.contains(t.as_str()))
        .collect()
}

static WARNED_DISABLED_BUNDLES: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn apply_selection(
    reg: &Registry,
    tools: &mut BTreeSet<String>,
    names: &[String],
    quiet: bool,
    disable: bool,
) {
    let (verb, icon) = if disable {
        ("Disabled", "🚫")
    } else {
        ("Enabled", "✅")
    };
    for name in names {
        let (label, resolved): (String, Vec<String>) = if validate_toolset(reg, name) {
            let posture = get_toolset(reg, name, true).is_some_and(|t| t.posture);
            if disable && (name.starts_with("hermes-") || posture) {
                let resolved: Vec<String> = bundle_non_core_tools(reg, name).into_iter().collect();
                if !quiet
                    && name.starts_with("hermes-")
                    && WARNED_DISABLED_BUNDLES
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(name.clone())
                {
                    tracing::info!(
                        "agent.disabled_toolsets contains platform-bundle name '{}'; core tools are preserved and only its platform-specific tools ({}) are removed. Bundle names usually belong in `toolsets:`, not `disabled_toolsets` (#33924).",
                        name,
                        if resolved.is_empty() {
                            "none".to_owned()
                        } else {
                            resolved.join(", ")
                        }
                    );
                }
                (format!("{verb} toolset"), resolved)
            } else {
                (format!("{verb} toolset"), resolve_toolset(reg, name, true))
            }
        } else if let Some((_, legacy)) = LEGACY_TOOLSET_MAP.iter().find(|(n, _)| n == name) {
            (
                format!("{verb} legacy toolset"),
                legacy.iter().map(|s| (*s).to_owned()).collect(),
            )
        } else {
            if !quiet {
                println!("⚠️  Unknown toolset: {name}");
            }
            continue;
        };
        if disable {
            for t in &resolved {
                tools.remove(t);
            }
        } else {
            tools.extend(resolved.iter().cloned());
        }
        if !quiet {
            let list = if resolved.is_empty() {
                "no tools".to_owned()
            } else {
                resolved.join(", ")
            };
            println!("{icon} {label} '{name}': {list}");
        }
    }
}

/// `_select_tool_names`: tool names of a session's enabled/disabled toolsets (before checks).
/// Disabled toolsets are subtracted last (#17309).
pub fn select_tool_names(
    reg: &Registry,
    enabled: Option<&[String]>,
    disabled: Option<&[String]>,
    quiet: bool,
) -> BTreeSet<String> {
    let mut tools = BTreeSet::new();
    match enabled {
        Some(e) => apply_selection(reg, &mut tools, e, quiet, false),
        None => {
            for ts in get_toolset_names(reg) {
                if !session_platform_gated(&ts) {
                    tools.extend(resolve_toolset(reg, &ts, true));
                }
            }
        }
    }
    if let Some(d) = disabled.filter(|d| !d.is_empty()) {
        apply_selection(reg, &mut tools, d, quiet, true);
    }
    tools
}

/// `session_disabled_toolsets`: disabled plus platform-gated toolsets the session platform lacks.
pub fn session_disabled_toolsets(
    disabled: Option<&[String]>,
    platform: &str,
) -> Option<Vec<String>> {
    let gated: Vec<String> = TOOLSETS
        .iter()
        .filter(|(n, t)| {
            t.platforms.as_ref().is_some_and(|p| !p.contains(&platform))
                && !disabled.unwrap_or(&[]).iter().any(|d| d == n)
        })
        .map(|(n, _)| (*n).to_owned())
        .collect();
    if gated.is_empty() {
        return disabled.map(<[String]>::to_vec);
    }
    let mut out = disabled.map(<[String]>::to_vec).unwrap_or_default();
    out.extend(gated);
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// Platform resolver

fn allowed_for_platform(ts: &str, platform: &str) -> bool {
    TOOLSET_PLATFORM_RESTRICTIONS
        .iter()
        .filter(|(t, _)| *t == ts)
        .all(|(_, p)| *p == platform)
}

fn restricted(ts: &str) -> Option<&'static str> {
    TOOLSET_PLATFORM_RESTRICTIONS
        .iter()
        .find(|(t, _)| *t == ts)
        .map(|(_, p)| *p)
}

fn platform_default_toolset(platform: &str) -> String {
    PLATFORMS
        .iter()
        .find(|(k, _, _)| *k == platform)
        .map_or_else(|| format!("hermes-{platform}"), |(_, _, d)| (*d).to_owned())
}

/// Python `ast.literal_eval` of a simple list literal of scalars (`['a', "b", 1]`).
pub fn parse_list_literal(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&c) = chars.peek() else { break };
        if c == '\'' || c == '"' {
            chars.next();
            let mut item = String::new();
            loop {
                match chars.next()? {
                    '\\' => item.push(chars.next()?),
                    ch if ch == c => break,
                    ch => item.push(ch),
                }
            }
            out.push(item);
        } else {
            let mut item = String::new();
            while chars.peek().is_some_and(|c| *c != ',') {
                item.push(chars.next()?);
            }
            let item = item.trim();
            match item {
                "True" | "False" | "None" => out.push(item.to_owned()),
                _ if item.parse::<f64>().is_ok() => out.push(item.to_owned()),
                _ => return None,
            }
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None => break,
            Some(',') => continue,
            Some(_) => return None,
        }
    }
    Some(out)
}

/// `parse_config_string_list`.
pub fn parse_config_string_list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => {
            if s.trim().starts_with('[')
                && let Some(l) = parse_list_literal(s)
            {
                return l;
            }
            vec![s.clone()]
        }
        Value::Array(a) => a.iter().map(crate::pyjson::py_str).collect(),
        _ => vec![],
    }
}

/// `parse_platform_toolsets_value`.
fn parse_platform_toolsets_value(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(a) => Some(a.iter().map(crate::pyjson::py_str).collect()),
        Value::String(s) if s.trim().starts_with('[') => parse_list_literal(s),
        _ => None,
    }
}

fn configurable_subset_of(
    reg: &Registry,
    tool_names: &BTreeSet<String>,
    platform: &str,
) -> BTreeSet<String> {
    CONFIGURABLE_TOOLSETS
        .iter()
        .filter(|(k, _, _)| allowed_for_platform(k, platform))
        .filter(|(k, _, _)| {
            let ts: BTreeSet<String> = resolve_toolset(reg, k, false).into_iter().collect();
            !ts.is_empty() && ts.is_subset(tool_names)
        })
        .map(|(k, _, _)| (*k).to_owned())
        .collect()
}

fn default_off_toolsets(platform: &str, explicitly_configured: bool) -> BTreeSet<String> {
    let mut off: BTreeSet<String> = DEFAULT_OFF_TOOLSETS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    if off.contains(platform) && restricted(platform).is_none() {
        off.remove(platform);
    }
    if explicitly_configured {
        off.retain(|ts| restricted(ts) != Some(platform));
    }
    off
}

fn resolve_preset(reg: &Registry, name: &str) -> Vec<String> {
    match RETIRED_CORE_BUNDLES.iter().find(|(n, _)| *n == name) {
        Some((_, t)) => t.tools.clone(),
        None => resolve_toolset(reg, name, true),
    }
}

fn platform_default_keys() -> BTreeSet<String> {
    let mut s: BTreeSet<String> = PLATFORMS.iter().map(|(_, _, d)| (*d).to_owned()).collect();
    s.extend(RETIRED_CORE_BUNDLES.iter().map(|(n, _)| (*n).to_owned()));
    s
}

fn xai_credentials_present(home: &std::path::Path) -> bool {
    hermes_core::config::get_env_value(home, "XAI_API_KEY").is_some_and(|v| !v.trim().is_empty())
        || std::env::var("XAI_API_KEY").is_ok_and(|v| !v.trim().is_empty())
}

fn recover_platform_native_toolsets(
    reg: &Registry,
    enabled: &mut BTreeSet<String>,
    platform: &str,
    skip: &BTreeSet<String>,
) {
    let universe: BTreeSet<String> =
        resolve_toolset(reg, &platform_default_toolset(platform), true)
            .into_iter()
            .collect();
    let configurable: BTreeSet<String> = CONFIGURABLE_TOOLSETS
        .iter()
        .flat_map(|(k, _, _)| resolve_toolset(reg, k, true))
        .collect();
    let mut claimed: BTreeSet<String> = enabled
        .iter()
        .flat_map(|k| resolve_toolset(reg, k, true))
        .collect();
    for (key, def) in TOOLSETS.iter() {
        let default_off_other = DEFAULT_OFF_TOOLSETS.contains(key) && *key != platform;
        if skip.contains(*key)
            || key.starts_with("hermes-")
            || default_off_other
            || !def.includes.is_empty()
            || def.posture
        {
            continue;
        }
        let tools: BTreeSet<String> = resolve_toolset(reg, key, false).into_iter().collect();
        if tools.is_empty() || !tools.is_subset(&universe) || tools.is_subset(&configurable) {
            continue;
        }
        if !tools.is_subset(&claimed) {
            enabled.insert((*key).to_owned());
            claimed.extend(tools);
        }
    }
}

/// MCP servers enabled in config (`enabled_mcp_server_names`).
pub fn enabled_mcp_server_names(config: &Value) -> BTreeSet<String> {
    config
        .get("mcp_servers")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, c)| c.is_object() && mcp_server_enabled(c))
                .map(|(n, _)| n.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// `tools.mcp.models.mcp_server_enabled`: enabled unless `enabled` is explicitly falsey.
fn mcp_server_enabled(cfg: &Value) -> bool {
    match cfg.get("enabled") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => !matches!(
            s.trim().to_lowercase().as_str(),
            "false" | "0" | "no" | "off" | ""
        ),
        v => crate::pyjson::truthy(v),
    }
}

fn merge_mcp_servers(
    config: &Value,
    toolset_names: &[String],
    passthrough: &BTreeSet<String>,
    include_default: bool,
) -> BTreeSet<String> {
    let enabled = enabled_mcp_server_names(config);
    let mut known = enabled.clone();
    if let Some(m) = config.get("mcp_servers").and_then(Value::as_object) {
        known.extend(m.keys().cloned());
    }
    let passthrough: BTreeSet<String> = passthrough
        .iter()
        .map(|ts| match ts.strip_prefix("mcp-") {
            Some(bare) if !known.contains(ts) && known.contains(bare) => bare.to_owned(),
            _ => ts.clone(),
        })
        .collect();
    let result: BTreeSet<String> = passthrough.difference(&known).cloned().collect();
    if toolset_names.iter().any(|t| t == "no_mcp") {
        return result.into_iter().filter(|t| t != "no_mcp").collect();
    }
    if include_default && passthrough.is_disjoint(&known) {
        return result.union(&enabled).cloned().collect();
    }
    result
        .union(&passthrough.intersection(&enabled).cloned().collect())
        .cloned()
        .collect()
}

fn context_engine_active(config: &Value) -> bool {
    match config.get("context") {
        Some(Value::Object(c)) => {
            let name = c
                .get("engine")
                .filter(|v| crate::pyjson::truthy(Some(v)))
                .map_or_else(
                    || "compressor".to_owned(),
                    |v| crate::pyjson::py_str(v).trim().to_lowercase(),
                );
            !name.is_empty() && name != "compressor"
        }
        _ => false,
    }
}

fn prune_disabled(
    reg: &Registry,
    enabled: BTreeSet<String>,
    disabled: &[String],
) -> BTreeSet<String> {
    let remaining: Vec<String> = enabled
        .into_iter()
        .filter(|n| !disabled.contains(n))
        .collect();
    let resolved: Vec<(String, BTreeSet<String>)> = remaining
        .into_iter()
        .map(|n| {
            let t = if validate_toolset(reg, &n) {
                resolve_toolset(reg, &n, true).into_iter().collect()
            } else {
                BTreeSet::new()
            };
            (n, t)
        })
        .collect();
    let mut surviving: BTreeSet<String> = resolved
        .iter()
        .flat_map(|(_, t)| t.iter().cloned())
        .collect();
    apply_selection(reg, &mut surviving, disabled, true, true);
    resolved
        .into_iter()
        .filter(|(_, t)| t.is_empty() || !t.is_disjoint(&surviving))
        .map(|(n, _)| n)
        .collect()
}

static WARNED_INVALID: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// `_get_platform_tools`: toolset names enabled for `platform` from `config` (the merged tree).
pub fn get_platform_tools(
    reg: &Registry,
    config: &Value,
    home: &std::path::Path,
    platform: &str,
    include_default_mcp_servers: bool,
) -> BTreeSet<String> {
    let raw = config
        .get("platform_toolsets")
        .and_then(|p| p.get(platform))
        .filter(|v| !v.is_null());
    let parsed = raw.and_then(parse_platform_toolsets_value);
    if let (Some(v), None) = (raw, &parsed)
        && WARNED_INVALID
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(platform.to_owned())
    {
        tracing::warn!(
            "platform_toolsets.{platform} is {}, expected a YAML list of toolset names (e.g. [terminal, file, web]) - falling back to the platform default. Run `hermes tools` to reconfigure.",
            crate::pyjson::py_str(v)
        );
    }
    let explicitly_configured = parsed.is_some();
    let names = parsed.unwrap_or_else(|| vec![platform_default_toolset(platform)]);
    let mut toolset_names = Vec::with_capacity(names.len());
    for n in names {
        if n == "hermes" {
            toolset_names.push("hermes-cli".to_owned());
            toolset_names.push("hermes-api-server".to_owned());
        } else {
            toolset_names.push(n);
        }
    }
    let configurable: BTreeSet<String> = CONFIGURABLE_TOOLSETS
        .iter()
        .map(|(k, _, _)| (*k).to_owned())
        .collect();
    let default_keys = platform_default_keys();
    let explicit_known = &configurable;

    let mut enabled = if toolset_names.iter().any(|t| explicit_known.contains(t)) {
        let mut e: BTreeSet<String> = toolset_names
            .iter()
            .filter(|t| explicit_known.contains(*t) && allowed_for_platform(t, platform))
            .cloned()
            .collect();
        let composite: BTreeSet<String> = toolset_names
            .iter()
            .filter(|t| !explicit_known.contains(*t) && static_toolset(t).is_some())
            .flat_map(|t| resolve_preset(reg, t))
            .collect();
        if !composite.is_empty() {
            let off = default_off_toolsets(platform, explicitly_configured);
            e.extend(
                configurable_subset_of(reg, &composite, platform)
                    .into_iter()
                    .filter(|t| !off.contains(t)),
            );
        }
        e
    } else {
        let all: BTreeSet<String> = toolset_names
            .iter()
            .flat_map(|t| resolve_preset(reg, t))
            .collect();
        let mut e = configurable_subset_of(reg, &all, platform);
        let mut off = default_off_toolsets(platform, explicitly_configured);
        if allowed_for_platform("x_search", platform) && xai_credentials_present(home) {
            e.insert("x_search".into());
            off.remove("x_search");
        }
        e.retain(|t| !off.contains(t));
        e
    };
    let skip: BTreeSet<String> = configurable.union(&default_keys).cloned().collect();
    recover_platform_native_toolsets(reg, &mut enabled, platform, &skip);

    let explicit_empty = explicitly_configured && toolset_names.is_empty();
    if context_engine_active(config) && !explicit_empty {
        enabled.insert("context_engine".into());
    }
    let passthrough: BTreeSet<String> = toolset_names
        .iter()
        .filter(|t| !explicit_known.contains(*t) && !default_keys.contains(*t))
        .cloned()
        .collect();
    if !explicit_empty {
        enabled.extend(merge_mcp_servers(
            config,
            &toolset_names,
            &passthrough,
            include_default_mcp_servers,
        ));
    }
    if !explicitly_configured
        && config
            .get("toolsets")
            .map(parse_config_string_list)
            .unwrap_or_default()
            .iter()
            .any(|t| t == "kanban")
    {
        enabled.insert("kanban".into());
    }
    if let Some(d) = config
        .get("agent")
        .and_then(|a| a.get("disabled_toolsets"))
        .filter(|d| crate::pyjson::truthy(Some(d)))
    {
        let names: Vec<String> = parse_config_string_list(d)
            .into_iter()
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        enabled = prune_disabled(reg, enabled, &names);
    }
    if explicitly_configured && !toolset_names.is_empty() {
        warn_all_invalid(reg, platform, &toolset_names);
    }
    enabled
}

fn warn_all_invalid(reg: &Registry, platform: &str, named: &[String]) {
    let own_bundle = platform_default_toolset(platform);
    if named
        .iter()
        .any(|t| validate_toolset(reg, t) || *t == own_bundle || t == "no_mcp")
    {
        return;
    }
    if WARNED_INVALID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(format!("{platform}\0all"))
    {
        tracing::warn!(
            "platform '{platform}' has no valid toolsets configured (unknown name(s): {}) - tools will be unavailable. Run `hermes tools` to reconfigure. See issue #38798.",
            named.join(", ")
        );
    }
}

/// `get_toolset_info`.
pub fn get_toolset_info(reg: &Registry, name: &str) -> Option<Value> {
    let t = get_toolset(reg, name, true)?;
    let resolved = resolve_toolset(reg, name, true);
    let resolved_len = resolved.len();
    Some(serde_json::json!({
        "name": name, "description": t.description, "direct_tools": t.tools, "includes": t.includes,
        "resolved_tools": resolved, "tool_count": resolved_len, "is_composite": !t.includes.is_empty(),
    }))
}
