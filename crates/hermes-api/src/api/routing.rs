//! Per-request model selection: `model_routes` aliases (`_parse_model_routes`, `_resolve_route`),
//! `_request_agent_overrides`, `_request_route_conflict_error` and the provider-prefixed model split.

use serde_json::{Map, Value};

/// One `platforms.api_server.extra.model_routes` entry. `api_key` is an upstream credential: never log.
#[derive(Clone, Default, PartialEq)]
pub struct Route {
    pub model: String,
    pub provider: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
}

fn redacted(k: &Option<String>) -> &'static str {
    if k.is_some() {
        "Some(<redacted>)"
    } else {
        "None"
    }
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Route")
            .field("model", &self.model)
            .field("provider", &self.provider)
            .field("api_key", &redacted(&self.api_key))
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl std::fmt::Debug for Selection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Selection")
            .field("model", &self.model)
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &redacted(&self.api_key))
            .field("alias", &self.alias)
            .field("route_source", &self.route_source)
            .finish()
    }
}

/// `_parse_model_routes`: invalid shapes are dropped (with a warning), never raised.
pub fn parse_model_routes(raw: Option<&Value>) -> Vec<(String, Route)> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Vec::new();
    };
    let Some(map) = raw.as_object() else {
        if hermes_core::config::truthy(raw) {
            tracing::warn!(
                "api_server model_routes ignored: expected a mapping, got {}",
                hermes_core::pyjson::py_type_name(raw)
            );
        }
        return Vec::new();
    };
    let mut routes = Vec::new();
    for (alias, cfg) in map {
        let alias = alias.trim();
        let Some(cfg) = cfg.as_object().filter(|_| !alias.is_empty()) else {
            tracing::warn!("api_server model_routes: dropping invalid route entry {alias:?}");
            continue;
        };
        let field = |k: &str| {
            cfg.get(k)
                .filter(|v| !v.is_null())
                .map(|v| hermes_core::pyjson::py_str(v).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let Some(model) = field("model") else {
            tracing::warn!("api_server model_routes: route {alias:?} has no 'model'; dropping");
            continue;
        };
        let route = Route {
            model,
            provider: field("provider"),
            api_key: field("api_key"),
            base_url: field("base_url"),
        };
        match routes.iter_mut().find(|(a, _)| a == alias) {
            Some(slot) => slot.1 = route,
            None => routes.push((alias.to_string(), route)),
        }
    }
    routes
}

/// `_resolve_route`: only a string alias selects a route.
pub fn resolve<'a>(routes: &'a [(String, Route)], alias: Option<&Value>) -> Option<&'a Route> {
    let alias = alias?.as_str()?;
    routes.iter().find(|(a, _)| a == alias).map(|(_, r)| r)
}

/// `_clean_request_string`.
pub fn clean(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `_clean_runtime_id`: `""` for over-long or control-bearing ids.
pub fn clean_runtime_id(v: Option<&Value>, max_len: usize) -> String {
    let text = match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => hermes_core::pyjson::py_str(v).trim().to_string(),
    };
    if text.chars().count() > max_len || text.contains(['\r', '\n', '\0']) {
        String::new()
    } else {
        text
    }
}

/// `_split_provider_prefixed_model`: `provider::model` → `(provider, model)`.
pub fn split_provider_prefixed(model: &str) -> (String, String) {
    if let Some((p, raw)) = model.split_once("::") {
        let ok = (2..=64).contains(&p.len())
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        if ok && !raw.trim().is_empty() {
            return (p.to_string(), raw.trim().to_string());
        }
    }
    (String::new(), model.to_string())
}

/// The runtime chosen for one turn plus what the caller asked for.
#[derive(Clone, Default, PartialEq)]
pub struct Selection {
    /// Effective model/provider/transport for the agent (`None` = session/global default).
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// The alias when a route was selected (persisted as the session model).
    pub alias: Option<String>,
    pub requested_model: Option<String>,
    pub requested_provider: Option<String>,
    /// `model_routes` | `raw_request` | `session_model_lock` | `global`.
    pub route_source: &'static str,
}

impl Selection {
    pub fn global() -> Self {
        Self {
            route_source: "global",
            ..Default::default()
        }
    }

    /// Apply a route (`_select_agent_runtime` route branch): the route's model, the explicit
    /// provider or the route's, then the route's transport secrets.
    pub fn routed(alias: &str, route: &Route, requested_provider: Option<String>) -> Self {
        Self {
            model: Some(route.model.clone()),
            provider: requested_provider
                .clone()
                .or_else(|| route.provider.clone()),
            base_url: route.base_url.clone(),
            api_key: route.api_key.clone(),
            alias: Some(alias.to_string()),
            requested_model: Some(alias.to_string()),
            requested_provider,
            route_source: "model_routes",
        }
    }

    /// Raw per-request model/provider (no route).
    pub fn raw(model: Option<String>, provider: Option<String>) -> Self {
        if model.is_none() && provider.is_none() {
            return Self::global();
        }
        Self {
            model: model.clone(),
            provider: provider.clone(),
            requested_model: model,
            requested_provider: provider,
            route_source: "raw_request",
            ..Default::default()
        }
    }

    /// `requested` block of `_sanitize_runtime_metadata`, when anything was requested.
    pub fn requested(&self) -> Option<Value> {
        (self.requested_model.is_some() || self.requested_provider.is_some()).then(|| {
            serde_json::json!({"provider": self.requested_provider.clone().unwrap_or_default(),
                "model": self.requested_model.clone().unwrap_or_default()})
        })
    }
}

/// `_request_route_conflict_error` (400 text) for an explicit provider against a pinned route.
pub fn conflict(
    requested_model: Option<&str>,
    requested_provider: Option<&str>,
    route: &Route,
) -> Option<String> {
    let provider = requested_provider?;
    let alias = requested_model.unwrap_or("requested model");
    match &route.provider {
        Some(rp) if rp != provider => Some(format!(
            "Model route '{alias}' is pinned to provider '{rp}'. Remove 'provider' or use '{rp}'."
        )),
        None if route.api_key.is_some() || route.base_url.is_some() => Some(format!(
            "Model route '{alias}' pins route credentials/base_url. Do not combine it with an explicit 'provider'."
        )),
        _ => None,
    }
}

/// `_select_request_route` + `_request_agent_overrides` for `/v1/*` and session chat bodies.
/// `allow_bare_model`: a `model` without `provider` is honored (Hermes-native endpoints always;
/// chat completions only with `direct_model_requests`). `Err` carries the 400 conflict text.
pub fn select(
    routes: &[(String, Route)],
    virtual_model: &str,
    body: &Map<String, Value>,
    allow_bare_model: bool,
) -> Result<Selection, String> {
    let provider = clean(body.get("provider"));
    let model = clean(body.get("model"))
        .filter(|m| m != virtual_model && (provider.is_some() || allow_bare_model));
    match resolve(routes, body.get("model")) {
        Some(route) => {
            if let Some(e) = conflict(model.as_deref(), provider.as_deref(), route) {
                return Err(e);
            }
            let alias = body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(Selection::routed(alias, route, provider))
        }
        None => Ok(Selection::raw(model, provider)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn routes() -> Vec<(String, Route)> {
        parse_model_routes(Some(&json!({
            "fast": {"model": "gpt-4o-mini", "provider": "openai-api"},
            "local": {"model": "llama3", "base_url": "http://127.0.0.1:11434/v1", "api_key": "k"},
            "bad": {"provider": "x"},
            "": {"model": "m"},
            "nomap": "x",
        })))
    }

    #[test]
    fn parse_drops_invalid_entries() {
        let r = routes();
        let names: Vec<&str> = r.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(names, ["fast", "local"]);
        assert_eq!(
            r[1].1.base_url.as_deref(),
            Some("http://127.0.0.1:11434/v1")
        );
        assert!(parse_model_routes(Some(&json!(["x"]))).is_empty());
        assert!(parse_model_routes(Some(&json!(7))).is_empty());
    }

    #[test]
    fn select_alias_raw_and_virtual() {
        let r = routes();
        let b = |v: Value| v.as_object().unwrap().clone();
        let s = select(&r, "hermes-agent", &b(json!({"model": "fast"})), false).unwrap();
        assert_eq!(
            (s.model.as_deref(), s.provider.as_deref(), s.route_source),
            (Some("gpt-4o-mini"), Some("openai-api"), "model_routes")
        );
        assert_eq!(s.alias.as_deref(), Some("fast"));
        let s = select(&r, "hermes-agent", &b(json!({"model": "local"})), false).unwrap();
        assert_eq!(
            (s.base_url.as_deref(), s.api_key.as_deref()),
            (Some("http://127.0.0.1:11434/v1"), Some("k"))
        );
        // Generic clients' hard-coded bare models are ignored unless direct requests are allowed.
        assert_eq!(
            select(&r, "hermes-agent", &b(json!({"model": "gpt-4o"})), false).unwrap(),
            Selection::global()
        );
        let s = select(&r, "hermes-agent", &b(json!({"model": "gpt-4o"})), true).unwrap();
        assert_eq!(
            (s.model.as_deref(), s.route_source),
            (Some("gpt-4o"), "raw_request")
        );
        assert_eq!(
            select(
                &r,
                "hermes-agent",
                &b(json!({"model": "hermes-agent"})),
                true
            )
            .unwrap(),
            Selection::global()
        );
        let s = select(
            &r,
            "hermes-agent",
            &b(json!({"model": "x", "provider": "p"})),
            false,
        )
        .unwrap();
        assert_eq!(
            (s.model.as_deref(), s.provider.as_deref()),
            (Some("x"), Some("p"))
        );
    }

    #[test]
    fn route_conflicts_match_upstream_text() {
        let r = routes();
        let b = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            select(
                &r,
                "hermes-agent",
                &b(json!({"model": "fast", "provider": "anthropic"})),
                true
            )
            .unwrap_err(),
            "Model route 'fast' is pinned to provider 'openai-api'. Remove 'provider' or use 'openai-api'."
        );
        assert_eq!(
            select(
                &r,
                "hermes-agent",
                &b(json!({"model": "local", "provider": "openai-api"})),
                true
            )
            .unwrap_err(),
            "Model route 'local' pins route credentials/base_url. Do not combine it with an explicit 'provider'."
        );
        assert!(
            select(
                &r,
                "hermes-agent",
                &b(json!({"model": "fast", "provider": "openai-api"})),
                true
            )
            .is_ok()
        );
    }

    #[test]
    fn provider_prefix_split() {
        assert_eq!(
            split_provider_prefixed("openrouter::a/b"),
            ("openrouter".into(), "a/b".into())
        );
        assert_eq!(split_provider_prefixed("x::a"), ("".into(), "x::a".into()));
        assert_eq!(
            split_provider_prefixed("anthropic:claude"),
            ("".into(), "anthropic:claude".into())
        );
    }
}
