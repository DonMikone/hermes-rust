//! Loop-side compression orchestration (`conversation_compression.compress_context`): the
//! summarizer bridge to `auxiliary.compression`, the turn-start preflight, the in-loop trigger,
//! the durable commit and the prompt rebuild. The algorithm lives in [`crate::compress`].

use crate::agent::Agent;
use crate::agent::HooksExt;
use crate::compress::{
    self, Compressor, ModelInfo, OutcomeKind, Settings, Summarizer, SummaryCall,
};
use crate::event::Event;
use crate::runtime::ProviderRuntime;
use crate::strings::value;
use hermes_core::Config;
use hermes_llm::Message;
use hermes_llm::auxiliary::Overrides;
use serde_json::{Map, Value};
use std::sync::Arc;

/// `get_model_context_length` without network probes: `model.context_length`, then the
/// family table (`DEFAULT_CONTEXT_LENGTHS`, longest key first), then the 256K fallback.
// ponytail: no live `/models` / models.dev / local-server probes and no relay-slug version
// normalisation; set `model.context_length` for endpoints the table does not know.
pub fn context_length(config: &Config, model: &str) -> u64 {
    if let Some(n) = config
        .get("model.context_length")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
    {
        return n;
    }
    let m = model.to_lowercase();
    let mut table: Vec<(&String, &Value)> = value("DEFAULT_CONTEXT_LENGTHS")
        .as_object()
        .map(|o| o.iter().collect())
        .unwrap_or_default();
    table.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));
    table
        .into_iter()
        .find(|(k, _)| m.contains(&k.to_lowercase()))
        .and_then(|(_, v)| v.as_u64())
        .unwrap_or_else(|| {
            value("DEFAULT_FALLBACK_CONTEXT")
                .as_u64()
                .unwrap_or(256_000)
        })
}

fn model_info(config: &Config, p: &ProviderRuntime, ctx: u64) -> ModelInfo {
    ModelInfo {
        model: p.model().to_string(),
        provider: p.provider().to_string(),
        context_length: ctx,
        max_tokens: config.get("model.max_tokens").and_then(Value::as_u64),
    }
}

/// A compressor for the active route (`None` when `compression.enabled` is off).
pub fn compressor_for(config: &Config, p: &ProviderRuntime, ctx: u64) -> Option<Compressor> {
    let settings = Settings::from_config(config);
    settings
        .enabled
        .then(|| Compressor::new(settings, model_info(config, p, ctx)))
}

impl Agent {
    /// The route changed (fallback / restore): resize the compressor window.
    pub(crate) fn refresh_compressor(&mut self) {
        let ctx = context_length(&self.opts.config, self.provider.model());
        self.context_length = Some(ctx);
        let info = model_info(&self.opts.config, &self.provider, ctx);
        if let Some(c) = self.compressor.as_mut() {
            c.update_model(info);
        }
    }

    fn summarizer(&self) -> Summarizer {
        let config = self.opts.config.clone();
        let secrets = self.secrets.clone();
        let home = self.opts.home.display().to_string();
        let main = self.provider.active.runtime.clone();
        Arc::new(move |call: SummaryCall| {
            let (config, secrets, home, main) =
                (config.clone(), secrets.clone(), home.clone(), main.clone());
            Box::pin(async move {
                let o = if call.use_main {
                    Overrides {
                        provider: Some(main.effective_provider().to_string()),
                        model: Some(main.model.clone()),
                        base_url: Some(main.base_url.clone()),
                        api_key: Some(main.api_key.clone()),
                        api_mode: Some(main.api_mode.clone()),
                    }
                } else {
                    Overrides::default()
                };
                crate::runtime::aux_call(
                    &config,
                    &secrets,
                    &home,
                    "compression",
                    &o,
                    Some(&main),
                    &call.request,
                )
                .await
            })
        })
    }

    /// The part of the transcript the model sees.
    pub(crate) fn window(&self) -> &[Message] {
        self.messages.get(self.window_start..).unwrap_or_default()
    }

    /// Start the window for a turn whose user message was just pushed.
    pub(crate) fn move_window(&mut self) {
        self.window_start = self
            .context_messages
            .map_or(0, |n| window_start(&self.messages, n));
    }

    /// Re-point the turn's user index after a compaction rebuilt the list.
    pub(crate) fn reanchor_user(&self, user_text: &str) -> usize {
        self.messages
            .iter()
            .rposition(|m| m.role == "user" && m.text() == user_text)
            .or_else(|| self.messages.iter().rposition(|m| m.role == "user"))
            .unwrap_or(0)
    }

    /// Compress the transcript now; `true` when a compaction was committed. Boxed to keep caller
    /// futures `Send` (rust-lang/rust#102211).
    pub(crate) fn compress_now<'a>(
        &'a mut self,
        focus: Option<&'a str>,
        reason: &'static str,
    ) -> futures::future::BoxFuture<'a, bool> {
        Box::pin(self.compress_now_inner(focus, reason))
    }

    async fn compress_now_inner(&mut self, focus: Option<&str>, reason: &'static str) -> bool {
        if self.compressor.is_none() {
            return false;
        }
        self.emit(Event::StatusUpdate {
            kind: "compacting".into(),
            text: compress::COMPACTION_STATUS.into(),
        });
        self.flush().await;
        let system = self.system_prompt.clone().unwrap_or_default();
        let mut input: Vec<Message> = Vec::with_capacity(self.window().len() + 1);
        input.push(Message {
            role: "system".into(),
            content: Some(Value::String(system.clone())),
            ..Default::default()
        });
        input.extend(self.window().iter().cloned());
        let before = compress::estimate_request_tokens(&system, self.window(), &self.tool_defs);
        let summarizer = self.summarizer();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let req = compress::Request {
            summarizer: &summarizer,
            focus_topic: focus,
            force: reason == "manual",
            bypass_cooldown: reason == "overflow",
            current_tokens: Some(before),
            today,
        };
        let Some(c) = self.compressor.as_mut() else {
            return false;
        };
        let outcome = c.compress(&input, &req).await;
        drop(input);
        match &outcome.kind {
            OutcomeKind::Compressed => {}
            OutcomeKind::NoOp(why) => {
                tracing::info!("compression no-op: {why}");
                return false;
            }
            OutcomeKind::Aborted { warning, .. } => {
                self.status("warn", warning.clone());
                return false;
            }
        }
        let old_session = self.session_id.clone();
        // Rebuild the prompt first so the committed row stores the post-compaction bytes.
        self.invalidate_system_prompt();
        self.build_system_prompt();
        let mut compressed = outcome.messages;
        if compressed.first().is_some_and(|m| m.role == "system") {
            compressed.remove(0);
        }
        let in_place = self
            .opts
            .config
            .get("compression.in_place")
            .is_none_or(hermes_core::config::truthy);
        let kind;
        if let Some(store) = self.store.clone() {
            let commit = compress::store::Commit {
                store,
                session_id: self.session_id.clone(),
                original_tokens: compress::estimate_messages_tokens(self.window()),
                in_place,
                lock_holder: None,
                watermark: None,
                system_prompt: self.system_prompt.clone(),
                model: Some(self.provider.model().to_string()),
                model_config: self.session_model_config(&self.session_id),
                cwd: Some(self.opts.cwd.display().to_string()),
                verbatim_tail: Vec::new(),
            };
            match compress::store::commit(commit, compressed).await {
                Ok(compress::store::Committed::InPlace { messages, .. }) => {
                    self.messages = messages;
                    kind = "in_place";
                }
                Ok(compress::store::Committed::Rotated {
                    new_session_id,
                    messages,
                    ..
                }) => {
                    self.messages = messages;
                    self.session_id = new_session_id;
                    kind = "rotation";
                }
                Ok(compress::store::Committed::RefusedWouldGrow) => {
                    if let Some(c) = self.compressor.as_mut() {
                        c.record_rejected_compaction();
                    }
                    self.status("warn", compress::COMPRESSION_REFUSED_WOULD_GROW_WARNING);
                    return false;
                }
                Err(e) => {
                    self.status(
                        "warn",
                        format!("⚠️ Context compaction could not be saved: {e}"),
                    );
                    return false;
                }
            }
        } else {
            self.messages = compressed;
            kind = "in_place";
        }
        self.flushed = self.messages.len();
        self.window_start = 0; // only the window was compacted
        if let Some(c) = self.compressor.as_mut() {
            c.record_completed_compaction(outcome.used_fallback, outcome.feasibility_skip);
            if let Some(store) = self.store.clone() {
                c.bind_session(store, &self.session_id);
            }
        }
        let after = compress::estimate_request_tokens(
            self.system_prompt.as_deref().unwrap_or(""),
            &self.messages,
            &self.tool_defs,
        );
        if self.hooks.has("post_compaction") {
            let mut kw = Map::new();
            kw.insert("session_id".into(), self.session_id.clone().into());
            kw.insert("old_session_id".into(), old_session.into());
            kw.insert("kind".into(), kind.into());
            kw.insert("reason".into(), reason.into());
            kw.insert("before_tokens".into(), before.into());
            kw.insert("after_tokens".into(), after.into());
            kw.insert("messages_removed".into(), outcome.dropped_count.into());
            self.hooks.fire_boxed("post_compaction", kw).await;
        }
        self.emit(Event::StatusUpdate {
            kind: "compacting".into(),
            text: compress::COMPACTION_DONE_STATUS.into(),
        });
        true
    }

    /// Turn-start preflight: compress when the request estimate is at the trigger.
    pub(crate) async fn preflight_compress_tokens(&mut self) -> bool {
        let est = compress::estimate_request_tokens(
            self.system_prompt.as_deref().unwrap_or(""),
            self.window(),
            &self.tool_defs,
        );
        let due = self
            .compressor
            .as_mut()
            .is_some_and(|c| c.should_compress(Some(est)));
        due && self.compress_now(None, "preflight").await
    }

    /// `/compress [focus]`: manual compaction outside a turn. Returns whether it committed.
    pub async fn compress(&mut self, focus: Option<&str>) -> bool {
        self.compress_now(focus, "manual").await
    }
}

/// Where the last `limit` chat messages begin. An answer never comes without its question, so the
/// window always starts with a user message and tool calls keep their results.
fn window_start(messages: &[Message], limit: usize) -> usize {
    let chat = |m: &Message| {
        m.role == "user"
            || (m.role == "assistant"
                && m.tool_calls.as_ref().is_none_or(|c| c.is_empty())
                && !m.text().trim().is_empty())
    };
    let Some((start, _)) = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| chat(m))
        .nth(limit.max(1) - 1)
    else {
        return 0;
    };
    messages[..=start]
        .iter()
        .rposition(|m| m.role == "user")
        .unwrap_or(0)
}
