//! Full-screen ratatui TUI (client of the owner). Owned by the TUI workstream.

/// Run the TUI until the user quits.
pub async fn run(launch: crate::launch::Launch) -> anyhow::Result<std::process::ExitCode> {
    let _ = launch;
    anyhow::bail!("the TUI is not available in this build")
}
