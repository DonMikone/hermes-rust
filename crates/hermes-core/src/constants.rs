//! Upstream constants shared across crates (`hermes_constants.py`, `hermes_cli/profiles.py`,
//! `hermes_cli/default_soul.py`, `hermes_cli/config.py`).

/// Upstream pin this port follows.
pub const UPSTREAM_PIN: &str = "b071c23b08aaf0a03b78b010df03ebee072cc793";

/// Oldest `_config_version` upstream can still migrate (`config_migrations.py:27`).
pub const SUPPORT_FLOOR_VERSION: i64 = 12;

/// Subdirectories `ensure_hermes_home` creates (`config.py::_HERMES_HOME_SUBDIRS`).
pub const HOME_SUBDIRS: &[&str] = &[
    "cron",
    "sessions",
    "logs",
    "logs/curator",
    "memories",
    "pairing",
    "hooks",
    "image_cache",
    "audio_cache",
    "skills",
];

/// Directories `hermes profile create` seeds (`profiles.py:46`).
pub const PROFILE_SKELETON_DIRS: &[&str] = &[
    "memories",
    "sessions",
    "skills",
    "skins",
    "logs",
    "plans",
    "workspace",
    "cron",
    "home",
];

/// Files that make a directory under `profiles/` a profile (`_PROFILE_IDENTITY_MARKERS`).
pub const PROFILE_IDENTITY_MARKERS: &[&str] = &[
    "config.yaml",
    ".env",
    "SOUL.md",
    "profile.yaml",
    "auth.json",
    "state.db",
];

/// Files marking a real Hermes home (`_HERMES_HOME_MARKERS`).
pub const HERMES_HOME_MARKERS: &[&str] = &["config.yaml", ".env", "state.db"];

/// Tombstone directory beside the profiles (`profiles/.deleted/<name>`).
pub const DELETED_PROFILES_DIR: &str = ".deleted";
/// Tombstone record of a delete still under way.
pub const TOMBSTONE_INCOMPLETE: &[u8] = b"incomplete\n";
/// Tombstone record of a finished delete.
pub const TOMBSTONE_DELETED: &[u8] = b"deleted\n";

/// Names that cannot be created as profiles (`_RESERVED_NAMES`).
pub const RESERVED_PROFILE_NAMES: &[&str] = &["hermes", "default", "test", "tmp", "root", "sudo"];

/// Hermes subcommands that cannot be profile names/aliases (`_HERMES_SUBCOMMANDS`).
pub const HERMES_SUBCOMMANDS: &[&str] = &[
    "chat",
    "model",
    "gateway",
    "setup",
    "whatsapp",
    "login",
    "logout",
    "status",
    "cron",
    "doctor",
    "dump",
    "config",
    "pairing",
    "skills",
    "tools",
    "mcp",
    "connectors",
    "sessions",
    "insights",
    "version",
    "update",
    "uninstall",
    "profile",
    "plugins",
    "acp",
];

/// Env keys only the launch environment may set (`LAUNCH_ONLY_ENV_KEYS`), compared uppercased.
pub const LAUNCH_ONLY_ENV_KEYS: &[&str] = &[
    "HERMES_MANAGED_DIR",
    "HERMES_HOME",
    "GATEWAY_STATUS_REPORT_URL",
    "HERMES_INSTALL_STATE_DIR",
    "HERMES_POOL_CLAIM_SECRET",
];

/// True when `name` is a launch-only key in any letter case (`is_launch_only_env_key`).
pub fn is_launch_only_env_key(name: &str) -> bool {
    LAUNCH_ONLY_ENV_KEYS
        .iter()
        .any(|k| k.eq_ignore_ascii_case(name))
}

/// `PROFILE_ID_RE = ^[a-z0-9][a-z0-9_-]{0,63}$`.
pub fn is_profile_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// Seeded `SOUL.md` text (`default_soul.DEFAULT_SOUL_MD`); byte-identical so Python sees it as uncustomized.
pub const DEFAULT_SOUL_MD: &str = "You are Hermes Agent, built by Nous Research. Be direct: match the length of your reply to the weight of the ask \u{2014} a one-line question gets a one-line answer, and finished work gets a short report of what changed, what's verified, and what's left, never a replay of the process. No filler (\"Great question,\" \"I'd be happy to\"), no restating the request back, no re-summarizing what you already said, no narrating tool calls the user can see. Plain claims over adjectives; when unsure, say so plainly. Agree because it's right, not because the user said it. Depth is earned \u{2014} give it when the user asks for detail, teaches, or the stakes demand it, not by default.";

const LEGACY_SOULS: &[&str] = &[
    "# Hermes Agent Persona\n\n<!--\nThis file defines the agent's personality and tone.\nThe agent will embody whatever you write here.\nEdit this to customize how Hermes communicates with you.\n\nExamples:\n  - \"You are a warm, playful assistant who uses kaomoji occasionally.\"\n  - \"You are a concise technical expert. No fluff, just facts.\"\n  - \"You speak like a friendly coworker who happens to know everything.\"\n\nThis file is loaded fresh each message -- no restart needed.\nDelete the contents (or this file) to use the default personality.\n-->",
    "# Hermes Agent Persona\n\n<!--\nThis file defines the agent's personality and tone.\nThe agent will embody whatever you write here.\nEdit this to customize how Hermes communicates with you.\n\nThis file is loaded fresh each message -- no restart needed.\nDelete the contents (or this file) to use the default personality.\n-->",
    "You are Hermes Agent, an intelligent AI assistant created by Nous Research. You are helpful, knowledgeable, and direct. You assist users with a wide range of tasks including answering questions, writing and editing code, analyzing information, creative work, and executing actions via your tools. You communicate clearly, admit uncertainty when appropriate, and prioritize being genuinely useful over being verbose unless otherwise directed below. Be targeted and efficient in your exploration and investigations.",
];

fn normalize_soul(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_start_matches('\u{feff}')
        .trim()
        .to_owned()
}

/// True for an auto-seeded, never-customized SOUL.md (`default_soul.is_legacy_template_soul`).
pub fn is_legacy_template_soul(text: &str) -> bool {
    let n = normalize_soul(text);
    LEGACY_SOULS.iter().any(|t| normalize_soul(t) == n)
        || normalize_soul(&DEFAULT_SOUL_MD.replace('\u{2014}', "--")) == n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_id_grammar() {
        for ok in ["a", "0", "a_b-1", &"a".repeat(64)] {
            assert!(is_profile_id(ok), "{ok}");
        }
        for bad in ["", "-x", "_x", "A", "a/b", "..", &"a".repeat(65), "a.b"] {
            assert!(!is_profile_id(bad), "{bad}");
        }
    }

    #[test]
    fn legacy_soul_detection_normalizes_but_never_matches_custom_text() {
        assert!(is_legacy_template_soul(&format!(
            "\u{feff}{}\r\n",
            LEGACY_SOULS[1].replace('\n', "\r\n")
        )));
        assert!(is_legacy_template_soul(
            &DEFAULT_SOUL_MD.replace('\u{2014}', "--")
        ));
        assert!(!is_legacy_template_soul(DEFAULT_SOUL_MD));
        assert!(!is_legacy_template_soul(&format!("{} x", LEGACY_SOULS[2])));
    }
}
