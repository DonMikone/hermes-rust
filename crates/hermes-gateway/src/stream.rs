//! Token streaming to messaging platforms (upstream `gateway/stream_consumer.py`): one live
//! message edited in place (or a Telegram draft), throttled by `streaming.edit_interval` /
//! `buffer_threshold`, split on overflow, disabled after repeated flood refusals, and finalized
//! with the full reply.

use crate::config::StreamingConfig;
use crate::hide_dirs::HideDirs;
use crate::media::strip_media_directives_for_display;
use crate::platform::{Metadata, PlatformAdapter};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Flood refusals after which edits stop for the turn.
pub const MAX_FLOOD_STRIKES: u32 = 3;
const OVERFLOW_RESERVE: usize = 32;

/// One turn's streaming state for one chat.
pub struct StreamConsumer {
    adapter: Arc<dyn PlatformAdapter>,
    chat_id: String,
    meta: Metadata,
    cfg: StreamingConfig,
    hide: HideDirs,
    draft: bool,
    draft_id: i64,
    msg_id: Option<String>,
    /// Text of the current segment.
    buf: String,
    /// Text of the current segment already shown.
    shown: String,
    last_edit: Option<Instant>,
    flood_strikes: u32,
    edits_disabled: bool,
    /// Something reached the chat this turn.
    pub delivered: bool,
}

impl StreamConsumer {
    /// Display form: media directives and hidden directories stripped, trailing whitespace trimmed.
    fn clean(&self, text: &str) -> String {
        self.hide
            .text(&strip_media_directives_for_display(text))
            .trim_end()
            .to_string()
    }

    /// Start a consumer; `chat_type` decides draft eligibility.
    pub fn new(
        adapter: Arc<dyn PlatformAdapter>,
        chat_id: &str,
        chat_type: &str,
        meta: Metadata,
        cfg: StreamingConfig,
        hide: HideDirs,
    ) -> Self {
        let draft = matches!(cfg.transport.as_str(), "auto" | "draft")
            && adapter.supports_draft_streaming(chat_type);
        StreamConsumer {
            adapter,
            chat_id: chat_id.to_string(),
            meta,
            cfg,
            hide,
            draft,
            draft_id: (hermes_core::now() * 1000.0) as i64 % 1_000_000_000 + 1,
            msg_id: None,
            buf: String::new(),
            shown: String::new(),
            last_edit: None,
            flood_strikes: 0,
            edits_disabled: false,
            delivered: false,
        }
    }

    fn limit(&self) -> usize {
        self.adapter
            .max_message_length()
            .saturating_sub(OVERFLOW_RESERVE)
            .max(64)
    }

    fn len(&self, s: &str) -> usize {
        (self.adapter.len_fn())(s)
    }

    /// One token chunk.
    pub async fn on_delta(&mut self, text: &str) {
        self.buf.push_str(text);
        let due = self
            .last_edit
            .is_none_or(|t| t.elapsed() >= Duration::from_secs_f64(self.cfg.edit_interval));
        let grown = self.buf.len().saturating_sub(self.shown.len()) >= self.cfg.buffer_threshold
            || self.msg_id.is_none();
        if due && grown && !self.edits_disabled {
            self.push().await;
        }
    }

    /// A segment boundary (`message.delta` with `text: null`, approval card): the current message is
    /// finalized and the next text opens a new one.
    pub async fn segment_break(&mut self) {
        if self.buf.trim().is_empty() {
            return;
        }
        let text = self.clean(&self.buf);
        self.finalize_segment(&text).await;
        self.buf.clear();
        self.shown.clear();
        self.msg_id = None;
        self.draft_id += 1;
    }

    async fn push(&mut self) {
        // Seal overflowing heads into their own messages.
        while self.len(&self.clean(&self.buf)) > self.limit() {
            let full = self.clean(&self.buf);
            let cut =
                crate::chunking::custom_unit_to_cp(&full, self.limit(), self.adapter.len_fn());
            let chars: Vec<char> = full.chars().collect();
            let head_end = chars[..cut]
                .iter()
                .rposition(|c| *c == '\n')
                .filter(|i| *i > cut / 2)
                .unwrap_or(cut);
            let head: String = chars[..head_end].iter().collect();
            let rest: String = chars[head_end..].iter().collect();
            self.finalize_segment(&head).await;
            self.buf = rest.trim_start().to_string();
            self.shown.clear();
            self.msg_id = None;
            self.draft_id += 1;
        }
        let ready = self.hide.settled(&self.buf).to_string();
        let text = self.clean(&ready);
        if text.is_empty() && ready != self.buf {
            return; // only the beginning of a path so far
        }
        let display = format!("{text}{}", self.cfg.cursor);
        if display.trim().is_empty() {
            return;
        }
        self.last_edit = Some(Instant::now());
        let res = if self.draft {
            self.adapter
                .send_draft(&self.chat_id, self.draft_id, &display, &self.meta)
                .await
        } else if let Some(id) = &self.msg_id {
            self.adapter
                .edit_message(&self.chat_id, id, &display, false)
                .await
        } else {
            let r = self
                .adapter
                .send(&self.chat_id, &display, None, &self.meta)
                .await;
            if r.success {
                self.msg_id = r.message_id.clone();
                self.delivered = true;
                if self.msg_id.is_none() {
                    self.edits_disabled = true;
                }
            }
            r
        };
        if res.success {
            self.shown = ready;
        } else if res.error_kind == Some("rate_limited") {
            self.flood_strikes += 1;
            if self.flood_strikes >= MAX_FLOOD_STRIKES {
                self.edits_disabled = true;
            }
        } else if self.draft {
            // Drafts unsupported here after all: fall back to edits.
            self.draft = false;
        }
    }

    async fn finalize_segment(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let ok = match (&self.msg_id, self.draft || self.edits_disabled) {
            (Some(id), false) => {
                self.adapter
                    .edit_message(&self.chat_id, id, text, true)
                    .await
                    .success
            }
            _ => false,
        };
        if !ok {
            let tail = if self.edits_disabled && self.msg_id.is_some() {
                // The live message shows a prefix; send only what it does not show.
                text.strip_prefix(self.clean(&self.shown).as_str())
                    .unwrap_or(text)
                    .trim_start()
                    .to_string()
            } else {
                text.to_string()
            };
            if !tail.trim().is_empty()
                && self
                    .adapter
                    .send(&self.chat_id, &tail, None, &self.meta)
                    .await
                    .success
            {
                self.delivered = true;
            }
        } else {
            self.delivered = true;
        }
    }

    /// Finish the turn with `final_text` (media directives are stripped for display; the caller
    /// still delivers attachments). Returns `true` when the reply text reached the chat here.
    pub async fn finish(&mut self, final_text: &str) -> bool {
        if self.msg_id.is_none() && !self.draft && !self.delivered {
            return false;
        }
        let text = self.clean(final_text);
        if self.len(&text) > self.limit() {
            self.buf = final_text.to_string();
            self.push().await;
            let rest = self.clean(&self.buf);
            self.finalize_segment(&rest).await;
        } else {
            self.finalize_segment(&text).await;
        }
        self.delivered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{BoxFut, InboundSink, MediaKind, SendResult};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<String>>,
        flood: bool,
    }

    impl PlatformAdapter for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn max_message_length(&self) -> usize {
            200
        }
        fn connect(&self, _: InboundSink, _: bool) -> BoxFut<'_, anyhow::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn disconnect(&self) -> BoxFut<'_, ()> {
            Box::pin(async {})
        }
        fn send<'a>(
            &'a self,
            _: &'a str,
            c: &'a str,
            _: Option<&'a str>,
            _: &'a Metadata,
        ) -> BoxFut<'a, SendResult> {
            Box::pin(async move {
                let mut l = self.log.lock().unwrap();
                l.push(format!("send:{c}"));
                SendResult::ok(Some(format!("m{}", l.len())))
            })
        }
        fn edit_message<'a>(
            &'a self,
            _: &'a str,
            id: &'a str,
            c: &'a str,
            fin: bool,
        ) -> BoxFut<'a, SendResult> {
            Box::pin(async move {
                if self.flood && !fin {
                    return SendResult::err("Too Many Requests: retry after 3");
                }
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("edit:{id}:{fin}:{c}"));
                SendResult::ok(Some(id.to_string()))
            })
        }
        fn send_media<'a>(
            &'a self,
            _: &'a str,
            _: MediaKind,
            _: &'a str,
            _: Option<&'a str>,
            _: &'a Metadata,
        ) -> BoxFut<'a, SendResult> {
            Box::pin(async { SendResult::ok(None) })
        }
    }

    fn cfg() -> StreamingConfig {
        StreamingConfig {
            enabled: true,
            edit_interval: 0.0,
            buffer_threshold: 1,
            ..Default::default()
        }
    }

    fn consumer(fake: &Arc<Fake>) -> StreamConsumer {
        StreamConsumer::new(
            fake.clone(),
            "1",
            "dm",
            Metadata::new(),
            cfg(),
            HideDirs::new(["/srv/agents/a1".to_string()]),
        )
    }

    #[tokio::test]
    async fn hidden_directories_never_flash_up() {
        let text = "/srv/agents/a1/workspace/a.pdf liegt in /srv/agents/a1/workspace";
        let fake = Arc::new(Fake::default());
        let mut s = consumer(&fake);
        for c in text.chars() {
            s.on_delta(&c.to_string()).await;
        }
        assert!(s.finish(text).await);
        let log = fake.log.lock().unwrap().clone();
        assert!(log.iter().all(|l| !l.contains("/srv")), "{log:?}");
        assert_eq!(
            log.last().unwrap(),
            "edit:m1:true:workspace/a.pdf liegt in workspace"
        );
    }

    // upstream tests/gateway/test_stream_final_contract.py
    #[tokio::test]
    async fn edits_in_place_and_finalizes_without_cursor() {
        let fake = Arc::new(Fake::default());
        let mut s = consumer(&fake);
        s.on_delta("Hello").await;
        s.on_delta(" world").await;
        assert!(s.finish("Hello world MEDIA:/tmp/x.png").await);
        let log = fake.log.lock().unwrap().clone();
        assert_eq!(log[0], "send:Hello ▉");
        assert_eq!(log.last().unwrap(), "edit:m1:true:Hello world");
    }

    #[tokio::test]
    async fn flood_strikes_disable_edits_and_send_the_tail() {
        let fake = Arc::new(Fake {
            flood: true,
            ..Default::default()
        });
        let mut s = consumer(&fake);
        for w in ["a", "b", "c", "d", "e"] {
            s.on_delta(w).await;
        }
        assert!(s.edits_disabled);
        assert!(s.finish("abcdef").await);
        let log = fake.log.lock().unwrap().clone();
        assert_eq!(log, vec!["send:a ▉".to_string(), "send:bcdef".to_string()]);
    }

    #[tokio::test]
    async fn overflow_opens_a_new_message() {
        let fake = Arc::new(Fake::default());
        let mut s = consumer(&fake);
        let long = "line of text\n".repeat(30);
        s.on_delta(&long).await;
        assert!(s.finish(&long).await);
        let log = fake.log.lock().unwrap().clone();
        assert!(
            log.iter().filter(|l| l.starts_with("send:")).count() >= 2,
            "{log:?}"
        );
        for l in &log {
            assert!(l.chars().count() <= 220);
        }
    }

    #[tokio::test]
    async fn nothing_streamed_leaves_delivery_to_the_caller() {
        let fake = Arc::new(Fake::default());
        let mut s = consumer(&fake);
        assert!(!s.finish("x").await);
        assert!(fake.log.lock().unwrap().is_empty());
    }
}
