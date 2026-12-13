//! Manual `/compress` (`agent/conversation_compression_manual.py`, `hermes_cli/partial_compress.py`,
//! `agent/manual_compression_feedback.py`): argument parsing, `--preview`, `here [N]` partial splits and the
//! user-facing result lines. [`compress_now`] runs the forced compression; the caller commits
//! (`store::commit` with `verbatim_tail`) and installs the result.

use super::{Compressor, Outcome, OutcomeKind, Request};
use hermes_llm::Message;

pub const AGGRESSIVE_UNSUPPORTED: &str = "--aggressive is not supported; use '/compress here [N]' to keep only recent exchanges, or /undo to drop turns.";
pub const DEFAULT_KEEP_LAST: usize = 2;
pub const MAX_KEEP_LAST: usize = 100;

/// Parsed `/compress` arguments.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CompressArgs {
    pub preview: bool,
    pub aggressive: bool,
    pub partial: bool,
    pub keep_last: usize,
    pub focus_topic: Option<String>,
}

fn coerce_keep(v: &str) -> usize {
    v.parse::<i64>().map_or(DEFAULT_KEEP_LAST, |n| {
        n.clamp(1, MAX_KEEP_LAST as i64) as usize
    })
}

/// `parse_compress_args`: flags anywhere, then `here [N]` / `up to here [N]` / `--keep N` / focus topic.
pub fn parse_compress_args(raw: &str) -> CompressArgs {
    let (mut preview, mut aggressive) = (false, false);
    let mut kept = Vec::new();
    for tok in raw.split_whitespace() {
        match tok.to_lowercase().as_str() {
            "--preview" | "--dry-run" | "--dryrun" => preview = true,
            "--aggressive" => aggressive = true,
            _ => kept.push(tok),
        }
    }
    let mut text = kept.join(" ");
    let mut out = CompressArgs {
        preview,
        aggressive,
        keep_last: DEFAULT_KEEP_LAST,
        ..Default::default()
    };
    if text.trim().is_empty() {
        return out;
    }
    let mut lowered = text.to_lowercase();
    if lowered.starts_with("up to here") {
        lowered = lowered["up to ".len()..].to_string();
        text = text["up to ".len()..].to_string();
    }
    let tokens: Vec<&str> = lowered.split_whitespace().collect();
    let head = tokens.first().copied().unwrap_or_default();
    if head == "here" {
        out.partial = true;
        out.keep_last = tokens.get(1).map_or(DEFAULT_KEEP_LAST, |t| coerce_keep(t));
    } else if matches!(head, "--keep" | "-k") && tokens.len() >= 2 {
        out.partial = true;
        out.keep_last = coerce_keep(tokens[1]);
    } else if let Some(n) = head.strip_prefix("--keep=") {
        out.partial = true;
        out.keep_last = coerce_keep(n);
    } else {
        out.focus_topic = Some(text);
    }
    out
}

/// `split_history_for_partial_compress`: `(head, tail)` where the tail holds the last `keep_last` exchanges.
pub fn split_for_partial(history: &[Message], keep_last: usize) -> (&[Message], &[Message]) {
    let keep_last = keep_last.max(1);
    let mut boundary = None;
    let mut seen = 0;
    for i in (0..history.len()).rev() {
        if history[i].role == "user" {
            boundary = Some(i);
            seen += 1;
            if seen >= keep_last {
                break;
            }
        }
    }
    match boundary {
        Some(b) if b > 0 => (&history[..b], &history[b..]),
        _ => (history, &[]),
    }
}

/// `summarize_compress_preview` lines.
pub fn preview_lines(
    history: &[Message],
    args: &CompressArgs,
    approx_tokens: usize,
) -> Vec<String> {
    let (head, tail) = if args.partial {
        split_for_partial(history, args.keep_last)
    } else {
        (history, &[][..])
    };
    let mut lines = vec![
        "Preview — no changes made.".to_string(),
        format!(
            "Would compress {} of {} message(s) (~{} tokens currently in context).",
            head.len(),
            history.len(),
            hermes_core::group_thousands(approx_tokens as i64)
        ),
    ];
    if args.partial && !tail.is_empty() {
        lines.push(format!(
            "Boundary: keeping the last {} exchange(s) ({} message(s)) verbatim.",
            args.keep_last,
            tail.len()
        ));
    } else if args.partial {
        lines.push(
            "Boundary: 'here' split would keep everything — falling back to full compression."
                .into(),
        );
    }
    if let Some(f) = &args.focus_topic {
        lines.push(format!("Focus topic: \"{f}\""));
    }
    lines.push("Run the command again without --preview to apply.".into());
    lines
}

/// `summarize_manual_compression`: headline, token line and optional note.
#[derive(Debug, Clone, PartialEq)]
pub struct Feedback {
    pub noop: bool,
    pub aborted: bool,
    pub refused_would_grow: bool,
    pub fallback_used: bool,
    pub headline: String,
    pub token_line: String,
    pub note: Option<String>,
}

const DATA_POLICY_NOTE: &str = "The compression model may train on your data, and this chat holds a connected-app result, so nothing was summarized. Set a no-training model for compression (auxiliary.compression.model), or start a new chat with /new.";

pub fn feedback(
    before: &[Message],
    after: &[Message],
    before_tokens: usize,
    after_tokens: usize,
    outcome: Option<&Outcome>,
    refused_would_grow: bool,
) -> Feedback {
    let (bc, ac) = (before.len(), after.len());
    let noop = before == after;
    let aborted = outcome.is_some_and(|o| matches!(o.kind, OutcomeKind::Aborted { .. }));
    let fallback_used = outcome.is_some_and(|o| o.used_fallback);
    let mut reason = outcome
        .and_then(|o| o.summary_error.clone())
        .filter(|r| !r.trim().is_empty());
    let data_policy = aborted
        && reason
            .as_deref()
            .is_some_and(|r| r.contains("data_policy_denied"));
    let mut note = None;
    let headline = if refused_would_grow {
        note = Some("The generated summary was larger than what it would replace; no messages were removed.".into());
        format!(
            "Compression refused (summary would grow the conversation): {bc} messages preserved"
        )
    } else if data_policy {
        note = Some(DATA_POLICY_NOTE.into());
        reason = None;
        format!("Compression skipped: {bc} messages preserved")
    } else if aborted {
        note = Some("Summary generation failed; no messages were removed.".into());
        format!("Compression aborted: {bc} messages preserved")
    } else if fallback_used {
        let dropped = outcome.map_or(bc.saturating_sub(ac), |o| o.dropped_count);
        note = Some(format!(
            "Summary generation failed; Hermes used limited fallback context and removed {dropped} message(s)."
        ));
        format!("Compressed with fallback: {bc} → {ac} messages")
    } else if noop {
        format!("No changes from compression: {bc} messages")
    } else {
        if ac < bc && after_tokens > before_tokens {
            note = Some("Note: fewer messages can still raise this estimate when compression rewrites the transcript into denser summaries.".into());
        }
        format!("Compressed: {bc} → {ac} messages")
    };
    let token_line = if (noop && after_tokens == before_tokens) || refused_would_grow {
        format!(
            "Approx request size: ~{} tokens (unchanged)",
            hermes_core::group_thousands(before_tokens as i64)
        )
    } else {
        format!(
            "Approx request size: ~{} → ~{} tokens",
            hermes_core::group_thousands(before_tokens as i64),
            hermes_core::group_thousands(after_tokens as i64)
        )
    };
    if let Some(r) = reason.filter(|_| aborted || fallback_used) {
        let redacted = hermes_tools::redact::redact_sensitive_text(
            r.trim(),
            hermes_tools::redact::Redact {
                force: true,
                ..Default::default()
            },
        );
        note = Some(format!("{} Reason: {redacted}", note.unwrap_or_default()));
    }
    Feedback {
        noop,
        aborted,
        refused_would_grow,
        fallback_used,
        headline,
        token_line,
        note,
    }
}

impl Feedback {
    pub fn lines(&self) -> Vec<String> {
        std::iter::once(self.headline.clone())
            .chain([self.token_line.clone()])
            .chain(self.note.clone())
            .collect()
    }
}

/// Result of [`compress_now`].
pub enum ManualResult {
    /// `--preview`: report lines, nothing changed.
    Preview(Vec<String>),
    /// `--aggressive`: refused with [`AGGRESSIVE_UNSUPPORTED`].
    Unsupported,
    /// The compressor ran; `head_outcome` covers the head, `verbatim_tail` must be committed after it.
    Ran {
        outcome: Outcome,
        verbatim_tail: Vec<Message>,
    },
}

/// `compress_now`: forced compression of `history` (or its head for `here [N]`).
pub async fn compress_now<'a>(
    compressor: &mut Compressor,
    history: &[Message],
    args: &'a CompressArgs,
    req: Request<'a>,
    approx_tokens: usize,
) -> ManualResult {
    if args.aggressive {
        return ManualResult::Unsupported;
    }
    if args.preview {
        return ManualResult::Preview(preview_lines(history, args, approx_tokens));
    }
    let (head, tail) = if args.partial {
        split_for_partial(history, args.keep_last)
    } else {
        (history, &[][..])
    };
    let req = Request {
        force: true,
        focus_topic: args.focus_topic.as_deref(),
        ..req
    };
    let outcome = compressor.compress(head, &req).await;
    let verbatim_tail = tail
        .iter()
        .map(|m| {
            let mut m = m.clone();
            m.extra.remove("_db_persisted");
            m
        })
        .collect();
    ManualResult::Ran {
        outcome,
        verbatim_tail,
    }
}
