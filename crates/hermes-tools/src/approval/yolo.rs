//! Session `/yolo`: toggle, restore and carry (`approval/yolo.py`).

use super::gate;

/// Flip (`enabled=None`) or set the bypass for `session_key`; returns the new state. `persist`
/// runs before the live flip, so a concurrent restore never revives a bypass being switched off.
pub fn toggle_session_yolo(
    session_key: &str,
    enabled: Option<bool>,
    persisted: bool,
    persist: Option<&dyn Fn(bool) -> Result<(), String>>,
) -> bool {
    let enabled =
        enabled.unwrap_or_else(|| !(persisted || gate::is_session_yolo_enabled(session_key)));
    if let Some(p) = persist
        && let Err(e) = p(enabled)
    {
        tracing::warn!("failed to persist session yolo={enabled} for {session_key}: {e}");
    }
    if enabled {
        gate::enable_session_yolo(session_key);
    } else {
        gate::disable_session_yolo(session_key);
    }
    enabled
}

/// Re-arm a persisted bypass in a fresh process; true when this call turned it on.
pub fn restore_session_yolo(session_key: &str, persisted: bool) -> bool {
    if session_key.is_empty()
        || !persisted
        || gate::yolo_frozen()
        || gate::is_session_yolo_enabled(session_key)
    {
        return false;
    }
    gate::enable_session_yolo(session_key);
    true
}

/// Seed a session's launch `--yolo` policy once per session boundary.
pub fn apply_launch_yolo(session_key: &str) {
    if session_key.is_empty() || gate::yolo_frozen() {
        return;
    }
    if gate::launch_yolo_mark(session_key) {
        gate::enable_session_yolo(session_key);
    }
}

/// Restore the authoritative routing value (including OFF) before launch seeding.
pub fn restore_gateway_yolo(session_key: &str, persisted: Option<bool>, launch: bool) {
    if session_key.is_empty() {
        return;
    }
    match persisted {
        None => {
            if launch {
                apply_launch_yolo(session_key);
            }
        }
        Some(p) => gate::restore_yolo_locked(session_key, p),
    }
}

/// Move the live bypass when the conversation continues under a new id.
pub fn transfer_session_yolo(old_key: &str, new_key: &str) {
    if old_key.is_empty()
        || new_key.is_empty()
        || old_key == new_key
        || !gate::is_session_yolo_enabled(old_key)
    {
        return;
    }
    gate::enable_session_yolo(new_key);
    gate::disable_session_yolo(old_key);
}

/// `model_config` for a session row being created, carrying a live bypass.
pub fn with_session_yolo(
    model_config: Option<serde_json::Value>,
    session_key: &str,
) -> Option<serde_json::Value> {
    if !gate::is_session_yolo_enabled(session_key) {
        return model_config;
    }
    let mut m = match model_config {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    m.insert("yolo_mode".into(), serde_json::Value::Bool(true));
    Some(serde_json::Value::Object(m))
}
