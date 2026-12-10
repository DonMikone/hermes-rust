//! Durable commit of a compaction (`conversation_compression._commit_compaction`): the anti-growth guard,
//! then either in-place `archive_and_compact` (default, `compression.in_place: true`) or the legacy rotation
//! that ends the parent with `end_reason='compression'` and publishes a lineage child.

use super::text::estimate_messages_tokens;
use super::turns::COMPACTION_TAIL_MARKER;
use hermes_llm::Message;
use hermes_state::{CompressionChild, Record, Store};
use serde_json::Value;
use std::sync::Arc;

/// Commit parameters.
pub struct Commit {
    pub store: Arc<Store>,
    pub session_id: String,
    /// `estimate_messages_tokens` of the transcript the compressor read (anti-growth baseline).
    pub original_tokens: usize,
    /// `compression.in_place`.
    pub in_place: bool,
    /// Holder that owns the session's compression lock (`None` skips the lease check).
    pub lock_holder: Option<String>,
    /// Newest durable row already represented in the handoff; later active rows are re-sequenced after it.
    pub watermark: Option<i64>,
    /// The rebuilt system prompt stored with the row/child.
    pub system_prompt: Option<String>,
    /// Child model on rotation.
    pub model: Option<String>,
    /// Child `model_config` on rotation.
    pub model_config: Option<Record>,
    /// Child cwd on rotation (default: the parent's).
    pub cwd: Option<String>,
    /// `/compress here N`: exchanges kept verbatim after the compacted head.
    pub verbatim_tail: Vec<Message>,
}

/// The committed boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum Committed {
    /// Same session id; old rows archived (`active=0, compacted=1`).
    InPlace {
        session_id: String,
        messages: Vec<Message>,
    },
    /// Parent ended with `end_reason='compression'`; the conversation continues in `new_session_id`.
    Rotated {
        old_session_id: String,
        new_session_id: String,
        messages: Vec<Message>,
    },
    /// The candidate would have grown the transcript: nothing written (the caller records one
    /// ineffective strike and warns with `COMPRESSION_REFUSED_WOULD_GROW_WARNING`).
    RefusedWouldGrow,
}

impl Committed {
    /// The session id that is live after the commit.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Committed::InPlace { session_id, .. } => Some(session_id),
            Committed::Rotated { new_session_id, .. } => Some(new_session_id),
            Committed::RefusedWouldGrow => None,
        }
    }
}

/// `new_session_id`: `<YYYYmmdd_HHMMSS>_<6 hex>`.
pub fn new_session_id() -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!(
        "{}_{}",
        chrono::Local::now().format("%Y%m%d_%H%M%S"),
        &hex[..6]
    )
}

fn to_records(msgs: &[Message]) -> Vec<Record> {
    msgs.iter()
        .filter_map(|m| match serde_json::to_value(m) {
            Ok(Value::Object(o)) => Some(o),
            _ => None,
        })
        .collect()
}

/// `rejoin_compressed_head_and_tail`: concatenate, folding a same-role seam.
pub fn rejoin_head_and_tail(head: Vec<Message>, tail: &[Message]) -> Vec<Message> {
    if tail.is_empty() {
        return head;
    }
    if head.is_empty() {
        return tail.to_vec();
    }
    let mut head = head;
    let mut rest = tail;
    let (lr, fr) = (head.last().unwrap().role.clone(), tail[0].role.clone());
    if lr == fr && matches!(lr.as_str(), "user" | "assistant") {
        match (
            head.last().unwrap().content.as_ref(),
            tail[0].content.as_ref(),
        ) {
            (Some(Value::String(a)), Some(Value::String(b))) => {
                let joined = format!("{a}\n\n{b}");
                head.last_mut().unwrap().content = Some(Value::String(joined));
                rest = &tail[1..];
            }
            _ => head.push(Message {
                role: if fr == "user" {
                    "assistant".into()
                } else {
                    "user".into()
                },
                content: Some(Value::String(String::new())),
                ..Default::default()
            }),
        }
    }
    head.extend(rest.iter().cloned());
    head
}

/// Persist `compressed` (blocking; run inside `spawn_blocking`).
pub fn commit_blocking(c: Commit, mut compressed: Vec<Message>) -> hermes_state::Result<Committed> {
    for m in &mut compressed {
        m.extra.remove(COMPACTION_TAIL_MARKER);
    }
    // Anti-growth guard at the commit site.
    // ponytail: no `salvage_grown_transcript` pass; a growing candidate is refused outright.
    let (rough_in, rough_out) = (c.original_tokens, estimate_messages_tokens(&compressed));
    if rough_out > rough_in {
        tracing::warn!(
            "Compression refused: compressed transcript would be larger than the original (session={}, ~{rough_in} -> ~{rough_out} tokens); keeping the original transcript unchanged",
            c.session_id
        );
        return Ok(Committed::RefusedWouldGrow);
    }
    let persisted = rejoin_head_and_tail(compressed, &c.verbatim_tail);
    let mut records = to_records(&persisted);
    if c.in_place {
        let mut patch = Record::new();
        patch.insert("_proactive_prune_rearm_tokens".into(), Value::Null);
        patch.insert("_proactive_prune_cold_credit".into(), Value::Null);
        c.store.archive_and_compact(
            &c.session_id,
            &mut records,
            c.watermark,
            c.lock_holder.as_deref(),
            Some(&patch),
        )?;
        c.store
            .update_system_prompt(&c.session_id, c.system_prompt.as_deref())?;
        return Ok(Committed::InPlace {
            session_id: c.session_id,
            messages: persisted,
        });
    }
    let parent = c
        .store
        .get_session(&c.session_id)?
        .ok_or(hermes_state::Error::NotFound)?;
    let source = parent
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("cli")
        .to_string();
    let old_title = c.store.get_session_title(&c.session_id)?;
    let title_source = c.store.get_session_title_source(&c.session_id)?;
    let child_id = new_session_id();
    c.store.publish_compression_child(
        &CompressionChild {
            parent_session_id: &c.session_id,
            child_session_id: &child_id,
            source: &source,
            model: c.model.as_deref(),
            model_config: c.model_config.clone(),
            system_prompt: c.system_prompt.as_deref(),
            cwd: c.cwd.as_deref(),
            profile_name: None,
            compression_lock_holder: c.lock_holder.as_deref(),
            watermark: c.watermark,
            watermark_ceiling: None,
        },
        &mut records,
    )?;
    // The title is carried unchanged, keeping its provenance (an inherited auto title stays upgradeable).
    if let Some(title) = old_title {
        match c.store.set_session_title(&child_id, Some(&title)) {
            Ok(_) => {
                if let Some(src) = title_source {
                    let _ = c.store.set_session_title_source(&child_id, &src);
                }
            }
            Err(e) => tracing::debug!("Could not propagate title on compression: {e}"),
        }
    }
    Ok(Committed::Rotated {
        old_session_id: c.session_id,
        new_session_id: child_id,
        messages: persisted,
    })
}

/// Async wrapper: runs [`commit_blocking`] on the blocking pool.
pub async fn commit(c: Commit, compressed: Vec<Message>) -> hermes_state::Result<Committed> {
    tokio::task::spawn_blocking(move || commit_blocking(c, compressed))
        .await
        .unwrap_or_else(|e| {
            Err(hermes_state::Error::Invalid(format!(
                "compression commit task failed: {e}"
            )))
        })
}
