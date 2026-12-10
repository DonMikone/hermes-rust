//! Process-wide tool state shared by every `ToolCtx` of one agent process: read tracking,
//! terminal environments, the process registry, env/credential passthrough, web cache.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Shared tool state (one per process; cheap to share via `Arc`).
#[derive(Default)]
pub struct ToolState {
    pub read_tracker: crate::files::tracking::ReadTracker,
    /// Per-path write locks for read-modify-write file tools.
    pub path_locks: crate::files::tracking::PathLocks,
    /// Session-registered env passthrough names (`env_passthrough._allowed`).
    pub env_passthrough: Mutex<BTreeSet<String>>,
    /// Registered credential files: container path → host path.
    pub credential_files: Mutex<BTreeMap<String, String>>,
    /// Last terminal cwd per task (`_session_cwd`), fed by the cwd marker.
    pub session_cwds: Mutex<HashMap<String, PathBuf>>,
    /// Background process registry.
    pub processes: Arc<crate::terminal::process::ProcessRegistry>,
    /// Live terminal environments per task (docker containers, local snapshot paths).
    pub terminals: crate::terminal::env::Environments,
    /// `web_extract` / `web_search` result cache.
    pub web_cache: crate::web::Cache,
}

impl ToolState {
    pub fn session_cwd(&self, task: &str) -> Option<PathBuf> {
        self.session_cwds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task)
            .cloned()
    }

    pub fn record_session_cwd(&self, task: &str, cwd: PathBuf) {
        self.session_cwds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task.to_owned(), cwd);
    }
}
