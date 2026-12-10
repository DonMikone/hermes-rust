//! hermes-memory: persistent agent memory.
//!
//! - [`builtin`]: upstream `MEMORY.md` / `USER.md` store (`§`-delimited, char limits, `.lock`
//!   flock, threat scan, drift guard), with the `memory` tool in [`tool`].
//! - [`articles`]: Rust-own article backends ([`okf`] bundle or [`sqlite`] database) with an
//!   index-in-prompt, `§`-mirroring to `MEMORY.md`/`USER.md` ([`mirror`]) and backend switching
//!   ([`switch`]).
//! - [`threat`]: shared prompt-injection / exfiltration scanner (also used by tools).
//!
//! [`Memory`] is the facade the agent holds: open by config, frozen prompt blocks, tool dispatch.

pub mod articles;
pub mod builtin;
mod fsutil;
pub mod mirror;
pub mod okf;
mod pyjson;
pub mod sqlite;
pub mod switch;
pub mod threat;
pub mod tool;

use std::path::{Path, PathBuf};

use serde_json::Value;

pub use articles::{Article, ArticleMemory};
pub use builtin::MemoryStore;
pub use switch::{SwitchReport, switch_backend};

/// Which store a write goes to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Target {
    /// Agent notes (`MEMORY.md`).
    #[default]
    Memory = 0,
    /// User profile (`USER.md`).
    User = 1,
}

impl Target {
    pub fn parse(s: &str) -> Option<Target> {
        match s {
            "memory" => Some(Target::Memory),
            "user" => Some(Target::User),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Target::Memory => "memory",
            Target::User => "user",
        }
    }
}

/// Memory backend (`hermes_rs.memory.backend`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Builtin,
    Okf,
    Sqlite,
}

impl Backend {
    pub fn parse(s: &str) -> Option<Backend> {
        match s {
            "builtin" => Some(Backend::Builtin),
            "okf" => Some(Backend::Okf),
            "sqlite" => Some(Backend::Sqlite),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Builtin => "builtin",
            Backend::Okf => "okf",
            Backend::Sqlite => "sqlite",
        }
    }
}

/// Memory settings resolved from `config.yaml` (upstream `memory.*` + `hermes_rs.memory.*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryConfig {
    pub memory_char_limit: usize,
    pub user_char_limit: usize,
    pub memory_enabled: bool,
    pub user_profile_enabled: bool,
    pub backend: Backend,
    pub article_char_limit: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        MemoryConfig {
            memory_char_limit: 2200,
            user_char_limit: 1375,
            memory_enabled: true,
            user_profile_enabled: true,
            backend: Backend::Builtin,
            article_char_limit: 8000,
        }
    }
}

/// Upstream `utils.env.is_truthy_value`.
fn is_truthy_value(v: Option<&Value>, default: bool) -> bool {
    match v {
        None | Some(Value::Null) => default,
        Some(Value::String(s)) => matches!(
            s.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        other => pyjson::truthy(other),
    }
}

fn as_usize(v: Option<&Value>, default: usize) -> usize {
    match v {
        Some(Value::Number(n)) => n.as_u64().map_or(default, |n| n as usize),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

impl MemoryConfig {
    /// Resolve from the merged config; an unknown `hermes_rs.memory.backend` is an error naming
    /// the valid values.
    pub fn from_config(cfg: &hermes_core::Config) -> Result<MemoryConfig, String> {
        let d = MemoryConfig::default();
        let backend = match cfg.get("hermes_rs.memory.backend") {
            None | Some(Value::Null) => Backend::Builtin,
            Some(v) => {
                let s = pyjson::py_str(v);
                Backend::parse(s.trim()).ok_or_else(|| {
                    format!("hermes_rs.memory.backend: unknown backend '{s}' (valid: builtin, okf, sqlite)")
                })?
            }
        };
        Ok(MemoryConfig {
            memory_char_limit: as_usize(cfg.get("memory.memory_char_limit"), d.memory_char_limit),
            user_char_limit: as_usize(cfg.get("memory.user_char_limit"), d.user_char_limit),
            memory_enabled: is_truthy_value(cfg.get("memory.memory_enabled"), true),
            user_profile_enabled: is_truthy_value(cfg.get("memory.user_profile_enabled"), true),
            backend,
            article_char_limit: as_usize(
                cfg.get("hermes_rs.memory.article_char_limit"),
                d.article_char_limit,
            ),
        })
    }

    pub fn char_limit(&self, target: Target) -> usize {
        match target {
            Target::Memory => self.memory_char_limit,
            Target::User => self.user_char_limit,
        }
    }

    pub fn target_enabled(&self, target: Target) -> bool {
        match target {
            Target::Memory => self.memory_enabled,
            Target::User => self.user_profile_enabled,
        }
    }

    /// Upstream `check_memory_requirements`: the tool exists when any store is enabled.
    pub fn tool_available(&self) -> bool {
        self.memory_enabled || self.user_profile_enabled
    }
}

/// Write-approval decision (upstream `approval.write_approval.GateDecision`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    /// The user denied the write; the message is returned to the model.
    Blocked(String),
    /// Stage the write for later approval; the message is returned with the pending id.
    Staged(String),
}

/// Approval gate wired by the tools/agent layer (`memory.write_approval`, pending store).
pub trait WriteGate {
    /// Running in an unattended background-review fork (destructive ops are staged).
    fn unattended_review(&self) -> bool {
        false
    }
    /// Decide a write (upstream `evaluate_gate(MEMORY, inline_summary, inline_detail)`).
    fn evaluate(&mut self, summary: &str, detail: &str) -> GateDecision;
    /// Stage `payload` under `pending/memory/`; returns the pending id.
    fn stage(&mut self, payload: &Value, summary: &str) -> Result<String, String>;
}

/// Gate that allows every write (write approval off).
pub struct NoGate;

impl WriteGate for NoGate {
    fn evaluate(&mut self, _: &str, _: &str) -> GateDecision {
        GateDecision::Allow
    }
    fn stage(&mut self, _: &Value, _: &str) -> Result<String, String> {
        Err("write approval is off".into())
    }
}

/// `1234567` → `"1,234,567"` (Python `f"{n:,}"`).
pub(crate) fn group_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `<home>/memories`.
pub fn memories_dir(home: &Path) -> PathBuf {
    home.join("memories")
}

/// The agent's memory: one backend, opened from config.
pub enum Memory {
    Builtin(MemoryStore),
    Articles(Box<ArticleMemory>),
}

/// Error opening a memory backend.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Other(String),
}

impl Memory {
    /// Open the configured backend under `<home>/memories` and capture the prompt snapshot.
    /// Article backends first import `MEMORY.md`/`USER.md` changes made by Python Hermes.
    pub fn open(home: &Path, cfg: &MemoryConfig) -> Result<Memory, MemoryError> {
        let dir = memories_dir(home);
        Ok(match cfg.backend {
            Backend::Builtin => {
                let mut s = MemoryStore::new(dir, cfg.memory_char_limit, cfg.user_char_limit);
                s.memory_enabled = cfg.memory_enabled;
                s.user_profile_enabled = cfg.user_profile_enabled;
                s.load_from_disk();
                Memory::Builtin(s)
            }
            backend => Memory::Articles(Box::new(ArticleMemory::open(&dir, backend, cfg.clone())?)),
        })
    }

    /// Frozen prompt blocks of the enabled stores (MEMORY first, then USER).
    pub fn prompt_blocks(&self) -> Vec<String> {
        [Target::Memory, Target::User]
            .into_iter()
            .filter_map(|t| match self {
                Memory::Builtin(s) => s
                    .target_enabled(t)
                    .then(|| s.format_for_system_prompt(t))
                    .flatten()
                    .map(str::to_owned),
                Memory::Articles(a) => a.format_for_system_prompt(t).map(str::to_owned),
            })
            .collect()
    }

    /// Re-read from disk and re-capture the prompt snapshot (after compression).
    pub fn reload(&mut self) -> Result<(), MemoryError> {
        match self {
            Memory::Builtin(s) => s.load_from_disk(),
            Memory::Articles(a) => a.load()?,
        }
        Ok(())
    }

    /// Run one `memory` tool call; returns the JSON result string.
    pub fn handle(&mut self, args: &Value, gate: &mut dyn WriteGate) -> String {
        match self {
            Memory::Builtin(s) => tool::handle(Some(s), args, gate),
            Memory::Articles(a) => a.handle(args, gate),
        }
    }

    /// Replay a staged write (`/memory approve`).
    pub fn apply_pending(&mut self, payload: &Value) -> Value {
        match self {
            Memory::Builtin(s) => Value::Object(tool::apply_memory_pending(payload, s)),
            Memory::Articles(a) => a.apply_pending(payload),
        }
    }

    /// The `memory` tool schema (`{name, description, parameters}`) for this backend.
    pub fn schema(&self) -> Value {
        match self {
            Memory::Builtin(s) => tool::builtin_schema(s.memory_enabled, s.user_profile_enabled),
            Memory::Articles(a) => articles::schema(a.config()),
        }
    }

    /// Call at each turn start.
    pub fn reset_consolidation_failures(&mut self) {
        if let Memory::Builtin(s) = self {
            s.reset_consolidation_failures();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_grouping() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(2200), "2,200");
        assert_eq!(group_thousands(1234567), "1,234,567");
    }

    #[test]
    fn config_resolution() {
        let cfg = hermes_core::Config {
            tree: serde_json::json!({
                "memory": {"memory_char_limit": 4400, "user_char_limit": "2750", "user_profile_enabled": "off"},
                "hermes_rs": {"memory": {"backend": "okf", "article_char_limit": 100}},
            }),
        };
        let m = MemoryConfig::from_config(&cfg).unwrap();
        assert_eq!(
            (
                m.memory_char_limit,
                m.user_char_limit,
                m.backend,
                m.article_char_limit
            ),
            (4400, 2750, Backend::Okf, 100)
        );
        assert!(m.memory_enabled && !m.user_profile_enabled);
        let bad = hermes_core::Config {
            tree: serde_json::json!({"hermes_rs": {"memory": {"backend": "redis"}}}),
        };
        assert_eq!(
            MemoryConfig::from_config(&bad).unwrap_err(),
            "hermes_rs.memory.backend: unknown backend 'redis' (valid: builtin, okf, sqlite)"
        );
    }
}
