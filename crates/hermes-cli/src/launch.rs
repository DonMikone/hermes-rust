//! What an interactive front-end (REPL or TUI) needs to start a chat.

use std::path::PathBuf;

/// Resolved launch parameters for an interactive chat surface.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    /// Active Hermes home (profile directory).
    pub home: PathBuf,
    /// Resume this session id (`--resume` / `--continue`).
    pub resume: Option<String>,
    /// `-m/--model` override.
    pub model: Option<String>,
    /// `--provider` override.
    pub provider: Option<String>,
    /// `-t/--toolsets` (comma list, already split).
    pub toolsets: Vec<String>,
    /// `-s/--skills` preloaded skills.
    pub skills: Vec<String>,
    /// `--yolo`: auto-approve dangerous commands.
    pub yolo: bool,
    /// Initial prompt to submit immediately (`chat -q` in interactive surfaces is not used).
    pub initial_prompt: Option<String>,
}
