//! Provider runtime of one agent: resolution (`hermes_llm::resolve`), the turn-scoped fallback
//! chain (`hermes_llm::fallback`), request assembly and prompt-cache tier.

use hermes_core::Config;
use hermes_llm::fallback::{FallbackState, Route, Switch};
use hermes_llm::resolve::{self, Ctx, Request, ResolveError, Runtime};
use hermes_llm::{ChatRequest, Transport};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Secret lookup: `<home>/.env` first, then the process environment (read once per agent).
#[derive(Clone, Default)]
pub struct Secrets(Arc<HashMap<String, String>>);

impl Secrets {
    pub fn load(home: &Path) -> Secrets {
        let map = hermes_core::dotenv::read_file_raw(&hermes_core::config::env_path(home))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| Some((k, v?)))
            .collect();
        Secrets(Arc::new(map))
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.0
            .get(key)
            .cloned()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var(key).ok())
    }
}

/// `auxiliary::call` with this agent's config/secrets as the resolution context.
pub async fn aux_call(
    config: &Config,
    secrets: &Secrets,
    home: &str,
    task: &str,
    o: &hermes_llm::auxiliary::Overrides,
    main: Option<&Runtime>,
    req: &hermes_llm::auxiliary::AuxRequest,
) -> Result<hermes_llm::auxiliary::AuxResponse, hermes_llm::LlmError> {
    let env = |k: &str| secrets.get(k);
    let ctx = Ctx {
        config,
        env: &env,
        home_display: home,
    };
    hermes_llm::auxiliary::call(&ctx, task, o, main, req).await
}

/// `resolve_runtime_provider` with `home`'s config and secrets as the context.
pub fn resolve_route(
    config: &Config,
    secrets: &Secrets,
    home: &Path,
    req: &Request,
) -> Result<Runtime, ResolveError> {
    let env = |k: &str| secrets.get(k);
    let home_display = home.display().to_string();
    let ctx = Ctx {
        config,
        env: &env,
        home_display: &home_display,
    };
    resolve::resolve_runtime_provider(&ctx, req)
}

/// `auxiliary.<task>.<key>`, trimmed (`""` when unset).
pub fn task_setting(config: &Config, task: &str, key: &str) -> String {
    config
        .get(&format!("auxiliary.{task}.{key}"))
        .filter(|v| !v.is_null())
        .map(hermes_core::config::py_display)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The served route plus how to reach it.
#[derive(Debug, Clone)]
pub struct Active {
    pub runtime: Runtime,
    pub transport: Transport,
}

/// Provider state across turns.
pub struct ProviderRuntime {
    pub primary: Active,
    pub active: Active,
    pub fallback: FallbackState,
    /// Monotonic origin for the fallback cooldown clock.
    epoch: std::time::Instant,
}

pub fn route_of(r: &Runtime) -> Route {
    Route::new(r.effective_provider(), &r.model, &r.base_url)
}

fn active(runtime: Runtime) -> Result<Active, ResolveError> {
    let transport = runtime.transport()?;
    Ok(Active { runtime, transport })
}

impl ProviderRuntime {
    /// Resolve the primary route (`requested`/`model` overrides as `-p/-m` would pass them);
    /// an auth failure walks the fallback chain like upstream agent construction.
    pub fn resolve(
        config: &Config,
        secrets: &Secrets,
        home: &Path,
        requested: Option<&str>,
        model: Option<&str>,
    ) -> Result<(ProviderRuntime, Option<String>), ResolveError> {
        let env = |k: &str| secrets.get(k);
        let home_display = home.display().to_string();
        let ctx = Ctx {
            config,
            env: &env,
            home_display: &home_display,
        };
        let req = Request {
            requested: requested.unwrap_or_default().to_string(),
            target_model: model.unwrap_or_default().to_string(),
            ..Default::default()
        };
        let (runtime, fb_entry) = resolve::resolve_runtime_with_fallback(&ctx, &req)?;
        let notice = fb_entry.map(|e| {
            hermes_llm::fallback::pre_agent_fallback_notice(
                &resolve::resolve_requested_provider(&ctx, &req.requested),
                &req.target_model,
                e.get("provider").and_then(Value::as_str).unwrap_or(""),
                e.get("model").and_then(Value::as_str).unwrap_or(""),
            )
        });
        let a = active(runtime)?;
        let fallback = FallbackState::from_config(config, route_of(&a.runtime));
        Ok((
            ProviderRuntime {
                primary: a.clone(),
                active: a,
                fallback,
                epoch: std::time::Instant::now(),
            },
            notice,
        ))
    }

    /// A runtime fixed by the caller (subagent with an explicit route, tests).
    pub fn fixed(config: &Config, runtime: Runtime) -> Result<ProviderRuntime, ResolveError> {
        let a = active(runtime)?;
        let fallback = FallbackState::from_config(config, route_of(&a.runtime));
        Ok(ProviderRuntime {
            primary: a.clone(),
            active: a,
            fallback,
            epoch: std::time::Instant::now(),
        })
    }

    pub fn now(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64()
    }

    /// `restore_primary_runtime` at turn start; returns the notice when a fallback was undone.
    pub fn restore_primary(&mut self) -> Option<String> {
        let now = self.now();
        let notice = self.fallback.restore_primary(now)?;
        self.active = self.primary.clone();
        Some(notice)
    }

    /// `_try_activate_fallback`: bind the next usable chain entry; returns the switch notice.
    pub fn try_activate_fallback(
        &mut self,
        config: &Config,
        secrets: &Secrets,
        home: &Path,
        reason: Option<hermes_llm::error::FailoverReason>,
        reset_at: Option<&Value>,
    ) -> Option<Switch> {
        let env = |k: &str| secrets.get(k);
        let home_display = home.display().to_string();
        let ctx = Ctx {
            config,
            env: &env,
            home_display: &home_display,
        };
        let mut bound: Option<Active> = None;
        let now = self.now();
        let now_wall = hermes_state::now();
        let sw = self
            .fallback
            .try_activate(reason, reset_at, now, now_wall, |entry| {
                let req = resolve::fallback_entry_request(&ctx, entry);
                match resolve::resolve_runtime_provider(&ctx, &req) {
                    Ok(mut rt) => {
                        rt.provider = rt.effective_provider().to_string();
                        let route = route_of(&rt);
                        bound = active(rt).ok();
                        bound.as_ref().map(|_| route)
                    }
                    Err(e) => {
                        tracing::warn!("Fallback to {} failed: {e}", req.requested);
                        None
                    }
                }
            })?;
        self.active = bound?;
        Some(sw)
    }

    pub fn has_pending_fallback(&self) -> bool {
        self.fallback.has_next()
    }

    pub fn model(&self) -> &str {
        &self.active.runtime.model
    }

    pub fn provider(&self) -> &str {
        self.active.runtime.effective_provider()
    }

    pub fn base_url(&self) -> &str {
        &self.active.runtime.base_url
    }

    pub fn api_mode(&self) -> &str {
        &self.active.runtime.api_mode
    }
}

/// Prompt-cache tier for a request: `prompt_caching.cache_ttl` (`auto` → by session source),
/// off-words disable, clamped to the route (`effective_cache_ttl`).
pub fn cache_tier(config: &Config, platform: &str, rt: &Runtime) -> (Option<String>, bool) {
    use hermes_llm::wire::cache;
    let raw = config
        .get("prompt_caching.cache_ttl")
        .cloned()
        .unwrap_or(Value::String("auto".into()));
    if cache::ttl_means_disabled(&raw) {
        return (None, false);
    }
    let (tier, auto) = match raw.as_str() {
        Some("auto") | None => (cache::auto_ttl_for_source(platform).to_string(), true),
        Some(t) => (t.to_string(), false),
    };
    let eff = cache::effective_ttl(
        &tier,
        &rt.model,
        rt.effective_provider(),
        &rt.base_url,
        auto,
        config.get("prompt_caching.route_ttl_ceilings"),
    );
    (Some(eff), auto)
}

/// Request skeleton for the active route (messages/tools filled by the caller).
pub fn base_request(
    config: &Config,
    platform: &str,
    session_id: &str,
    cache_scope: &str,
    a: &Active,
) -> ChatRequest {
    let (cache_ttl, cache_ttl_auto) = cache_tier(config, platform, &a.runtime);
    let mut req = ChatRequest {
        model: a.runtime.model.clone(),
        session_id: Some(session_id.to_string()),
        cache_scope_id: Some(cache_scope.to_string()),
        cache_ttl,
        cache_ttl_auto,
        cache_ttl_ceilings: config.get("prompt_caching.route_ttl_ceilings").cloned(),
        reasoning: config
            .get("agent.reasoning_effort")
            .and_then(hermes_llm::effort::parse_reasoning_effort),
        max_tokens: config.get("model.max_tokens").and_then(Value::as_u64),
        timeout: std::env::var("HERMES_API_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok()),
        reasoning_echo: config
            .get("model.reasoning_echo")
            .is_some_and(hermes_core::config::truthy),
        text_verbosity: config
            .get_str("agent.text_verbosity")
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        provider_preferences: config
            .get("provider_routing")
            .filter(|v| v.is_object())
            .cloned(),
        ..Default::default()
    };
    if let Some(Value::Object(h)) = config.get("model.default_headers") {
        req.headers = h
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
            .collect();
    }
    a.runtime.apply(&mut req);
    req.provider_request_timeout = hermes_llm::transport::provider_request_timeout(
        config,
        &a.runtime.provider,
        &a.runtime.model,
    );
    req.provider_stale_timeout = hermes_llm::transport::provider_stale_timeout(
        config,
        &a.runtime.provider,
        &a.runtime.model,
    );
    req
}
