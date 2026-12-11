//! Exec-approval card text (`gateway/platforms/base_exec_approval.py::render_exec_approval`) in a
//! platform's own markup. The gateway decides the choice set; adapters render the card.

use hermes_gateway::platform::{ExecApprovalPrompt, fit_prefix};
use std::path::Path;

/// Shortest preview a hard-capped card keeps beside the cut notice.
const EA_MIN_PREVIEW: i64 = 120;
const EA_CMD_BUDGET: i64 = 3000;

/// One platform's card markup (the adapter's `_EA_*` attributes).
pub struct ApprovalStyle {
    pub header: String,
    /// Contains ```` ``` ```` when the fence must grow around backticks in the command.
    pub code_open: String,
    pub code_close: String,
    pub reason_label: String,
    pub smart_deny_line: String,
    pub escape: fn(&str) -> String,
    /// `message_len_fn(escape(s))`: what an escaped preview costs.
    pub measure: fn(&str) -> usize,
    /// `message_len_fn`.
    pub len: fn(&str) -> usize,
    /// `_EA_REASON_BUDGET` (0 = never truncated).
    pub reason_budget: usize,
    /// `_EA_CARD_CAP` (0 = uncapped).
    pub card_cap: usize,
}

/// `format_approval_window`: 300 → "5 minutes".
pub fn format_window(home: &Path, lang: &str, seconds: u64) -> String {
    let (count, unit) = if seconds != 0 && seconds.is_multiple_of(3600) {
        (seconds / 3600, "hour")
    } else if seconds != 0 && seconds.is_multiple_of(60) {
        (seconds / 60, "minute")
    } else {
        (seconds, "second")
    };
    let key = format!(
        "approval.window.{unit}_{}",
        if count == 1 { "one" } else { "other" }
    );
    hermes_core::i18n::t(home, lang, &key, &[("count", &count.to_string())])
}

/// Backtick fence longer than any backtick run in `command`.
fn code_fence(command: &str) -> String {
    let longest = command.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(3.max(longest + 1))
}

impl ApprovalStyle {
    fn fit(&self, text: &str, budget: i64) -> String {
        fit_prefix(text, budget.max(0) as usize, self.measure, "...")
    }

    fn cmd_budget(&self, description: &str, smart_denied: bool, deadline: &str) -> i64 {
        if self.card_cap == 0 {
            return EA_CMD_BUDGET;
        }
        let fixed = format!(
            "{}{}{}{}{}...{}{}",
            self.header,
            self.code_open,
            self.code_close,
            self.reason_label,
            (self.escape)(description),
            deadline,
            if smart_denied {
                self.smart_deny_line.as_str()
            } else {
                ""
            }
        );
        (self.card_cap as i64 - (self.len)(&fixed) as i64).max(0)
    }

    /// Card text for `p`; the cut notice names the full-command message when the gateway offered
    /// more than Deny (it only does that once the whole command was shown).
    pub fn render(&self, home: &Path, lang: &str, p: &ExecApprovalPrompt) -> String {
        let t = |k: &str, a: &[(&str, &str)]| hermes_core::i18n::t(home, lang, k, a);
        let deadline = format!(
            "\n\n{}",
            (self.escape)(&t(
                "gateway.exec_approval.deadline",
                &[("window", &format_window(home, lang, p.timeout_secs))]
            ))
        );
        let command = p.command.as_str();
        let mut description = p.description.clone();
        if self.reason_budget > 0 {
            description = self.fit(&description, self.reason_budget as i64);
        }
        let full_shown = p.actions.iter().any(|a| a.1 != "deny");
        let key = if full_shown {
            "truncated_full_above"
        } else {
            "truncated_deny_only"
        };
        let cut_notice = format!(
            "\n\n{}",
            (self.escape)(&t(
                &format!("gateway.exec_approval.{key}"),
                &[("total", &command.chars().count().to_string())]
            ))
        );
        let capped = self.card_cap > 0;
        if capped {
            let room =
                self.cmd_budget("", p.smart_denied, &deadline) - (self.len)(&cut_notice) as i64;
            description = self.fit(&description, (room - EA_MIN_PREVIEW - 3).max(0));
        }
        let base = self.cmd_budget(&description, p.smart_denied, &deadline);
        let fit = |fence_len: usize| -> String {
            let budget = base - 2 * (fence_len as i64 - 3);
            let preview = self.fit(command, budget);
            if preview == command {
                return preview;
            }
            let left = budget - (self.len)(&cut_notice) as i64;
            self.fit(
                command,
                if capped {
                    left.max(0)
                } else {
                    left.max(budget / 2)
                },
            )
        };
        let (mut lo, mut hi) = (3usize, code_fence(command).len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if code_fence(&fit(mid)).len() <= mid {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        let preview = fit(lo);
        let fence = code_fence(&preview);
        let notice = if preview != command {
            cut_notice.as_str()
        } else {
            ""
        };
        let text = format!(
            "{}{}{}{}{}{}{}{}",
            self.header,
            self.code_open.replacen("```", &fence, 1),
            (self.escape)(&preview),
            self.code_close.replacen("```", &fence, 1),
            self.reason_label,
            (self.escape)(&description),
            notice,
            deadline
        );
        if p.smart_denied {
            text + &self.smart_deny_line
        } else {
            text
        }
    }
}
