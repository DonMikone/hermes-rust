//! What an interactive front-end (REPL or TUI) needs to start a chat.

use serde_json::{Map, Value};
use std::path::PathBuf;

/// Resolved launch parameters for an interactive chat surface.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    /// Active Hermes home (profile directory).
    pub(crate) home: PathBuf,
    /// Resume this session id (`--resume` / `--continue`).
    pub(crate) resume: Option<String>,
    /// `-m/--model` override.
    pub(crate) model: Option<String>,
    /// `--provider` override.
    pub(crate) provider: Option<String>,
    /// `-t/--toolsets` (comma list, already split).
    pub(crate) toolsets: Vec<String>,
    /// `-s/--skills` preloaded skills.
    pub(crate) skills: Vec<String>,
    /// `--yolo`: auto-approve dangerous commands.
    pub(crate) yolo: bool,
    /// The remaining `_POLICY` creation flags (`reasoning`, `max_turns`, `base_url`, `api_key`,
    /// `ignore_rules`, `safe_mode`, `ignore_user_config`, `checkpoints`, `accept_hooks`,
    /// `pass_session_id`) plus the documented env opt-ins; ride `session.create` as-is.
    pub(crate) policy: Map<String, Value>,
    /// Initial prompt to submit immediately (`chat -q` in interactive surfaces is not used).
    pub(crate) initial_prompt: Option<String>,
}
