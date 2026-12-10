//! Write-approval gate and pending store for memory and skill writes (`approval/write_approval.py`).

use super::context;
use crate::ToolCtx;
use hermes_core::fsutil::{Mode, atomic_write};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const MEMORY: &str = "memory";
pub const SKILLS: &str = "skills";

/// Result of evaluating the write gate; exactly one flag is true.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateDecision {
    /// Do the real write.
    pub allow: bool,
    /// The user denied the inline prompt (`message` says why).
    pub blocked: bool,
    /// The caller must `stage_write` the payload (`message` is the staged note).
    pub stage: bool,
    pub message: String,
}

/// `<subsystem>.write_approval`; any unset/invalid value means gate off.
pub fn write_approval_enabled(config: &hermes_core::Config, subsystem: &str) -> bool {
    if subsystem != MEMORY && subsystem != SKILLS {
        return false;
    }
    match config.get(&format!("{subsystem}.write_approval")) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            matches!(
                s.trim().to_lowercase().as_str(),
                "on" | "true" | "yes" | "1" | "approve" | "enabled"
            )
        }
        _ => false,
    }
}

fn pending_dir(home: &Path, subsystem: &str) -> PathBuf {
    home.join("pending").join(subsystem)
}

fn pending_path(home: &Path, subsystem: &str, id: &str) -> PathBuf {
    pending_dir(home, subsystem).join(format!("{id}.json"))
}

fn pending_files(home: &Path, subsystem: &str) -> Vec<PathBuf> {
    std::fs::read_dir(pending_dir(home, subsystem))
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect()
        })
        .unwrap_or_default()
}

/// Persist a pending write and return its record (`id` + metadata). On disk failure it logs and
/// still returns the record (nothing silently committed).
pub fn stage_write(
    home: &Path,
    subsystem: &str,
    payload: Value,
    summary: &str,
    origin: &str,
) -> Value {
    let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let action = payload.get("action").cloned().unwrap_or(json!(""));
    let record = json!({
        "id": id, "subsystem": subsystem, "action": action, "summary": summary.trim(),
        "origin": if origin.is_empty() { "foreground" } else { origin },
        "created_at": now, "payload": payload,
    });
    let path = pending_path(home, subsystem, &id);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| {
            let text = serde_json::to_string_pretty(&record).unwrap_or_default();
            atomic_write(&path, text.as_bytes(), Mode::Preserve)
        });
    if let Err(e) = written {
        tracing::error!("Failed to stage pending {subsystem} write: {e}");
    }
    record
}

fn read_record(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
}

/// All pending records for `subsystem`, oldest first.
pub fn list_pending(home: &Path, subsystem: &str) -> Vec<Value> {
    let mut records: Vec<Value> = pending_files(home, subsystem)
        .iter()
        .filter_map(|p| {
            let r = read_record(p);
            if r.is_none() {
                tracing::warn!("Skipping unreadable pending record: {}", p.display());
            }
            r
        })
        .collect();
    let created = |r: &Value| r.get("created_at").and_then(Value::as_f64).unwrap_or(0.0);
    records.sort_by(|a, b| created(a).total_cmp(&created(b)));
    records
}

/// One pending record by id.
pub fn get_pending(home: &Path, subsystem: &str, id: &str) -> Option<Value> {
    read_record(&pending_path(home, subsystem, id))
}

/// Delete a pending record; true when it existed.
pub fn discard_pending(home: &Path, subsystem: &str, id: &str) -> bool {
    let path = pending_path(home, subsystem, id);
    path.exists() && std::fs::remove_file(&path).is_ok()
}

/// Count of pending records (notification badges).
pub fn pending_count(home: &Path, subsystem: &str) -> usize {
    pending_files(home, subsystem).len()
}

/// Whether the turn has a human who can type `/<subsystem> pending`.
fn slash_review_surface(platform: &str) -> bool {
    if std::env::var("HERMES_KANBAN_TASK").is_ok_and(|v| !v.trim().is_empty()) {
        return false;
    }
    if context::env_enabled("HERMES_CRON_SESSION") || platform == "cron" {
        return false;
    }
    let platform = if platform.is_empty() {
        std::env::var("HERMES_PLATFORM").unwrap_or_default()
    } else {
        platform.to_string()
    };
    !["webhook", "msgraph_webhook", "api_server"].contains(&platform.trim().to_lowercase().as_str())
}

fn staged(home: &Path, platform: &str, subsystem: &str) -> GateDecision {
    let command = format!("/{subsystem} pending");
    let where_ = if slash_review_surface(platform) {
        format!("review with {command}")
    } else {
        format!(
            "pending records live in {} (review from an interactive CLI session with {command})",
            pending_dir(home, subsystem).display()
        )
    };
    GateDecision {
        stage: true,
        message: format!(
            "Staged for approval ({subsystem}.write_approval is on). Not yet saved — {where_}."
        ),
        ..Default::default()
    }
}

/// Gate decision without an inline prompt: off → allow; on → stage (skills, background writes,
/// and memory writes nobody can answer inline).
pub fn evaluate_gate(
    config: &hermes_core::Config,
    home: &Path,
    platform: &str,
    subsystem: &str,
    _origin: &str,
) -> GateDecision {
    if !write_approval_enabled(config, subsystem) {
        return GateDecision {
            allow: true,
            ..Default::default()
        };
    }
    staged(home, platform, subsystem)
}

/// Inline memory-write prompt: `Some(true)` approved, `Some(false)` denied, `None` → stage.
fn prompt_inline_memory_approval(ctx: &ToolCtx, summary: &str, detail: &str) -> Option<bool> {
    if context::no_user_can_answer(ctx) {
        return None;
    }
    let prompt = ctx.approval_prompt.clone()?;
    let handle = tokio::runtime::Handle::try_current().ok()?;
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        return None;
    }
    let header = if summary.trim().is_empty() {
        "Save to memory?"
    } else {
        summary.trim()
    };
    let request = super::ApprovalRequest {
        command: if detail.trim().is_empty() {
            header.to_string()
        } else {
            detail.trim().to_string()
        },
        description: format!("Save to memory: {header}"),
        pattern_key: String::new(),
        pattern_keys: Vec::new(),
        allow_permanent: false,
        allow_session: true,
        smart_denied: false,
        surface: if ctx.interactive { "cli" } else { "gateway" }.into(),
        title: Some("Save to memory?".into()),
    };
    // ponytail: the memory tool's gate is a sync trait; block this worker on the async prompt.
    let choice = tokio::task::block_in_place(|| handle.block_on(prompt(request.to_value())));
    match choice.trim().to_lowercase().as_str() {
        "once" | "session" => Some(true),
        "deny" => Some(false),
        _ => None,
    }
}

/// `hermes_memory::WriteGate` over `memory.write_approval` and the pending store.
pub struct MemoryWriteGate {
    ctx: ToolCtx,
}

/// The memory tool's write gate for this call context.
pub fn memory_write_gate(ctx: &ToolCtx) -> MemoryWriteGate {
    MemoryWriteGate { ctx: ctx.clone() }
}

fn origin(ctx: &ToolCtx) -> &'static str {
    if ctx.background_review {
        "background_review"
    } else {
        "foreground"
    }
}

impl hermes_memory::WriteGate for MemoryWriteGate {
    fn unattended_review(&self) -> bool {
        self.ctx.background_review
    }

    fn evaluate(&mut self, summary: &str, detail: &str) -> hermes_memory::GateDecision {
        let ctx = &self.ctx;
        if !write_approval_enabled(&ctx.config, MEMORY) {
            return hermes_memory::GateDecision::Allow;
        }
        let staged_note = || staged(&ctx.home, &ctx.platform, MEMORY).message;
        if ctx.background_review {
            return hermes_memory::GateDecision::Staged(staged_note());
        }
        match prompt_inline_memory_approval(ctx, summary, detail) {
            None => hermes_memory::GateDecision::Staged(staged_note()),
            Some(true) => hermes_memory::GateDecision::Allow,
            Some(false) => hermes_memory::GateDecision::Blocked(
                "Memory write denied by user. The change was not saved.".into(),
            ),
        }
    }

    fn stage(&mut self, payload: &Value, summary: &str) -> Result<String, String> {
        let record = stage_write(
            &self.ctx.home,
            MEMORY,
            payload.clone(),
            summary,
            origin(&self.ctx),
        );
        record
            .get("id")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| "failed to stage".to_string())
    }
}
