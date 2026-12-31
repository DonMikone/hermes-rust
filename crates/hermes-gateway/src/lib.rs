//! hermes-gateway: the per-profile owner process (upstream `gateway/`, `tui_gateway/`): process
//! files and owner election, the control socket and tickets, the canonical `hermes-gateway-v1`
//! WebSocket server and client, the session runtime, and the messaging-platform core
//! (pairing, authorization, delivery ledger, streaming, approvals) that `hermes-platforms`
//! adapters plug into.

pub mod agent;
pub mod agent_bridge;
pub mod authority;
pub mod authz;
pub mod chunking;
pub mod clarify_text;
pub mod client;
pub mod commands;
pub mod config;
pub mod control;
pub mod cron;
pub mod hide_dirs;
pub mod ledger;
pub mod maintenance;
pub mod media;
pub mod multiplex;
pub mod owner;
pub mod pairing;
pub mod platform;
pub mod prune_advisor;
pub mod routing;
pub mod runner;
pub mod runtime;
pub mod service;
pub mod session;
pub mod status;
pub mod stream;
pub mod tickets;
pub mod ws;

pub use config::GatewayConfig;
pub use platform::{
    BoxFut, ExecApprovalPrompt, Inbound, InboundSink, Interaction, InteractionReply, MediaKind,
    MessageEvent, MessageType, Metadata, PlatformAdapter, ProcessingOutcome, SendResult,
};
pub use session::SessionSource;

/// Poison-tolerant `Mutex` lock: a panicked holder never wedges the owner.
trait Guard<T> {
    fn guard(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> Guard<T> for std::sync::Mutex<T> {
    fn guard(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}
