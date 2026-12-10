//! Static tool table entry. No trait objects: every tool is one `ToolSpec`.

use futures::future::BoxFuture;
use hermes_core::Config;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// Per-call context handed to schema builders, checks and handlers.
#[derive(Clone)]
pub struct ToolCtx {
    pub config: Arc<Config>,
    pub home: PathBuf,
    pub session_id: String,
    /// `cli`, `tui`, `telegram`, `discord`, `webhook`, `api_server`, `cron`, ...
    pub platform: String,
    pub cwd: PathBuf,
}

/// Tool output: the string the model sees (upstream tools return JSON strings).
pub type ToolResult = Result<String, String>;

pub struct ToolSpec {
    pub name: &'static str,
    pub toolset: &'static str,
    pub schema: fn(&ToolCtx) -> Value,
    pub check: fn(&ToolCtx) -> bool,
    pub handler: fn(ToolCtx, Value) -> BoxFuture<'static, ToolResult>,
}
