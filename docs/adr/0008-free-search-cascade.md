# Free search cascade instead of the keyless ring

Without a configured backend, `web_search` asks free services in a fixed order until one has results: Parallel, Exa, Firecrawl, Keenable, Startpage, DuckDuckGo. This is a deliberate deviation from the Upstream Pin, which rotates a ring of the first four, stops at an empty answer and knows neither a pause nor Startpage and DuckDuckGo. It applies to `web_search` only; `web_extract` keeps the upstream ring.

- Errors, timeouts (20 seconds per service) and empty answers lead to the next service. A service that refuses because of too many requests is skipped for 5 minutes.
- A configured backend always comes first: `web.search_backend`, `web.backend`, API keys, `SEARXNG_URL`, then the cascade. Unlike upstream, a Brave key therefore comes before SearXNG.
- If a configured backend fails, the cascade answers without that service, so a refused key is never retried without the key. An empty answer of a configured backend is valid and does not start the cascade.
- DuckDuckGo is asked through the system's `curl`, because it blocks the Rust HTTP client in spite of browser headers.

## Consequences

- By default search queries go to several services, some of them in the USA, even when a configured SearXNG fails. `web.keyless_rescue: false` switches the latter off, `web.keyless_fallback: false` the cascade as a whole, and `web.provider_tier.<service>: paid` a single service.
- Parallel describes its free access as "for hobby use and personal agents".
- Startpage and DuckDuckGo offer no interface for programs and can block at any time. The cascade then names the reason and moves on; there is no further workaround.
