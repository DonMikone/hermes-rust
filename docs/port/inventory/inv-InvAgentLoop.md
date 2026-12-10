# Vertical report: agent loop, system prompt, compression, hooks

All paths are under `/tmp/hermes-upstream` (upstream at the pin) or `/tmp/hermes-go-port` (Go port).

**Blockers for this report:**
- **`session_rules/` is not in the sparse checkout.** It holds `session_rules/turns.py`, which defines strings the loop and compressor import (`agent/context_compressor.py:57-74`, `agent/conversation_loop.py:67-77`). These are UNVERIFIED:
  - the exact steer markers `STEER_MARKER_OPEN` / `STEER_MARKER_CLOSE`. Partial text from tests: open starts with `[OUT-OF-BAND USER MESSAGE — a direct message from the user]`, close is `[/OUT-OF-BAND USER MESSAGE]` (`tests/gateway/test_hosted_room_context.py:64`, `agent/conversation_compression.py:2119-2120`).
  - `_SUMMARY_END_MARKER`, `_MERGED_PRIOR_CONTEXT_HEADER`, `_MERGED_SUMMARY_DELIMITER`. The Go port's dump has older values: `--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---`, `[PRIOR CONTEXT — for reference only; not a new message]`, `[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]` (`/tmp/hermes-go-port/internal/compress/prompts.json:7-10`).
  - `_DB_PERSISTED_MARKER` and the loop nudge texts (`_DROPPED_TOOLCALL_NUDGE_CONTENT`, `_EMPTY_TOOL_RESPONSE_NUDGE`, the length-continuation texts).
  - Add `session_rules/` to the checkout.
- **`apps/docs/` is also absent.** The long-form docs `agent/AGENTS.md` points to could not be read.
- **Test classification is mostly by file name.** Only a few files were opened. The others are marked "by name" and are UNVERIFIED.
- No commands were run.

---

## 1. Upstream entry points

| Piece | File:line | Role |
|---|---|---|
| Public facade | `run_agent.py:253-282` | `AIAgent` built from mixins. Callbacks: `tool_progress_callback`, `tool_start_callback`, `tool_complete_callback`, `thinking_callback`, `reasoning_callback`, `stream_delta_callback`, `interim_assistant_callback`, `step_callback`, `status_callback`, `event_callback`, … `_MAX_TOOL_WORKERS = 8` (`run_agent.py:144`). |
| Turn driver | `agent/conversation_loop.py:1649-1885` | `run_conversation` → `_run_conversation_turn`. Loop condition: `(api_call_count < max_iterations and iteration_budget.remaining > 0) or _budget_grace_call` (`:1745-1747`). Phases run through `_run_phase` (`:1559`). |
| Per-iteration phases | `agent/turn_*.py` | `begin_iteration` / `prepare_iteration` (`turn_iteration_prep.py:150`) → `route_change_offload` → `assemble_api_request` → `run_preflight_gate` → `announce_api_call` → `_run_api_retry_loop` (`conversation_loop.py:1580`: `nous_rate_limit_guard`, `build_api_request`, `perform_api_call`, `check_api_response`, `handle_api_interrupt` / `handle_api_error`) → `apply_retry_restarts` → `normalize_model_response` → `run_tool_round` or `finish_text_response` → `finalize_turn` (`turn_finalizer.py`). |
| Turn setup and `pre_llm_call` | `agent/turn_context.py:929-1000` (`_collect_pre_llm_call_context`), `:837` (`_tick_memory_nudge`) | |
| Interrupt / steer / redirect | `agent/interrupt_control.py:213-520` | `InterruptControlMixin` |
| Steer delivery | `agent/turn_iteration_prep.py:282` (pre-API, tool-tail only); `agent/agent_runtime_helpers.py:3113` (post-batch); `agent/turn_finalizer.py:654` (leftover hand-back) | |
| Tool batch planner | `agent/tool_dispatch_helpers.py:33-330` | |
| Tool executor | `agent/tool_executor.py:141-260, 729-750, 1040-1200` | |
| Tool hook sites | `tools/calls.py:96-140, 364-380`; `hermes_cli/plugins.py:1305-1425` | |
| `<think>` scrubber | `agent/think_scrubber.py` (whole file) | |
| System prompt | `agent/system_prompt.py:774-850` (`build_system_prompt_parts` / `build_system_prompt`), `:852` (invalidate), `:873` (reconstruct static prefix) | |
| Prompt pieces | `agent/prompt_builder.py` | constants `:163-760`, environment hints `:915-1041`, context-file caps `:1043-1072`, skills index `:1087-1475`, truncation `:1476`, SOUL `:1526`, context files `:1578-1806` |
| Prompt restore / persist | `agent/conversation_loop.py:740-976` | |
| Iteration budget | `agent/iteration_budget.py`; `hermes_cli/config.py:1568-1604` (`resolve_turn_limit`); `agent/turn_iteration_prep.py:41-107` (budget warning); `agent/chat_completion_helpers.py:2199` (`handle_max_iterations`) | |
| Nudges / background review | `agent/agent_init.py:1120-1196`; `turn_context.py:829-848`; `turn_iteration_prep.py:166`; `tool_executor.py:742-745`; `turn_finalizer.py:623-650`; `agent/background_review.py` | |
| Compressor | `agent/context_compressor.py` (5098 lines) plus mixins: `context_compressor_{prune,window,summary,sampling,prellm,durable,telemetry,tail,typed_input,prompt_rules,handoff_drive}.py`, `micro_compaction.py` | Key spots: `compress()` `:4947`, `_build_summary_prompt` `:3625`, `_prune_old_tool_results` `:3092`, thresholds `:2635-2681`, `__init__` `:2683` |
| Compression orchestration | `agent/conversation_compression.py:3897` (`compress_context`); `conversation_compression_manual.py:80` (`compress_now`, `/compress`); `turn_context_compaction.py`; `compaction_events.py:241` (`post_compaction`) | |
| Lineage / persistence | `persistence/sqlite/conversation/_store/compression.py` (chain, tip, cooldowns, durable counters); `.../session_list.py:11` (tip projection); `.../messages.py:854` (`archive_and_compact`), `:1696-1783` (resume lineage, ancestor prefix, root); `.../sessions.py:43-70, 924-1075` (lineage CTE and lineage-wide columns); `lineage_adoption.py` | |
| Shell hooks | `agent/shell_hooks.py` (863 lines) | |
| Event registry and dispatch | `hermes_cli/plugins.py:114-220`; `hermes_cli/plugins_dispatch.py:30-420`; `hermes_cli/lifecycle.py` | |
| Hooks CLI | `hermes_cli/hooks.py` | |
| Hook output spill | `agent/hook_output_spill.py` | |
| Outbound webhooks | `agent/outbound_webhooks.py` | |

---

## 2. Feature checklist

### 2a. Loop: iterations, retries, budget
- **`agent.max_turns`** default `None` = unlimited (`hermes_cli/config_defaults.py:67`).
  - Values `none|null|unlimited|infinite|infinity|inf|∞|-1|0` or `<=0` mean unlimited, stored as `sys.maxsize` (`config.py:1570-1604`).
  - A legacy root-level `max_turns` is moved under `agent` (`config.py:1550`).
  - AGENTS.md says the constructor's `max_iterations` defaults to 500.
- **Budget exhausted:** the loop prints `⚠️  Reached maximum iterations ({N}). Requesting summary...`, appends the user row `MAX_ITERATIONS_SUMMARY_REQUEST` (`context_compressor.py:347`), and makes one tool-less summary call with one retry on empty. `<think>` blocks are stripped from the result (`chat_completion_helpers.py:2199-2235`). There is also a one-turn grace call (`_budget_grace_call`, `turn_truncation.py:676`).
- **`agent.budget_warning_ratio`** (default `None`; valid only strictly between 0 and 1). Once, it appends `ITERATION_BUDGET_WARNING_TEMPLATE` to the newest unpersisted tool row (`turn_iteration_prep.py:41-98`).
- **`agent.run_budget_seconds`** (`None`). At 80% it appends `RUN_BUDGET_WRAPUP_NOTICE` to the newest tool row (`conversation_loop.py:89-170`).
- **`agent.api_max_retries: 3`** (`config_defaults.py:121`). Backoff is `jittered_backoff(attempt, base_delay=5, max_delay=120, jitter_ratio=0.5)` (`agent/retry_utils.py:166`).
- **`agent.auto_recovery_cycles: 5`**: after retries and fallbacks are spent, it waits jittered 15/30/60/60/60 s and retries; a provider Retry-After wins up to 120 s (`config_defaults.py:126`; `turn_recovery_autorecover.py`).
- **Other loop limits:**
  - outer-loop exception cap `_MAX_OUTER_LOOP_ERRORS = 8` (`conversation_loop.py:251`)
  - `agent.empty_response_guard {enabled: true, cost_threshold_usd: 0.25}`
  - `agent.stall_guards: true`
  - `agent.intent_ack_continuation: "auto"` (at most 2 nudges per turn)
  - `agent.max_verify_nudges: 3`
  - `agent.verify_on_stop: false`
  - (all `config_defaults.py:121-215`)
- **Result dict.** Keys seen: `final_response`, `messages`, `api_calls`, `error`, `partial`, `compression_exhausted`, `interrupt_message`, `failure_reason` (`session_persistence_failed:<cause>`), `user_intervened`, `session_id`, token/cost keys (`turn_finalizer.py:860-900`; `conversation_loop.py:1803-1883`).
- **Fixed final responses:**
  - compression timeout: `_COMPRESSION_TIMEOUT_FINAL_RESPONSE` (`conversation_loop.py:212-215`)
  - sole-handoff skip: `_HANDOFF_SKIP_FINAL_RESPONSE` (`:200-202`)
  - `pre_llm_call` veto: exit reason `blocked_by_plugin_pre_llm_call` (`turn_context.py:880`); the stored user row is replaced by a withheld placeholder (`:883-927`)

### 2b. Interrupt, steer, redirect
- **`interrupt(message, hard_cancel, tool_reason)`** (`interrupt_control.py:218`).
  - Reasons: `"explicit stop requested"`, `"user sent a new message"`, `"user interrupt"`, `"gateway shutdown"` (`:21-26`).
  - It signals the execution thread and the tool workers, aborts the in-flight HTTP request, and propagates to child agents.
  - It prints `⚡ Interrupt requested…` unless quiet.
- **`steer(text)`** (`:404`): whitespace-stripped, queued, multiple steers joined with `\n`.
  - Delivered as a standalone row `{"role":"user","content":<marker-wrapped>,"display_kind":"steer"}` (`prompt_builder.py:577-591`).
  - It is appended only right after a tool-result tail: pre-API (`turn_iteration_prep.py:282`) or post-batch (`agent_runtime_helpers.py:3113`).
  - A leftover steer at turn end becomes the next user turn, unless the user pressed Stop (`interrupt_control.py:363-380`; `turn_finalizer.py:654`).
- **`redirect(text)`** (`:415`):
  - During tool execution it degrades to `steer` and asks terminal workers to yield.
  - During a model request it cancels only that request and appends the correction as a real user message (joined with `\n\n[Additional user correction]\n`), then retries.
- **`STEER_CHANNEL_NOTE`** goes in the system prompt when tools exist and the platform is not cron or one-shot (`system_prompt.py:597-603`; text at `prompt_builder.py:594-611`).

### 2c. `<think>` scrubbing (`agent/think_scrubber.py`)
- Tag names: `think, thinking, reasoning, thought, REASONING_SCRATCHPAD, 思考, 反思, 推理, 推敲, mm:think`, matched case-insensitively (`:23-28`). The Go port's list should be checked against this.
- Rules:
  - closed pairs are always removed
  - an unterminated open tag starts a block only at a block boundary
  - partial-tag suffixes are held back between deltas
  - orphan close tags and the whitespace after them are stripped
  - `flush()` discards an unterminated block and resets the boundary flag
  - `last_hidden` exposes the stripped reasoning

### 2d. Observable tool event stream
- `tool_progress_callback("tool.started", name, preview, display_args)` (`tool_executor.py:1054`).
- `tool_progress_callback("tool.completed", name, None, None, duration=, is_error=, result=)`. It fires after the session-DB flush (`:1195-1198`).
- `tool_start_callback(tool_call_id, name, args)`.
- `tool_progress_callback("_thinking", first_line)` and `("reasoning.available", "_thinking", text[:500], None)` (`turn_response_intake.py:150,165`).
- The TUI wire mapping belongs to the TUI vertical.

### 2e. Parallel tool policy (`tool_dispatch_helpers.py:33-300`)
- Never parallel (always a barrier): `clarify, manage_connections, manage_catalog, setup_beat, set_theme`.
- Parallel-safe: `connectors__execute, image_generate, read_file, search_files, session_search, skill_view, skills_list, vision_analyze, web_extract, web_search`, plus `tool_search`, `tool_describe`, and MCP tools whose server opted in.
- Path-scoped tools are admitted by path overlap:
  - readers `read_file, search_files`; writers `write_file, patch`
  - paths are canonicalized (realpath + normcase) against the execution cwd
  - V4A `patch` scope comes from the patch-body headers
  - `search_files` with no path reserves `.`
  - a path-scoped call with no path is a barrier
- Unparseable or non-dict arguments are a barrier. So is any tool whose registered timeout extends the batch deadline.
- The batch becomes ordered `("parallel"|"sequential", calls)` segments. A run shorter than 2 is demoted to sequential, and adjacent sequential segments merge. Result order stays the call order.
- Workers: `min(len, 8)`; `image_generate` is capped by `image_gen.max_parallel_requests` (default 4) (`tool_executor.py:141-258`).
- Batch deadline: `timeouts.tools.concurrent_batch` (default 420 s), env `HERMES_CONCURRENT_TOOL_TIMEOUT_S`; `0` or negative disables (`:195-203`).

### 2f. System prompt (`system_prompt.py:774-850`)
The prompt has three tiers, joined with `\n\n`, built once per session and rebuilt only after compression.

**Stable tier, in order:**
1. SOUL.md, else `DEFAULT_AGENT_IDENTITY` (`prompt_builder.py:163`).
2. `HERMES_AGENT_HELP_GUIDANCE`. Use the skill variant only when `skill_view` is loaded and `- hermes-agent:` appears in the skills index; otherwise the `_NO_SKILLS` variant.
3. If tools exist: `TASK_COMPLETION_GUIDANCE` (`agent.task_completion_guidance: true`) and `PARALLEL_TOOL_CALL_GUIDANCE` (`agent.parallel_tool_call_guidance: true`).
4. The tool-guidance block, joined with spaces:
   - `build_memory_guidance(...)` if `memory` is loaded
   - `SESSION_SEARCH_GUIDANCE` if `session_search` is loaded
   - `SKILLS_GUIDANCE` if `skill_manage` is loaded
   - kanban guidance (out of scope)
5. `STEER_CHANNEL_NOTE`.
6. `TOOL_USE_ENFORCEMENT_GUIDANCE`, gated by `agent.tool_use_enforcement: "auto"` over `("gpt","codex","gemini","gemma","grok","glm","qwen","deepseek","muse")`; plus `GOOGLE_MODEL_OPERATIONAL_GUIDANCE` for gemini or gemma.
7. `execution_guidance_text(valid_tools)`, gated by `agent.execution_guidance: "auto"` over `EXECUTION_GUIDANCE_MODELS`. Lines naming absent tools are dropped (`prompt_builder.py:507-536`).
   - Gate values (`system_prompt.py:39-53`): true/always/yes/on, false/never/no/off, or a list of model substrings.
8. Alibaba identity line (provider `alibaba`).
9. `skills.auto_load` blocks.
10. Coding-posture prefix (`agent.coding_context: "auto"`).
11. For non-workspace sessions: environment-probe line, bot-mode parts, platform hint, user-device block.

**Context tier, in order:**
1. The caller's `system_message`.
2. Context files.
3. Workspace snapshot + coding trailing parts + post-workspace parts, when a workspace exists.

**Volatile tier, in order:**
1. Skills index.
2. Memory blocks, rendered as `"═"*46\n{MEMORY (your personal notes)|USER PROFILE (who the user is)} [usage]\n"═"*46\n{entries}` from the load-time snapshot (`tools/memory_tool_store.py:23,657-684`). Defaults: `memory_char_limit` 2200, `user_char_limit` 1375 (`agent_init.py:1158-1159`).
3. External memory-provider block (out of scope).
4. Plugin sections (out of scope).
5. Active-profile line (`system_prompt.py:392-429`).
6. Timestamp line (`:521-545`):
   - `Conversation started: {%A, %B %d, %Y} ({IANA}, {abbrev}, UTC±HH:MM)`.
   - The start date comes from the lineage root's session-id stamp `YYYYMMDD_HHMMSS`, then the session id, then `session_start`, then now.
   - If today differs from the start date, add a second line `Today's date (as of the last context rebuild): … — trust this over the start date…`.
   - Then `\nSession ID: ` (only when `pass_session_id`), `\nModel:`, `\nProvider:`, `\nPlatform:`.
7. `# Hermes runtime environment\n\n{hints}\n\n<!-- End Hermes runtime environment -->` (`prompt_builder.py:1024-1041`):
   - local backend: `Host: …`, `User home directory: …`, `Current working directory: …`, `Scratch directory: …`
   - remote backends (`docker, modal, daytona, ssh, vercel_sandbox, managed_modal`): backend text only
   - WSL hint when applicable
   - `HERMES_ENVIRONMENT_HINT`, which overrides `agent.environment_hint`

**Platform hints** (`prompt_builder.py:662-727`): built in for `cron, cli, tui, desktop, api_server`; plugin platforms supply their own `platform_hint`.
- Override `platform_hints.<platform>.{replace|append}`; a bare string means append (`system_prompt.py:56-70`).
- Telegram adds `TELEGRAM_RICH_MESSAGES_HINT` when `rich_messages` is on.
- `HERMES_DESKTOP_TERMINAL` adds the TUI pane clarifier.
- Cron adds `Delivery destination ({platform}): {hint}` from `HERMES_CRON_AUTO_DELIVER_PLATFORM`.

**Context files** (`prompt_builder.py:1617-1806`). Exactly one kind loads; the first kind with any non-empty file wins:
1. `.hermes.md` / `HERMES.md` — nearest, walking up to the git root (cwd only when there is no git root); YAML frontmatter stripped.
2. The AGENTS chain from git root down to cwd. Per directory, the first non-empty of `AGENTS.override.md`, `AGENTS.md`, `agents.md`. Identical content is deduplicated, and the merged chain is capped again.
3. `CLAUDE.md` / `claude.md` in cwd.
4. `.cursorrules` + `.cursor/rules/*.mdc` in cwd, concatenated.

Rules for every context file:
- Rendered under `# Project Context\n\nThe following project context files have been loaded and should be followed:\n\n` with each section as `## {label}`.
- Threat-scanned. A hit becomes `[BLOCKED: {name} contained potential prompt injection (...). Content not loaded.]`, except SOUL.md the user wrote, which only warns.
- Containment: a file resolving outside the project root, or root at or above `$HOME`, is skipped.
- The install-tree fallback is allowed only for `cli` and `tui`.
- Read timeout: `context_file_read_timeout` (5 s).
- Cap: `context_file_max_chars`, else `clamp(ctx_len * CHARS_PER_TOKEN * 0.06, 20_000, 500_000)`.
- Truncation keeps 70% head + 20% tail with a marker listing omitted headings, and queues `⚠️  Context file … TRUNCATED: …` to chat.
- `skip_context_files` skips project files but SOUL still loads when `load_soul_identity` is set.

**Skills index** (`prompt_builder.py:1308-1371`):
- `## Skills` preamble, then `<available_skills>` with rows `  - name: desc`, or category headers with `    - name` indented rows.
- Demoted categories render as `  {cat} [names only]: a, b`.
- One-shot sessions get a different variant.

**Byte stability:**
- The prompt is persisted to `sessions.system_prompt` and restored when the stored copy matches the runtime (`conversation_loop.py:811-976`).
- `invalidate_system_prompt` after compression reloads memory from disk (`system_prompt.py:852-870`).
- `DEVELOPER_ROLE_MODELS = ("gpt-5","codex")` switch to the developer role (`prompt_builder.py:658`).
- On a compacted conversation, the system row gets `_COMPRESSION_NOTE` appended (`context_compressor.py:4770-4785`).

### 2g. Memory and skill nudges
Both nudges now trigger a background review fork after the turn. Neither adds text to the prompt.

- **Memory nudge:**
  - `memory.nudge_interval: 10` (`config_defaults.py:1270`).
  - Counts user turns when `memory` is loaded and the store exists (`turn_context.py:837-848`).
  - The counter is hydrated from history as `prior_user_turns % interval` (`:829-834`).
- **Skill nudge:**
  - `skills.creation_nudge_interval`: code default 10 (`agent_init.py:1194-1196`); the example config says 15 (`cli-config.yaml.example:1215`).
  - Counts tool-calling iterations when `skill_manage` is loaded (`turn_iteration_prep.py:166`).
- Using the `memory` tool resets the memory counter; `skill_manage` resets the skill counter (`tool_executor.py:742-745`).
- **The fork runs** (`turn_finalizer.py:623-650`) only when there is a final response, the turn was not interrupted or vetoed, and `skip_background_review` is false.
  - Settings: `auxiliary.background_review.enabled: true` (`config_defaults.py:796`), max 16 iterations, input budget `min(600k, 0.75 * ctx)` or `max_input_tokens` (`background_review.py:249-330`).
  - Prompts: `_MEMORY_REVIEW_PROMPT`, `_SKILL_REVIEW_PROMPT`, `_COMBINED_REVIEW_PROMPT` (`background_review.py:446-655`).

### 2h. Compression

**Config** (`config_defaults.py:564-689`):

| Key | Default | Notes |
|---|---|---|
| `enabled` | true | |
| `checkpoint_required` | false | |
| `progress_notices` | false | |
| `threshold` | 0.50 | |
| `threshold_tokens` | null | |
| `target_ratio` | 0.20 | clamped to [0.10, 0.80] |
| `tail_mode` | `lean` | or `legacy` |
| `protect_last_n` | 20 | |
| `min_tail_user_messages` | 1 | |
| `max_attempts` | 3 | must be ≥1, capped at 10 |
| `proactive_prune_tokens` | 0 | |
| `proactive_prune_min_result_chars` | 8000 | floored at 200 |
| `proactive_prune_min_reclaim_tokens` | 4096 | |
| `micro_compact` | false | |
| `micro_compact_every_n_turns` | 1 | |
| `micro_compact_defrag_threshold_tokens` | 2000 | |
| `hygiene_hard_message_limit` | 5000 | |
| `hygiene_timeout_seconds` | 30 | |
| `hygiene_total_ceiling_seconds` | 600 | |
| `hygiene_failure_cooldown_seconds` | 300 | |
| `hygiene_max_turn_hold_seconds` | 10 | |
| `context_timeout_seconds` | 120 | floored at `auxiliary.compression.timeout`, min 300 |
| `context_total_ceiling_seconds` | 600 | |
| `protect_first_n` | 3 | |
| `abort_on_summary_failure` | false | |
| `in_place` | **true** | |
| `model_thresholds` | `{}` | substring match, longest wins, optional `provider:` prefix |
| `idle_compact_after_seconds` | 0 | |
| `prepare_ahead` | false | |
| `codex_*` | — | out of scope |

**Trigger** (`context_compressor.py:2635-2681`):
- Base = `(ctx - max_tokens) * pct`, floored at `MINIMUM_CONTEXT_LENGTH`.
- When the floor binds, cap it at 85% of the input window.
- Windows under 512K are floored at 0.75 (raise-only).
- `threshold_tokens` caps the result.
- Anti-thrash: 300 s recovery, structural-no-op backoff 300 s.
- An attempt counts as ineffective only when the provider's next real prompt count is still at or over the threshold (`:2779-2830`).

**Algorithm** (`compress()` `:4947-5045`):
1. Exit if `n <= head + 4`.
2. Prune and plan the window on a pruned copy (`_prune_old_tool_results` `:3092`):
   - deduplicate tool outputs
   - shorten old results to summaries; the placeholder is `[Old tool output cleared to save context space]`
   - skill_view bodies loaded in the last 10 messages, or named in the tail, are protected
   - image payloads retire, keeping the newest 3
   - pressure-demote the tail
3. Pick the tail. Lean mode: 2.5% of the window clamped to 10K–25K, never more than 20% of the window; legacy: 0.20 × threshold. Message floor `max(3, min(protect_last_n, 8))`.
4. Summarize with ONE auxiliary call (`_build_summary_prompt` `:3625-3687`):
   - `[system: instructions, user: source]`
   - fresh vs. iterative-update form; focus topic appended last
   - section template (`:3709-3768`): `## Historical Task Snapshot`, `## Goal`, `## Constraints & Preferences`, `## Completed Actions`, `## Active State`, `## Blocked`, `## Key Decisions`, `## Errors & Fixes`, `## Resolved Questions`, `## Relevant Files`, `## Critical Context`, `## Unverified / Working Hypotheses`, lean `## Detailed Session Log (oldest first)`, `## Pruned Skills`
   - temporal-anchoring line with the current date
   - `_SECTION_INSTRUCTIONS[has_user_turn]` (`:1992-2052`)
   - budget `max(2000, min(0.20 * content, max_summary_tokens ≤ 10_000))`; summarizer input capped at 160,000 chars; per-message body 6000 (4000 head / 1500 tail); tool args 1500
   - secrets redacted; `MEDIA:` directives stripped
5. On failure, retry once on the main model. Cooldowns:
   - 600 s when no provider is configured
   - timeouts climb 60/300/900 s
   - an overload streak of 3 falls back to the deterministic summary
   - a stalled stream retries once on `auxiliary.compression.fallback_chain`
6. Deterministic fallback summary (`_fallback_summary_for_window` `:4789`): caps 8000 / 3000 / 700 chars.
7. Lean extras:
   - `## User Messages (verbatim, newest first)` (24,000 chars total, 4000 per message)
   - `## Anchor Index (mechanically extracted, exact)` (regex categories, 7000 chars)
   - `## Context Recovery` footer pointing at `session_search(...)` (`:946-1060`)
8. Assemble (`:5047-5085`):
   - head with `_COMPRESSION_NOTE` on the system row
   - summary row = `SUMMARY_PREFIX` (`:283-322`) + body + end marker, flagged `_compressed_summary`
   - the summary's role is chosen to keep alternation; otherwise it is merged into the first tail row
   - then the tail
9. Finalize: sanitize tool pairs, re-append the in-flight user task, strip historical media, increment the count (`:4870-4945`).
10. Commit: in-place by default — `archive_and_compact`: old rows become `active=0, compacted=1`, new rows are inserted, rows that arrived during the slow summary are re-sequenced (`persistence/.../messages.py:854-905`). This runs under the `compression_locks` lease. Then rebuild the system prompt and fire `post_compaction`.

**Other compression features:**
- Manual `/compress [here N] [focus] [--preview] [--aggressive]` (`conversation_compression_manual.py:80`).

**Compression lineage (legacy rotation path, and pre-existing data):**
- A continuation is a child of a session with `end_reason='compression'`, excluding children whose `model_config` has `_branched_from` or `_delegate_from`, reset children, `source='tool'` children, and subagent children (`compression.py:37-61`).
- Walk cap 1000.
- `get_compression_tip`: the last element of the chain (`:728`).
- Tip projection: list rows for roots take the tip's `id, ended_at, end_reason, message_count, tool_call_count, title, last_active, preview, model, system_prompt, cwd, git_branch, git_repo_root`, plus `_lineage_root_id`, `_lineage_ids`, `continuation_kind:"compression"`. An untitled tip inherits the nearest titled segment's title (`session_list.py:11-66`).
- Ancestor messages: resume loads the verified root→tip chain (bound 100); `get_ancestor_display_prefix` returns only the ancestor rows; `get_conversation_root` gives the conversation id (`messages.py:1696-1783`).
- Lineage-wide flags: `archived` (clears `auto_archived`), `pinned`, `hidden`, `last_read_at`, `project_id`, title clear, all via `_LINEAGE_CTE_SQL` (`sessions.py:43-70, 924-1075`; `authority/_mutation.py:150-172`).
- `created_source` is stamped onto ancestors (`compression.py:126`). Model-config keys carried across segments: `onboarding_run, prompt_refresh_epoch, _chat_adopted, cron_inbox, cron_inbox_continued, _worktrees` (`:74`).
- Durable per-session counters: `compression_failure_cooldown_until`, `compression_failure_error`, fallback streak, ineffective count, recovery deadline, overload streak (`compression.py:490-640`).

### 2i. Shell hooks (`agent/shell_hooks.py`)

**Config:**
- `hooks.<event>: [{command, matcher?, timeout?, fail_closed?|failClosed?}]`.
- Reserved sub-keys `output_spill` and `outbound` are skipped (`:388`).
- `timeout` default 60, clamped to 1..300; an invalid value warns and uses the default (`:440-450`).
- `matcher` is honored only for `pre_tool_call`, `on_tool_start`, `post_tool_call`. It is stripped, matched with `fullmatch`; an invalid regex falls back to literal equality (`:112-136`).
- `fail_closed` applies only to `pre_tool_call` (`:451-459`).

**Validation:**
- An unknown event logs `unknown hook event %r in hooks: config — did you mean %r?` (difflib cutoff 0.6) or `(valid: …)` (`:391-397`).
- `transform_api_error_classification` is refused loudly (`plugins.py:224`).
- A malformed entry marks the config "incomplete", which suspends removal of stale registrations.

**Consent:**
- Allowlist `<HERMES_HOME>/shell-hooks-allowlist.json`: `{"approvals":[{event, command, approved_at:"…Z", script_mtime_at_approval}]}`.
- Written atomically with sorted keys, mode 0600, under an flock on `shell-hooks-allowlist.json.lock` (`:707-763`).
- Opt-ins: `--accept-hooks`, `HERMES_ACCEPT_HOOKS`, `hooks_auto_accept` (bool or truthy string) (`:802-809`).
- A TTY prompt is shown only by interactive foreground CLI: `Allow this hook to run? [y/N]:` (`:766-787`).
- Unapproved hooks log `shell hook for %s (%s) not allowlisted in %s — skipped…`.
- The gateway calls `sync_from_config` about every 30 s and unregisters revoked or removed hooks (`:181-238`).
- `HERMES_SAFE_MODE=1` disables all hooks, as does safe-worker mode (`:264-268`).

**Spawn** (`:524-575`):
- argv from `split_command_line(expanduser(command))`, `shell=False`, own process group.
- On Windows, `.sh`/`.bash` run via bash and `.py` via python.
- Env from `build_subprocess_env(scrub_secrets=multiplex)`.
- On timeout or interrupt the whole process tree is killed.
- Errors: `command not found`, `command not executable`, `command %r cannot be parsed: …`, `empty command`.

**Stdin payload** (`:82-100, 643-645`): `{"hook_event_name", "tool_name", "tool_input" (args if dict else null), "session_id" (session_id or parent_session_id or ""), "cwd", "profile", "extra"}`.
- `extra` holds every other kwarg, plus `kanban_task_id` and `telemetry_schema_version:"hermes.observer.v1"` (`plugins_dispatch.py:322-323`; `hermes_cli/middleware.py:16`).
- Serialized with `ensure_ascii=False`; non-JSON values pass through Python `default=str`.

**Exit and directive semantics** (`_evaluate_result` `:593-640`):
- Spawn error or timeout: fail open (`None`), or with `fail_closed` → `{"action":"block","message":"hook {cmd} failed closed: {reason|timed out after Ns}"}`.
- Exit 2 on `pre_tool_call`: a block from stdout JSON if present, else stderr (first 400 chars), else `Blocked by shell hook.`
- Other non-zero exits: warn and still parse stdout. With `fail_closed` and no directive → `hook exited N with no directive`; with non-JSON stdout → `unparseable stdout (expected a JSON object)`.
- Parsers (`:661-699`):
  - `pre_tool_call`: Hermes `action` then Claude-Code `decision`; `block` (message, falling back to reason, then default), `modify` (`args` / `tool_input` dict), `approve` (`message`, `rule_key` stripped).
  - `pre_llm_call`: `block` (either dialect), else `{"context"}`.
  - `pre_verify`: `action` or `decision` ∈ {`continue`, `block`} with a non-empty `message` or `reason` → `{"action":"continue","message"}`.
  - Every other event: `{"context"}` if it is a non-blank string.

**What consumers do with directives:**
- `pre_tool_call`: modify args are shallow-merged in order; precedence is block > approve (first wins) > none. A block needs a message. Approve goes to the human gate and fails closed (`BLOCKED: plugin approval gate failed for {tool}` / `BLOCKED: plugin approval required for {tool}`) (`plugins.py:1305-1425`).
- `pre_llm_call` context is joined with `\n\n` and injected into the user message, never the system prompt. Context over `hooks.output_spill.max_chars` (10000) is spilled to `<HERMES_HOME>/hook_outputs/<session>/<uuid>.txt` with head/tail preview 500/500 (`hook_output_spill.py`).
- `pre_verify` continue: up to `max_verify_nudges`, only when files were edited this turn (`turn_stop_gates.py:54-76`).
- Every other event is an observer for shell hooks: `transform_*` consumers need a `str`, and `on_session_finalize` needs `{"message"}`.

**Dispatcher timeouts** (`plugins_dispatch.py:43-63, 211-212, 351-385`): the bounded events below also run every shell callback under `plugins.hook_callback_timeout` (default 30 s, max 600, `<=0` disables).
- Bounded events: `on_tool_start, post_tool_call, transform_*, pre/post_llm_call, pre/post_api_request, api_request_error, pre/post_auxiliary_call, pre_verify, on_session_start/end/open, post_gateway_admission, pre_command, post_compaction`, plus `pre_tool_call`.
- A `pre_tool_call` timeout becomes a block: `pre_tool_call plugin callback timed out or is still running`.
- After a timeout the callback is suppressed for 60 s; at most 3 abandoned workers.
- `subagent_stop` always runs on the caller thread.

**All 51 valid events** (`hermes_cli/plugins.py:114-219`), with fire sites:

| Event | Fire site / payload kwargs |
|---|---|
| `pre_tool_call` | `plugins.py:1321`: tool_name, args, task_id, session_id, tool_call_id, turn_id, api_request_id, middleware_trace, conversation_id |
| `on_tool_start` | `tools/calls.py:96`: same ids + middleware_trace |
| `post_tool_call` | `calls.py:115`: + result, duration_ms, status, error_type, error_message |
| `transform_terminal_output` | `tools/terminal_tool_result.py:162` |
| `transform_tool_result` | `calls.py:374` |
| `transform_llm_output` | `turn_finalizer.py:556`: response_text, session_id, model, platform, turn_id |
| `pre_llm_call` | `turn_context.py:945`: session_id, task_id, turn_id, user_message, conversation_history, is_first_turn, model, platform, parent_session_id, sender_id |
| `post_llm_call` | `turn_finalizer.py:507`: + assistant_response, side_question_token, review_signals |
| `on_stream_start` / `on_stream_delta` / `on_stream_end` / `on_interim_message` | `stream_delivery.py:342,425` (plugin_stream_hooks) |
| `pre_verify` | `plugins.py:1435`: session_id, platform, model, coding, attempt, final_response, changed_paths |
| `pre_api_request` | `turn_api_request.py:86`: task_id, turn_id, api_request_id, session_id, user_message, conversation_history, platform, model, provider, base_url, api_mode, api_call_count, retry_count, request_messages, system_prompt, message_count, tool_count, approx_input_tokens, request_char_count, max_tokens, started_at, middleware_trace, request |
| `post_api_request` | `turn_response_intake.py:82`: … api_duration, started_at, ended_at, first_chunk_at, finish_reason, response_model, response, usage, context_length, assistant_message, assistant_content_chars, assistant_tool_call_count, moa_references |
| `api_request_error` | `agent/api_request_hooks.py:177` |
| `pre_auxiliary_call` / `post_auxiliary_call` | `agent/auxiliary_hooks.py`: api-request shape + `aux_task`; never fire for the main loop |
| `transform_api_error_classification` | plugin-only |
| `on_session_start` | `conversation_loop.py:953`: session_id, model, platform |
| `on_session_end` | per turn, `turn_finalizer.py:928`: session_id, task_id, turn_id, completed, failed, interrupted, turn_exit_reason, model, platform. Also CLI shutdown (`cli_shutdown.py:206`) and TUI (`tui_gateway/session_lifecycle.py:525`) |
| `on_session_finalize` / `on_session_reset` / `on_session_delete` / `on_session_open` | `hermes_cli/lifecycle.py:101`; `gateway/run_shutdown_session_end.py:43`; `session_retention.py:53`; `gateway/session_open.py:88` |
| `on_skill_lifecycle` | `tools/skill_usage.py:490` |
| `subagent_start` | `agent/subagents/spawn.py:395`: parent_session_id, parent_turn_id, parent_subagent_id, child_session_id, child_subagent_id, child_role, child_goal |
| `subagent_stop` | `agent/subagents/results.py:382`: parent_session_id, parent_turn_id, child_session_id, child_role, child_summary, child_status, tool_call_history, duration_ms |
| `pre_gateway_dispatch` / `post_gateway_admission` | `gateway/run_inbound_hooks.py:145`, `run_inbound_consumer.py:24` |
| `agent_loop_stopped` | `gateway/run_agent_cache.py:581`, `tui_gateway/session_lifecycle.py:866`: session_key, platform, reason, invalidation_reason |
| `pre_approval_request` / `post_approval_response` | `approval/gate.py:1217,1221`, `prompt.py`, `smart.py`, `gateway_wait.py`: command, description, pattern_key, pattern_keys, session_key, surface; post adds choice, decided_by |
| `on_human_input_request` / `on_human_input_resolved` | `approval/human_input_hooks.py` |
| `on_session_prompt` / `on_session_prompt_settled` | `gateway/session_prompt_hooks.py` |
| `on_room_member_activity` | hosted rooms |
| `pre_transcription` | voice |
| `kanban_task_claimed` / `kanban_task_completed` / `kanban_task_blocked`, `on_kanban_worker_spawned` / `on_kanban_worker_exited` / `on_kanban_worker_stale_claim`, `on_kanban_task_updated`, `on_kanban_dispatch_tick` | kanban (out of scope) |
| `gateway_platform_event` | `gateway/run_adapters.py:1813` |
| `pre_command` | slash commands |
| `post_compaction` | `compaction_events.py:249`: session_id, old_session_id, kind, reason, before_tokens, after_tokens, messages_removed |
| `post_curator_run` | `agent/curator.py:712` |

- **`pre_compress` is not a hook event.** It exists only as the memory-provider method `on_pre_compress` (`memory_manager.py:749`). The compaction hook is `post_compaction`.
- **CLI:** `hermes hooks {list|test|revoke|doctor}`, with `test --for-tool`, `--payload-file`. The synthetic payloads `hooks test` sends (`hermes_cli/hooks.py:99-190`) are good fixture shapes. Output strings: `✓ allowed`, `✗ not allowlisted`, `⚠ script modified since approval…`, `parsed (Hermes wire shape): …`.

**Outbound webhooks** (`hooks.outbound`, `agent/outbound_webhooks.py`):
- Entry: `{url (http/https), events[], name, secret_env|secret, matcher, timeout 1..60 (default 10)}`.
- POST body: the shell payload + `delivery_id`, `timestamp`.
- Headers: `Content-Type`, `User-Agent: Hermes-Agent-Outbound-Webhook`, `X-Hermes-Event`, `X-Hermes-Delivery`, `X-Hermes-Signature-256: sha256=<hmac hex>`.
- Queue of 256, 2 attempts with 1 s backoff, no redirects, 4xx is final.

---

## 3. On-disk formats and hazards when sharing `~/.hermes` with a running Python hermes

| Artifact | Format | Hazard |
|---|---|---|
| `shell-hooks-allowlist.json` (+ `.lock`) | see 2i | Rust must take the same `flock`, write atomically, keep unknown keys, sort keys, mode 0600, and use `…Z` timestamps. The Go port never writes; if Rust writes, any mismatch breaks Python's consent. |
| `hook_outputs/<session>/<uuid32hex>.txt` | exclusive create, private perms, trailing `\n`, session id sanitized (`/` `\` `..` → `_`) | low |
| `.skills_prompt_snapshot.json` | version 5, `desc_limit`, `manifest` of `file_cache_version` digests | **Rust must not write this file** unless it matches byte for byte; Python trusts any manifest that matches. Reading it is optional. |
| `state.db sessions.system_prompt` | the full prompt bytes | Python restores the stored prompt only if `_stored_prompt_matches_runtime`, which checks the runtime-environment block and cwd. Rust must emit identical blocks, or the result is a rebuild (a cache miss, not corruption). |
| messages `active` / `compacted` flags; `compression_locks`; session compression columns | in-place compaction under the lease; rewind flags `active=0, compacted=0` | Rust must use the same lease row and the same CAS/watermark rules, or concurrent compaction corrupts the transcript (shared with the persistence vertical). |
| Rotation lineage | `end_reason='compression'`, `parent_session_id`, `model_config._branched_from/_delegate_from/_chat_adopted`, `created_source` | Read paths (tip, ancestor, lineage CTE) must honor the same exclusions. |
| Summary row | content starts with `SUMMARY_PREFIX` (legacy `[CONTEXT SUMMARY]:`); `_`-prefixed keys are not persisted | Detection is by content prefix and end marker (marker text UNVERIFIED, see top). |
| Steer row | `display_kind:"steer"` + marker | marker UNVERIFIED |
| Memory files | load-time snapshot used in the prompt | memory vertical |
| Hook payload `extra` | Python `default=str` repr of objects (e.g. `assistant_message`) | Rust cannot reproduce Python reprs; document as "string, unspecified". |

---

## 4. Delta vs the Go port

**Loop**
- Go runs every tool call concurrently (`/tmp/hermes-go-port/internal/agent/agent.go:524-541`). Upstream uses the segmented barrier / path-overlap planner with ≤8 workers and a 420 s batch deadline. **Port.**
- Go appends a steer as a plain user message and keeps looping even after a text answer (`agent.go:362-377`). Upstream wraps it in the marker, uses `display_kind:"steer"`, appends only at a tool tail, and hands a leftover steer back as the next user turn (dropped after Stop). Upstream also has `redirect`. **Port.**
- Go returns `ErrMaxTurns` when the budget runs out (`agent.go:248`). Upstream makes a summary grace call and supports `budget_warning_ratio` and `run_budget_seconds`. **Port.**
- Go caps compressions at 3 per run. Upstream uses `compression.max_attempts` (cap 10), with real-usage rearm and anti-thrash. **Port.**
- Auto-recovery cycles, empty-response guard, intent-ack continuation, stall guards: **port**.
- MoA, codex app-server, Nous rate guard / wire switching, fast mode, voice route: **skip** — out-of-scope providers or runtime.

**System prompt.** Go has identity + spaced tool guidance + context files + skills + memory + timestamp (`internal/prompt/prompt.go:62-91`). Missing in Go, all **port**:
- help guidance
- task-completion and parallel guidance
- steer channel note
- tool-use enforcement, Google guidance, execution guidance with their gates
- platform hints and `platform_hints` overrides
- active-profile line
- `Session ID` line and the lineage-root start date / "as of" second line
- the runtime-environment block, environment probe, `HERMES_ENVIRONMENT_HINT`
- dynamic context-file cap, `context_file_max_chars`, `context_file_read_timeout`, `AGENTS.override.md`, containment rules, threat scanning, heading-aware truncation marker, truncation warnings to chat
- `skills.auto_load`

Skip: Bot Mode and Bot Screen, kanban guidance, desktop HUD, plugin prompt sections (no Python plugins), Alibaba identity (port only if the alibaba provider is in scope). Coding posture (`agent.coding_context`): **port**, since it is a config-gated prompt feature.

**Nudges.** Go has `nudge_interval` only in its config doc (`docs/WIRE_FORMATS.md:70`). Upstream implements both nudges as the background review fork. **Port**, as it is the in-scope nudge mechanism; it depends on `auxiliary.background_review` routing.

**Compression.** Go has the legacy prompt only, with no session log or anchors (PARITY row 69).
- **Port:** sectioned prompt with system/user split; iterative update; `_SECTION_INSTRUCTIONS` for no-user sessions; epistemic and temporal rules; lean tail (verbatim user section, anchor index, session log, recovery footer); skill-prune markers; tool-pair sanitize; in-flight task re-append; media stripping; cooldown ladders, overload escalation, deterministic fallback; feasibility skip; per-model thresholds; `threshold_tokens`; real-usage anti-thrash; `in_place` commit; `/compress` manual options; `idle_compact_after_seconds`; `prepare_ahead`; proactive prune; `micro_compact` (opt-in).
- **Skip:** codex/Responses native compaction (provider out of scope), memory-provider `on_pre_compress` (memory plugins out), Relay compaction events (first-party telemetry).
- **Lineage** (Go row 108 "later"): **port** chain, tip, projection, ancestor prefix, lineage-wide columns. Note that new upstream sessions compact in place, so the lineage matters mainly for reading pre-existing rotated data and for the `in_place: false` path.

**Hooks.** Go supports 8 events, with `pre_compress` / `post_compress` listed as valid but not fired (`internal/hooks/config.go:18-31`).
- Upstream has 51 events. `pre_compress` / `post_compress` do not exist (it is `post_compaction`). Go should accept all 51 names and fire every event whose subsystem exists in Rust. **Port:** `on_tool_start`, `pre/post_api_request`, `api_request_error`, `pre/post_auxiliary_call`, `pre_verify`, `on_session_finalize/reset/delete/open`, `agent_loop_stopped`, `pre_gateway_dispatch`, `post_gateway_admission`, `pre/post_approval_request/response`, `on_human_input_*`, `on_session_prompt*`, `gateway_platform_event` (telegram/discord), `pre_command`, `post_compaction`, `on_skill_lifecycle`, `on_stream_*`, `on_interim_message`, `transform_*` (valid but no shell effect).
- **Skip firing** (still accept the names): kanban `*`, `post_curator_run`, `on_room_member_activity`, `pre_transcription` — their subsystems are out of scope.
- New parser behavior: `pre_llm_call` block, `pre_verify` continue, `on_tool_start` counts as a tool event for matchers, `profile` and `kanban_task_id` / `telemetry_schema_version` in `extra`, `HERMES_SAFE_MODE`, `hooks.output_spill`, dispatcher timeout semantics, gateway resync every 30 s, TTY consent prompt with allowlist write (Go never writes — see question 1). **Port.**
- `hooks.outbound` webhooks: **port**; small, config-shared, no Python dependency.

**Renamed / moved since the Go port:** `hermes_state_compression.py` → `persistence/sqlite/conversation/_store/compression.py`; the loop is split across `agent/turn_*.py`; the steer/interrupt mixin is `agent/interrupt_control.py`.

---

## 5. Tests

**Upstream `tests/agent/`** — counts from globs. Classification is by file name except where noted.

| Area | Files | Contract (translate to Rust) | Internal (do not translate) |
|---|---|---|---|
| Shell hooks / spill / CLI | 5 + `tests/hermes_cli/test_hooks_cli.py` + `tests/gateway/{test_shell_hook_resync,test_hook_consent_resync}.py` | `test_shell_hooks.py` (parse/matcher/aggregation), `test_shell_hooks_consent.py`, `test_shell_hooks_tree_kill.py`, `test_hook_output_spill.py`, `test_hooks_cli.py` (opened; mostly contract) | plugin-manager mocks within |
| Other hook events | `test_pre_llm_block_hook*.py` (2), `test_post_compaction_hook.py`, `test_subagent_stop_hook.py`, `test_verify_hooks.py`, `test_auxiliary_hooks.py`, `test_outbound_webhooks.py`, `test_first_chunk_at_hook.py`, `test_compression_boundary_hook.py`; `tests/gateway/{test_agent_loop_stopped_hook,test_session_open_hook,test_gateway_platform_event_hook,test_hooks}.py`; `tests/hermes_cli/{test_session_boundary_hooks,test_pre_command_hook}.py`; `tests/tools/test_approval_plugin_hooks.py` | payload and directive tests | dispatch/thread internals |
| Think scrubber | `test_think_scrubber.py` | all contract | — |
| Tool batching | `test_tool_batch_segmentation.py`, `test_local_tool_batches.py`, `test_image_generate_parallel.py`, `test_sequential_tool_interrupt.py` | segmentation contract | — |
| Prompt | `test_prompt_builder.py` (opened; contract), `test_system_prompt*.py` (3), `test_platform_hint_overrides.py`, `test_soul_*.py` (2), `test_context_file_sources.py`, `test_subdirectory_hints*.py` (2), `test_skills_index_format.py`, `test_skills_index_delta.py` | mostly contract | restore-path mocks |
| Steer / interrupt | `test_steer*.py` (7), `test_interrupt_*.py` (3), `test_concurrent_interrupt.py`, `test_cascading_interrupt.py` | steer row shape, leftover hand-back | thread/socket internals |
| Loop phases | about 30 `test_turn_*.py`, `test_iteration_budget_*.py` (2), `test_run_budget.py`, `test_max_iteration_handoff.py` | budget / exit behavior | most phase-wiring tests |
| Nudges / review | 15 `test_background_review*.py`, `test_skip_background_review.py` | triggers, budgets | fork internals |
| Compression | about 142 files matching `*compress*` / `*compact*` | e.g. `test_context_compressor*.py`, `_summary_roles`, `_task_heading`, `_temporal_anchoring`, `_stance_preservation`, `_zero_user_provenance`, `test_compression_config_defaults`, `_small_ctx_threshold_floor`, `_tail_threshold_share`, `test_per_model_compression_threshold`, `test_in_place_compaction`, `test_compress_focus`, `test_compaction_recovery_pointers`, `test_compressor_*`, `test_413_compression` | lease/fence/race/telemetry/codex/relay/native files (`*_commit_fence_race`, `*_attempt_ownership`, `*_worker_isolation`, `test_native_compaction*`, `test_relay_compaction*`, `test_codex_*`) |

**Persistence contract tests** (lineage), translate: `tests/contracts/conversation/{test_lineage,test_local_lineage_contract,test_lineage_*_parity,test_reference_lineage_roots,test_reset_lineage_contract,test_compaction_carried_tail_contract,test_held_compaction_contract}.py`, `tests/contracts/workers/test_worker_compression*_contract.py`, `tests/contracts/housekeeping/test_lineage_adoption.py`, `tests/contracts/authority/test_rename_compressed_lineage_contract.py`.

AGENTS.md says loop tests should assert shape invariants (role alternation, byte-stable system prompt) rather than snapshot prompt text.

**Go port, to translate:**
- `internal/agent/{agent,continuation,fallback,toolargs,toolargs_guard,turnhooks}_test.go`
- `internal/prompt/prompt_test.go`
- `internal/compress/compress_test.go` + embedded `prompts.json` (stale — re-dump)
- `internal/hooks/{hooks,lifecycle}_test.go` + `testdata/upstream.json`
- `internal/llm/think_test.go`
- `internal/skills/testdata/upstream.json` (3 skills-index variants)
- Dump script: `internal/hooks/testdata/dump_upstream.py`. It covers 14 command-split lines and `_evaluate_result` for `pre_tool_call` / `post_tool_call` only. Extend it to `pre_llm_call`, `pre_verify` and `on_tool_start`, and add a prompt/compressor string dump (summary template, `SUMMARY_PREFIX`, `_COMPRESSION_NOTE`, guidance constants).

---

## 6. External dependencies and protocols
- **Auxiliary LLM** for summaries and review: `auxiliary.compression.*` / `auxiliary.background_review.*`, using the main provider protocols (OpenAI chat / Anthropic Messages). One call per compaction; never set a `max_tokens` wire cap on the summary call (`context_compressor.py:752-754`).
- **Outbound webhook HTTP POST:** headers listed in 2i, HMAC-SHA256 over the raw body.
- **Hook subprocess:** stdin JSON, stdout JSON, exit code 2 blocks.
- **SQLite `state.db`:** schema owned by the persistence vertical (`compression_locks`, `sessions` columns, `messages.active/compacted`).

## 7. Open questions for the product owner
1. **Consent writes.** Should Rust show the TTY consent prompt and write `shell-hooks-allowlist.json` (needs flock parity with Python), or stay read-only like the Go port and rely on the opt-in flags?
2. **`compression.in_place` default true.** Should Rust ever implement the rotating path (`in_place: false`), or only read rotated lineages already in the database?
3. **Background review fork.** It costs about 30K tokens per event. Port it on by default as upstream does (`auxiliary.background_review.enabled: true`)?
4. **`skills.creation_nudge_interval`.** The code default is 10 but the example config says 15. Which default should Rust use?

### Critical files for implementation
- `/tmp/hermes-upstream/agent/conversation_loop.py` + `agent/turn_*.py` — the loop and its phases
- `/tmp/hermes-upstream/agent/system_prompt.py` + `agent/prompt_builder.py` — prompt tiers and text constants
- `/tmp/hermes-upstream/agent/context_compressor.py` + `agent/conversation_compression.py` — compression algorithm and commit
- `/tmp/hermes-upstream/agent/shell_hooks.py` + `hermes_cli/plugins.py:114-219` + `hermes_cli/plugins_dispatch.py` — hook events and wire semantics
- `/tmp/hermes-upstream/persistence/sqlite/conversation/_store/{compression,messages,sessions,session_list}.py` — lineage, tip, ancestor messages, in-place archive