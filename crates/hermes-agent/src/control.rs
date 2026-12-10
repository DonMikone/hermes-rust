//! Interrupt / steer / redirect (`agent/interrupt_control.py`). One [`Control`] per agent, shared
//! (`Arc`) with the surface that drives the turn; every method is callable from any task.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::Notify;

/// `_REASON_HARD_STOP`.
pub const REASON_HARD_STOP: &str = "explicit stop requested";
/// `_REASON_NEW_MESSAGE`.
pub const REASON_NEW_MESSAGE: &str = "user sent a new message";
/// `_REASON_USER_INTERRUPT`.
pub const REASON_USER_INTERRUPT: &str = "user interrupt";
/// `_REASON_GATEWAY_SHUTDOWN`.
pub const REASON_GATEWAY_SHUTDOWN: &str = "gateway shutdown";
const USER_INTERRUPT_REASONS: [&str; 3] =
    [REASON_HARD_STOP, REASON_NEW_MESSAGE, REASON_USER_INTERRUPT];

#[derive(Default)]
struct State {
    hard: bool,
    reason: Option<String>,
    message: Option<String>,
    steer: Vec<String>,
    redirect: Option<String>,
    executing_tools: bool,
    model_request_active: bool,
    user_intervened: bool,
}

/// Cross-task control surface of one agent.
#[derive(Default)]
pub struct Control {
    interrupted: AtomicBool,
    state: Mutex<State>,
    notify: Notify,
    children: Mutex<Vec<Arc<Control>>>,
}

impl Control {
    pub fn new() -> Arc<Control> {
        Arc::new(Control::default())
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `interrupt(message, hard_cancel, tool_reason)`: stop the turn at the next boundary, abort
    /// the in-flight request and cancel running tools; propagates to child agents.
    pub fn interrupt(
        &self,
        message: Option<&str>,
        hard_cancel: bool,
        tool_reason: Option<&str>,
    ) -> bool {
        let reason = match (hard_cancel, tool_reason) {
            (_, Some(r)) => r.to_string(),
            (true, None) => REASON_HARD_STOP.to_string(),
            (false, None) if message.is_some() => REASON_NEW_MESSAGE.to_string(),
            (false, None) => REASON_USER_INTERRUPT.to_string(),
        };
        {
            let mut st = self.st();
            let keep_user_stop = tool_reason == Some(REASON_GATEWAY_SHUTDOWN)
                && self.interrupted.load(Ordering::SeqCst)
                && st
                    .reason
                    .as_deref()
                    .is_some_and(|r| USER_INTERRUPT_REASONS.contains(&r));
            if !keep_user_stop {
                st.message = message.map(str::to_owned);
                st.reason = Some(reason.clone());
            }
            if hard_cancel {
                st.hard = true;
            }
            st.user_intervened = true;
            st.redirect = None;
            self.interrupted.store(true, Ordering::SeqCst);
        }
        tracing::info!(
            "Interrupt requested ({}): {reason}",
            if hard_cancel { "hard" } else { "soft" }
        );
        self.notify.notify_waiters();
        for child in self
            .children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            child.interrupt(message, hard_cancel, Some(&reason));
        }
        true
    }

    /// `steer(text)`: queue text delivered as its own user row after the current tool batch.
    pub fn steer(&self, text: &str) -> bool {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return false;
        }
        let mut st = self.st();
        st.steer.push(cleaned.to_string());
        st.user_intervened = true;
        true
    }

    /// `redirect(text)`: during tool execution degrades to [`Control::steer`]; during a model request
    /// cancels only that request and the loop re-issues it with the correction. `false` when no
    /// request or tool batch is live.
    pub fn redirect(&self, text: &str) -> bool {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return false;
        }
        {
            let mut st = self.st();
            if st.executing_tools {
                drop(st);
                return self.steer(cleaned);
            }
            if !st.model_request_active {
                return false;
            }
            let interrupted = self.interrupted.load(Ordering::SeqCst);
            if interrupted && st.redirect.is_none() {
                return false;
            }
            st.redirect = Some(match st.redirect.take() {
                Some(existing) => format!("{existing}\n\n[Additional user correction]\n{cleaned}"),
                None => cleaned.to_string(),
            });
            st.message = None;
            st.user_intervened = true;
            self.interrupted.store(true, Ordering::SeqCst);
        }
        self.notify.notify_waiters();
        true
    }

    /// An interrupt (or redirect) is pending.
    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    /// Resolves once an interrupt is pending (immediately when one already is).
    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_interrupted() {
                return;
            }
            notified.await;
        }
    }

    /// The pending interrupt is the user's own Stop (`is_user_stop`).
    pub fn is_user_stop(&self) -> bool {
        let st = self.st();
        st.hard && st.reason.as_deref() == Some(REASON_HARD_STOP)
    }

    /// `interrupt_issuer`: slug of the system producer behind the interrupt, `None` for a human.
    pub fn issuer(&self) -> Option<String> {
        let st = self.st();
        let r = st.reason.as_deref()?;
        (!USER_INTERRUPT_REASONS.contains(&r)).then(|| r.trim().replace(' ', "_"))
    }

    /// `interrupt_skip_wording`.
    pub fn skip_wording(&self) -> String {
        let st = self.st();
        match st.reason.as_deref() {
            None => "Turn interrupted".into(),
            Some(r) if USER_INTERRUPT_REASONS.contains(&r) => {
                let mut c = r.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            }
            Some(r) => format!("Turn aborted — {}", r.replace('_', " ")),
        }
    }

    /// The interrupting reason (`_tool_interrupt_reason`).
    pub fn reason(&self) -> Option<String> {
        self.st().reason.clone()
    }

    /// The message that came with the interrupt (`_interrupt_message`).
    pub fn interrupt_message(&self) -> Option<String> {
        self.st().message.clone()
    }

    pub(crate) fn has_redirect(&self) -> bool {
        self.st().redirect.is_some()
    }

    pub(crate) fn drain_redirect(&self) -> Option<String> {
        self.st().redirect.take()
    }

    /// `_drain_pending_steer`: steers joined with `\n`.
    pub(crate) fn drain_steer(&self) -> Option<String> {
        let mut st = self.st();
        (!st.steer.is_empty()).then(|| std::mem::take(&mut st.steer).join("\n"))
    }

    /// `clear_interrupt(preserve_redirect)`; with `preserve_redirect` it only clears when a
    /// redirect is pending (returns whether it did).
    pub(crate) fn clear_interrupt(&self, preserve_redirect: bool) -> bool {
        let mut st = self.st();
        if preserve_redirect && st.redirect.is_none() {
            return false;
        }
        st.hard = false;
        st.reason = None;
        st.message = None;
        if !preserve_redirect {
            st.redirect = None;
        }
        self.interrupted.store(false, Ordering::SeqCst);
        true
    }

    /// `_settle_turn_end_steer`: clear the interrupt; return the leftover steer unless the user
    /// pressed Stop (then it is dropped).
    pub(crate) fn settle_turn_end(&self) -> Option<String> {
        let mut st = self.st();
        let user_stop = st.hard && st.reason.as_deref() == Some(REASON_HARD_STOP);
        let leftover =
            (!user_stop && !st.steer.is_empty()).then(|| std::mem::take(&mut st.steer).join("\n"));
        if user_stop {
            st.steer.clear();
        }
        st.hard = false;
        st.reason = None;
        st.message = None;
        st.redirect = None;
        self.interrupted.store(false, Ordering::SeqCst);
        leftover
    }

    pub(crate) fn set_executing_tools(&self, on: bool) {
        self.st().executing_tools = on;
    }

    pub(crate) fn set_model_request_active(&self, on: bool) {
        self.st().model_request_active = on;
    }

    pub(crate) fn take_user_intervened(&self) -> bool {
        std::mem::take(&mut self.st().user_intervened)
    }

    pub(crate) fn add_child(&self, child: Arc<Control>) {
        self.children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(child);
    }

    pub(crate) fn remove_child(&self, child: &Arc<Control>) {
        self.children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|c| !Arc::ptr_eq(c, child));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steers_join_and_drain_once() {
        let c = Control::default();
        assert!(!c.steer("   "));
        assert!(c.steer(" a ") && c.steer("b"));
        assert_eq!(c.drain_steer().as_deref(), Some("a\nb"));
        assert_eq!(c.drain_steer(), None);
    }

    #[test]
    fn user_stop_drops_leftover_steer() {
        let c = Control::default();
        c.steer("later");
        c.interrupt(None, true, None);
        assert!(c.is_user_stop());
        assert_eq!(c.settle_turn_end(), None);
        assert!(!c.is_interrupted());

        c.steer("keep");
        c.interrupt(Some("new msg"), false, None);
        assert_eq!(c.reason().as_deref(), Some(REASON_NEW_MESSAGE));
        assert_eq!(c.settle_turn_end().as_deref(), Some("keep"));
    }

    #[test]
    fn redirect_requires_live_request_and_degrades_to_steer() {
        let c = Control::default();
        assert!(!c.redirect("x"), "no live request");
        c.set_executing_tools(true);
        assert!(c.redirect("fix"));
        assert!(!c.is_interrupted(), "tool-time redirect is a steer");
        assert_eq!(c.drain_steer().as_deref(), Some("fix"));
        c.set_executing_tools(false);
        c.set_model_request_active(true);
        assert!(c.redirect("a") && c.redirect("b"));
        assert!(c.is_interrupted());
        assert!(c.clear_interrupt(true));
        assert_eq!(
            c.drain_redirect().as_deref(),
            Some("a\n\n[Additional user correction]\nb")
        );
    }

    #[test]
    fn skip_wording_and_issuer() {
        let c = Control::default();
        assert_eq!(c.skip_wording(), "Turn interrupted");
        c.interrupt(None, false, None);
        assert_eq!(c.skip_wording(), "User interrupt");
        assert_eq!(c.issuer(), None);
        c.interrupt(None, false, Some("lease_lost"));
        assert_eq!(c.skip_wording(), "Turn aborted — lease lost");
        assert_eq!(c.issuer().as_deref(), Some("lease_lost"));
    }

    #[tokio::test]
    async fn cancelled_wakes_on_interrupt() {
        let c = Arc::new(Control::default());
        let c2 = c.clone();
        let h = tokio::spawn(async move { c2.cancelled().await });
        tokio::task::yield_now().await;
        c.interrupt(None, false, None);
        tokio::time::timeout(std::time::Duration::from_secs(2), h)
            .await
            .unwrap()
            .unwrap();
    }
}
