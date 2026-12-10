I've built the inventory for the gateway core + Telegram + Discord vertical, but it isn't a complete feature-by-feature audit. I was asked to wrap up early, so I read the main parts of the 6,671-line Telegram adapter and the 7,054-line Discord adapter, not every line. Anything I didn't read is marked UNVERIFIED. Paths are under `/tmp/hermes-upstream` (U) and `/tmp/hermes-go-port` (G).

## Summary
- **Upstream has grown far past the Go port's picture.** The Go port has one `internal/gateway` core of about 300 lines. Upstream's `gateway/` has about 350 files, and the Telegram and Discord adapters are about 7,000 lines each, split into roughly 80 helper modules.
- **Three things block a full port:**
  - **Discord voice channels.** Spoken replies need text-to-speech (TTS), which is out of scope. Listening needs native libopus, ffmpeg, NaCl and DAVE end-to-end decryption.
  - **The whole `/voice` reply mode** depends on TTS.
  - **Prompt and button wording.** Almost every user-visible string comes from `t("…")` lookups in `locales/en.yaml`, which is **not in the sparse checkout** (U `agent/i18n.py:72-87`). Exact prompt and button text is UNVERIFIED until that file is pulled.
- **Sharing `~/.hermes` with a running Python gateway is risky.** The token locks, the pairing file lock and the delivery-ledger table must be honored byte-for-byte, or two bots will poll the same token (Telegram answers with 409 conflicts) and replies can be delivered twice.

## 1. Upstream entry points
| Area | Location |
|---|---|
| Gateway map and invariants (two message guards, streaming contract, profile scope) | U `gateway/AGENTS.md` |
| Runner facade; phases | `gateway/run.py`; `run_startup.py`, `run_adapters.py`, `run_inbound.py`, `run_busy.py`, `run_turn*.py`, `run_shutdown.py` |
| Config model | `gateway/config.py:434-937` (HomeChannel, PlatformConfig, StreamingConfig, GatewayConfig); YAML bridging `gateway/config_loader.py:94-255`; env overrides `gateway/config_env.py:369` |
| Session key and routing index | `gateway/session.py:71-160` (SessionSource), `:499-640` (SessionEntry), `:752-797` (`build_session_key`); persistence `gateway/session_persistence.py` |
| Authorization and pairing | `gateway/authz_mixin.py:866-1000`; `gateway/pairing.py`; unauthorized-DM copy `gateway/run_inbound_unauthorized.py` |
| Delivery ledger | `gateway/delivery_ledger.py`; SQL `persistence/sqlite/gateway/_delivery_ledger.py`; constants `persistence/authority/coordination.py:116-127` |
| Process model, pid/status files, token locks | `gateway/status.py` (`write_pid_file:1035`, `write_runtime_status:1146`, `acquire_scoped_lock:1479`) |
| CLI | `hermes_cli/subcommands/gateway.py:64-262`; `hermes_cli/subcommands/pairing.py` |
| Base adapter | `gateway/platforms/base.py` (pending-message guard :1848, `handle_message:3836`, `truncate_message:4620`, `extract_media:3138`); `base_chunking.py`; `base_exec_approval.py` |
| Approvals | `approval/gate.py:129-264`; `approval/gateway_wait.py:169`; text prompt `gateway/run_turn_runner_approval_text.py` |
| Streaming | `gateway/stream_consumer.py` (+ `_transport/_fallback/_ceiling/_redact/_think/_fences`) |
| Voice-note speech-to-text (STT) | `gateway/run_inbound_transcription.py` → `speech.transcription.transcriber` (**not in checkout**) |
| Slash commands | registry `hermes_cli/commands.py:85-375`; handlers in `gateway/slash_commands*.py`; `/sethome` at `gateway/slash_commands.py:746` |
| Telegram | `plugins/platforms/telegram/adapter.py` (6,671 lines) + 60 modules (`update_admission.py`, `telegram_markdown.py`, `telegram_split.py`, `telegram_chunking.py`, `standalone.py`, `gateway_env.py`, …) |
| Discord | `plugins/platforms/discord/adapter.py` (7,054 lines) + `adapter_command_sync.py`, `adapter_exec_approval_view.py`, `recovery.py`, `adapter_opus.py`, `voice_mixer.py`, `gateway_env.py`, … |

**How they connect:** an adapter receives an event, canonicalizes the identity, applies the base guard (`_pending_messages` when the session is active), then the runner's guard (bypass for `/stop /new /queue /status /approve /deny`), then authorization, then the session key, then the turn. Replies go through the stream consumer for edits/drafts and through the ledger before the final `send`.

## 2. Feature checklist
**Process model**
- **Subcommands:** `hermes gateway run|start|stop|restart|status|install|uninstall|list|setup|ensure|attach|service-status|tickets|migrate-legacy`.
  - `run` takes `-v/-q/--replace/--force/--no-supervise/--external-supervisor`; `stop` and `restart` take `--all/-y`.
  - Defined at U `subcommands/gateway.py:71-262`.
- **Service names:** systemd `hermes-gateway[-<profile>].service`; launchd `ai.hermes.gateway[-<profile>]` at `~/Library/LaunchAgents/…plist` (U `gateway_launchd.py:34`, `bundle_migration/services.py:357,372`).
- **Files in `<home>`:**
  - `gateway.pid` is JSON: `{pid, kind:"hermes-gateway", argv, start_time, hermes_home, pidns}` (`status.py:767-775`).
  - `gateway.lock` sits next to it.
  - `gateway_state.json` = pid record + `gateway_state` ("starting"/"running"/"degraded"…), `exit_reason`, `restart_requested`, `active_agents`, `platforms{}`, `session_store`, `updated_at` (ISO UTC), `code_sha`, `code_version` (`:804-811`). It is treated as stale after 120 s (`:1203`).
  - Takeover markers `.gateway-takeover.json` and `.gateway-planned-stop.json`, TTL 60 s (`:1546-1549`).
- **Token locks:**
  - Path: `$HERMES_GATEWAY_LOCK_DIR`, else `$XDG_STATE_HOME/hermes/gateway-locks` (absolute paths only), else `~/.local/state/hermes/gateway-locks` (`:320-337`).
  - File: `<scope>-<sha256(token)[:16]>.lock`, scopes `telegram-bot-token` / `discord-bot-token` (`:453-458`; telegram adapter `:2952`, discord `:1421`).
  - Content: `{…pid record, scope, identity_hash, metadata, updated_at, profile?}`, created with O_EXCL; a stale lock is renamed to `.stale` before takeover (`:1484-1540`).
- **Gateway config defaults** (`hermes_cli/config_defaults.py:2051-2194`):

  | Key | Default |
  |---|---|
  | `delivery_ledger` | true |
  | `platform_connect_timeout` | 30 (env `HERMES_GATEWAY_PLATFORM_CONNECT_TIMEOUT`) |
  | `signal_interrupt_grace_timeout` | 1 |
  | `loop_watchdog` | true (30 / 10 / 3) |
  | `allow_all_users` | false |
  | `bot_loop_guard` | `{enabled true, max_events 20, window_seconds 300, cooldown_seconds 600, max_hops 4}` |
  | `write_sessions_json` | true |
  | `multiplex_profiles` | true |
  | `restart_loop_guard` | `{3, 60, 300}` |
  | `respawn_storm` | `{5, 120}` |
  | `message_timestamps.enabled` | false |
  | `max_inbound_media_bytes` | 134217728 |
  | `trust_env` | true |
  | `strict` | false |
  | `media_delivery_allow_dirs` | [] |
  | `trust_recent_files` | true / 600 s |

- **Top-level keys read by GatewayConfig**, with defaults (`gateway/config.py:694-720`):
  - `reset_triggers` ["/new","/reset"]; `group_sessions_per_user` true; `thread_sessions_per_user` false.
  - `unauthorized_dm_behavior` "pair", one of pair / ignore / decline; decline text default `"Hi! I'm a personal assistant and can only chat with my owner, so I can't help you directly. Sorry!"` (`:166-170`).
  - `session_store_max_age_days` 90; `max_concurrent_sessions`; `quick_commands`; `filter_silence_narration` true.
  - `on_all_adapters_down` "exit" (env `GATEWAY_ON_ALL_ADAPTERS_DOWN`).
  - Each key may also be nested as `gateway.<key>` (`config_loader.py:94-145`).
  - A legacy `<home>/gateway.json` is the base layer (`config_loader.py:26-41`).
  - The idle/daily `session_reset` setting is retired; upstream only warns about it (`run_startup.py:981`).

**Sessions, queueing, interrupts**
- **Session key:** `agent:main[:…]` — `<ns>:<platform>:<chat_type>[:<chat_id>]` + DM: `[:user][:thread]`, groups: `[:thread][:user]` (`session.py:752-797`).
  - The namespace is `agent:main` for the default profile, `agent:<profile>` otherwise, `agent:main~` for a profile literally named "main" (`:704-713`).
  - Groups add the user unless inside a thread (threads are shared unless `thread_sessions_per_user`).
  - In shared group sessions, input is labelled `[Name] text` (`:683-700`).
- **Routing index:** primary copy in the `state.db` table `gateway_routing(scope, session_key, entry_json, updated_at)` (`_schema_ddl.py:375`), mirrored to `<home>/sessions/sessions.json`. The `entry_json` schema is `SessionEntry.to_dict` (`session.py:575-615`).
- **Busy behavior:** `display.busy_input_mode` "interrupt" | "queue" | "steer" (`config_defaults.py:815`).
  - "interrupt" is demoted to "queue" while subagents or compression are running (`run_busy.py:860-908`).
  - The busy acknowledgement is rate-limited to one per 30 s (`:1174`).
- **Commands that work mid-run:** `/stop` (interrupt plus stop background subagents and processes), `/new` `/reset`, `/queue`, `/steer`, `/status`, `/approve`, `/deny`, `/busy`, `/mute [30m|2h|1d]`, `/start`, `/sethome`, `/restart`, `/help` (registry `commands.py:85-310`, with `busy_policy`). These must bypass both guards (`AGENTS.md`).

**Approvals in chat**
- Typed answers: `/approve [session|always|all]`, `/deny [all] [reason]`, resolved FIFO or by `request_id` (`approval/gate.py:151-198`).
- The card starts Deny-only until it shows the whole command (`:201-238`).
- Timeout `approvals.timeout` 300; `discord_prompt_timeout` 300, clamped to at least 30; `approvers` ["*"]; `approvers_only` false; `destructive_slash_confirm` true (`config_defaults.py:1632-1667`).
- English source strings: header `"Hermes wants to run a command that needs your OK"`; label `"Why it was flagged"`; timeout text `"⌛ Approval timed out after {window} — the command was NOT run. …"` (`base_exec_approval.py:25-31`).
- Telegram cards use HTML; buttons are `ea:{once|session|always|deny}:{id}` laid out two per row (`telegram/adapter.py:3862-3880`).
- Slash confirmations: `sc:{once|always|cancel}:{id}`. Clarify: `cl:{id}:{idx|other|t{idx}|go}`. Model picker: `mp:`/`cp:`. Update prompt: `update_prompt:y|n:{id}`.
- Discord uses a view with Allow Once / Allow Session / Always Allow / Deny buttons (`adapter_exec_approval_view.py`).

**DM pairing** (`gateway/pairing.py`)
- Codes: 8 characters from `ABCDEFGHJKLMNPQRSTUVWXYZ23456789`.
- TTL 3600 s; rate limit 600 s per user; at most 3 pending per platform; 5 failures cause a 3600 s lockout; decline dedupe 24 h (`:28-36`).
- Storage directory: `<home>/platforms/pairing`, or legacy `<home>/pairing` if that directory has content (`hermes_constants.py:711`).
- Files (mode 0600, atomic writes):
  - `{platform}-pending.json` = `{<16-hex id>: {hash: sha256(salt+CODE), salt: hex16, user_id, user_name, created_at}}`
  - `{platform}-approved.json` = `{user_id: {user_name, approved_at}}`
  - `_rate_limits.json` = keys `"{p}:{uid}"`, `"_failures:{p}"`, `"_lockout:{p}"`
  - `_declined.json`
  - `.lock`, taken with non-blocking exclusive `flock`, 10 s timeout (`auth.py:576,640`).
- Approving a code also writes the user into `TELEGRAM_ALLOWED_USERS` / `DISCORD_ALLOWED_USERS` in `.env` when that allowlist is configured (`:142-155`).
- `hermes pairing list|approve <platform> <request-id|code>|revoke <platform> <user_id>|clear-pending`. The approve command printed to the user is `hermes [-p prof ]pairing approve {platform} {code}` (`run_inbound_unauthorized.py:39-45`).
- Default behavior becomes "ignore" whenever any allowlist is configured (`authz_mixin.py:952-1000`).

**Allowed users**
- Check order (`authz_mixin.py:866-950`): `{PLATFORM}_ALLOW_ALL_USERS`, then Discord role authorization, then the pairing store, then `{PLATFORM}_ALLOWED_USERS` ∪ group lists ∪ `GATEWAY_ALLOWED_USERS` ("*" = everyone), then `GATEWAY_ALLOW_ALL_USERS`, else deny.
- Telegram extras: `TELEGRAM_ALLOW_BOTS`, `TELEGRAM_GROUP_ALLOWED_CHATS` (`telegram/gateway_env.py:23-29`).

**Home channel**
- `/sethome` saves `platforms.<p>.home_channel = {platform, chat_id, name, thread_id?, user_id?, scope_id?}` to config.yaml.
- It also writes legacy env values (`<P>_HOME_CHANNEL` and a thread variable).
- Reply: `t("gateway.set_home.success")` (`slash_commands.py:746-787`; `config.py:434-470`).
- Env: `TELEGRAM_HOME_CHANNEL[_NAME]`, `DISCORD_HOME_CHANNEL[_NAME]`. Discord channel links are normalized to IDs (`config.py:421-431`).

**Streaming** (`config_defaults.py:2198-2210`, `config.py:596-650`)
- `streaming.enabled` false; `transport` auto | draft | edit | off; `edit_interval` 0.8; `buffer_threshold` 24; `cursor` " ▉"; `fresh_final_after_seconds` 0.
- Per-platform overrides: `display.platforms.telegram.streaming` true, `display.platforms.discord.streaming` false. An override can only narrow the global switch.
- Telegram uses `sendMessageDraft` in private chats (Bot API 9.5); everywhere else it edits in place.
- After 3 flood strikes, edits are disabled (`stream_consumer.py:114`).

**Voice notes (STT)**
- Config: `stt.enabled` true; `echo_transcripts` true (echoed as `🎙️ "…"`); `language` "en".
- Providers: local (faster-whisper) | groq | openai | mistral | elevenlabs | deepinfra | xai, with per-provider models (`config_defaults.py:1138-1194`).
- Transcribed note format: `"<transcript>"\n[User sent audio: <path>]`.
- Failure note: `[voice message could not be transcribed automatically; the audio is available at: …]`.
- Empty transcript produces a sentinel note (`run_inbound_transcription.py:212-373`).
- If the configured provider fails, it falls back to local STT.
- STT does not depend on media generation, but the `speech/` package is missing from the checkout.

**Telegram**
- **Transport:** long polling by default.
  - Webhook mode when `TELEGRAM_WEBHOOK_URL` is set; `TELEGRAM_WEBHOOK_SECRET` is then **required** or the adapter refuses to start (`adapter.py:2873-2901`).
  - `TELEGRAM_WEBHOOK_PORT` 8443; `TELEGRAM_WEBHOOK_HOST` defaults to all interfaces; the path comes from the URL, else `/telegram`.
  - Polling calls `deleteWebhook` first; `allowed_updates` = all types; `extra.drop_pending_on_cold_boot` false.
- **Deduplication:** `<home>/telegram_update_receipts_<bot_id>.json` = `{"update_ids": {id: ts}}`, TTL 24 h, at most 4096 kept (`update_admission.py:30-110`). Up to 32 updates run concurrently, FIFO within a chat.
- **Limits:** 4096 UTF-16 units per message; `MAX_SPLIT_MESSAGES` 8, beyond which the reply goes out as a `.md` file (≤45 MiB); captions 1024; downloads 20 MB (2 GB with a local Bot API) (`adapter.py:419-440`, `telegram_split.py:16`).
- **Splitting:** markdown-aware, closes and reopens code fences, repeats table headers, appends ` (i/N)` (`base_chunking.py`).
- **Formatting:** MarkdownV2 via `to_markdown_v2`; on a parse error it resends as plain text (`:3223-3232`). Rich messages (Bot API 10.1) are opt-in via `extra.rich_messages` false.
- **Media out:** images → `sendPhoto`; mp4/mov/… → `sendVideo`; ogg/opus with `[[audio_as_voice]]` → `sendVoice`; mp3/m4a → `sendAudio`; anything else → `sendDocument`; `[[as_document]]` forces a document (`standalone.py:24-29,176-182`).
- **Media in:** cached under `<home>/cache/{images,audio,videos,documents}`. Albums are debounced 0.8 s / 1.5 s; text bursts 0.18–2.0 s (`adapter.py:452-458`).
- **Topics:** thread "1" (General) omits `message_thread_id`; on "thread not found" it retries without the thread.
- **Command menu:** `set_my_commands` for the Default, AllPrivateChats and AllGroupChats scopes; cap `platforms.telegram.extra.command_menu.max_commands` (`commands_platforms.py:103-149`).
- **Other config:**
  - Mention gating: `require_mention` false (env `TELEGRAM_REQUIRE_MENTION`).
  - `reactions` false; `allowed_chats`; `channel_prompts`; `reply_to_mode` first (env `TELEGRAM_REPLY_TO_MODE`).
  - `TELEGRAM_FALLBACK_IPS`, `TELEGRAM_PROXY`, `HERMES_TELEGRAM_*` timeouts (`telegram_network.py:94-102`), `HERMES_TELEGRAM_NOTIFICATIONS`.

**Discord**
- **Intents:** default + message_content, dm_messages, guild_messages, voice_states; `members` only when allowlists need usernames resolved (`adapter.py:1426-1435`).
- **Limits:** 2000 characters; split cap 8. Allowed mentions default to deny @everyone and roles (`:617-645`).
- **Slash commands:**
  - 28 native commands (`:101-178`), then registry and plugin commands, plus one `/skill` with autocomplete; capped at 100.
  - Sync policy env `DISCORD_COMMAND_SYNC_POLICY`: safe | bulk | off.
  - Safe mode diffs against the stored registry, waits 4.5 s between mutations, and keeps state in `<home>/gateway/discord_command_sync_state.json` (`:85-93,2160-2392`; `adapter_command_sync.py`).
  - `DISCORD_HIDE_SLASH_COMMANDS` hides them from non-admins.
- **Threads:** `auto_thread` true. Threads the bot joined persist in `<home>/discord_threads.json`. `/thread name message auto_archive_duration=1440`.
- **Config** (`config_defaults.py:1485-1563`): `require_mention` true, `free_response_channels`, `allowed_channels`, `ignored_channels`, `no_thread_channels`, `history_backfill` 50, `missed_message_backfill` (`<home>/gateway/discord_message_recovery.db`, `recovery.py`), `reactions` 👀/✅/❌, websocket liveness 15/2/60/30/14400, `max_attachment_bytes` 32 MiB.
- **Env:** `DISCORD_ALLOWED_ROLES`, `DISCORD_PROXY`, `DISCORD_ALLOW_MENTION_*`, plus the gate keys at `:556-560`.
- **Voice:** `/voice join|channel|leave|on|tts|off|status`.
  - Inactivity timeout 300 s; playback timeout 120 s; optional `voice_fx` mixer.
  - Requires libopus, ffmpeg, aead_xchacha20_poly1305 (NaCl) and DAVE (`davey`) (`:659-1170,951-1013`; `adapter_opus.py`).

## 3. On-disk formats and hazards when sharing `~/.hermes` with a running Python gateway
- **Must interoperate:**
  - Pairing files plus the `flock` on `<dir>/.lock`.
  - `config.yaml` `platforms.<p>.home_channel`, written atomically.
  - `.env` allowlist rewrites.
  - The scoped token locks. If you skip these, both processes call `getUpdates` and get 409s, or Discord delivers duplicate messages.
  - `gateway.pid`, `gateway.lock` and `gateway_state.json`. The Python CLI reads these for `gateway status`, and `kind` must be `"hermes-gateway"`.
  - Telegram receipt JSON.
  - `delivery_obligations` in `state.db`:
    - Columns: `obligation_id` PK = `sha256(f"{session_key}|{message_ref}|{content}")[:24]`, `session_key`, `platform`, `chat_id`, `thread_id`, `content`, `state` (pending / attempting / delivered / failed / abandoned), `attempts`, `created_at`, `updated_at`, `owner_pid`, `owner_started_at`, `last_error`, `adapter_profile`.
    - Max 3 attempts; stale after 24 h; retention 7 d; at most 500 rows; retry backoff 30/120 s; flood errors recorded as `flood_control:<s>`, waits capped at 900 s.
    - Recovery markers start with `♻️ Recovered reply — …` (`delivery_ledger.py:32-68`; `_delivery_ledger.py:33-110`).
  - `gateway_routing` plus `sessions.json`.
- **Hazards:**
  - Python's dead-owner sweep uses `get_process_start_time`, whose fingerprint format is UNVERIFIED. If a Rust process writes owner stamps Python can't validate, Python may claim and redeliver Rust's rows.
  - Session keys must stay byte-identical to share history.
  - The Go port sidestepped all of this by using its own `hermes-go/state.db` and leaving these tables alone (G `docs/WIRE_FORMATS.md:111-115`).

## 4. Delta vs the Go port
- **Config keys:** Go invented `gateway.allowed_chats`, `gateway.telegram.token`, `gateway.telegram.api_base`, `discord.allowed_chats` (G `cmd/hermes-go/gateway.go:109-147`). Upstream uses env/`platforms.<p>.token`, `telegram.allowed_chats` (group chats only), `extra.base_url`. **Port upstream's keys.**
- **Approvals:** Go uses a typed `[o]nce/[s]ession/[d]eny` menu (G `internal/gateway/approval.go`). Upstream uses `/approve` and `/deny` plus buttons, has an `always` tier, and times out after 300 s. **Port.**
- **Upstream features beyond the Go port's picture — all verdict "port" unless noted:**
  - Pairing including `decline` mode and request IDs.
  - Delivery ledger in `state.db`.
  - Token locks.
  - Busy modes (interrupt / queue / steer).
  - `/mute`, `/queue`, `/steer`.
  - Streaming drafts and edits.
  - Telegram webhook mode, receipts, MarkdownV2, file hand-off past 8 chunks.
  - Discord safe command sync, auto-threads, missed-message backfill, websocket liveness probe.
  - Text batching.
  - STT echo.
- **Skip, with reasons:**
  - Multiplex profiles / `profile_routes`, relay, hosted rooms: these belong to other platforms or Desktop and are not in the row.
  - Rich messages (Bot API 10.1): opt-in, default off — port later, or let the product owner decide.
  - Telegram DoH fallback IPs: port only if wanted.
  - Lazy pip install (`check_discord_requirements`): Python-only.
  - `voice_fx` mixer: depends on TTS.
- **"Rooms":** the brief asks about rooms. In upstream these are hosted rooms (`gateway/hosted_room*.py`) tied to the Desktop/relay surface. Recommended: **skip** as outside the Telegram/Discord rows. This needs product-owner confirmation.

## 5. Tests
- **Upstream `tests/gateway`:**
  - `test_telegram_*` ×123, `test_discord_*` ×63.
  - Core: `test_pairing*` ×3, `test_delivery_ledger*` ×5, `test_stream_*` ×24, `test_busy_*` ×24, `test_stop_*` ×8, `test_stt_*` ×4, `test_unauthorized_*` ×2, `test_sethome_synthetic_thread`, `test_approve_deny_commands`, `test_config*` ×8, `test_status*` ×11, `test_session_store*` ×7, `test_routing_*` ×2, `test_voice_*` ×5.
  - Contract tests: `tests/contracts/authority/test_delivery_ledger_contract.py`, `tests/gateway/test_stream_final_contract.py`.
  - Golden fixtures: `tests/conformance/vectors/telegram.json` (MarkdownV2 input → expected output; about 40 vectors) and `discord.json`, generated by `scripts/generate_conformance_vectors.py` (not in checkout).
- **Classification heuristic (per-file sorting not done):**
  - **Contract:** formats and observable behavior — pairing, ledger, format/split/chunk, approval buttons, slash commands, reply mode, webhook secret, command scopes, conformance vectors.
  - **Internal:** PTB/discord.py lifecycle and mocks — closewait, pool, init deadline, lazy install, polling stall watchdogs.
- **Go port:** `internal/gateway/{core_test,approval_test}.go`, `internal/telegram/telegram_test.go`, `internal/discord/{adapter_test,gateway_test,testhelpers_test}.go`, `cmd/hermes-go/gateway_test.go`. There are no testdata fixtures. The approval tests pin the non-upstream menu, so **rewrite them**.

## 6. External APIs and protocols
- **Telegram Bot API** `https://api.telegram.org/bot<token>/<method>` — `getUpdates`, `deleteWebhook`, `setWebhook` (header `X-Telegram-Bot-Api-Secret-Token`), `sendMessage` (`parse_mode=MarkdownV2`, `message_thread_id`, `reply_parameters`), `editMessageText`, `sendMessageDraft`, `sendPhoto`/`Video`/`Voice`/`Audio`/`Document`, `getFile`, `sendChatAction`, `answerCallbackQuery`, `setMyCommands`, `setMessageReaction`, `getMe`, `getWebhookInfo`; 429 responses carry `retry_after`.
- **Discord** Gateway v10 (HELLO / IDENTIFY / heartbeat / RESUME; intents 1, 512, 4096, 32768, plus GUILD_VOICE_STATES 128 and GUILD_MEMBERS 2 when needed) and REST v10 (messages, threads, reactions, `applications/{id}/commands`, interaction callbacks with defer / ephemeral, components). Voice gateway plus UDP RTP (xchacha20 + DAVE).
- **STT HTTP APIs** for groq / openai / mistral / elevenlabs / deepinfra / xai — UNVERIFIED, because `speech/` is absent.
- **ffmpeg** for audio transcoding.

## 7. Open questions for the product owner
1. Discord voice channels and `/voice tts` need TTS, which is out of scope. Should they be dropped, or should TTS be brought in?
2. Which STT backends to support: local faster-whisper (a native model) or only the cloud providers? This also needs the `speech/` sources pulled into the checkout.
3. Should hermes-rs share `state.db`, `gateway_routing` and the delivery ledger with Python hermes (full interop), or keep a separate database as the Go port does?
4. Rooms: confirm they are out of this vertical.
5. Should the locale catalog `locales/en.yaml` be vendored for exact strings?

### Critical Files for Implementation
- `/tmp/hermes-upstream/gateway/platforms/base.py` — base adapter: message guard, chunking, media directives, approval cards
- `/tmp/hermes-upstream/gateway/session.py` — session key, SessionSource/SessionEntry wire formats
- `/tmp/hermes-upstream/gateway/pairing.py` — pairing store format and rules
- `/tmp/hermes-upstream/plugins/platforms/telegram/adapter.py` — Telegram transport, send/split, approval buttons
- `/tmp/hermes-upstream/plugins/platforms/discord/adapter.py` — Discord intents, slash commands, threads, voice