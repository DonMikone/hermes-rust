//! Tool registry, toolsets and built-in tools.
// Handlers mirror upstream keyword-heavy signatures and hook types; splitting them adds noise.
#![allow(clippy::type_complexity, clippy::too_many_arguments)]
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]

pub mod approval;
pub mod checkpoint;
pub mod clarify;
pub mod credential_files;
pub mod cronjob;
pub mod delegate;
pub mod difflib;
pub mod env_passthrough;
pub mod files;
pub mod fuzzy_match;
pub mod memory_tool;
pub mod pyjson;
pub mod redact;
pub mod registry;
pub mod results;
pub mod session_search;
pub mod skills;
pub mod spec;
pub mod state;
pub mod terminal;
pub mod todo;
pub mod toolsets;
pub mod web;

pub use registry::{Registry, tool_error};
pub use spec::{DynamicTool, ToolCtx, ToolResult, ToolSpec};
