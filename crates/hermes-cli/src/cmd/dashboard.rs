//! `hermes-rs dashboard …` → hermes-api's dashboard backend (web UI enable check, Python-owner
//! refusal, asset download and serving live there).

use crate::cli::{DashboardArgs, DashboardCmd};
use hermes_api::{DashboardCommand, DashboardOptions};
use std::path::Path;

/// Entry.
pub(crate) fn run(home: &Path, a: DashboardArgs) -> i32 {
    let command = match a.command {
        Some(DashboardCmd::Password {
            username,
            password_stdin,
        }) => DashboardCommand::Password {
            username,
            password_stdin,
        },
        None if a.stop => DashboardCommand::Stop,
        None if a.status => DashboardCommand::Status,
        None => DashboardCommand::Serve,
    };
    let opts = DashboardOptions {
        home: home.to_path_buf(),
        host: a.host,
        port: a.port,
        no_open: a.no_open,
        command,
    };
    // `ExitCode` has no accessor; the dashboard returns 0, 1 or 3 (Python owner).
    let code = hermes_api::run_dashboard(opts);
    (0u8..=3)
        .find(|&c| code == std::process::ExitCode::from(c))
        .map_or(1, i32::from)
}
