//! Providers, transports, error handling and the auxiliary client.

pub mod auxiliary;
pub mod client;
pub mod effort;
pub mod error;
pub mod fallback;
pub mod keepalive;
pub mod message;
pub mod profiles;
pub mod resolve;
pub mod retry;
pub mod stream;
pub mod think;
pub mod transport;
pub mod url;
pub mod usage;
pub mod wire;

pub use message::Message;
pub use transport::{ChatRequest, LlmError, StreamEvent, Transport};
