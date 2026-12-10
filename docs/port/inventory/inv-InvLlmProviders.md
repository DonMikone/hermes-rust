# Vertical: LLM transports and provider resolution — inventory for the hermes-rs port

## Summary

- **Upstream is much bigger than what the Go port copied.**
  - Provider resolution is a 9-rung ladder (`hermes_cli/runtime_provider.py:1311-1404`) on top of `auth.resolve_provider` (`hermes_cli/auth.py:1600`).
  - Provider profiles are Python plugins (`plugins/model-providers/*/__init__.py`) mirrored into `PROVIDER_REGISTRY` (`hermes_cli/auth.py:180-245`).
  - Errors are classified by an 8-stage pipeline into 30+ `FailoverReason` values (`agent/error_classifier.py:37-75,1205-1253`).
  - The fallback walk has a cooldown, a provider `reset_at`, and `min_switch_reset_seconds` (`agent/fallback_cooldown.py`, `agent/chat_completion_helpers.py:1969`).
  - The auxiliary client covers every side-LLM task (`agent/auxiliary_client.py`, 8,143 lines).
- **Go port coverage.**
  - It hardcodes 6 profiles (`/tmp/hermes-go-port/internal/provider/provider.go:38-47`).
  - It classifies by HTTP status only (`internal/agent/fallback.go:42-66`).
  - The auxiliary client is compression-only (`internal/provider/auxiliary.go:9-15`).
  - It sends no Anthropic thinking request.
  - Its cache TTL is "1h only when pinned" (`cmd/hermes-go/run.go:420`); upstream defaults to `auto`.
- **Rust has to compile profiles in.** Python plugin discovery (`providers/__init__.py`, `$HERMES_HOME/plugins/model-providers/`) can't be loaded from Rust. This needs a product-owner decision (see section 7).
- **"Smart model routing" no longer exists upstream.** `smart_model_routing` is only an accepted root key (`hermes_cli/config.py:953`) that setup writes as `enabled: false` (`hermes_cli/setup_quick.py:302`). Nothing reads it at runtime. Verdict: skip, because it does nothing.
- **What I could not do.**
  - No shell, so I ran no upstream or Go tests.
  - The golden fixture `tests/fixtures/provider_wire_snapshot.json` is not in the sparse checkout. I checked with a glob and it was absent.

## 1. Upstream entry points

| Concern | Location |
|---|---|
| Requested provider: arg > `model.provider` > `HERMES_INFERENCE_PROVIDER` > `auto` | `hermes_cli/runtime_provider.py:622-634` |
| `model:` normalization (string, or dict with `default`/`model`; a dict `default` is split; a localhost model is auto-detected) | `runtime_provider.py:594-619` |
| Runtime ladder (disabled guard → shortcuts moa/azure/vertex → named custom → local bypass → `resolve_provider` → explicit → pool → OAuth → anthropic env → bedrock → api-key registry → OpenRouter/bare-custom) | `runtime_provider.py:1311-1404`; rung bodies at `1134-1300` |
| Auto pick (CLI creds → `model.provider` → `OPENROUTER_API_KEY` or an `sk-or-` value in `OPENAI_API_KEY` → OpenRouter pool → env keys in registry order (skipping `lmstudio` and ambient providers) → `auth.json` `active_provider` → Nous free tier → AWS chain → `AuthError no_provider_configured`) | `hermes_cli/auth.py:1600-1690,1480-1598` |
| Registry rows (id, display name, base URL, key env vars, base-URL env var) in priority order | `hermes_cli/auth.py:180-245` |
| Alias table | `hermes_cli/auth.py:1409-1443`, plus plugin aliases (`1446-1456`) |
| API-key secret order: profile hook → `model.key_env` (when `model.provider` matches) → env vars preferring `~/.hermes/.env` → credential pool (OUT) | `auth.py:374-420` |
| Placeholder and prefix validation (`sk-or-` for OpenRouter) | `auth.py:270-345` |
| api_mode detection: host-mandated table; `/anthropic` path suffix; `api.kimi.com/coding` → `anthropic_messages`; official OpenAI host → `codex_responses` | `runtime_provider.py:127-203` |
| api_mode alias spellings | `hermes_cli/config_providers.py:44-67` |
| `providers:` / legacy `custom_providers:` normalization and known keys | `config_providers.py:119-325`; lookup `runtime_provider_custom.py:213-430` |
| Declared (non-registry) `providers.<id>` credentials (`key_cmd` > `api_key` > `key_env`) | `hermes_cli/auth_declared_providers.py:59-110` |
| OpenRouter / bare-custom terminal rung (URL and key precedence, `no-key-required` placeholder) | `hermes_cli/runtime_provider_backends.py:116-221` |
| Resolution-time fallback walk | `runtime_provider.py:1435-1474` |
| Fallback chain config | `hermes_cli/fallback_config.py` (`get_fallback_chain`, `resolve_entry_api_key`, `pre_agent_fallback_notice`) |
| Per-turn fallback activation | `agent/chat_completion_helpers.py:1734-1968` (skip rules), `1969-2026` (activate) |
| Primary restore at turn start | `agent/agent_runtime_helpers.py:835-1015` |
| Init-time fallback | `agent/agent_init_fallback.py` |
| Cooldown, `reset_at`, `min_switch_reset_seconds` | `agent/fallback_cooldown.py:16-112` |
| `reset_at` extraction from headers and body | `agent/provider_error_resets.py`, `agent/retry_utils.py:66-205` |
| Fallback notices and reason labels | `agent/fallback_notice.py` |
| Error classification | `agent/error_classifier.py` (stages `1205-1253`, status handlers `1365-1710`) |
| Retry loop and eager fallback | `agent/turn_recovery.py:1476-1540` (backoff), `1691-1979` (routing); `agent/turn_api_error.py:380-440`; auto-recovery ladder `agent/turn_recovery_autorecover.py` |
| Chat Completions transport | `agent/transports/chat_completions.py` (`build_kwargs` `490-575`, profile path `577-621`, `normalize_response` `623-676`, cache stats `709-720`) |
| Chat Completions streaming accumulation | `agent/chat_completion_helpers.py:2815-3260` |
| Anthropic transport | `agent/transports/anthropic.py`; `agent/anthropic_adapter.py` (client `387-575`, kwargs and thinking `692-790`, stream `821-962`); message conversion `agent/anthropic_message_convert.py` |
| Prompt caching plan | `agent/prompt_caching.py`; policy `agent/agent_runtime_helpers.py:1294-1420` |
| Auxiliary client | `agent/auxiliary_client.py` (auto route `4406-4436`, discovery chain `3051-3060`, task chain `4130-4185`, main chain `4217-4268`, task resolve `5904-5975`, timeout/extra_body/reasoning `6084-6160`, kwargs `6435-6500`, `call_llm` `7767`, transient retries `3168-3180,7965-7980`); task config `agent/auxiliary_task_config.py` |
| Usage normalization and cost | `agent/usage_pricing.py:645-870` |
| Reasoning effort parsing and resolution | `hermes_constants.py:1408-1545` |

## 2. Feature checklist

### Config keys and defaults (`hermes_cli/config_defaults.py`)

- `model: ""`, `providers: {}`, `fallback_providers: []`, `fallback: {min_switch_reset_seconds: 0}` (`:23-29`).
- `custom_providers` and `fallback_model` are legacy roots (`config.py:948-949`).
- `agent.api_max_retries: 3`, floored at 1 (`agent/agent_init.py:1250`). The SDK's own retries are disabled; upstream comment at `:119-121`.
- `agent.auto_recovery_cycles: 5`. Delays are 15/30/60/60/60 s with a 60 s cap; a provider `Retry-After` wins up to 120 s (`:123-127`, `turn_recovery_autorecover.py:23-26`).
  - Status text: `⏳ Provider temporarily unavailable — retrying automatically in {N}s (cycle {c}/{t})`.
- `prompt_caching: {cache_ttl: "auto", route_ttl_ceilings: {}}` (`:689`).
- `openrouter: {response_cache: True, response_cache_ttl: 300, min_coding_score: 0.65}` (`:696`).
- Env overrides `HERMES_OPENROUTER_CACHE` and `HERMES_OPENROUTER_CACHE_TTL` (1-86400) (`auxiliary_client.py:899-926`).
- `provider_routing: {sort, only, ignore, order, require_parameters, data_collection, models:{<id>:{...}}}` → `extra_body.provider` (`cli-config.yaml.example:342-372`, `openrouter/__init__.py:150-160`).
- `agent.reasoning_effort` (example `medium`) and `agent.reasoning_overrides`.
  - Levels: `minimal|low|medium|high|xhigh|max|ultra`.
  - `none`, `false`, `disabled`, or YAML `false` → `{"enabled": false}`.
  - Per-model match is spelling-tolerant (`hermes_constants.py:1408-1545`).
- `model.streaming` (default true), `model.default_headers` / `model.extra_headers` (user wins, case-insensitive), `model.key_env` / `api_key_env`, `model.api_key`, `model.api_mode`, `model.context_length`, `model.ollama_num_ctx` (`cli-config.yaml.example:118-170`, `auxiliary_client.py:885-897`).

### `providers.<key>` entry fields

Source: `config_providers.py:119-127,170-300`.

- Endpoint and identity: `name`, `base_url` (aliases `url`, `api`, camelCase `baseUrl`).
- Credentials: `api_key`, `key_env` / `api_key_env`, `key_cmd`.
  - `key_cmd` prints a token per request, bare or as JSON `{access_token, expires_in}`, and is cached until near expiry.
  - Precedence: explicit `--api-key` > `key_cmd` > inline `api_key` > `key_env` (`cli-config.yaml.example:238-300`).
- Wire: `api_mode` / `transport`.
- Models: `model` / `default_model`, `models`, `models_discovered`, `discover_models`, `catalog_provider`.
- Limits and timeouts: `context_length`, `rate_limit_delay`, `request_timeout_seconds`, `stale_timeout_seconds`, and `models.<id>.timeout_seconds` / `stale_timeout_seconds`.
- Request shaping: `extra_body` (merged into every request), `extra_headers` (values are secrets and are never logged), `session_affinity_header`, `capabilities` (bool map, e.g. `prompt_caching`).
- TLS: `ssl_ca_cert`, `ssl_verify`.
- Other: `enabled` (`false` makes resolution raise `ValueError "provider 'X' is disabled in config (providers.X.enabled: false)"`, `runtime_provider.py:1188-1196`), `gemini_api`, `provider`.
- camelCase keys are auto-mapped with a one-time warning. Unknown keys log `providers.%s: unknown config keys ignored: %s`.

### Timeouts

- `HERMES_API_TIMEOUT` default 1800 s.
- `HERMES_STREAM_READ_TIMEOUT` default 120 s; local endpoints raise it to the base timeout.
- Connect timeout 30 s, or capped at 60 s when configured (`chat_completion_helpers.py:2816-2836`).
- Anthropic client: read 900 s, connect 10 s, `max_retries=0` (`anthropic_adapter.py:415-433`).
- `HERMES_API_CALL_STALE_TIMEOUT` default 90 s (`cli-config.yaml.example:307-311`).

### Resolution behaviors to reproduce

- Unknown provider message: `Unknown provider '{x}'.` followed by a hint, or `Check 'hermes model' for available providers, or run 'hermes doctor' to diagnose config issues.` (code `invalid_provider`, `auth.py:1620-1627`).
- Nothing configured: `Hermes is not connected to any AI provider yet. Run \`hermes model\` to pick one, type \`/login\` in chat, or add a key with \`hermes auth add <provider>\`. (Advanced: put an API key such as OPENROUTER_API_KEY in {home}/.env.)` (`auth.py:1684-1690`).
- Missing key: `No usable credentials found for provider '{p}'. Set {ENV,...}.` (code `missing_api_key`, `runtime_provider.py:1163-1170`).
- A local alias with no endpoint raises `missing_base_url` (`:1199-1229`).
- A bare `custom` with no key raises (`:1351-1370`).
- An `auto` request whose config `base_url` is not openrouter.ai / anthropic.com / openai.com routes to custom (`:1274-1285`).
- A placeholder key is never treated as usable. Rejected: `*`, `changeme`, `your_..._here`, `sk-xxx`, all-x strings, keys shorter than 4 characters (`auth.py:270-320`).
- `OPENAI_API_KEY` goes to openrouter.ai only when it starts with `sk-or-` or `OPENAI_BASE_URL` binds it to that origin (`runtime_provider_backends.py:160-175`).
- Custom endpoints get `no-key-required` when keyless (`:218`).
- Model-level `key_env` support (`auth.py:345-372`).
- `lmstudio` is never auto-detected and gets a no-auth placeholder (`auth.py:1564-1568,2192-2195`).

### Fallback (lifting the Go limitations)

- **Chain building.**
  - `fallback_providers` (list or single dict) is read first, then `fallback_model`.
  - Duplicates by (normalized provider, lowercased model, base_url) are dropped.
  - Dropped entries get one warning: `Ignoring %d unusable fallback %s declared in config: ...` (`fallback_config.py:126-255`).
  - Entry key: `api_key` > `key_env` / `api_key_env`.
  - Entry fields: `api_mode` / `transport`, `base_url`.
- **When it triggers.**
  - Immediately for `rate_limit`, `billing`, and `upstream_rate_limit`, unless the 429 wraps an output-cap error, the context has `usage_window`, or a hook declines.
  - For `timeout` / `overloaded` only after `retry_count>=2` (`turn_recovery.py:1928-1947`).
  - Once for auth failures, with status `🔐 Authentication failed and could not be refreshed — switching to fallback provider...` (`:1951-1963`).
  - For any `should_fallback` non-retryable verdict: `⚠️ {label} — trying fallback...` (`turn_api_error.py:380-397`).
  - After retries are exhausted: `⚠️ Max retries ({n}) exhausted — trying fallback...` (`:414-425`).
  - Eager-switch status lines are at `turn_recovery.py:1724-1740`.
- **Activation (`chat_completion_helpers.py:1969-2026`).**
  - Optional `min_switch_reset_seconds` deferral, then cooldown arming, then the walk.
  - The walk skips entries that are unavailable, entitlement-rejected, have an exhausted pool (OUT), are Nous without a token, or resolve to the same backend that just failed.
  - On switch it rewrites the prompt model identity and re-resolves `reasoning_config` (`:1915-1928`), `extra_body` (`:1931-1953`), the compressor context (`:1888-1912`), and api_mode (`:1758-1823`).
  - Notice: `⚠️ Model fallback: {old_model} via {old_provider} could not respond ({label[: provider detail ≤200 chars, redacted]}); using {fb_model} via {fb_provider}.` plus, when a cooldown is armed, ` Primary retry eligible in ~{N} s; recovery is not guaranteed.`
  - The status kind is `fallback`. It is hidden on background wake turns.
  - Reason labels are at `fallback_notice.py:17-42`.
  - Billing switches log a WARNING with the remedy `hermes model` / `hermes -p {profile} model` (`:1847-1862`).
- **Cooldown (`fallback_cooldown.py`).**
  - Armed only for rate_limit, billing, and upstream_rate_limit, and only when leaving the primary route.
  - Duration is `ceil(reset_at - now)` when the provider gives a future `reset_at`; otherwise `min(60·2^n, 14400)` s. Counter `_rate_limit_backoff_count` resets only on route rebind (`route_binding.py:236`).
  - If the chain is exhausted on a non-rate-limit reason, a 5 s cooldown is armed (`:16-28`).
  - `min_switch_reset_seconds > 0` with a future reset below the threshold keeps the primary and logs `Rate limit resets in %.0f s (< fallback.min_switch_reset_seconds=%.0f): staying on the primary` (`:42-60`).
- **Restore at turn start.**
  - Skipped while the cooldown runs, or while the pool's `next_available_at` is in the future (pool is OUT).
  - Message: `✅ Primary model restored: {m} via {p}; fallback {fm} via {fp} is no longer active.` (`fallback_notice.py:105-117`).
- **`reset_at` sources, in order.**
  1. Body fields `resets_in_seconds|resets_at|reset_at|retry_after`.
  2. `Retry-After` header.
  3. Message grammar via `RETRY_DELAY_PATTERNS` (`retry_utils.py:66-140`, classifier `1738-1754`).
  4. Vendor headers: `x-ratelimit-reset-requests|tokens`, `anthropic-ratelimit-requests|tokens-reset`. OpenAI durations look like `6m0s`, `20ms`.
  5. `anthropic-ratelimit-unified-status` of `blocked`/`rejected` → earliest of `anthropic-ratelimit-unified-5h-reset` / `-7d-reset` (`provider_error_resets.py`).
- **Pre-agent notice.** `⚠️ Provider fallback: {p/m} unavailable; using {fp/fm} for this response.` (`fallback_config.py:110-118`).

### Retries and backoff

Source: `turn_recovery.py:1476-1540`, `retry_utils.py`.

- **Wait choice.**
  - `Retry-After` header or body `retry_after` wins, capped at 600 s (`RETRY_AFTER_CAP_S`).
  - Otherwise jittered backoff: `min(2·2^(n-1), 60) + U(0, 0.5·delay)`.
  - Z.AI Coding GLM-5.2 429 code 1305: 3 short retries, then 30/60/90/120 s with ±20% jitter; ceiling 8.
- **Status lines.**
  - Retry: `⏳ Retrying in {w:.1f}s (attempt {n}/{max})...`.
  - Rate-limited: `⏱️ Rate limited. Resets in ~X. Waiting {w}s (attempt …)...`.
  - Live wait: `⏳ waiting on provider — retrying in {w}s (attempt n/max)`.
  - A non-rate-limit wait over 60 s is announced immediately instead of buffered.

### Error classification

Source: `error_classifier.py`.

- Enum values (wire strings) are at `:37-75`.
- **Hint defaults:**

  | Reason | retryable | should_rotate_credential | should_fallback | should_compress |
  |---|---|---|---|---|
  | billing | false | true | true | — |
  | rate_limit | true | true | true | — |
  | auth (401) | false | true | true | — |
  | auth (403) | false | — | true | — |
  | model_not_found, format_error, content_policy, ssl | false | — | true | — |
  | context_overflow, payload_too_large | — | — | — | true |

  (`:614-640`)
- **Stage order:** plugin → profile → provider special cases → status → MoA → error code → message → transport (`:1205-1213`).
- **Status table** (`:1696-1708`):

  | Status | Verdict |
  |---|---|
  | 400 | `_classify_400` |
  | 401 | auth, or timeout when the body has connect wording |
  | 402 | billing, or rate_limit when a transient signal is present |
  | 403 | billing / region / WAF / policy / auth |
  | 404 | billing code, rules, or model_not_found for a bare id with a known prefix; else unknown |
  | 408 | timeout |
  | 413 | payload_too_large |
  | 422 | image/tool check |
  | 429 | billing code; overload phrases → overloaded; OpenRouter upstream → upstream_rate_limit; long quota window → billing; else rate_limit with `reset_at` |
  | 500, 502 | validation → format_error; else server_error |
  | 503, 529 | overloaded |
  | Other 4xx | format_error |
  | Other 5xx | server_error |

- Pattern tables are at `:116-460`.
- For auth reasons, a non-stock host is appended to the message: ` (endpoint: host)` (`:1240-1246`).
- `TRANSIENT_REASONS = {timeout, overloaded, server_error}`.

### OpenAI Chat Completions transport

- **Request body.**
  - `model`, `messages`, `tools`, `stream:true`, `stream_options:{include_usage:true}`.
  - If the endpoint rejects `stream_options`, it is retried without it (`chat_completion_helpers.py:2339`).
  - Sampling and limits: `temperature` (profile `fixed_temperature` / OMIT), `max_tokens` or `max_completion_tokens` (`_apply_max_tokens :297-309`).
  - `prompt_cache_key` is sent only when the profile sets `supports_prompt_cache_key`; it is content-addressed and at most 64 characters (`:76-117`).
  - `extra_body` is built from the profile body, profile extras, additions, and `request_overrides`. Native Gemini keeps only thinking keys (`:577-621`).
- **Message sanitization (`:379-450`).**
  - Strips `_`-prefixed keys, persistence sidecars, empty `tool_calls`, `name` on tool messages, reasoning carriers the route doesn't read, and foreign `.native_assistant` reasoning_details.
  - Mistral routes get 9-character base62 tool IDs.
- **Stream parsing (`:2924-3120`).**
  - `delta.content` may be a string or a list of blocks.
  - Reasoning comes from `delta.reasoning_content` or `delta.reasoning`, including `model_extra`.
  - `delta.reasoning_details` is accumulated.
  - `delta.refusal` is accumulated; a sole refusal becomes the content with finish_reason `content_filter` (`:655-664`).
  - `delta.tool_calls` is accumulated by index.
  - `finish_reason` is normalized: an int, or uppercase `STOP` / `MAX_TOKENS`.
  - Usage comes from the final chunk.
  - Choiceless chunks: `error_type` / `error_message` → `ProviderStreamError`; `lastOne:true` → stop (`:2838-2860`).
  - Runaway repetition cuts the stream to `length`.
  - Router shim text `Connect timeout, please try again later.` is held back and retried (`:119-155`).
- **Finish handling (`:3209-3280`).**
  - Stream ends with no finish_reason and no data → `EmptyStreamError`.
  - Truncated tool args with no finish → partial stub, "Clean EOF" warning.
  - Tool-arg JSON repair only when a finish_reason exists.
  - Inline `<think>` text fills reasoning when no structured reasoning arrived.
- **Usage (`usage_pricing.py:688-775`).**
  - Fields: `prompt_tokens|input_tokens`, `completion_tokens|output_tokens`.
  - Cache reads: `prompt_tokens_details.cached_tokens | cache_read_input_tokens | prompt_cache_hit_tokens | cached_tokens`.
  - Cache writes: `prompt_tokens_details.cache_write_tokens | cache_creation_input_tokens | cache_write_tokens`.
  - Reasoning: `completion_tokens_details.reasoning_tokens`.
  - `input = prompt − cache_read − cache_write`.
- **Default headers.**
  - OpenRouter: `HTTP-Referer: https://hermes-agent.nousresearch.com`, `X-Title: Hermes Agent`, `X-OpenRouter-Categories: productivity,cli-agent`, plus `X-OpenRouter-Cache: true` and `X-OpenRouter-Cache-TTL` (`auxiliary_client.py:877-926`).
  - NVIDIA: `X-BILLING-INVOKE-ORIGIN: HermesAgent` on `integrate.api.nvidia.com`.
  - Profile `default_headers`.
- **OpenRouter profile (`plugins/model-providers/openrouter/__init__.py:130-200`).**
  - `extra_body.session_id` sticky key, `extra_body.provider`, and `plugins:[{id:"pareto-router",min_coding_score}]` for `openrouter/pareto-code`.
  - `extra_body.reasoning`, clamped to the catalog's `supported_efforts`.
  - Mandatory-thinking Claude models get top-level `verbosity` set to the effort instead.
  - Unset reasoning defaults to `{"enabled":true,"effort":"medium"}`.
  - Grok models get `x-grok-conv-id`.
- **Custom profile (`custom/__init__.py:40-85`).**
  - Top-level `reasoning_effort` clamped to the OpenAI-compatible set.
  - Disabled reasoning → `"none"`, or `low` for MiniMax-M4.
  - Ollama hosts (port 11434 or an `ollama` host label) get `think:false` and `options.num_ctx`.
  - Groq gets `default`.
  - Unset defaults to medium.

### Anthropic Messages transport

- **Client (`anthropic_adapter.py:387-575`).**
  - Base URL has a trailing `/v1` stripped. Azure gets `api-version=2025-04-15`.
  - Auth style:
    - `kimi`: attribution headers.
    - `bearer`: MiniMax-type endpoints.
    - `api_key`: third-party endpoints.
    - `oauth`: `sk-ant-oat…` tokens → Bearer, betas plus `claude-code-20250219,oauth-2025-04-20`, `user-agent: claude-code/{ver} (external, cli)`, `x-app: cli`.
  - Exactly one credential is sent; the other header is omitted.
  - `anthropic-beta: interleaved-thinking-2025-05-14,fine-grained-tool-streaming-2025-05-14`. Both are dropped on MiniMax. `context-1m-2025-08-07` is added only for URLs that need it.
  - Entry `extra_headers` win.
- **kwargs (`:725-790`).**
  - `max_tokens` = requested value, or a per-model table (default 128000), clamped to `context_length − 1`.
  - `tool_choice` map: auto, required→any, a name→tool, none→omit tools.
  - Thinking (`:692-722`):
    - Adaptive models (Claude 4.6+, Kimi) → `{"thinking":{"type":"adaptive","display":"summarized"},"output_config":{"effort":…}}`. Effort map: ultra/max→max, minimal→low; xhigh→max on 4.6.
    - Legacy models → `{"type":"enabled","budget_tokens":{xhigh:32000,high:16000,medium:8000,low:4000}}`, `temperature:1`, `max_tokens ≥ budget+4096`.
    - Disable → `{"type":"disabled"}` where allowed, `between_tools` for Sonnet 5.5, omitted for mandatory families.
    - Haiku through 4.5 gets nothing.
  - Opus 4.7+ drops temperature / top_p / top_k.
  - Fast mode → `extra_body.speed="fast"` plus beta `fast-mode-2026-02-01`, native host only.
  - Responses-only keys are stripped.
- **Streaming (`:865-962`; main path `chat_completion_helpers.py:3283-3330`).**
  - `usage:null` is normalized.
  - No `message_stop`, or a `tool_use` block with no `stop_reason` → `EmptyStreamError`.
  - "stream not supported" errors fall back to `create()`.
- **Response normalization (`transports/anthropic.py:42-110`).**
  - stop_reason map: end_turn→stop, tool_use→tool_calls, max_tokens→length, refusal→content_filter, model_context_window_exceeded→length.
  - thinking and redacted_thinking blocks go to `reasoning_details` and are replayed with their signatures.
  - Ordered `anthropic_content_blocks` are kept when signed thinking interleaves with `tool_use`.
- **Usage.** `input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`, `cache_creation.ephemeral_5m|1h_input_tokens`.
- **Claude Code OAuth wire transforms.** `mcp__` tool prefixing, tool aliases `session_search→chat_history_lookup` and `memory→context_notes`, and the system prefix `You are Claude Code, Anthropic's official CLI for Claude.` (`:355-380,633-690`). Whether this is in scope depends on the OAuth scope decision (open question 2).

### Prompt caching

- **Layout (`prompt_caching.py`).**
  - At most 4 markers.
  - With a static system prefix: the prefix and the full system prompt are marked (three parts when an ephemeral tail exists), plus the last 2 cacheable non-system messages.
  - Otherwise: the system message plus the last 3.
  - Marker: `{"type":"ephemeral"}` or `{"type":"ephemeral","ttl":"1h"}`.
  - Envelope layout (OpenRouter, Nous): markers on the last content part. role:tool parts are skipped on LiteLLM routes. Empty assistant/tool messages are skipped.
  - Decoration is idempotent: prior markers are stripped before re-planning.
  - Tool-cache layout is an alternative: the static prefix, the last tool, and the last 2 completed transaction ends.
- **TTL.**
  - `auto` → `5m` for `subagent, cron, oneshot, webhook, kanban, api, api_server, tool, batch, curator, a2a, msgraph_webhook, gateway_hygiene`; `1h` otherwise.
  - Clamp: Qwen/Alibaba family → 5m, except `opencode-go` minus `minimax-m2.5`.
  - Route ceiling comes from `prompt_caching.route_ttl_ceilings`, then the profile's `prompt_cache_max_ttl`.
  - Falsy values disable caching.
- **Policy (`agent_runtime_helpers.py:1294-1420`).**
  - Native Anthropic → native layout.
  - OpenRouter or Nous with Claude/Kimi → envelope.
  - Third-party anthropic_messages + Claude → native.
  - LiteLLM + Claude → envelope.
  - MiniMax M2 → native; MiniMax M3 → none.
  - Alibaba-family + Qwen → envelope.
  - An entry's `capabilities.prompt_caching` overrides all of the above.

### Auxiliary client (all in scope now)

- **Top-level keys.**
  - `auxiliary.transient_retries: 2` (clamped 0-6). Backoff `min(1·2^(k-1), 8)` s.
  - `free_only: false`, `openrouter_model: ""`, `stream_only_base_urls: []` (`config_defaults.py:725-745`).
- **Per-task block** (`_aux`, `config_defaults_auxiliary.py`): `provider:auto, model:"", base_url:"", api_key:"", timeout, extra_body:{}, reasoning_effort:""`. Also accepted: `key_env`/`api_key_env`, `api_mode`, `fallback_chain: [{provider, model?, base_url?, api_key?, key_env?, api_mode?}]`, `max_concurrency`.
- **Tasks and timeouts:**

  | Task | Timeout (s) | Notes |
  |---|---|---|
  | vision | 120 | `download_timeout: 30` |
  | compression | 120 | floor 300 s; `no_progress_timeout: null` (60 s built-in) |
  | approval | 30 | |
  | review | — | `{provider, model, base_url, api_key, api_mode}` |
  | mcp | 30 | |
  | title_generation | 30 | `enabled`, `model_upgrade_enabled`, `prefer_fast_model:false`, `language:""` |
  | memory_query_rewrite | 8 | no reasoning_effort key |
  | tts_audio_tags | 30 | |
  | voice_chat | 120 | `reasoning_effort: "none"` |
  | triage_specifier | 120 | |
  | kanban_decomposer | 180 | |
  | profile_describer | 60 | |
  | goal_judge | 60 | |
  | group_router | 20 | |
  | curator | 600 | |
  | monitor | 60 | |
  | background_review | 120 | `enabled: true` |
  | moa_reference | 900 | no reasoning_effort key |
  | moa_aggregator | 900 | no reasoning_effort key |

  Default aux timeout is 30 s (`auxiliary_client.py:5976`).
- **Resolution (`:5904-5975`).**
  - Explicit args > `auxiliary.<task>` > `auto`. The model value `auto` means unset.
  - A bare `base_url` means custom; a first-class provider keeps its identity.
  - Direct-API aliases are expanded.
- **Auto route (`:4406-4436`).**
  1. Main provider + main model, with the main runtime's key.
  2. `auxiliary.<task>.fallback_chain`.
  3. Top-level `fallback_providers`.
  4. Discovery chain `openrouter → nous → local/custom → api-key` (`:3051-3060`), only when the main provider is unset or `auto`.
  - Otherwise warn `Auxiliary %s: main provider %s is unavailable and no fallback_chain / fallback_providers is configured — refusing to guess …`.
- **Unhealthy cache.** 402'd providers are hidden for 600 s; in-process only (`:3063-3105`).
- **Compression minimum context.** Candidates below `MINIMUM_CONTEXT_LENGTH` are skipped (`:4093`).
- **`extra_body` and `reasoning_effort` (`:6132-6160`).**
  - `reasoning_effort` folds into `extra_body.reasoning` unless `extra_body.reasoning` is already set.
  - An invalid value warns `auxiliary.%s.reasoning_effort %r is not a valid level (none, minimal, low, medium, high, xhigh, max, ultra) — ignoring`.
  - MoA tasks warn and ignore it.
  - Reasoning is projected through the provider profile, otherwise generic nested `extra_body.reasoning`, clamped so `ultra` never reaches the wire (`:6380-6440`).
  - The destination custom entry's `extra_body` is layered underneath (`:6103-6130`).
- **Semaphores and hooks.** Per-task `max_concurrency` semaphore. `pre_auxiliary_call` / `post_auxiliary_call` hooks fire; the main-loop `pre/post_api_request` hooks must not.
- **Plugin-registered tasks with `inherit_from`** (`auxiliary_task_config.py`). Rust has no plugin host, so this applies only if plugins are ported.

### Pricing and usage (user-visible via usage/cost fields)

- `CanonicalUsage {input, output, cache_read, cache_write, reasoning, request_count, cache_write_by_ttl}`.
- `estimate_usage_cost` returns `status ∈ {actual, estimated, included, unknown}`, a `source`, and a `label` (`usage_pricing.py:60-145,801-870`).
- Pricing sources: OpenRouter models API → bundled official snapshots (`:170-290`) → `{base_url}/models` metadata → models.dev.
- 1h cache writes are billed at 2× input.

## 3. Wire/on-disk formats and `~/.hermes` sharing hazards

- **Read-only shared state:**
  - `config.yaml` sections above.
  - `.env` (preferred over the process environment).
  - `auth.json`: `active_provider` and `credential_pool.<provider>` (pool is OUT, but auto-detect reads it).
  - Do not write `auth.json`; Python writes it under `_auth_store_lock` (`auth.py:2253`).
- **Caches Python writes atomically.**
  - `cache/prompt_cache_routes.json`: keys `provider|endpoint|model|explicit|implicit`; fields `reads, attempts, write_on_hit, samples, longest_hit, *_gaps, *_sessions, updated`; 7-day expiry; at most 500 entries (`prompt_cache_routes.py:1-110`).
  - `context_length_cache.yaml` (`model_metadata.py:1104`).
  - `cache/openrouter_model_metadata.json`, `cache/local_endpoint_probes.json` (`model_metadata.py:199-214`).
  - `models_dev_cache.json` (`models_dev.py:242`).
  - If Rust writes any of these it must use atomic replace with the identical schema. Safer: read-only, or a separate namespace like the Go port's `hermes-go/`.
- **Usage persistence.** `state.db` session token/cost columns and `session_model_usage` rows keyed by task (`persistence/sqlite/conversation/_store/usage.py:251`). This belongs to the state vertical.
- **Unsafe to share across processes.** Upstream's rate-limit cooldown, aux unhealthy cache, and entitlement rejects are in-process. Two processes on one home will independently re-hit a rate-limited primary. Matches upstream.

## 4. Delta vs the Go port (Go ref bda3a363e9)

| Area | Go | Upstream now | Verdict |
|---|---|---|---|
| Provider catalog | 6 hardcoded profiles; lmstudio `localhost`, upstream `127.0.0.1` (`provider.go:42`) | ~40 profiles plus registry rows (table below) | port every api_key provider on chat/anthropic wires; OAuth / Responses / Bedrock / Vertex / Gemini-native / external-process stay out |
| Auto-detect order | OpenRouter, then the first profile with a key | registry order, lmstudio/ambient excluded, placeholder and prefix validation, `model.key_env` | port |
| Ladder rungs | none | disabled guard, local-alias guard, local bypass, declared `providers.<id>`, `key_cmd`, `session_affinity_header`, `extra_headers`, `extra_body`, TLS, `enabled` | port |
| api_mode | entry value or profile default | URL detection (`/anthropic` suffix, kimi coding), aliases (`openai`, `responses`, …) | port the chat/anthropic subset; `codex_responses` hosts (api.openai.com, x.ai, meta, router) are out, so treat them as unsupported with a clear error. UNVERIFIED whether official OpenAI should be forced to chat — PO decision |
| Classification | status codes only | pattern pipeline | port; translate the `test_error_classifier*.py` phrasings |
| Fallback notice wording | `… unavailable (rate limit) …` (`internal/agent/fallback_test.go:45`) | `… could not respond ({label[: detail]}) …` | port the new wording |
| `reset_at`, `min_switch_reset_seconds`, 5 s exhausted cooldown, same-backend skip, auth-once fallback, transport after 2 retries | absent / partial | present | port |
| Cooldown counter | reset on restore (`fallback.go:98`) | not reset on restore; reset on route rebind (`route_binding.py:236`) | port upstream |
| Auto-recovery ladder | — | `agent.auto_recovery_cycles` | port |
| Anthropic thinking / effort / betas / fast mode / per-model `max_tokens` | none (`DefaultMaxTokens = 64000`, `anthropic.go:23`) | table above | port |
| Cache TTL `auto` | 1h only when pinned | source-based, plus ceilings and route learning | port `auto`, ceilings, policy; see open question 3 for the lifecycle warmer |
| Learned cache routes, prompt-cache keep-alive warmer (`agent/prompt_cache_lifecycle/`, `prompt_cache_routes.py`) | absent | new | see open question 3 |
| OpenRouter extras: response cache headers, provider_routing, pareto, sticky `session_id` | absent | present | port |
| Aux: all tasks, discovery chain, per-task `fallback_chain`, `extra_body`, `reasoning_effort`, `transient_retries`, `max_concurrency`, `free_only`, `openrouter_model`, `stream_only_base_urls` | compression only | present | port. Tasks whose consumers are out (kanban, tts, vision, curator, moa, monitor) need the config surface only |
| Cost estimation | null `estimated_cost_usd` | present | port (it feeds `estimated_cost_usd` and the empty-response guard `cost_threshold_usd`, `config_defaults.py:135-139`) |
| `smart_model_routing` | — | dead key | skip: no runtime consumer |
| Credential pool, OAuth, `free_tier`, Nous rate guard | out | — | keep out |

### Provider catalog (in-scope candidates)

Base URL and env vars from registry rows `auth.py:180-245` or plugin files.

| Provider | Base URL | Key env vars | Wire |
|---|---|---|---|
| openrouter | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` | chat |
| anthropic | `https://api.anthropic.com` | `ANTHROPIC_API_KEY`, `ANTHROPIC_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`; URL env `ANTHROPIC_BASE_URL` | anthropic |
| lmstudio | `http://127.0.0.1:1234/v1` | `LM_API_KEY`; URL env `LM_BASE_URL` | chat |
| zai | `https://api.z.ai/api/paas/v4` | `GLM_API_KEY`, `ZAI_API_KEY`, `Z_AI_API_KEY`; URL env `GLM_BASE_URL` | chat |
| kimi-coding | `https://api.moonshot.ai/v1` | `KIMI_API_KEY`, `KIMI_CODING_API_KEY`; URL env `KIMI_BASE_URL` | chat |
| kimi-coding-cn | `https://api.moonshot.cn/v1` | `KIMI_CN_API_KEY` | chat |
| stepfun | `https://api.stepfun.ai/step_plan/v1` | `STEPFUN_API_KEY` | chat |
| arcee | `https://api.arcee.ai/api/v1` | `ARCEEAI_API_KEY` | chat |
| gmi | `https://api.gmi-serving.com/v1` | `GMI_API_KEY` | chat |
| actual | `DEFAULT_ACTUAL_BASE_URL` | `ACTUAL_API_KEY` | chat |
| minimax | `https://api.minimax.io/anthropic` | `MINIMAX_API_KEY` | anthropic |
| minimax-cn | `https://api.minimaxi.com/anthropic` | `MINIMAX_CN_API_KEY` | anthropic |
| alibaba | `https://dashscope-intl.aliyuncs.com/compatible-mode/v1` | `DASHSCOPE_API_KEY` | chat |
| alibaba-coding-plan | `https://coding-intl.dashscope.aliyuncs.com/v1` | `ALIBABA_CODING_PLAN_API_KEY`, `DASHSCOPE_API_KEY` | chat |
| deepseek | `https://api.deepseek.com/v1` | `DEEPSEEK_API_KEY` | chat |
| nvidia | `https://integrate.api.nvidia.com/v1` | `NVIDIA_API_KEY` | chat; `default_max_tokens` 16384 |
| ai-gateway | `https://ai-gateway.vercel.sh/v1` | `AI_GATEWAY_API_KEY` | chat |
| opencode-zen | `https://opencode.ai/zen/v1` | `OPENCODE_ZEN_API_KEY` | chat |
| opencode-go | `https://opencode.ai/zen/go/v1` | `OPENCODE_GO_API_KEY` | api_mode chosen per model |
| kilocode | `https://api.kilo.ai/api/gateway` | `KILOCODE_API_KEY` | chat |
| huggingface | `https://router.huggingface.co/v1` | `HF_TOKEN` | chat |
| xiaomi | `https://api.xiaomimimo.com/v1` | `XIAOMI_API_KEY` | chat |
| tencent-tokenhub | `https://tokenhub.tencentmaas.com/v1` | `TOKENHUB_API_KEY` | chat |
| tencent-tokenplan | `https://api.lkeap.cloud.tencent.com/plan/anthropic` | `TOKENPLAN_API_KEY` | anthropic |
| ollama-cloud | `https://ollama.com/v1` | `OLLAMA_API_KEY` | chat |
| azure-foundry | per-resource | `AZURE_FOUNDRY_API_KEY` | chat |
| custom | user-configured | — | chat |

- More plugin profiles, same shape (`plugins/model-providers/*/__init__.py`): deepinfra `https://api.deepinfra.com/v1/openai` (`DEEPINFRA_API_KEY`); fireworks `https://api.fireworks.ai/inference/v1`; novita `https://api.novita.ai/openai/v1`; nebius-token-factory `https://api.tokenfactory.nebius.com/v1` (`NEBIUS_API_KEY`, `NEBIUS_TOKEN_FACTORY_API_KEY`); upstage `https://api.upstage.ai/v1`; commandcode and commandcode-anthropic; the alibaba-cn and token-plan variants.
- Key env names UNVERIFIED: fireworks, novita, upstage.
- `kimi-coding` has `fixed_temperature=OMIT_TEMPERATURE` and `default_max_tokens=32000` (`kimi-coding/__init__.py:76-78`).

## 5. Tests

- **Upstream contract tests** (behavior and format → translate), about 120 files:
  - `tests/agent/test_error_classifier*.py` (13)
  - `test_retry_utils.py`
  - `test_prompt_caching.py`, `test_prompt_cache_ttl_{auto,default,finite,propagation}.py`, `test_anthropic_prompt_cache_policy.py`
  - `test_anthropic_adapter.py`, `test_anthropic_thinking_{disable,block_order}.py`, `test_anthropic_adapter_extra_headers.py`, `test_kimi_coding_anthropic_thinking.py`, `test_deepseek_anthropic_thinking.py`
  - `tests/agent/transports/test_chat_completions*.py` (4), `test_finish_reason_normalization.py`, `test_transport.py`, `test_types.py`, `test_provider_wire_snapshot{,_variants}.py`. The snapshot test needs `tests/fixtures/provider_wire_snapshot.json`, which is missing from the checkout; fetch it.
  - `test_fallback_*.py` (18), `test_provider_fallback.py`, `test_api_max_retries_config.py`, `test_usage_pricing.py`
  - `test_auxiliary_*.py` / `test_aux_*.py` (~60). Contract subset: `main_first`, `auto_never_guesses_provider`, `transient_retry`, `reasoning_extra_body`, `compression_timeout_floor`, `concurrency`, `named_custom_providers`, `fallback_multihop`, `error_policy`.
  - `tests/hermes_cli/test_runtime_provider_resolution.py`, `test_provider_precedence.py`, `test_fallback_config.py`, `test_fallback_dropped_entries.py`, `test_fallback_chain_alias_dedup.py`, `test_custom_provider_*.py` (9), `test_api_key_providers.py`, `test_resolve_provider_*.py`, `test_aux_config.py`, per-provider `test_<name>_provider.py`
  - `tests/providers/test_provider_profiles.py`
- **Internal** (Python plugin, registry and mock wiring; do not translate):
  - `tests/providers/test_*plugin*`, `*registry*`, `*snapshot_lifetime*`, `*import_order*`
  - pool, OAuth, codex, bedrock and vertex tests
  - `test_auxiliary_client_cache_*`, `*_bootstrap_skew*`
- **Counts are approximate.** Glob results were capped at 200; there are ~110 fallback/aux files plus ~40 classifier/caching files in `tests/agent`.
- **Go tests to translate:**
  - `internal/provider/{provider,fallback,auxiliary}_test.go`
  - `internal/llm/{llm,retry,think}_test.go`
  - `internal/llm/anthropic/{anthropic,truncation_stop}_test.go`
  - `internal/llm/openai/{openai,truncation_stop}_test.go`
  - `internal/agent/fallback_test.go` (update the notice wording)
  - No Go testdata or dump scripts exist for these packages.

## 6. External protocols

- **OpenAI Chat Completions.**
  - `POST {base}/chat/completions` with `Authorization: Bearer`.
  - SSE `data:` JSON chunks, terminated by `data: [DONE]`; empty or ping frames are legal.
  - `GET {base}/models`.
- **Anthropic.**
  - `POST {base}/v1/messages` with `x-api-key` or `Authorization: Bearer`, `anthropic-version: 2023-06-01`, `anthropic-beta`.
  - SSE events: `message_start`, `content_block_start/delta/stop` (`text_delta`, `thinking_delta`, `signature_delta`, `input_json_delta`), `message_delta`, `message_stop`, `ping`, `error`.
  - `/v1/models` is paginated with `has_more` / `last_id`.
- **Rate-limit headers:** `Retry-After`, `x-ratelimit-reset*`, `anthropic-ratelimit-*`.
- **OpenRouter:** `/api/v1/models` (public, used for pricing and reasoning caps); `X-OpenRouter-Cache-Status` response header.
- **models.dev:** `https://models.dev/api.json`.
- **`key_cmd`:** subprocess whose stdout is the token or JSON.

## 7. Open questions for the product owner

1. **Provider plugin extensibility.** Ship compiled-in profiles only, or a declarative YAML profile format under `$HERMES_HOME/plugins/model-providers/`?
2. **OAuth-shaped Anthropic tokens.** `CLAUDE_CODE_OAUTH_TOKEN` / `sk-ant-oat` are listed as API-key env vars upstream but need the Claude Code identity transforms. Treat them as in scope (env-token use) or out (OAuth)?
3. **Prompt-cache lifecycle.** Port the keep-alive warmer and learned routes (`agent/prompt_cache_lifecycle/`, `prompt_cache_routes.py`)? They issue background billed requests; my default verdict is port, behind the same economics gates.
4. **`codex_responses` hosts.** Official `api.openai.com`, `api.x.ai`, `api.meta.ai` and `api.router.com` force a wire that is out of scope. Should Rust reject them, or downgrade them to chat completions?
5. **Aux tasks without consumers.** For tasks whose features are out (kanban, tts, vision, curator, moa, monitor, voice_chat), port only the config schema, or omit them?

### Critical Files for Implementation
- `/tmp/hermes-upstream/hermes_cli/runtime_provider.py` — resolution ladder, api_mode detection, resolution-time fallback.
- `/tmp/hermes-upstream/agent/error_classifier.py` — failover taxonomy, hint defaults, and status/pattern rules.
- `/tmp/hermes-upstream/agent/chat_completion_helpers.py` — fallback walk, streaming accumulation, timeouts.
- `/tmp/hermes-upstream/agent/anthropic_adapter.py` (with `agent/prompt_caching.py`) — Messages client, thinking, betas, cache plan.
- `/tmp/hermes-upstream/agent/auxiliary_client.py` (with `hermes_cli/config_defaults.py:679-801`) — auxiliary routing and task defaults.