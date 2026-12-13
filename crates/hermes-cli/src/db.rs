//! Read-only `state.db` access for CLI views (the owner is the only writer).

use std::path::Path;

/// Open `<home>/state.db` read-only; `None` when it does not exist.
pub(crate) fn open_ro(home: &Path) -> Option<hermes_state::Store> {
    let db = home.join("state.db");
    if !db.exists() {
        return None;
    }
    hermes_state::Store::open(
        &db,
        hermes_state::OpenOptions {
            read_only: true,
            ..Default::default()
        },
    )
    .ok()
}

/// Messages of a session as upstream conversation dicts.
pub(crate) fn conversation(home: &Path, session_id: &str) -> Vec<hermes_state::Record> {
    open_ro(home)
        .and_then(|s| s.get_messages(session_id, &Default::default()).ok())
        .unwrap_or_default()
}
