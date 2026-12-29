//! Free search cascade behind `web_search`: asks the free services in a fixed order until one has
//! results. Rust-only, see ADR 0008; upstream rotates a keyless ring instead.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, REFERER};
use reqwest::{Client, RequestBuilder, Url};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::providers::{self, search_fail, search_ok, web_hit};
use crate::spec::ToolCtx;

const CHAIN: [&str; 6] = [
    "parallel",
    "exa",
    "firecrawl",
    "keenable",
    "startpage",
    "duckduckgo",
];
/// How long a service is skipped after it refused because of too many requests.
const PAUSE: Duration = Duration::from_secs(5 * 60);
/// Limit for each service.
const TIMEOUT: Duration = Duration::from_secs(20);
const NO_RESULTS: &str = "no results";

#[derive(Debug)]
struct Failure {
    text: String,
    /// The service refused because of too many requests.
    limited: bool,
}

impl From<String> for Failure {
    fn from(text: String) -> Self {
        Self {
            text,
            limited: false,
        }
    }
}

// ------------------------------------------------------------------ cascade

/// Asks `first` before the others and never asks `skip`.
pub async fn search(
    ctx: &ToolCtx,
    first: Option<&str>,
    skip: Option<&str>,
    query: &str,
    limit: i64,
) -> Value {
    let order = order(ctx, first, skip);
    if order.is_empty() {
        return search_fail(providers::ALL_PAID);
    }
    let pauses = &ctx.state.web_cache.pauses;
    run(&order, pauses, query, limit, |v| ask(v, query, limit)).await
}

fn order(ctx: &ToolCtx, first: Option<&str>, skip: Option<&str>) -> Vec<&'static str> {
    let mut order: Vec<&'static str> = CHAIN
        .into_iter()
        .filter(|v| Some(*v) != skip && providers::provider_tier(ctx, v) != "paid")
        .collect();
    // Stable: the rest keeps its order.
    order.sort_by_key(|v| Some(*v) != first);
    order
}

async fn run<F, Fut>(
    order: &[&'static str],
    pauses: &Mutex<HashMap<&'static str, Instant>>,
    query: &str,
    limit: i64,
    ask: F,
) -> Value
where
    F: Fn(&'static str) -> Fut,
    Fut: Future<Output = Result<Vec<Value>, Failure>>,
{
    let mut reasons: Vec<(&'static str, String)> = Vec::new();
    for &vendor in order {
        let paused = pauses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(vendor)
            .is_some_and(|since| since.elapsed() < PAUSE);
        let reason = if paused {
            "rate-limited within the last 5 minutes".to_owned()
        } else {
            match tokio::time::timeout(TIMEOUT, ask(vendor)).await {
                Err(_) => format!("timed out after {}s", TIMEOUT.as_secs()),
                Ok(Err(f)) => {
                    if f.limited {
                        pauses
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(vendor, Instant::now());
                    }
                    f.text
                }
                Ok(Ok(hits)) => {
                    let hits = refine(hits, query, limit);
                    if !hits.is_empty() {
                        let mut found = search_ok(hits);
                        found["data"]["served_by"] = vendor.into();
                        return found;
                    }
                    NO_RESULTS.to_owned()
                }
            }
        };
        tracing::debug!("web search: {vendor}: {reason}");
        reasons.push((vendor, reason));
    }
    if reasons.iter().all(|(_, r)| r == NO_RESULTS) {
        return search_ok(vec![]);
    }
    let list: Vec<String> = reasons.iter().map(|(v, r)| format!("{v}: {r}")).collect();
    search_fail(&format!(
        "All free web search services failed: {}. Set an API key (e.g. EXA_API_KEY) or SEARXNG_URL for reliable service.",
        list.join("; ")
    ))
}

async fn ask(vendor: &'static str, query: &str, limit: i64) -> Result<Vec<Value>, Failure> {
    match vendor {
        "startpage" => startpage(query).await,
        "duckduckgo" => duckduckgo(query).await,
        _ => providers::keyless_search_one(vendor, query, limit)
            .await
            .map_err(|e| {
                if providers::is_rate_limitish(&e) {
                    // Exa adds advertising and orders for AI assistants, which the model must not see.
                    Failure {
                        text: "rate limit reached".into(),
                        limited: true,
                    }
                } else {
                    words(&e).chars().take(240).collect::<String>().into()
                }
            }),
    }
}

// ------------------------------------------------------------------ results

/// What `site:` in the query allows; the services do not always keep to it.
fn sites(query: &str) -> Vec<Url> {
    query
        .split_whitespace()
        .filter_map(|word| {
            let site = word.trim_start_matches('(').strip_prefix("site:")?;
            let site = site.trim_end_matches([')', '/']);
            let site = site.rsplit_once("://").map_or(site, |(_, rest)| rest);
            let site = site.trim_start_matches("*.").trim_start_matches('.');
            Url::parse(&format!("https://{site}")).ok()
        })
        .collect()
}

fn on_site(url: &str, site: &Url) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let host = |u: &Url| {
        u.host_str()
            .unwrap_or_default()
            .trim_start_matches("www.")
            .to_owned()
    };
    let (found, wanted) = (host(&url), host(site));
    (found == wanted || found.ends_with(&format!(".{wanted}")))
        && url.path().starts_with(site.path())
}

/// Removes duplicates and what does not fit the query, then numbers the rest.
fn refine(mut hits: Vec<Value>, query: &str, limit: i64) -> Vec<Value> {
    let sites = sites(query);
    let mut seen = HashSet::new();
    hits.retain(|h| {
        let url = h["url"].as_str().unwrap_or_default();
        !url.is_empty()
            && (sites.is_empty() || sites.iter().any(|s| on_site(url, s)))
            && seen.insert(url.to_owned())
    });
    hits.truncate(limit.max(0) as usize);
    for (i, h) in hits.iter_mut().enumerate() {
        h["position"] = (i + 1).into();
    }
    hits
}

// ------------------------------------------------------------------ Startpage and DuckDuckGo

/// Looks like a browser: Startpage and DuckDuckGo refuse other programs.
const BROWSER_HEADERS: [(&str, &str); 10] = [
    (
        "user-agent",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/149.0.0.0 Safari/537.36",
    ),
    (
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
    ),
    ("accept-language", "en-US,en;q=0.9"),
    ("upgrade-insecure-requests", "1"),
    ("sec-fetch-dest", "document"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-user", "?1"),
    (
        "sec-ch-ua",
        r#""Google Chrome";v="149", "Chromium";v="149", ";Not A Brand";v="99""#,
    ),
    ("sec-ch-ua-mobile", "?0"),
    ("sec-ch-ua-platform", r#""macOS""#),
];

/// Startpage also refuses HTTP/2.
static BROWSER: LazyLock<Client> = LazyLock::new(|| {
    let headers: HeaderMap = BROWSER_HEADERS
        .map(|(name, value)| {
            (
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            )
        })
        .into_iter()
        .collect();
    Client::builder()
        .http1_only()
        .no_gzip()
        .no_brotli()
        .connect_timeout(Duration::from_secs(10))
        .default_headers(headers)
        .build()
        .expect("static configuration")
});

/// Status and text of a page; `referer` is empty for the first page of a visit.
async fn page(req: RequestBuilder, referer: &str) -> Result<(u16, String), Failure> {
    let req = if referer.is_empty() {
        req.header("sec-fetch-site", "none")
    } else {
        req.header("sec-fetch-site", "same-origin")
            .header(REFERER, referer)
    };
    let error = |e: reqwest::Error| format!("not reachable: {}", e.without_url());
    let resp = req.send().await.map_err(error)?;
    let status = resp.status().as_u16();
    Ok((status, resp.text().await.map_err(error)?))
}

fn refused(status: u16) -> Failure {
    Failure {
        text: format!("refused the search (HTTP {status})"),
        limited: true,
    }
}

async fn startpage(query: &str) -> Result<Vec<Value>, Failure> {
    let (status, home) = page(BROWSER.get("https://www.startpage.com/"), "").await?;
    let mut form = startpage_form(&home).ok_or_else(|| refused(status))?;
    form.push(("query".into(), query.into()));
    let req = BROWSER
        .post("https://www.startpage.com/sp/search")
        .form(&form);
    let (status, body) = page(req, "https://www.startpage.com/").await?;
    startpage_answer(status, &body)
}

fn startpage_answer(status: u16, body: &str) -> Result<Vec<Value>, Failure> {
    let blocked = ["Anubis", "component---src-pages-captcha", "/sp/captcha"];
    if status != 200 || blocked.iter().any(|b| body.contains(b)) {
        return Err(refused(status));
    }
    Ok(startpage_hits(body))
}

/// DuckDuckGo refuses `BROWSER` in spite of the headers, but not `curl`.
async fn duckduckgo(query: &str) -> Result<Vec<Value>, Failure> {
    const URL: &str = "https://html.duckduckgo.com/html/";
    let form = Url::parse_with_params(URL, [("q", query), ("kl", "us-en"), ("b", "")])
        .expect("static address");
    let mut cmd = tokio::process::Command::new("curl");
    // `-q` comes first: it ignores `~/.curlrc`. The search goes over stdin to stay out of the
    // process list.
    cmd.args(["-q", "--silent", "--show-error", "--max-time", "20"])
        .args(["--data-binary", "@-", "--write-out", "\n%{http_code}"]);
    let more = [
        ("sec-fetch-site", "same-origin"),
        ("referer", "https://html.duckduckgo.com/"),
    ];
    for (name, value) in BROWSER_HEADERS.into_iter().chain(more) {
        cmd.arg("-H").arg(format!("{name}: {value}"));
    }
    cmd.arg(URL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        ErrorKind::NotFound => "curl is not installed".to_owned(),
        _ => e.to_string(),
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        // If curl ended early, its exit status tells why.
        let _ = stdin
            .write_all(form.query().unwrap_or_default().as_bytes())
            .await;
    }
    let out = child.wait_with_output().await.map_err(|e| e.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(stderr
            .lines()
            .next()
            .map_or_else(|| format!("curl failed ({})", out.status), str::to_owned)
            .into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (page, status) = stdout.rsplit_once('\n').unwrap_or_default();
    duckduckgo_answer(status.trim().parse().unwrap_or_default(), page)
}

fn duckduckgo_answer(status: u16, page: &str) -> Result<Vec<Value>, Failure> {
    if status != 200 || page.contains("anomaly-modal") || page.contains("anomaly.js") {
        return Err(refused(status));
    }
    Ok(duckduckgo_hits(page))
}

fn css(selector: &str) -> Selector {
    Selector::parse(selector).expect("static selector")
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn element_text(e: ElementRef) -> String {
    words(&e.text().collect::<String>())
}

/// Hidden fields of the search form; without the token `sc` Startpage refuses the search.
fn startpage_form(html: &str) -> Option<Vec<(String, String)>> {
    let page = Html::parse_document(html);
    let form = page.select(&css(r#"form[action="/sp/search"]"#)).next()?;
    let fields: Vec<_> = form
        .select(&css(r#"input[type="hidden"][name]"#))
        .filter_map(|i| {
            Some((
                i.attr("name")?.to_owned(),
                i.attr("value").unwrap_or_default().to_owned(),
            ))
        })
        .collect();
    fields
        .iter()
        .any(|(name, _)| name == "sc")
        .then_some(fields)
}

fn startpage_hits(html: &str) -> Vec<Value> {
    let page = Html::parse_document(html);
    let (link, heading, description) = (css("a.result-link"), css("h2, h3"), css("p.description"));
    page.select(&css("div.result"))
        .filter_map(|r| {
            let a = r.select(&link).next()?;
            let url = Url::parse(a.attr("href")?).ok()?;
            let host = url.host_str()?;
            if host == "startpage.com" || host.ends_with(".startpage.com") {
                return None;
            }
            let title = element_text(a.select(&heading).next().unwrap_or(a));
            let text = r.select(&description).next().map(element_text);
            Some((url, title, text.unwrap_or_default()))
        })
        .enumerate()
        .map(|(i, (url, title, text))| web_hit(url.as_str(), &title, &text, i + 1))
        .collect()
}

fn duckduckgo_hits(html: &str) -> Vec<Value> {
    let page = Html::parse_document(html);
    let (link, snippet) = (css("a.result__a"), css(".result__snippet"));
    page.select(&css("div.result"))
        .filter_map(|r| {
            let a = r.select(&link).next()?;
            let url = duckduckgo_target(a.attr("href")?)?;
            let text = r.select(&snippet).next().map(element_text);
            Some((url, element_text(a), text.unwrap_or_default()))
        })
        .enumerate()
        .map(|(i, (url, title, text))| web_hit(&url, &title, &text, i + 1))
        .collect()
}

/// The address behind a link of the result page; nothing for ads.
fn duckduckgo_target(href: &str) -> Option<String> {
    let full = match href.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => href.to_owned(),
    };
    let url = Url::parse(&full).ok()?;
    let target = url
        .query_pairs()
        .find(|(k, _)| k == "uddg")
        .map(|(_, v)| v.into_owned());
    let target = target.unwrap_or(full);
    (!target.contains("duckduckgo.com/y.js")).then_some(target)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    type Pauses = Mutex<HashMap<&'static str, Instant>>;

    fn ctx_with(home: &Path, tree: Value) -> ToolCtx {
        let mut cfg = hermes_core::Config::default();
        cfg.tree = tree;
        ToolCtx::new(Arc::new(cfg), home.into(), home.into())
    }

    fn hit(url: &str) -> Value {
        web_hit(url, "t", "", 1)
    }

    fn urls(hits: &[Value]) -> Vec<&str> {
        hits.iter().map(|h| h["url"].as_str().unwrap()).collect()
    }

    fn failure(text: &str, limited: bool) -> Result<Vec<Value>, Failure> {
        Err(Failure {
            text: text.into(),
            limited,
        })
    }

    /// Runs the first three services with fixed answers; also returns which were asked.
    async fn run_with(
        pauses: &Pauses,
        answer: impl Fn(&str) -> Result<Vec<Value>, Failure>,
    ) -> (Value, Vec<&'static str>) {
        let asked = Mutex::new(Vec::new());
        let found = run(&CHAIN[..3], pauses, "q", 10, |v| {
            asked.lock().unwrap().push(v);
            std::future::ready(answer(v))
        })
        .await;
        (found, asked.into_inner().unwrap())
    }

    #[tokio::test]
    async fn failures_and_empty_answers_lead_to_the_next_service() {
        let (found, asked) = run_with(&Pauses::default(), |v| match v {
            "parallel" => failure("HTTP 500", false),
            "exa" => Ok(vec![]),
            _ => Ok(vec![hit("https://f.example")]),
        })
        .await;
        assert_eq!(asked, ["parallel", "exa", "firecrawl"]);
        assert_eq!(found["success"], true);
        assert_eq!(found["data"]["served_by"], "firecrawl");
        assert_eq!(found["data"]["web"][0]["url"], "https://f.example");

        let (found, asked) =
            run_with(&Pauses::default(), |_| Ok(vec![hit("https://p.example")])).await;
        assert_eq!(asked, ["parallel"]);
        assert_eq!(found["data"]["served_by"], "parallel");
    }

    #[tokio::test]
    async fn only_a_limit_pauses_a_service() {
        let pauses = Pauses::default();
        let answer = |v: &str| match v {
            "parallel" => failure("rate limit reached", true),
            "exa" => failure("HTTP 500", false),
            _ => Ok(vec![hit("https://f.example")]),
        };
        let (_, asked) = run_with(&pauses, answer).await;
        assert_eq!(asked, ["parallel", "exa", "firecrawl"]);
        let (_, asked) = run_with(&pauses, answer).await;
        assert_eq!(asked, ["exa", "firecrawl"]);
        // `None` only on a machine that started less than five minutes ago.
        if let Some(past) = Instant::now().checked_sub(PAUSE) {
            pauses.lock().unwrap().insert("parallel", past);
            let (_, asked) = run_with(&pauses, answer).await;
            assert_eq!(asked, ["parallel", "exa", "firecrawl"]);
        }
    }

    #[tokio::test]
    async fn nothing_found_differs_from_failure() {
        let (found, _) = run_with(&Pauses::default(), |_| Ok(vec![])).await;
        assert_eq!(found, json!({"success": true, "data": {"web": []}}));

        let pauses = Pauses::default();
        pauses.lock().unwrap().insert("parallel", Instant::now());
        let (found, _) = run_with(&pauses, |v| match v {
            "exa" => failure("HTTP 500", false),
            _ => Ok(vec![]),
        })
        .await;
        assert_eq!(
            found,
            json!({"success": false, "error": "All free web search services failed: \
                parallel: rate-limited within the last 5 minutes; exa: HTTP 500; firecrawl: no results. \
                Set an API key (e.g. EXA_API_KEY) or SEARXNG_URL for reliable service."})
        );
    }

    #[test]
    fn order_of_the_services() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx_with(d.path(), json!({}));
        assert_eq!(order(&c, None, None), CHAIN);
        assert_eq!(
            order(&c, Some("exa"), None),
            [
                "exa",
                "parallel",
                "firecrawl",
                "keenable",
                "startpage",
                "duckduckgo"
            ]
        );
        assert_eq!(
            order(&c, None, Some("exa")),
            [
                "parallel",
                "firecrawl",
                "keenable",
                "startpage",
                "duckduckgo"
            ]
        );
        let c = ctx_with(
            d.path(),
            json!({"web": {"provider_tier": {"startpage": "paid"}}}),
        );
        assert_eq!(
            order(&c, None, None),
            ["parallel", "exa", "firecrawl", "keenable", "duckduckgo"]
        );
    }

    #[test]
    fn only_results_of_the_wanted_site() {
        let run = |query: &str, limit| {
            let hits = [
                "https://blog.rust-lang.org/a",
                "https://blog.rust-lang.org/a",
                "https://rust-lang.org/a",
                "https://evilblog.rust-lang.org.example/a",
                "https://www.docs.example/guide/x",
                "https://docs.example/other",
            ];
            let hits = refine(hits.map(hit).into(), query, limit);
            let positions: Vec<_> = hits.iter().map(|h| h["position"].as_u64()).collect();
            let wanted: Vec<_> = (1..=hits.len() as u64).map(Some).collect();
            assert_eq!(positions, wanted);
            urls(&hits)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let blog = "https://blog.rust-lang.org/a";
        assert_eq!(run("x site:blog.rust-lang.org", 10), [blog]);
        assert_eq!(
            run("site:rust-lang.org", 10),
            [blog, "https://rust-lang.org/a"]
        );
        assert_eq!(
            run("(site:blog.rust-lang.org OR site:docs.example/guide/)", 10),
            [blog, "https://www.docs.example/guide/x"]
        );
        assert!(run("site:other.example", 10).is_empty());
        assert_eq!(run("x -site:docs.example", 10).len(), 5);
        assert_eq!(run("x", 2), [blog, "https://rust-lang.org/a"]);
    }

    #[test]
    fn startpage_pages() {
        let home = r#"<form action="/sp/search"><input type="hidden" name="sc" value="token">
            <input type="hidden" name="cat" value="web"><input name="query"></form>"#;
        let field = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        assert_eq!(
            startpage_form(home),
            Some(vec![field("sc", "token"), field("cat", "web")])
        );
        assert_eq!(startpage_form("<title>Anubis</title>"), None);
        assert_eq!(startpage_form(r#"<form action="/sp/search"></form>"#), None);

        let page = r#"<div class="result"><a class="result-link" href="https://bank.example/zins">
                <h2>Der <b>Zins</b></h2></a><p class="description">Er
                steigt.</p></div>
            <div class="result"><a class="result-link" href="https://www.startpage.com/more">More</a></div>"#;
        assert_eq!(
            startpage_answer(200, page).unwrap(),
            [web_hit(
                "https://bank.example/zins",
                "Der Zins",
                "Er steigt.",
                1
            )]
        );
        assert!(startpage_answer(429, page).unwrap_err().limited);
        assert!(
            startpage_answer(200, "<title>Anubis</title>")
                .unwrap_err()
                .limited
        );
    }

    #[test]
    fn duckduckgo_pages() {
        let page = r#"
            <div class="result results_links"><a class="result__a"
                href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fa.example%2Fx%3Fy%3D1&amp;rut=0">A  <b>b</b></a>
                <a class="result__snippet">One <b>two</b></a></div>
            <div class="result result--ad"><a class="result__a"
                href="https://duckduckgo.com/y.js?ad_domain=ad.example">Ad</a></div>
            <div class="result"><a class="result__a" href="https://b.example/">B</a></div>"#;
        assert_eq!(
            duckduckgo_answer(200, page).unwrap(),
            [
                web_hit("https://a.example/x?y=1", "A b", "One two", 1),
                web_hit("https://b.example/", "B", "", 2)
            ]
        );
        assert!(duckduckgo_answer(202, page).unwrap_err().limited);
        assert!(
            duckduckgo_answer(200, r#"<div class="anomaly-modal">"#)
                .unwrap_err()
                .limited
        );
        assert!(duckduckgo_answer(200, "<html></html>").unwrap().is_empty());
    }

    /// Shows whether the services still answer as expected.
    #[tokio::test]
    #[ignore = "asks the real services"]
    async fn live_services() {
        let query = "aktueller Leitzins EZB";
        for vendor in CHAIN {
            match ask(vendor, query, 10).await {
                Ok(hits) => println!(
                    "{vendor}: {} results, first: {:?}",
                    hits.len(),
                    hits.first()
                ),
                Err(f) => println!("{vendor}: {} (limited: {})", f.text, f.limited),
            }
        }
        let d = tempfile::tempdir().unwrap();
        let c = ctx_with(d.path(), json!({}));
        let found: Value =
            serde_json::from_str(&crate::web::web_search(&c, query, 5).await).unwrap();
        println!("web_search: {found}");
        assert_eq!(found["success"], true);
        assert!(found["data"]["served_by"].is_string());
    }
}
