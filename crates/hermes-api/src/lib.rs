//! hermes-api: the OpenAI-compatible API server the owner serves (upstream
//! `gateway/platforms/api_server*.py`) and the `hermes-rs dashboard` web UI backend (upstream
//! `hermes_cli/web_server*.py`, `web_routers/*`).

pub mod api;
pub mod dashboard;
pub mod util;

pub use api::{ApiServerConfig, serve_api};
pub use dashboard::{DashboardCommand, DashboardOptions, run_dashboard};
