//! Session persistence through `hermes-state` (`agent/session_persistence.py`): lazy session row,
//! append-only incremental flush of the live transcript, system-prompt snapshot, token counters.
//! The store API is blocking; every call runs on the blocking pool.

use hermes_llm::Message;
use hermes_state::{NewSession, Record, Store, TokenUsage};
use serde_json::Value;
use std::sync::Arc;

/// Flags of private scaffolding rows that are never persisted (`_EPHEMERAL_SCAFFOLDING_FLAGS` +
/// the length-continuation trail until it is absorbed).
pub const EPHEMERAL_FLAGS: &[&str] = &[
    "_empty_recovery_synthetic",
    "_empty_terminal_sentinel",
    "_thinking_prefill",
    "_verification_stop_synthetic",
    "_pre_verify_synthetic",
    "_kanban_stop_synthetic",
    "_dropped_toolcall_nudge",
];

pub fn is_ephemeral(m: &Message) -> bool {
    EPHEMERAL_FLAGS
        .iter()
        .any(|f| m.extra.get(*f).is_some_and(hermes_core::config::truthy))
}

/// A message as the store's row dict (upstream message-dict keys; `_`-keys are dropped by the store).
pub fn to_record(m: &Message) -> Record {
    match serde_json::to_value(m) {
        Ok(Value::Object(o)) => o,
        _ => Record::new(),
    }
}

/// A stored row back into a message.
pub fn from_record(r: Record) -> Option<Message> {
    serde_json::from_value(Value::Object(r)).ok()
}

/// Run a blocking store call off the async runtime.
pub async fn blocking<T: Send + 'static>(
    store: &Arc<Store>,
    f: impl FnOnce(&Store) -> hermes_state::Result<T> + Send + 'static,
) -> hermes_state::Result<T> {
    let s = store.clone();
    match tokio::task::spawn_blocking(move || f(&s)).await {
        Ok(r) => r,
        Err(e) => Err(hermes_state::Error::Invalid(format!(
            "store task failed: {e}"
        ))),
    }
}

/// Create the session row (idempotent: unset fields never overwrite).
pub async fn ensure_session(store: &Arc<Store>, row: NewSession) -> hermes_state::Result<()> {
    blocking(store, move |s| s.create_session(&row)).await
}

/// Append `msgs` (already filtered) in one transaction.
pub async fn append(
    store: &Arc<Store>,
    session_id: &str,
    msgs: Vec<Record>,
) -> hermes_state::Result<usize> {
    if msgs.is_empty() {
        return Ok(0);
    }
    let sid = session_id.to_string();
    blocking(store, move |s| {
        let mut msgs = msgs;
        s.append_messages_batch(&sid, &mut msgs, None)
    })
    .await
}

/// Store the assembled system prompt snapshot.
pub async fn save_system_prompt(
    store: &Arc<Store>,
    session_id: &str,
    prompt: String,
) -> hermes_state::Result<()> {
    let sid = session_id.to_string();
    blocking(store, move |s| s.update_system_prompt(&sid, Some(&prompt))).await
}

/// Add one API call's usage to the session counters.
pub async fn add_usage(
    store: &Arc<Store>,
    session_id: &str,
    source: &str,
    u: TokenUsage,
) -> hermes_state::Result<()> {
    let (sid, src) = (session_id.to_string(), source.to_string());
    blocking(store, move |s| s.update_token_counts(&sid, &u, Some(&src))).await
}

/// Load a session's replay history (lineage-aware, active rows only) and its stored prompt.
pub async fn load_history(
    store: &Arc<Store>,
    session_id: &str,
) -> hermes_state::Result<(Vec<Message>, Option<String>)> {
    let sid = session_id.to_string();
    blocking(store, move |s| {
        let rows = s.get_messages_as_conversation(&sid, true, false, false)?;
        let prompt = s.get_session(&sid)?.and_then(|r| {
            r.get("system_prompt")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        Ok((rows.into_iter().filter_map(from_record).collect(), prompt))
    })
    .await
}
