//! Web search/extract vendors (`plugins/web/*/provider.py`) and the keyless free-tier ring
//! (`plugins/web/keyless_mcp.py`). Out: ddgs, the Nous managed gateway, openai_native.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::spec::ToolCtx;
use hermes_core::pyjson;

pub const SEARCH_LIMIT_CAP: i64 = 20;
const USER_AGENT: &str = "hermes-agent";

/// Built-in vendors, in `_LEGACY_PREFERENCE`-compatible naming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Tavily,
    Perplexity,
    Exa,
    Parallel,
    Keenable,
    Firecrawl,
    Searxng,
    BraveFree,
    Xai,
}

pub const ALL: [Provider; 9] = [
    Provider::Firecrawl,
    Provider::Parallel,
    Provider::Tavily,
    Provider::Perplexity,
    Provider::Exa,
    Provider::Searxng,
    Provider::BraveFree,
    Provider::Keenable,
    Provider::Xai,
];

pub const KEYLESS_RING: [Provider; 4] = [
    Provider::Exa,
    Provider::Parallel,
    Provider::Firecrawl,
    Provider::Keenable,
];

impl Provider {
    pub fn by_name(name: &str) -> Option<Provider> {
        Some(match name {
            "tavily" => Provider::Tavily,
            "perplexity" => Provider::Perplexity,
            "exa" => Provider::Exa,
            "parallel" => Provider::Parallel,
            "keenable" => Provider::Keenable,
            "firecrawl" => Provider::Firecrawl,
            "searxng" => Provider::Searxng,
            "brave-free" => Provider::BraveFree,
            "xai" => Provider::Xai,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Provider::Tavily => "tavily",
            Provider::Perplexity => "perplexity",
            Provider::Exa => "exa",
            Provider::Parallel => "parallel",
            Provider::Keenable => "keenable",
            Provider::Firecrawl => "firecrawl",
            Provider::Searxng => "searxng",
            Provider::BraveFree => "brave-free",
            Provider::Xai => "xai",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Provider::Tavily => "Tavily",
            Provider::Perplexity => "Perplexity",
            Provider::Exa => "Exa",
            Provider::Parallel => "Parallel",
            Provider::Keenable => "Keenable",
            Provider::Firecrawl => "Firecrawl",
            Provider::Searxng => "SearXNG",
            Provider::BraveFree => "Brave Search (Free)",
            Provider::Xai => "xAI Web Search (Grok)",
        }
    }

    fn key_env(self) -> &'static str {
        match self {
            Provider::Tavily => "TAVILY_API_KEY",
            Provider::Perplexity => "PERPLEXITY_API_KEY",
            Provider::Exa => "EXA_API_KEY",
            Provider::Parallel => "PARALLEL_API_KEY",
            Provider::Keenable => "KEENABLE_API_KEY",
            Provider::Firecrawl => "FIRECRAWL_API_KEY",
            Provider::Searxng => "SEARXNG_URL",
            Provider::BraveFree => "BRAVE_SEARCH_API_KEY",
            Provider::Xai => "XAI_API_KEY",
        }
    }

    pub fn supports_extract(self) -> bool {
        matches!(
            self,
            Provider::Tavily
                | Provider::Perplexity
                | Provider::Exa
                | Provider::Parallel
                | Provider::Keenable
                | Provider::Firecrawl
        )
    }

    fn keyless_capable(self) -> bool {
        matches!(
            self,
            Provider::Tavily
                | Provider::Exa
                | Provider::Parallel
                | Provider::Keenable
                | Provider::Firecrawl
        )
    }

    /// `is_available` (keyed / configured only; the keyless tier is separate).
    pub fn is_available(self, ctx: &ToolCtx) -> bool {
        match self {
            Provider::Firecrawl => {
                !env(ctx, "FIRECRAWL_API_KEY").is_empty()
                    || !env(ctx, "FIRECRAWL_API_URL").is_empty()
                    || explicit_selection(ctx, "firecrawl")
            }
            p => !env(ctx, p.key_env()).is_empty(),
        }
    }

    /// `is_keyless_available`.
    pub fn is_keyless_available(self, ctx: &ToolCtx) -> bool {
        self.keyless_capable() && keyless_enabled(ctx) && provider_tier(ctx, self.name()) != "paid"
    }
}

/// `get_provider_env` / `_env_value`: config-aware env lookup.
pub fn env(ctx: &ToolCtx, name: &str) -> String {
    hermes_core::config::get_env_value(&ctx.home, name)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

pub fn web_cfg<'a>(ctx: &'a ToolCtx, key: &str) -> Option<&'a Value> {
    ctx.config
        .get(&format!("web.{key}"))
        .filter(|v| !v.is_null())
}

pub fn web_cfg_str(ctx: &ToolCtx, key: &str) -> String {
    web_cfg(ctx, key)
        .map(pyjson::py_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

/// `_web_config_selects`.
pub fn explicit_selection(ctx: &ToolCtx, name: &str) -> bool {
    ["backend", "search_backend", "extract_backend"]
        .iter()
        .any(|k| web_cfg_str(ctx, k) == name)
}

/// `web.keyless_fallback` (default on).
pub fn keyless_enabled(ctx: &ToolCtx) -> bool {
    web_cfg(ctx, "keyless_fallback").is_none_or(hermes_core::config::truthy)
}

/// `provider_tier`: `free` | `paid` | `auto`.
pub fn provider_tier(ctx: &ToolCtx, name: &str) -> &'static str {
    match ctx
        .config
        .get(&format!("web.provider_tier.{name}"))
        .map(pyjson::py_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase()
        .as_str()
    {
        "free" => "free",
        "paid" => "paid",
        _ => "auto",
    }
}

/// `use_keyless`.
pub fn use_keyless(ctx: &ToolCtx, name: &str, api_key: &str) -> bool {
    match provider_tier(ctx, name) {
        "free" => true,
        "paid" => false,
        _ => api_key.is_empty() && keyless_enabled(ctx),
    }
}

fn with_params(base: &str, params: &[(&str, &str)]) -> String {
    reqwest::Url::parse_with_params(base, params)
        .map_or_else(|_| base.to_owned(), |u| u.to_string())
}

fn client(timeout: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .build()
        .unwrap_or_default()
}

pub fn search_ok(web: Vec<Value>) -> Value {
    json!({"success": true, "data": {"web": web}})
}

pub fn search_fail(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn web_hit(url: &str, title: &str, desc: &str, pos: usize) -> Value {
    json!({"url": url, "title": title, "description": desc, "position": pos})
}

fn title_hit(title: &str, url: &str, desc: &str, pos: usize) -> Value {
    json!({"title": title, "url": url, "description": desc, "position": pos})
}

pub fn document(url: &str, title: &str, content: &str, source_url: Option<&str>) -> Value {
    json!({"url": url, "title": title, "content": content, "raw_content": content, "metadata": {"sourceURL": source_url.unwrap_or(url), "title": title}})
}

pub fn page_error(url: &str, error: &str) -> Value {
    json!({"url": url, "title": "", "content": "", "error": error})
}

fn extract_fail(urls: &[String], error: &str) -> Vec<Value> {
    urls.iter().map(|u| page_error(u, error)).collect()
}

static ORIGIN_ERR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^HTTP \d{3} from origin(?::|$)").unwrap());

pub fn is_origin_http_error(e: &str) -> bool {
    ORIGIN_ERR.is_match(e)
}

fn origin_http_error(status: Option<i64>, reason: Option<&str>) -> Option<String> {
    let code = status.filter(|c| *c >= 400)?;
    Some(match reason.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => format!("HTTP {code} from origin: {r}"),
        None => format!("HTTP {code} from origin"),
    })
}

fn vendor_error_entry(
    url: &str,
    status: Option<i64>,
    reason: Option<&str>,
    body: Option<&str>,
) -> Value {
    let mut e = match origin_http_error(status, None) {
        Some(o) => {
            let mut e = page_error(url, &o);
            e["content"] = body.unwrap_or("").into();
            e
        }
        None => page_error(
            url,
            body.filter(|b| !b.is_empty())
                .or(reason)
                .unwrap_or("extraction failed"),
        ),
    };
    e["metadata"] = json!({"sourceURL": url});
    e
}

fn keenable_origin_error(status: u16, body: &str) -> Option<String> {
    static MSG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^the (?:target server|page does not exist)\b").unwrap());
    let data: Value = serde_json::from_str(body).ok()?;
    let msg = data
        .get("message")
        .map(pyjson::py_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if MSG.is_match(&msg) {
        origin_http_error(Some(i64::from(status)), Some(&msg))
    } else {
        None
    }
}

fn exa_crawl_status(text: &str) -> Option<i64> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bCRAWL_(?:HTTP_(\d{3})|(NOT_FOUND))\s*$").unwrap());
    let c = RE.captures(text)?;
    Some(
        c.get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(404),
    )
}

/// POST JSON; `Err(body or "HTTP n")` on >=400.
async fn post_json(
    url: &str,
    body: &Value,
    headers: &[(&str, String)],
    timeout: u64,
) -> Result<Value, String> {
    let mut req = client(timeout).post(url).json(body);
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if status.as_u16() >= 400 {
        let t = text.trim();
        return Err(if t.is_empty() {
            format!("HTTP {}", status.as_u16())
        } else {
            t.to_owned()
        });
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn arr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn join_strs(v: &Value, k: &str, sep: &str) -> String {
    arr(v, k)
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(sep)
}

// ------------------------------------------------------------------ search

pub async fn search(ctx: &ToolCtx, p: Provider, query: &str, limit: i64) -> Value {
    match p {
        Provider::Tavily => {
            let key = env(ctx, "TAVILY_API_KEY");
            let keyless = use_keyless(ctx, "tavily", &key);
            if !keyless && key.is_empty() {
                return search_fail(
                    "TAVILY_API_KEY is not set. Get a key at https://app.tavily.com/home or select Tavily in `hermes tools` for opt-in keyless search.",
                );
            }
            let body = json!({"query": query, "max_results": limit.min(SEARCH_LIMIT_CAP), "include_raw_content": false, "include_images": false});
            match tavily(ctx, "search", &body, if keyless { "" } else { &key }).await {
                Ok(r) => search_ok(
                    arr(&r, "results")
                        .iter()
                        .enumerate()
                        .map(|(i, x)| title_hit(s(x, "title"), s(x, "url"), s(x, "content"), i + 1))
                        .collect(),
                ),
                Err(e) => search_fail(&e),
            }
        }
        Provider::Perplexity => {
            let key = env(ctx, "PERPLEXITY_API_KEY");
            if key.is_empty() {
                return search_fail(
                    "PERPLEXITY_API_KEY is not set. Get a key at https://www.perplexity.ai/account/api",
                );
            }
            let body = json!({"query": query, "max_results": limit.clamp(1, 20), "search_context_size": "low"});
            match perplexity(ctx, "search", &body, &key).await {
                Ok(r) => search_ok(
                    arr(&r, "results")
                        .iter()
                        .enumerate()
                        .map(|(i, x)| title_hit(s(x, "title"), s(x, "url"), s(x, "snippet"), i + 1))
                        .collect(),
                ),
                Err(e) => search_fail(&e),
            }
        }
        Provider::Exa => {
            let key = env(ctx, "EXA_API_KEY");
            if use_keyless(ctx, "exa", &key) {
                return search_with_failover(ctx, "exa", query, limit).await;
            }
            if key.is_empty() {
                return search_fail(
                    "EXA_API_KEY environment variable not set. Get your API key at https://exa.ai",
                );
            }
            // ponytail: Exa REST (`POST /search`) instead of the exa_py SDK; same request fields.
            let body =
                json!({"query": query, "numResults": limit, "contents": {"highlights": true}});
            match post_json(
                "https://api.exa.ai/search",
                &body,
                &[
                    ("x-api-key", key),
                    ("x-exa-integration", "hermes-agent".into()),
                ],
                60,
            )
            .await
            {
                Ok(r) => search_ok(
                    arr(&r, "results")
                        .iter()
                        .enumerate()
                        .map(|(i, x)| {
                            web_hit(
                                s(x, "url"),
                                s(x, "title"),
                                &join_strs(x, "highlights", " "),
                                i + 1,
                            )
                        })
                        .collect(),
                ),
                Err(e) => search_fail(&format!("Exa search failed: {e}")),
            }
        }
        Provider::Parallel => {
            let key = env(ctx, "PARALLEL_API_KEY");
            if use_keyless(ctx, "parallel", &key) {
                return search_with_failover(ctx, "parallel", query, limit).await;
            }
            if key.is_empty() {
                return search_fail(
                    "PARALLEL_API_KEY environment variable not set. Get your API key at https://parallel.ai",
                );
            }
            let mode = std::env::var("PARALLEL_SEARCH_MODE")
                .unwrap_or_else(|_| "agentic".into())
                .trim()
                .to_lowercase();
            let mode = if ["fast", "one-shot", "agentic"].contains(&mode.as_str()) {
                mode
            } else {
                "agentic".into()
            };
            let body = json!({"search_queries": [query], "objective": query, "mode": mode, "max_results": limit.min(SEARCH_LIMIT_CAP)});
            match post_json(
                "https://api.parallel.ai/v1beta/search",
                &body,
                &[
                    ("x-api-key", key),
                    ("parallel-beta", "search-extract-2025-10-10".into()),
                ],
                60,
            )
            .await
            {
                Ok(r) => search_ok(
                    arr(&r, "results")
                        .iter()
                        .enumerate()
                        .map(|(i, x)| {
                            web_hit(
                                s(x, "url"),
                                s(x, "title"),
                                &join_strs(x, "excerpts", " "),
                                i + 1,
                            )
                        })
                        .collect(),
                ),
                Err(e) => search_fail(&format!("Parallel search failed: {e}")),
            }
        }
        Provider::Keenable => {
            let key = env(ctx, "KEENABLE_API_KEY");
            if use_keyless(ctx, "keenable", &key) {
                return search_with_failover(ctx, "keenable", query, limit).await;
            }
            let body = json!({"query": query, "max_results": limit.clamp(1, SEARCH_LIMIT_CAP)});
            match post_json(
                "https://api.keenable.ai/v1/search",
                &body,
                &keenable_headers(&key),
                30,
            )
            .await
            {
                Ok(r) => search_ok(
                    arr(&r, "results")
                        .iter()
                        .enumerate()
                        .map(|(i, x)| {
                            web_hit(
                                s(x, "url"),
                                s(x, "title"),
                                Some(s(x, "snippet"))
                                    .filter(|t| !t.is_empty())
                                    .unwrap_or(s(x, "description")),
                                i + 1,
                            )
                        })
                        .collect(),
                ),
                Err(e) => search_fail(&format!("Keenable search failed: {e}")),
            }
        }
        Provider::Firecrawl => {
            if firecrawl_keyless(ctx) {
                return search_with_failover(ctx, "firecrawl", query, limit).await;
            }
            let Some((base, key)) = firecrawl_direct(ctx) else {
                return search_fail(
                    "Web tools are not configured. Set FIRECRAWL_API_KEY for cloud Firecrawl or set FIRECRAWL_API_URL for a self-hosted Firecrawl instance.",
                );
            };
            match firecrawl_post(
                &base,
                key.as_deref(),
                "/v2/search",
                &json!({"query": query, "limit": limit}),
            )
            .await
            {
                Ok(r) => search_ok(firecrawl_search_rows(&r)),
                Err(e) => search_fail(&format!("Firecrawl search failed: {e}")),
            }
        }
        Provider::Searxng => {
            let base = env(ctx, "SEARXNG_URL").trim_end_matches('/').to_owned();
            if base.is_empty() {
                return search_fail("SEARXNG_URL is not set");
            }
            let resp = client(15)
                .get(with_params(
                    &format!("{base}/search"),
                    &[("q", query), ("format", "json"), ("pageno", "1")],
                ))
                .header("Accept", "application/json")
                .send()
                .await;
            let data = match http_json("SearXNG", resp, &format!("SearXNG at {base}")).await {
                Ok(d) => d,
                Err(f) => return f,
            };
            let mut rows: Vec<Value> = arr(&data, "results").to_vec();
            rows.sort_by(|a, b| {
                score(b)
                    .partial_cmp(&score(a))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            search_ok(
                rows.iter()
                    .take(limit as usize)
                    .enumerate()
                    .map(|(i, r)| {
                        title_hit(
                            &str_of(r, "title"),
                            &str_of(r, "url"),
                            &str_of(r, "content"),
                            i + 1,
                        )
                    })
                    .collect(),
            )
        }
        Provider::BraveFree => {
            let key = env(ctx, "BRAVE_SEARCH_API_KEY");
            if key.is_empty() {
                return search_fail("BRAVE_SEARCH_API_KEY is not set");
            }
            let count = limit.clamp(1, 20).to_string();
            let resp = client(15)
                .get(with_params(
                    "https://api.search.brave.com/res/v1/web/search",
                    &[("q", query), ("count", count.as_str())],
                ))
                .header("X-Subscription-Token", key)
                .header("Accept", "application/json")
                .send()
                .await;
            let data = match http_json("Brave Search", resp, "Brave Search").await {
                Ok(d) => d,
                Err(f) => return f,
            };
            let rows = data
                .pointer("/web/results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            search_ok(
                rows.iter()
                    .take(limit as usize)
                    .enumerate()
                    .map(|(i, r)| {
                        title_hit(
                            &str_of(r, "title"),
                            &str_of(r, "url"),
                            &str_of(r, "description"),
                            i + 1,
                        )
                    })
                    .collect(),
            )
        }
        Provider::Xai => xai_search(ctx, query, limit).await,
    }
}

fn str_of(v: &Value, k: &str) -> String {
    v.get(k).map(pyjson::py_str).unwrap_or_default()
}

fn score(v: &Value) -> f64 {
    v.get("score")
        .and_then(|x| {
            x.as_f64()
                .or_else(|| x.as_str().and_then(|t| t.parse().ok()))
        })
        .unwrap_or(0.0)
}

async fn http_json(
    label: &str,
    resp: Result<reqwest::Response, reqwest::Error>,
    reach: &str,
) -> Result<Value, Value> {
    let resp = resp.map_err(|e| search_fail(&format!("Could not reach {reach}: {e}")))?;
    if resp.status().as_u16() >= 400 {
        return Err(search_fail(&format!(
            "{label} returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    resp.json::<Value>()
        .await
        .map_err(|_| search_fail(&format!("Could not parse {label} response as JSON")))
}

fn keenable_headers(key: &str) -> Vec<(&'static str, String)> {
    let mut h = vec![("X-Keenable-Title", "hermes-agent".to_owned())];
    if !key.is_empty() {
        h.push(("Authorization", format!("Bearer {key}")));
    }
    h
}

async fn tavily(ctx: &ToolCtx, endpoint: &str, body: &Value, key: &str) -> Result<Value, String> {
    let base = Some(env(ctx, "TAVILY_BASE_URL"))
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "https://api.tavily.com".into());
    let mut h = vec![("X-Client-Name", "hermes-agent".to_owned())];
    if key.is_empty() {
        h.push(("X-Tavily-Access-Mode", "keyless".into()));
    } else {
        h.push(("Authorization", format!("Bearer {key}")));
    }
    post_json(&format!("{base}/{endpoint}"), body, &h, 60).await
}

async fn perplexity(
    ctx: &ToolCtx,
    endpoint: &str,
    body: &Value,
    key: &str,
) -> Result<Value, String> {
    let base = Some(env(ctx, "PERPLEXITY_BASE_URL"))
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "https://api.perplexity.ai".into());
    let h = [
        ("Authorization", format!("Bearer {key}")),
        (
            "HTTP-Referer",
            "https://hermes-agent.nousresearch.com".into(),
        ),
        ("X-Title", "Hermes Agent".into()),
        (
            "User-Agent",
            format!("HermesAgent/{}", env!("CARGO_PKG_VERSION")),
        ),
        ("X-Pplx-Integration", "hermes-agent".into()),
    ];
    post_json(
        &format!("{}/{endpoint}", base.trim_end_matches('/')),
        body,
        &h,
        60,
    )
    .await
}

/// Direct Firecrawl config (`_get_direct_firecrawl_config`): (base url, key).
fn firecrawl_direct(ctx: &ToolCtx) -> Option<(String, Option<String>)> {
    let key = env(ctx, "FIRECRAWL_API_KEY");
    let url = env(ctx, "FIRECRAWL_API_URL")
        .trim_end_matches('/')
        .to_owned();
    if !key.is_empty() || !url.is_empty() {
        let base = if url.is_empty() {
            "https://api.firecrawl.dev".to_owned()
        } else {
            url
        };
        return Some((base, Some(key).filter(|k| !k.is_empty())));
    }
    explicit_selection(ctx, "firecrawl").then(|| ("https://api.firecrawl.dev".to_owned(), None))
}

/// `_use_keyless_ring` (no managed gateway in hermes-rs).
pub fn firecrawl_keyless(ctx: &ToolCtx) -> bool {
    env(ctx, "FIRECRAWL_API_KEY").is_empty()
        && env(ctx, "FIRECRAWL_API_URL").is_empty()
        && use_keyless(ctx, "firecrawl", "")
}

async fn firecrawl_post(
    base: &str,
    key: Option<&str>,
    path: &str,
    body: &Value,
) -> Result<Value, String> {
    let mut h = vec![];
    if let Some(k) = key {
        h.push(("Authorization", format!("Bearer {k}")));
    }
    post_json(&format!("{base}{path}"), body, &h, 60)
        .await
        .map_err(|e| {
            if e.starts_with("HTTP ") {
                e
            } else {
                e.chars().take(300).collect()
            }
        })
}

/// `_extract_web_search_results`.
fn firecrawl_search_rows(r: &Value) -> Vec<Value> {
    let objs = |v: Option<&Value>| {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|x| x.is_object())
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    match r.get("data") {
        Some(Value::Array(_)) => objs(r.get("data")),
        Some(d @ Value::Object(_)) => [
            d.get("web"),
            d.get("results"),
            r.get("web"),
            r.get("results"),
        ]
        .into_iter()
        .map(objs)
        .find(|v| !v.is_empty())
        .unwrap_or_default(),
        _ => [r.get("web"), r.get("results")]
            .into_iter()
            .map(objs)
            .find(|v| !v.is_empty())
            .unwrap_or_default(),
    }
}

async fn xai_search(ctx: &ToolCtx, query: &str, limit: i64) -> Value {
    // ponytail: XAI_API_KEY only (Grok OAuth is out of scope); annotation fallback dropped.
    let key = env(ctx, "XAI_API_KEY");
    if key.is_empty() {
        return search_fail(
            "No xAI credentials found. Run `hermes auth` to sign in with xAI Grok OAuth, or set XAI_API_KEY.",
        );
    }
    let base = Some(env(ctx, "XAI_BASE_URL"))
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "https://api.x.ai/v1".into());
    let limit = limit.clamp(1, 100);
    let model = ctx
        .config
        .get("web.xai.model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("grok-build-0.1");
    let doms = |k: &str| -> Vec<String> {
        ctx.config
            .get(&format!("web.xai.{k}"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .take(5)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (allowed, excluded) = (doms("allowed_domains"), doms("excluded_domains"));
    if !allowed.is_empty() && !excluded.is_empty() {
        return search_fail(
            "web.xai.allowed_domains and web.xai.excluded_domains cannot both be set (xAI restriction).",
        );
    }
    let mut tool = json!({"type": "web_search"});
    if !allowed.is_empty() {
        tool["filters"] = json!({"allowed_domains": allowed});
    } else if !excluded.is_empty() {
        tool["filters"] = json!({"excluded_domains": excluded});
    }
    let prompt = format!(
        "Use the web_search tool to find current information for the query below, then respond with ONLY a single JSON object — no prose, no markdown fences, no inline citation links — matching this exact schema:\n\n{{\"results\": [{{\"title\": \"string\", \"url\": \"string\", \"description\": \"1-2 sentence summary\"}}]}}\n\nReturn at most {limit} results, ordered by relevance, with absolute https:// URLs. If no usable results exist, return {{\"results\": []}}.\n\nQuery: {query}"
    );
    let body = json!({"model": model, "input": [{"role": "user", "content": prompt}], "tools": [tool], "include": ["no_inline_citations"]});
    let timeout = ctx
        .config
        .get("web.xai.timeout")
        .and_then(Value::as_f64)
        .unwrap_or(90.0) as u64;
    let resp = client(timeout)
        .post(format!("{}/responses", base.trim_end_matches('/')))
        .bearer_auth(&key)
        .json(&body)
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return search_fail(&format!("Could not reach xAI: {e}")),
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if status >= 400 {
        return search_fail(
            format!(
                "xAI web search returned HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )
            .trim_end(),
        );
    }
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return search_fail("Could not parse xAI Responses API reply as JSON");
    };
    if let Some(e) = data.get("error").filter(|e| e.is_object()) {
        return search_fail(&format!(
            "xAI returned an error: {}",
            e.get("message")
                .or(e.get("code"))
                .map(pyjson::py_str)
                .unwrap_or_else(|| "unknown error".into())
        ));
    }
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{[\s\S]*\}").unwrap());
    let texts: Vec<String> = arr(&data, "output")
        .iter()
        .filter(|i| s(i, "type") == "message")
        .flat_map(|i| arr(i, "content").iter())
        .filter(|c| s(c, "type") == "output_text")
        .map(|c| s(c, "text").to_owned())
        .filter(|t| !t.trim().is_empty())
        .collect();
    for t in &texts {
        let mut cands = vec![t.clone()];
        if let Some(m) = BLOCK.find(t).filter(|m| m.as_str() != t) {
            cands.push(m.as_str().to_owned());
        }
        for c in cands {
            let Ok(p) = serde_json::from_str::<Value>(&c) else {
                continue;
            };
            let Some(rows) = p.get("results").and_then(Value::as_array) else {
                continue;
            };
            let mut out = Vec::new();
            for r in rows.iter().take(limit as usize) {
                let url = r
                    .get("url")
                    .map(pyjson::py_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if !url.is_empty() {
                    out.push(title_hit(
                        str_of(r, "title").trim(),
                        &url,
                        str_of(r, "description").trim(),
                        out.len() + 1,
                    ));
                }
            }
            if !out.is_empty() {
                return search_ok(out);
            }
        }
    }
    let cites: Vec<Value> = arr(&data, "citations")
        .iter()
        .take(limit as usize)
        .enumerate()
        .filter_map(|(i, u)| {
            u.as_str()
                .filter(|u| !u.trim().is_empty())
                .map(|u| title_hit("", u, "", i + 1))
        })
        .collect();
    search_ok(cites)
}

// ------------------------------------------------------------------ extract

pub async fn extract(
    ctx: &ToolCtx,
    p: Provider,
    urls: &[String],
    format: Option<&str>,
) -> Vec<Value> {
    match p {
        Provider::Tavily => {
            let key = env(ctx, "TAVILY_API_KEY");
            let keyless = use_keyless(ctx, "tavily", &key);
            if !keyless && key.is_empty() {
                return extract_fail(
                    urls,
                    "TAVILY_API_KEY is not set. Get a key at https://app.tavily.com/home or select Tavily in `hermes tools` for opt-in keyless extract.",
                );
            }
            match tavily(
                ctx,
                "extract",
                &json!({"urls": urls, "include_images": false}),
                if keyless { "" } else { &key },
            )
            .await
            {
                Ok(r) => {
                    let mut out: Vec<Value> = arr(&r, "results")
                        .iter()
                        .map(|x| {
                            document(
                                s(x, "url"),
                                s(x, "title"),
                                Some(s(x, "raw_content"))
                                    .filter(|t| !t.is_empty())
                                    .unwrap_or(s(x, "content")),
                                None,
                            )
                        })
                        .collect();
                    let failed = |u: &str, e: &str| json!({"url": u, "title": "", "content": "", "raw_content": "", "error": e, "metadata": {"sourceURL": u}});
                    out.extend(arr(&r, "failed_results").iter().map(|f| {
                        failed(
                            s(f, "url"),
                            Some(s(f, "error"))
                                .filter(|e| !e.is_empty())
                                .unwrap_or("extraction failed"),
                        )
                    }));
                    out.extend(
                        arr(&r, "failed_urls")
                            .iter()
                            .map(|u| failed(&pyjson::py_str(u), "extraction failed")),
                    );
                    out
                }
                Err(e) => extract_fail(urls, &e),
            }
        }
        Provider::Perplexity => {
            let key = env(ctx, "PERPLEXITY_API_KEY");
            if key.is_empty() {
                return extract_fail(
                    urls,
                    "PERPLEXITY_API_KEY is not set. Get a key at https://www.perplexity.ai/account/api",
                );
            }
            let body = json!({"query": perplexity_query(urls), "urls": urls, "max_tokens": 16384, "max_tokens_per_page": 4096});
            match perplexity(ctx, "sdk/content/snippets", &body, &key).await {
                Ok(r) => {
                    let by: Vec<&Value> = arr(&r, "results")
                        .iter()
                        .filter(|x| x.is_object())
                        .collect();
                    urls.iter()
                        .map(|u| {
                            let res = by.iter().find(|x| s(x, "url") == u);
                            let text = res.map_or("", |x| s(x, "text"));
                            let mut d = json!({"url": u, "title": "", "content": text, "raw_content": text, "metadata": {"sourceURL": u}});
                            let err = res.and_then(|x| x.get("error")).filter(|e| hermes_core::config::truthy(e));
                            if err.is_some() || text.is_empty() {
                                d["error"] = err.map_or_else(|| "no content returned".into(), pyjson::py_str).into();
                            }
                            d
                        })
                        .collect()
                }
                Err(e) => extract_fail(urls, &e),
            }
        }
        Provider::Exa => {
            let key = env(ctx, "EXA_API_KEY");
            if use_keyless(ctx, "exa", &key) {
                return extract_with_failover(ctx, "exa", urls).await;
            }
            if key.is_empty() {
                return extract_fail(
                    urls,
                    "EXA_API_KEY environment variable not set. Get your API key at https://exa.ai",
                );
            }
            match post_json(
                "https://api.exa.ai/contents",
                &json!({"urls": urls, "text": true}),
                &[
                    ("x-api-key", key),
                    ("x-exa-integration", "hermes-agent".into()),
                ],
                60,
            )
            .await
            {
                Ok(r) => {
                    let mut out: Vec<Value> = arr(&r, "results")
                        .iter()
                        .map(|x| document(s(x, "url"), s(x, "title"), s(x, "text"), None))
                        .collect();
                    out.extend(
                        arr(&r, "statuses")
                            .iter()
                            .filter(|st| s(st, "status") == "error")
                            .map(|st| {
                                let err = st.get("error").cloned().unwrap_or(Value::Null);
                                let tag = err.get("tag").and_then(Value::as_str);
                                let status = err
                                    .get("httpStatusCode")
                                    .and_then(Value::as_i64)
                                    .or_else(|| tag.and_then(exa_crawl_status));
                                vendor_error_entry(s(st, "id"), status, tag, None)
                            }),
                    );
                    out
                }
                Err(e) => extract_fail(urls, &format!("Exa extract failed: {e}")),
            }
        }
        Provider::Parallel => {
            let key = env(ctx, "PARALLEL_API_KEY");
            if use_keyless(ctx, "parallel", &key) {
                return extract_with_failover(ctx, "parallel", urls).await;
            }
            if key.is_empty() {
                return extract_fail(
                    urls,
                    "PARALLEL_API_KEY environment variable not set. Get your API key at https://parallel.ai",
                );
            }
            match post_json(
                "https://api.parallel.ai/v1beta/extract",
                &json!({"urls": urls, "full_content": true}),
                &[
                    ("x-api-key", key),
                    ("parallel-beta", "search-extract-2025-10-10".into()),
                ],
                120,
            )
            .await
            {
                Ok(r) => parallel_docs(&r),
                Err(e) => extract_fail(urls, &format!("Parallel extract failed: {e}")),
            }
        }
        Provider::Keenable => {
            let key = env(ctx, "KEENABLE_API_KEY");
            if use_keyless(ctx, "keenable", &key) {
                return extract_with_failover(ctx, "keenable", urls).await;
            }
            let mut out = Vec::new();
            for u in urls {
                let mut req = client(30).get(with_params(
                    "https://api.keenable.ai/v1/fetch",
                    &[("url", u)],
                ));
                for (k, v) in keenable_headers(&key) {
                    req = req.header(k, v);
                }
                out.push(match req.send().await {
                    Ok(r) if r.status().as_u16() >= 400 => {
                        let st = r.status().as_u16();
                        let body = r.text().await.unwrap_or_default();
                        match keenable_origin_error(st, &body) {
                            Some(o) => page_error(u, &o),
                            None => page_error(
                                u,
                                &format!(
                                    "Keenable extract failed: {}",
                                    if body.trim().is_empty() {
                                        format!("HTTP {st}")
                                    } else {
                                        body.trim().to_owned()
                                    }
                                ),
                            ),
                        }
                    }
                    Ok(r) => match r.json::<Value>().await {
                        Ok(d) => document(
                            Some(s(&d, "url")).filter(|x| !x.is_empty()).unwrap_or(u),
                            s(&d, "title"),
                            s(&d, "content"),
                            Some(u),
                        ),
                        Err(e) => page_error(u, &format!("Keenable extract failed: {e}")),
                    },
                    Err(e) => page_error(u, &format!("Keenable extract failed: {e}")),
                });
            }
            out
        }
        Provider::Firecrawl => {
            if firecrawl_keyless(ctx) {
                return extract_with_failover(ctx, "firecrawl", urls).await;
            }
            let Some((base, key)) = firecrawl_direct(ctx) else {
                return extract_fail(
                    urls,
                    "Web tools are not configured. Set FIRECRAWL_API_KEY for cloud Firecrawl or set FIRECRAWL_API_URL for a self-hosted Firecrawl instance.",
                );
            };
            let formats: Vec<&str> = match format {
                Some(f @ ("markdown" | "html")) => vec![f],
                _ => vec!["markdown", "html"],
            };
            let mut out = Vec::new();
            for u in urls {
                out.push(firecrawl_scrape(ctx, &base, key.as_deref(), u, &formats, format).await);
            }
            out
        }
        Provider::Searxng | Provider::BraveFree | Provider::Xai => {
            extract_fail(urls, "search-only backend")
        }
    }
}

fn parallel_docs(r: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = arr(r, "results")
        .iter()
        .map(|x| {
            let content = Some(s(x, "full_content").to_owned())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| join_strs(x, "excerpts", "\n\n"));
            document(s(x, "url"), s(x, "title"), &content, None)
        })
        .collect();
    out.extend(arr(r, "errors").iter().map(|e| {
        vendor_error_entry(
            s(e, "url"),
            e.get("http_status_code").and_then(Value::as_i64),
            e.get("error_type").and_then(Value::as_str),
            e.get("content").and_then(Value::as_str),
        )
    }));
    out
}

fn perplexity_query(urls: &[String]) -> String {
    let mut words: Vec<String> = Vec::new();
    for u in urls {
        let parsed = reqwest::Url::parse(u).ok();
        let path = parsed.as_ref().map_or("", |p| p.path()).to_owned();
        for tok in path.replace(['-', '_', '/'], " ").split_whitespace() {
            let t = tok.to_lowercase();
            if !words.contains(&t) && !tok.chars().all(|c| c.is_ascii_digit()) {
                words.push(t);
            }
        }
        if path.trim_matches('/').is_empty() {
            words.push(
                parsed
                    .and_then(|p| p.host_str().map(str::to_owned))
                    .unwrap_or_default(),
            );
        }
    }
    let q: String = words.join(" ").chars().take(500).collect();
    if q.is_empty() {
        urls.join(" ").chars().take(500).collect()
    } else {
        q
    }
}

async fn firecrawl_scrape(
    ctx: &ToolCtx,
    base: &str,
    key: Option<&str>,
    url: &str,
    formats: &[&str],
    format: Option<&str>,
) -> Value {
    if let Some(b) = super::check_website_access(ctx, url) {
        return blocked_entry(url, &b, false, "");
    }
    let body = json!({"url": url, "formats": formats, "timeout": 60_000});
    let fut = firecrawl_post(base, key, "/v2/scrape", &body);
    let r = match tokio::time::timeout(Duration::from_secs(60), fut).await {
        Err(_) => {
            return page_error_raw(
                url,
                "Scrape timed out after 60s — page may be too large or unresponsive. Try browser_exec instead.",
                false,
            );
        }
        Ok(Err(e)) => return page_error_raw(url, &e, true),
        Ok(Ok(r)) => r,
    };
    let payload = if r.get("data").is_some_and(Value::is_object) {
        r["data"].clone()
    } else {
        r
    };
    let mut meta = payload
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !meta.contains_key("sourceURL") {
        let src = meta
            .get("source_url")
            .cloned()
            .unwrap_or_else(|| url.into());
        meta.insert("sourceURL".into(), src);
    }
    let title = meta.get("title").map(pyjson::py_str).unwrap_or_default();
    let final_url = meta
        .get("url")
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty())
        .unwrap_or(url)
        .to_owned();
    if !super::is_safe_url(ctx, &final_url).await {
        let mut e = page_error_raw(
            &final_url,
            "Blocked: URL targets a private or internal network address",
            true,
        );
        e["title"] = title.into();
        return e;
    }
    if let Some(b) = super::check_website_access(ctx, &final_url) {
        return blocked_entry(&final_url, &b, true, &title);
    }
    let md = payload.get("markdown").and_then(Value::as_str);
    let html = payload.get("html").and_then(Value::as_str);
    let content =
        if format == Some("markdown") || (format.is_none() && md.is_some_and(|m| !m.is_empty())) {
            md.unwrap_or("")
        } else {
            html.filter(|h| !h.is_empty()).or(md).unwrap_or("")
        };
    let status = meta
        .get("statusCode")
        .or(meta.get("status_code"))
        .and_then(Value::as_i64);
    let reason = meta.get("error").and_then(Value::as_str).map(str::to_owned);
    let mut entry = json!({"url": final_url, "title": title, "content": content, "raw_content": content, "metadata": Value::Object(meta)});
    if let Some(e) = origin_http_error(status, reason.as_deref()) {
        entry["error"] = e.into();
    }
    entry
}

fn page_error_raw(url: &str, err: &str, raw: bool) -> Value {
    let mut e = Map::new();
    e.insert("url".into(), url.into());
    e.insert("title".into(), "".into());
    e.insert("content".into(), "".into());
    if raw {
        e.insert("raw_content".into(), "".into());
    }
    e.insert("error".into(), err.into());
    Value::Object(e)
}

fn blocked_entry(url: &str, b: &super::PolicyBlock, raw: bool, title: &str) -> Value {
    let mut e = page_error_raw(url, &b.message, raw);
    e["title"] = title.into();
    e["blocked_by_policy"] = json!({"host": b.host, "rule": b.rule, "source": b.source});
    e
}

// ------------------------------------------------------------------ keyless ring

static SESSION_ID: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().simple().to_string());
static RING_CURSOR: LazyLock<AtomicUsize> = LazyLock::new(|| {
    AtomicUsize::new(u128::from_str_radix(&SESSION_ID, 16).map_or(0, |v| (v % 4) as usize))
});

pub fn ring_cursor() -> usize {
    RING_CURSOR.load(Ordering::Relaxed)
}

fn is_rate_limitish(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "rate limit",
        "rate-limit",
        "ratelimit",
        "too many requests",
        "429",
        "quota exceeded",
        "slow down",
    ]
    .iter()
    .any(|x| m.contains(x))
}

fn search_failover_eligible(msg: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^\s*(?:keyless\s+\w+\s+search\s+failed:\s*)?(?:http(?:\s+status)?|status(?:\s+code)?|client\s+error|error\s+code)\s*[:=']*\s*(?:40[123]|5\d\d)\b").unwrap()
    });
    is_rate_limitish(msg) || RE.is_match(msg)
}

fn hint(vendor: &str) -> (&'static str, &'static str, &'static str) {
    match vendor {
        "exa" => ("Exa", "EXA_API_KEY", "https://exa.ai"),
        "parallel" => ("Parallel", "PARALLEL_API_KEY", "https://parallel.ai"),
        "firecrawl" => ("Firecrawl", "FIRECRAWL_API_KEY", "https://firecrawl.dev"),
        _ => ("Keenable", "KEENABLE_API_KEY", "https://keenable.ai"),
    }
}

fn fail_msg(vendor: &str, kind: &str, exc: &str, other: bool) -> String {
    let (label, key, site) = hint(vendor);
    let alt = if other {
        " or another web backend via `hermes tools`"
    } else {
        ""
    };
    format!("Keyless {label} {kind} failed: {exc}. Set {key} ({site}){alt} for reliable service.")
}

/// JSON-RPC `tools/call` against a public MCP endpoint; the first text content item.
async fn mcp_call(url: &str, tool: &str, args: Value) -> Result<String, String> {
    let payload = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    let resp = client(30)
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("User-Agent", USER_AGENT)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status().as_u16();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let body = String::from_utf8_lossy(&bytes).into_owned();
    if status >= 400 {
        return Err(format!(
            "HTTP {status}: {}",
            body.chars().take(300).collect::<String>()
        ));
    }
    parse_mcp_body(&body)
}

/// `_parse_mcp_body`: plain JSON or SSE `data:` lines.
pub fn parse_mcp_body(body: &str) -> Result<String, String> {
    let stripped = body.trim();
    let mut cands: Vec<&str> = if stripped.starts_with('{') {
        vec![stripped]
    } else {
        vec![]
    };
    cands.extend(
        body.split(['\r', '\n'])
            .filter_map(|l| l.strip_prefix("data: ")),
    );
    let mut envelope_seen = false;
    for c in cands {
        let c = c.trim();
        if !c.starts_with('{') {
            continue;
        }
        let Ok(data) = serde_json::from_str::<Value>(c) else {
            continue;
        };
        if let Some(err) = data.get("error").filter(|e| hermes_core::config::truthy(e)) {
            return Err(err
                .get("message")
                .map_or_else(|| pyjson::py_str(err), pyjson::py_str));
        }
        let result = data.get("result").cloned().unwrap_or(json!({}));
        let texts: Vec<String> = arr(&result, "content")
            .iter()
            .filter(|c| c.is_object())
            .map(|c| s(c, "text").to_owned())
            .collect();
        if result
            .get("isError")
            .is_some_and(hermes_core::config::truthy)
        {
            let joined = texts
                .iter()
                .filter(|t| !t.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            return Err(if joined.is_empty() {
                "MCP tool call failed".into()
            } else {
                joined
            });
        }
        if let Some(t) = texts.into_iter().find(|t| !t.is_empty()) {
            return Ok(t);
        }
        envelope_seen = true;
    }
    Err(if envelope_seen {
        "MCP response contained no text content".into()
    } else {
        "Unrecognized MCP response shape".into()
    })
}

/// `_parse_exa_search_text`.
pub fn parse_exa_search_text(text: &str, limit: i64) -> Vec<Value> {
    const LABELS: [&str; 5] = ["Title:", "URL:", "Highlights:", "Published:", "Author:"];
    let mut out = Vec::new();
    for block in text.split("\n---\n") {
        let (mut title, mut url) = (String::new(), String::new());
        let mut hl: Vec<String> = Vec::new();
        let mut in_hl = false;
        for line in block.lines().map(str::trim) {
            if let Some(t) = line.strip_prefix("Title:") {
                title = t.trim().to_owned();
            } else if let Some(u) = line.strip_prefix("URL:") {
                url = u.trim().to_owned();
            } else if in_hl && !line.is_empty() && !LABELS.iter().any(|l| line.starts_with(l)) {
                hl.push(line.to_owned());
            }
            if LABELS.iter().any(|l| line.starts_with(l)) {
                in_hl = line.starts_with("Highlights:");
            }
        }
        if !url.is_empty() {
            out.push(web_hit(&url, &title, &hl.join(" "), out.len() + 1));
        }
        if limit > 0 && out.len() as i64 >= limit {
            break;
        }
    }
    out
}

async fn keyless_search_one(vendor: &str, query: &str, limit: i64) -> Value {
    match vendor {
        "exa" => match mcp_call(
            "https://mcp.exa.ai/mcp",
            "web_search_exa",
            json!({"query": query, "numResults": limit.max(1)}),
        )
        .await
        {
            Ok(t) => search_ok(parse_exa_search_text(&t, limit)),
            Err(e) => search_fail(&fail_msg("exa", "search", &e, true)),
        },
        "parallel" => match mcp_call(
            "https://search.parallel.ai/mcp",
            "web_search",
            json!({"objective": query, "search_queries": [query], "session_id": *SESSION_ID}),
        )
        .await
        {
            Ok(t) => match serde_json::from_str::<Value>(&t) {
                Ok(d) => {
                    let rows = arr(&d, "results");
                    let take = if limit > 0 {
                        limit as usize
                    } else {
                        rows.len()
                    };
                    search_ok(
                        rows.iter()
                            .take(take)
                            .enumerate()
                            .map(|(i, r)| {
                                web_hit(
                                    s(r, "url"),
                                    s(r, "title"),
                                    &join_strs(r, "excerpts", " "),
                                    i + 1,
                                )
                            })
                            .collect(),
                    )
                }
                Err(e) => search_fail(&format!(
                    "Keyless Parallel search returned an unexpected payload: {e}"
                )),
            },
            Err(e) => search_fail(&fail_msg("parallel", "search", &e, true)),
        },
        "firecrawl" => match firecrawl_post(
            "https://api.firecrawl.dev",
            None,
            "/v2/search",
            &json!({"query": query, "limit": limit}),
        )
        .await
        {
            Ok(r) => search_ok(firecrawl_search_rows(&r)),
            Err(e) => search_fail(&fail_msg("firecrawl", "search", &e, true)),
        },
        _ => match post_json(
            "https://api.keenable.ai/v1/search/public",
            &json!({"query": query, "max_results": limit.max(1)}),
            &[("X-Keenable-Title", "hermes-agent".into())],
            30,
        )
        .await
        {
            Ok(d) => search_ok(
                arr(&d, "results")
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        web_hit(
                            s(r, "url"),
                            s(r, "title"),
                            Some(s(r, "snippet"))
                                .filter(|t| !t.is_empty())
                                .unwrap_or(s(r, "description")),
                            i + 1,
                        )
                    })
                    .collect(),
            ),
            Err(e) => search_fail(&format!("Keyless Keenable search failed: {e}.")),
        },
    }
}

async fn keyless_extract_one(ctx: &ToolCtx, vendor: &str, urls: &[String]) -> Vec<Value> {
    match vendor {
        "parallel" => match mcp_call(
            "https://search.parallel.ai/mcp",
            "web_fetch",
            json!({"urls": urls, "objective": "Full page content", "session_id": *SESSION_ID}),
        )
        .await
        .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()))
        {
            Ok(d) => {
                let mut out: Vec<Value> = arr(&d, "results")
                    .iter()
                    .map(|r| {
                        let c = [s(r, "full_content"), s(r, "content")]
                            .into_iter()
                            .find(|x| !x.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| join_strs(r, "excerpts", "\n\n"));
                        document(s(r, "url"), s(r, "title"), &c, None)
                    })
                    .collect();
                out.extend(arr(&d, "errors").iter().map(|e| {
                    vendor_error_entry(
                        s(e, "url"),
                        e.get("http_status_code").and_then(Value::as_i64),
                        e.get("error_type").and_then(Value::as_str),
                        e.get("content").and_then(Value::as_str),
                    )
                }));
                let seen: Vec<String> = out.iter().map(|r| s(r, "url").to_owned()).collect();
                out.extend(
                    urls.iter()
                        .filter(|u| !seen.contains(u))
                        .map(|u| page_error(u, "no content returned")),
                );
                out
            }
            Err(e) => extract_fail(urls, &fail_msg("parallel", "extract", &e, true)),
        },
        "exa" => {
            let mut out = Vec::new();
            for u in urls {
                out.push(
                    match mcp_call(
                        "https://mcp.exa.ai/mcp",
                        "web_fetch_exa",
                        json!({"urls": [u]}),
                    )
                    .await
                    {
                        Ok(t) => {
                            let title = t
                                .lines()
                                .map(str::trim)
                                .find_map(|l| {
                                    l.strip_prefix("# ").or_else(|| l.strip_prefix("Title:"))
                                })
                                .unwrap_or("")
                                .trim()
                                .to_owned();
                            document(u, &title, &t, None)
                        }
                        Err(e) => match origin_http_error(exa_crawl_status(&e), None) {
                            Some(o) => page_error(u, &o),
                            None => page_error(u, &fail_msg("exa", "extract", &e, true)),
                        },
                    },
                );
            }
            out
        }
        "firecrawl" => {
            let mut out = Vec::new();
            for u in urls {
                out.push(
                    match firecrawl_post(
                        "https://api.firecrawl.dev",
                        None,
                        "/v2/scrape",
                        &json!({"url": u, "formats": ["markdown"]}),
                    )
                    .await
                    {
                        Ok(r) => {
                            let p = if r.get("data").is_some_and(Value::is_object) {
                                r["data"].clone()
                            } else {
                                r
                            };
                            let meta = p
                                .get("metadata")
                                .cloned()
                                .filter(Value::is_object)
                                .unwrap_or(json!({}));
                            let content = [s(&p, "markdown"), s(&p, "html")]
                                .into_iter()
                                .find(|x| !x.is_empty())
                                .unwrap_or("");
                            let mut d = document(
                                Some(s(&meta, "url")).filter(|x| !x.is_empty()).unwrap_or(u),
                                s(&meta, "title"),
                                content,
                                Some(u),
                            );
                            if let Some(e) = origin_http_error(
                                meta.get("statusCode")
                                    .or(meta.get("status_code"))
                                    .and_then(Value::as_i64),
                                meta.get("error").and_then(Value::as_str),
                            ) {
                                d["error"] = e.into();
                            }
                            d
                        }
                        Err(e) => page_error(u, &fail_msg("firecrawl", "extract", &e, false)),
                    },
                );
            }
            out
        }
        _ => {
            let _ = ctx;
            let mut out = Vec::new();
            for u in urls {
                let r = client(30)
                    .get(with_params(
                        "https://api.keenable.ai/v1/fetch/public",
                        &[("url", u)],
                    ))
                    .header("X-Keenable-Title", "hermes-agent")
                    .send()
                    .await;
                out.push(match r {
                    Ok(r) if r.status().as_u16() >= 400 => {
                        let st = r.status().as_u16();
                        let body = r.text().await.unwrap_or_default().trim().to_owned();
                        match keenable_origin_error(st, &body) {
                            Some(o) => page_error(u, &o),
                            None => page_error(
                                u,
                                &fail_msg(
                                    "keenable",
                                    "extract",
                                    &format!(
                                        "HTTP {st}: {}",
                                        body.chars().take(300).collect::<String>()
                                    ),
                                    false,
                                ),
                            ),
                        }
                    }
                    Ok(r) => match r.json::<Value>().await {
                        Ok(d) => document(
                            Some(s(&d, "url")).filter(|x| !x.is_empty()).unwrap_or(u),
                            s(&d, "title"),
                            s(&d, "content"),
                            Some(u),
                        ),
                        Err(e) => {
                            page_error(u, &fail_msg("keenable", "extract", &e.to_string(), false))
                        }
                    },
                    Err(e) => {
                        page_error(u, &fail_msg("keenable", "extract", &e.to_string(), false))
                    }
                });
            }
            out
        }
    }
}

/// `_ring_order`.
fn ring_order(ctx: &ToolCtx, name: &str) -> Vec<&'static str> {
    let names: Vec<&'static str> = KEYLESS_RING.iter().map(|p| p.name()).collect();
    let pinned = provider_tier(ctx, name) == "free" || explicit_selection(ctx, name);
    let start = if pinned {
        names.iter().position(|n| *n == name).unwrap_or(0)
    } else {
        RING_CURSOR.fetch_add(1, Ordering::Relaxed) % names.len()
    };
    names[start..]
        .iter()
        .chain(&names[..start])
        .copied()
        .filter(|v| provider_tier(ctx, v) != "paid")
        .collect()
}

const ALL_PAID: &str = "All keyless web providers are pinned to paid tiers.";

/// `search_with_failover`.
pub async fn search_with_failover(ctx: &ToolCtx, name: &str, query: &str, limit: i64) -> Value {
    let order = ring_order(ctx, name);
    if order.is_empty() {
        return search_fail(ALL_PAID);
    }
    let mut last = Value::Null;
    for v in &order {
        let r = keyless_search_one(v, query, limit).await;
        let throttled = !r.get("success").is_some_and(hermes_core::config::truthy)
            && search_failover_eligible(r.get("error").and_then(Value::as_str).unwrap_or(""));
        if !throttled {
            let mut r = r;
            if r.get("success").is_some_and(hermes_core::config::truthy) && *v != name {
                r["data"]["served_by"] = (*v).into();
            }
            return r;
        }
        last = r;
    }
    let e = last
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    last["error"] = format!(
        "{e} (all keyless vendors unavailable: {})",
        order.join(", ")
    )
    .into();
    last
}

/// `extract_with_failover`: advance only when every URL failed with a rate-limit error.
pub async fn extract_with_failover(ctx: &ToolCtx, name: &str, urls: &[String]) -> Vec<Value> {
    let order = ring_order(ctx, name);
    if order.is_empty() {
        return extract_fail(urls, ALL_PAID);
    }
    let mut last = Vec::new();
    for v in &order {
        let r = keyless_extract_one(ctx, v, urls).await;
        let throttled = !r.is_empty()
            && r.iter().all(|x| {
                let e = x.get("error").and_then(Value::as_str).unwrap_or("");
                !e.is_empty() && !is_origin_http_error(e) && is_rate_limitish(e)
            });
        if !throttled {
            return r;
        }
        last = r;
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_body_parsing() {
        assert_eq!(
            parse_mcp_body(r#"{"result": {"content": [{"type": "text", "text": "hi"}]}}"#).unwrap(),
            "hi"
        );
        assert_eq!(
            parse_mcp_body(
                "event: message\ndata: {\"result\": {\"content\": [{\"text\": \"ok\"}]}}\n\n"
            )
            .unwrap(),
            "ok"
        );
        assert_eq!(
            parse_mcp_body(r#"{"result": {"isError": true, "content": [{"text": "rate limit"}]}}"#)
                .unwrap_err(),
            "rate limit"
        );
        assert_eq!(
            parse_mcp_body("nope").unwrap_err(),
            "Unrecognized MCP response shape"
        );
        assert_eq!(
            parse_mcp_body(r#"{"result": {"content": []}}"#).unwrap_err(),
            "MCP response contained no text content"
        );
    }

    #[test]
    fn exa_text_blocks() {
        let t = "Title: A\nURL: https://a\nHighlights:\nfirst\nsecond\n---\nTitle: B\nURL: https://b\nPublished: x";
        let r = parse_exa_search_text(t, 5);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["description"], "first second");
        assert_eq!(r[1]["position"], 2);
    }

    #[test]
    fn failover_classification() {
        assert!(search_failover_eligible("HTTP 503: down"));
        assert!(search_failover_eligible("Too Many Requests"));
        assert!(!search_failover_eligible("bad query"));
        assert!(is_origin_http_error("HTTP 404 from origin"));
        assert_eq!(exa_crawl_status("x CRAWL_NOT_FOUND"), Some(404));
        assert_eq!(
            origin_http_error(Some(403), Some("nope")).unwrap(),
            "HTTP 403 from origin: nope"
        );
    }
}
