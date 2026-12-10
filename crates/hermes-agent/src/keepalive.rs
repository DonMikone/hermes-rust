//! Prompt-cache keep-alive timer (`agent/prompt_cache_lifecycle`): after a completed turn the last
//! request is replayed with a minimal output cap shortly before the cache entry expires, while the
//! economics say a read is cheaper than the rewrite it prevents. The decisions live in
//! `hermes_llm::keepalive::Warmer`; this module owns the timer task and the cache clock.

use crate::agent::Agent;
use hermes_llm::keepalive::{StartArgs, Warmer, send_replay, ttl_seconds};
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;

/// Per-session keep-alive state.
#[derive(Default)]
pub struct KeepAlive {
    warmer: Arc<Mutex<Warmer>>,
    task: Option<JoinHandle<()>>,
    /// Wall-clock time of the last real reply and its prompt split (cached, uncached).
    last: Option<(f64, u64, u64)>,
}

impl KeepAlive {
    /// Turn start / new request: stop warming.
    pub fn cancel(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.warmer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel();
    }

    /// The route changed: a different cache.
    pub fn route_changed(&mut self) {
        self.cancel();
        self.warmer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .route_changed();
        self.last = None;
    }

    /// Record a real reply's prompt split (the guaranteed-warm window starts now).
    pub fn note_reply(&mut self, _model: &str, cache_read: u64, prompt_tokens: u64) {
        self.last = Some((
            hermes_state::now(),
            cache_read,
            prompt_tokens.saturating_sub(cache_read),
        ));
    }
}

impl Agent {
    /// Arm the keep-alive after a completed turn (`start_prompt_cache_warming`).
    pub(crate) fn arm_keepalive(&mut self) {
        let Some((at, cached, uncached)) = self.warmer.last else {
            return;
        };
        let req = self.build_request_for_replay();
        let Some(tier) = req.cache_ttl.clone() else {
            return;
        };
        let Some(ttl) = ttl_seconds(&tier) else {
            return;
        };
        let transport = self.provider.active.transport;
        let kwargs = hermes_llm::wire::build(transport, &req);
        let http = hermes_llm::wire::http(transport, &req, kwargs, None);
        let pricing = hermes_llm::usage::get_pricing_entry(
            self.provider.model(),
            self.provider.provider(),
            self.provider.base_url(),
            None,
        );
        let model = self.provider.model().to_string();
        let api_mode = self.provider.api_mode().to_string();
        let provider = self.provider.provider().to_string();
        let now = hermes_state::now();
        let started = {
            let mut w = self.warmer.warmer.lock().unwrap_or_else(|e| e.into_inner());
            w.start(StartArgs {
                turn: self.user_turn_count,
                http: &http,
                api_mode: &api_mode,
                provider: &provider,
                model: &model,
                caching: true,
                window: Some((at + ttl, ttl)),
                cached_tokens: cached,
                uncached_tokens: uncached,
                pricing: pricing.as_ref(),
                now,
            })
        };
        let Ok(first_delay) = started else {
            return;
        };
        let Some(pricing) = pricing else { return };
        let warmer = self.warmer.warmer.clone();
        self.warmer.task = Some(tokio::spawn(async move {
            let mut delay = first_delay;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs_f64(delay)).await;
                let run = {
                    let mut w = warmer.lock().unwrap_or_else(|e| e.into_inner());
                    if w.admit(&pricing, false, &model, hermes_state::now())
                        .is_err()
                    {
                        return;
                    }
                    match w.run.clone() {
                        Some(r) => r,
                        None => return,
                    }
                };
                let usage = match send_replay(&run).await {
                    Ok(u) => u,
                    Err(e) => {
                        tracing::debug!("prompt cache keep-alive failed: {e}");
                        return;
                    }
                };
                let cu = usage
                    .as_ref()
                    .map(|u| hermes_llm::usage::normalize_usage(u, &run.provider, &run.api_mode))
                    .unwrap_or_default();
                let next = warmer.lock().unwrap_or_else(|e| e.into_inner()).on_reply(
                    cu.cache_read_tokens,
                    cu.cache_write_tokens,
                    false,
                    None,
                    hermes_state::now(),
                );
                match next {
                    Ok(d) => delay = d,
                    Err(r) => {
                        tracing::info!("prompt cache keep-alive stopped: {r}");
                        return;
                    }
                }
            }
        }));
    }
}
