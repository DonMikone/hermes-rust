//! Agent loop, prompt builder, compression, hooks and subagents.

pub mod agent;
pub mod budget;
pub mod compaction;
pub mod compress;
pub mod control;
pub mod event;
pub mod guards;
pub mod hooks;
pub mod keepalive;
pub mod mcp;
pub mod persist;
pub mod planner;
pub mod prompt;
pub mod reasoning;
pub mod review;
pub mod runtime;
pub mod strings;
pub mod subagent;
pub mod title;
pub mod tools_exec;
pub mod turn;

pub use agent::{Agent, AgentError, AgentOptions};
pub use control::Control;
pub use event::{Event, UsagePayload};
pub use turn::{TurnInput, TurnResult};

/// Where a turn streams its events (gateway / CLI / API consumers own the receiver).
pub type EventSink = tokio::sync::mpsc::UnboundedSender<Event>;
