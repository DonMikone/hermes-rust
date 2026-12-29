//! MCP client for hermes-rs (port of upstream `tools/mcp/` @ b071c23b): stdio, Streamable HTTP
//! and legacy SSE transports with handshake-era and 2026-07-28 (`server/discover`) negotiation,
//! tool/resource/prompt/event tools, sampling, elicitation, OAuth, reconnect/park supervision,
//! lazy servers with a schema cache, and the trust/spend policy.
//!
//! Integrators create one [`McpManager`] per Hermes home, call [`McpManager::discover`] with the
//! config tree, expose [`McpManager::tools`] to the model and route calls through
//! [`McpManager::call`].

mod elicitation;
mod errors;
mod events;
mod hooks;
mod manager;
mod oauth;
mod osv;
mod policy;
mod render;
mod schema;
mod security;
mod server;
mod session;
mod transport;
mod util;

pub mod config;

pub use errors::McpError;
pub use events::{EventStore, callback_base, route_name};
pub use hooks::{
    CallContext, ConsentAnswer, ConsentFn, ConsentRequest, FormAsker, FormReply, Hooks, ProgressFn,
    Question, SamplingFn, SamplingRequest, SamplingResponse, SamplingToolCall, TrustGrantedFn,
};
pub use manager::{McpManager, McpOptions, McpTool, ReconcileReport};
pub use oauth::{
    AuthorizationCode, OAuthProvider, OAuthToken, OAuthUi, TokenStorage, remove_oauth_tokens,
};
pub use policy::{mask_secret_fields, trust_approval_key};
pub use schema::{
    MCP_TOOL_NAME_PREFIX, format_reconcile_notice, prefixed_tool_name, sanitize_name_component,
};
pub use security::validate_mcp_server_entry;
pub use server::Sleeper;
pub use session::META_SESSION;
pub use transport::{stderr_log_path, tail_server_stderr};
