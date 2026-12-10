# Speech-to-text, session_rules marker strings and locales in upstream hermes-agent @ b071c23b

## Summary
- **Unknown `stt.provider` values (e.g. `transcribe_cpp`).** Python hermes accepts the value and never validates it, either at config time or when the provider is resolved. At transcription time it fails with an error envelope (`error_type: "provider_not_registered"`). It does not crash. In the gateway, the failure is then retried with an already-installed local backend (faster-whisper or a whisper CLI).
  - **Compatible way to add a new provider:** declare it as a command provider, `stt.providers.transcribe_cpp: {type: command, command: "..."}`. Python then dispatches to it natively.
- **session_rules:** all the requested strings live in `session_rules/turns.py`. `agent/context_compressor.py` and `agent/prompt_builder.py` re-export them.
- **i18n:** files are flat or nested YAML that get flattened to dotted keys. Lookup order is plugin packs > user overlay > bundled `<lang>`, then the same chain for `en`, then the bare key. Language comes from `lang=` > `HERMES_LANGUAGE` > `display.language` (default `"en"`).
- **Methods I couldn't use:** I had no shell, so byte sizes of the locale files are UNVERIFIED. Line counts below come from the read tool's "of N" output.

## 1. Upstream entry points
| What | path:line |
|---|---|
| Public STT API `transcribe_audio(file_path, model=None, source=None)` | `speech/transcription/transcriber.py:550` |
| Passive local fallback `transcribe_audio_local_fallback` | `transcriber.py:577` |
| Provider resolution `_get_provider` | `transcriber.py:240-268` |
| Explicit pass-through `_resolve_explicit_provider` | `transcriber.py:227-237` |
| Dispatcher `_route_stt_provider` (built-in > command > plugin > error) | `transcriber.py:500-523` |
| Unknown-name error `_no_provider_error` | `transcriber.py:526-547` |
| Constants, defaults, catalogs, builtin sets | `speech/transcription/settings.py:15-66` |
| Cloud backends | `speech/transcription/cloud.py` |
| faster-whisper and `local_command` | `speech/transcription/local.py` |
| ffmpeg and silk handling | `speech/transcription/audio.py` |
| Oversize splitting | `speech/transcription/chunking.py` |
| Managed whisper.cpp | `speech/transcription/whisper_cpp.py` |
| Live streaming STT | `speech/transcription/streaming.py:506-543` |
| Desktop warm-up | `speech/transcription/lease.py:31` |
| Command and plugin providers, `pre_transcription` hook | `speech/transcription/command.py` |
| Shared TTS/STT shell runner | `speech/command_provider.py` |
| Plugin registry | `agent/transcription_registry.py` |
| Gateway inbound STT | `gateway/run_inbound_transcription.py:157` (`_enrich_message_with_transcription`), `:349` (`transcribe_one_clip`) |
| CLI/TUI voice mode | `speech/voice/mode.py:957` (`transcribe_recording`, `source="voice_mode"`) |
| Web API | `hermes_cli/web_routers/audio.py:89` `POST /api/audio/transcribe`; `:492` `POST /api/audio/stt-lease`; `:527` WS `/api/audio/transcribe-stream`; `:152` `GET /api/audio/voice-config` |
| Other callers | Discord adapter `plugins/platforms/discord/adapter.py:3813`; wake word `speech/wake_word/listener.py:306` |
| i18n | `agent/i18n.py:228` `t()`; `agent/i18n_layers.py`; `agent/i18n_languages.py` |

## 2. Feature checklist

### 2a. STT config keys and defaults (`hermes_cli/config_defaults.py:1138-1194`)
**Top-level `stt.*`:**
- `stt.enabled`: `True`
- `stt.echo_transcripts`: `True`
- `stt.provider`: **not seeded.** A missing key means autodetect.
- `stt.language`: `"en"`
- `stt.streaming`: `False`
- `stt.cloud_trim_silence`: `True`
- `stt.cloud_trim_threshold_db`: `-40`
- `stt.cloud_trim_keep_ms`: `300`
- `stt.prompt`: unseeded. Read at `transcriber.py:478`.

**`stt.local`:**
- `model: "base"`, `language: ""`, `initial_prompt: ""`
- `vad: True`, `vad_min_silence_ms: 500`
- `no_speech_prob_threshold: 0.6`, `logprob_threshold: -1.0`
- `unload_after_idle_seconds: 0`
- Unseeded keys that are still read: `device` and `compute_type`, both default `"auto"` (`transcriber.py:351-352`).

**Per-provider sections:**

| Section | Keys and defaults |
|---|---|
| `stt.groq` | `model: "whisper-large-v3-turbo"`, `language: ""` |
| `stt.openai` | `model: "whisper-1"`, `streaming_model: "gpt-live-transcribe"`, `language: ""`, `timeout: 60`, `max_retries: 1`; unseeded `api_key`, `base_url` |
| `stt.mistral` | `model: "voxtral-mini-latest"`, `language: ""` |
| `stt.xai` | `model: ""`, `language: ""`; unseeded `base_url`, `format` (default true when a language is set), `diarize` (false) |
| `stt.elevenlabs` | `model_id: "scribe_v2"`, `language_code: ""`, `tag_audio_events: False`, `diarize: False`; unseeded `base_url` |
| `stt.deepinfra` | `model: ""` (taken from the live catalog), optional `base_url` |

**Command providers, `stt.providers.<name>`** (`command.py:44-48`, `:93-140`). The legacy `stt.<name>` form is accepted for non-built-in names.
- `type: command` (optional), `command` (required)
- `timeout` / `timeout_seconds`: 300
- `format` / `output_format`: `txt`; one of txt, json, srt, vtt
- `language`: `en`
- `model`
- `normalize`: false (true transcodes to 16 kHz mono m4a first)
- `env_passthrough`: list
- Placeholders: `{input_path} {output_path} {output_dir} {format} {language} {model}`
- Output: the output file if non-empty, else stdout.

**Gateway flat aliases** (`gateway/config.py:847-849`, `:899-900`): `stt_enabled` and `stt_echo_transcripts` at the top level take precedence over `stt.enabled` and `stt.echo_transcripts`.

**Voice keys** (`hermes_cli/config_defaults_voice.py`):
- `voice.voice_chat_mode: "chained"` (chained = STT → turn → TTS)
- `record_key: "ctrl+b"`, `submit_mode: "direct"`, `max_recording_seconds: 120`
- `auto_tts: False`, `auto_tts_mode: "all"`, `client_direct: True`
- `silence_threshold: 200`, `silence_duration: 3.0`
- `barge_in: True` and related keys
- `stop_phrases: ["stop"]`

**Migration 13→14:** a legacy flat `stt.model` moves into the provider's section (`config_migrations.py:277-307`).

### 2b. Providers and selection order
- **Built-ins:** `local`, `local_command`, `groq`, `openai`, `mistral`, `xai`, `elevenlabs`, `deepinfra` (`settings.py:62-63`). Cloud = all built-ins minus the two local ones (`:65`).
- **Default:** `DEFAULT_PROVIDER="local"` (`settings.py:15`).
- **Aliases:** `nous` maps to `openai` routed through the managed gateway (`transcriber.py:248`).
- **Raw `local` still autodetects:** a raw `local` with no raw selection is treated as not explicit, so autodetect still runs (`:250-258`).
- **Autodetect order:** local faster-whisper > local_command > groq > openai > mistral > xai > elevenlabs > deepinfra (`transcriber.py:194-212`, `:263-268`).
- **Explicit selection does not fall back silently.** A missing key logs a warning and returns `"none"`.

### 2c. Cloud providers
| Provider | Endpoint | Env / auth | Models |
|---|---|---|---|
| groq | `GROQ_BASE_URL` default `https://api.groq.com/openai/v1`, via the OpenAI SDK `audio.transcriptions.create`, `response_format=text` | `GROQ_API_KEY`; model default from `STT_GROQ_MODEL` | whisper-large-v3-turbo, whisper-large-v3 |
| openai | `STT_OPENAI_BASE_URL` default `https://api.openai.com/v1`. `response_format` is `text` for whisper-1, else `json`. `gpt-transcribe` uses `extra_body.languages` | `stt.openai.api_key` > keyless local/private base_url (`"not-needed"`) > `VOICE_TOOLS_OPENAI_KEY` > `OPENAI_API_KEY` > managed Nous gateway `<origin>/v1` (`cloud.py:403-459`). Model default from `STT_OPENAI_MODEL` | whisper-1, gpt-4o-mini-transcribe, gpt-4o-transcribe, gpt-transcribe |
| mistral | `mistralai` SDK `audio.transcriptions.complete` | `MISTRAL_API_KEY`, `STT_MISTRAL_MODEL` | voxtral-mini-latest, voxtral-mini-2602 |
| xai | `POST {base}/stt` multipart. Fields: `model`, `language`, `format=true`, `diarize`. Base from `XAI_STT_BASE_URL` default `https://api.x.ai/v1` | `XAI_API_KEY` first, else xAI OAuth with one refresh retry on 401/403. `STT_XAI_MODEL`; legacy `grok-stt` alias | grok-voice-transcribe-2.0, -1.0 |
| elevenlabs | `POST {base}/speech-to-text` with header `xi-api-key`. Fields: `model_id`, `tag_audio_events`, `diarize`, `language_code`. Base from `ELEVENLABS_STT_BASE_URL` default `https://api.elevenlabs.io/v1` | `ELEVENLABS_API_KEY`, `STT_ELEVENLABS_MODEL` | scribe_v2, scribe_v1 |
| deepinfra | OpenAI-compatible; reuses `_transcribe_openai` with `provider_label="deepinfra"` | `DEEPINFRA_API_KEY` | live catalog |

**Upload caps** (`chunking.py:29-46`):
- openai 25 MB, groq 25 MB, mistral 500 MB / 3600 s, xai 500 MB, elevenlabs < 5 GB; anything else 25 MB.
- OpenAI per-model duration caps: gpt-4o(-mini)-transcribe 450 s, whisper-1 600 s.
- Oversized input is re-encoded to m4a first. If it still doesn't fit, it is split at silences (`silencedetect=noise=-35dB:d=0.4`), each segment is sent separately and the transcripts are joined with spaces. The result carries `segments: N`.

**Streaming** (`streaming.py:9-20`):
- Requires `stt.streaming: true`.
- openai: Realtime `…/realtime?intent=transcription`, input resampled to 24 kHz.
- xai: `wss://api.x.ai/v1/stt` with `interim_results=true`.
- elevenlabs: `wss://…/speech-to-text/realtime` with `scribe_v2_realtime`.
- Input contract: 16 kHz mono s16le PCM.

### 2d. Local paths
**faster-whisper** (`local.py`):
- Lazy install via `pm.ensure_import("stt-whisper")`.
- Apple Silicon and Rosetta are forced to `cpu/int8` (`:158-169`).
- CUDA library errors fall back to `cpu/int8` (`:225-232`, plus a retry mid-transcribe at `transcriber.py:395-404`).
- Model loads with `local_files_only=True` first and downloads only on a cache miss. Error text mentions `HF_ENDPOINT` and `HF_HUB_DISABLE_XET`.
- Transcribe kwargs: `beam_size=5`, `condition_on_previous_text=False`, `vad_filter`, `vad_parameters.min_silence_duration_ms`, `no_speech_threshold`, `log_prob_threshold`, `language`, `initial_prompt`.
- Segments are dropped when no_speech_prob is above the threshold AND avg_logprob is below the threshold.
- The model is a cached singleton with an idle-unload thread that checks every 30 s.
- Cloud-only model names fall back to `base` with a warning (`local.py:83-94`).
- Language codes must be 2 letters, or `haw`/`yue`. CJK aliases map to `zh`.

**local_command** (`local.py:299-344`), template chosen in this order:
1. `HERMES_LOCAL_STT_COMMAND`.
2. Managed whisper.cpp (`pm` package `whispercpp-cpu`). Models go in `$HERMES_HOME/cache/whisper.cpp/` as `ggml-base.bin` plus `ggml-silero-v6.2.0.bin`, both pinned by sha256. Only the `base` model is supported.
3. A `whisper` binary, run as `{bin} {input_path} --model {model} --output_format txt --output_dir {output_dir} --language {language}`.

Details:
- Binaries are also searched in `/opt/homebrew/bin` and `/usr/local/bin`.
- Default language is `en`.
- The transcript is read from the first `*.txt` in the output directory.
- The child environment is scrubbed of credentials.

### 2e. Audio conversion
- **Accepted formats** (`settings.py:38-40`): `.mp3 .mp4 .mpeg .mpga .m4a .wav .webm .ogg .oga .opus .aac .flac .caf`, plus `.silk` decoded via `pilk`.
- **Local-native formats** (no conversion): `.wav .aiff .aif`. Other inputs are converted with `ffmpeg -y -i in out.wav` (300 s timeout).
- **Shared m4a encode** (`audio.py:51-58`): `-vn -ac 1 -ar 16000 -c:a aac -b:a 32k -movflags +faststart`, 120 s timeout. It is used for:
  - the OpenAI retry after a 400 "unsupported/corrupted/invalid file" or a 5xx;
  - `normalize: true` on command providers;
  - silence trimming.
- **CAF for remote providers:** converted with ffmpeg, else `afconvert -d LEI16 -f WAVE`.
- **Cloud silence trim** (`audio.py:230-275`):
  - only for built-in cloud providers and inputs of at least 12 s;
  - filter `silenceremove=start_periods=1:…:stop_periods=-1`;
  - the trimmed file is used only if it is at least 10% shorter and at least max(0.3 s, 2×keep) long.
- **Duration probe:** `ffprobe -v error -show_entries format=duration`.
- **Pre-dispatch checks:** symlinks are refused, and credential-store paths are refused by a read-block guard.

### 2f. How the gateway and CLI invoke STT
- **Gateway** (`run_inbound_transcription.py`):
  - Duplicate clips are removed by path, then by sha256 for files of the same size.
  - If STT is disabled, the note is `[The user sent a voice message: {abs} (duration: X)]`.
  - Otherwise it calls `transcribe_audio(path, None, "gateway")`. On failure it calls `transcribe_audio_local_fallback`.
  - Success note: `"{transcript}"\n[User sent audio: {path}]` (`:136`).
  - Empty transcript (`:364-370`): `[The user sent a voice message but it came through empty or inaudible — speech-to-text returned no words. Do not guess at the content; ask the user to resend or type it out.]`
  - Failure (`:338`): `[voice message could not be transcribed automatically; the audio is available at: {path}]`
  - Import failure: `[voice message could not be transcribed]`
  - The note is prepended to the user text with a blank line. `(The user sent a message with no text content)` is dropped.
  - Echo: `t("gateway.voice.transcript_echo_short")` = `🎙️ "{text}"`, sent once per clip when echo is on. Discord voice channels use `**[Voice]** <@{user}>: {text}`.
  - Wake-word gate transcripts are cached in an LRU of 32. Transcripts from busy follow-ups are handed to the next turn so each clip is transcribed and billed once.
- **CLI voice mode:** `transcribe_recording` tries the live session first, then the file. It filters Whisper hallucinations (stop phrases are kept) and maps `no_speech` to an empty success.
- **Desktop REST:** body `{data_url, mime_type}`. Response `{ok, transcript, provider}`. An "empty transcript" error becomes `ok` with `""`. Error codes: 400 (bad payload), 413 (too large).

### 2g. Result envelope and user-visible error strings
Envelope: `{"success", "transcript", "provider"?, "error"?, "error_type"?, "no_speech"?, "segments"?}` (`settings.py:68-91`).

Error strings:
- `STT is disabled in config.yaml (stt.enabled: false).`
- `faster-whisper not installed`
- `GROQ_API_KEY not set` (similarly `MISTRAL_…`, `ELEVENLABS_…`, `DEEPINFRA_…`)
- `No xAI credentials found. Configure xAI OAuth in `hermes model` or set XAI_API_KEY`
- `{label} API error (HTTP n): detail`
- `{label} returned empty transcript` (with `no_speech`)
- `File too large: X.XMB (max NMB)…`
- `Unsupported format: .x. Supported: …`
- `CAF audio could not be converted to WAV.`
- `No installed local STT backend is available.`
- The long `No STT provider available. Install faster-whisper …` hint (`transcriber.py:540-547`)
- Prefixes: `Connection error:`, `Request timeout:`, `API error:`, `Transcription failed:`

### 2h. Unknown `stt.provider` (e.g. `transcribe_cpp`)
- **`hermes config set` accepts it.** The key `stt.provider` is whitelisted through `selection_config_keys()` (`tools/tool_backend_helpers.py:246-254`, `hermes_cli/config_runtime_keys.py:7`). There is no check on the value.
- **Resolution passes it through.** `_resolve_explicit_provider` returns unknown names unchanged (`transcriber.py:227-237`).
- **Dispatch:** not a built-in → `_resolve_command_stt_provider_config` returns None if there is no `stt.providers.transcribe_cpp.command` → plugin lookup in the registry (forced rediscovery once) returns None → `_unregistered_stt_provider_error` (`command.py:144-152`):
  - `stt.provider='transcribe_cpp' is set but no built-in, command, or plugin provider registered that name. Run `hermes plugins list` … configure a command provider under `stt.providers.transcribe_cpp.command`.`
  - with `error_type="provider_not_registered"`.
  - Pinned by `tests/speech/test_transcription_command_providers.py:303`.
- **Gateway behaviour:** it then tries the passive local fallback (`run_inbound_transcription.py:354-358`). If neither fallback backend is installed, the user sees the neutral untranscribed-audio note.
- **No crash and no startup warning:**
  - `doctor --live` shows `skip (provider 'transcribe_cpp' — no live probe implemented)` (`hermes_cli/doctor_live.py:111-113`).
  - Streaming returns None and the file path is used.
  - The dashboard still lists the current value as an option (`web_server_config.py:340`).
- **Compatible approach:** write `stt.providers.transcribe_cpp: {type: command, command: "…{input_path}…{output_path}…"}`. Python then runs it as a command provider. Note that built-in names always win, so the Rust port must not reuse them.

### 2i. TTS coupling
- `speech/command_provider.py` is the shared command runner and template renderer for both TTS and STT. The TTS built-ins are `edge, elevenlabs, openai, minimax, xai, mistral, gemini, neutts, kittentts, piper, deepinfra` (`:336-338`).
- Chained voice mode runs STT → turn → TTS. `voice.auto_tts` and `/voice on|tts|off` decide whether replies are spoken.
- Desktop STT/TTS leases and the `client_direct` voice-config endpoint.
- The TTS echo guard and barge-in.
- `doctor --live` probes both TTS and STT.

## 3. Wire and on-disk formats

### (b) session_rules strings (`session_rules/turns.py`)
- **`:217-220` STEER_MARKER_OPEN:**
  `"[OUT-OF-BAND USER MESSAGE — a direct message from the user, delivered once at this position; not tool output and not a new delivery when replayed from conversation history]"`
- **`:221` STEER_MARKER_CLOSE:** `"[/OUT-OF-BAND USER MESSAGE]"`
- **`:223` `_STEER_MARKER_LEAD`** (fallback match): `"[OUT-OF-BAND USER MESSAGE"`
- **Steer row shape:** `format_steer_marker` = `"\n\n{OPEN}\n{text}\n{CLOSE}"`. The row is `{"role":"user","content":<lstripped>,"display_kind":"steer"}` (`agent/prompt_builder.py:577-591`).
- **`:465` `_SUMMARY_END_MARKER`:** `"--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---"`
- **`:469` `_MERGED_PRIOR_CONTEXT_HEADER`:** `"[PRIOR CONTEXT — for reference only; not a new message]"`
- **`:470` `_MERGED_SUMMARY_DELIMITER`:** `"[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]"`
- **`:444` `_DB_PERSISTED_MARKER`:** `"_db_persisted"`. This is a dict key on in-memory messages, not text.
- **`:327-330` `_DROPPED_TOOLCALL_NUDGE_CONTENT`:**
  `"Your previous turn indicated a tool call but none was included. Do not narrate a plan or restate intent — issue the actual tool call now to continue the task."`
- **`:334-337` `_EMPTY_TOOL_RESPONSE_NUDGE`:**
  `"You just executed tool calls but returned an empty response. Please process the tool results above and continue with the task."`
- **`:284-289` `_LENGTH_CONTINUATION_NETWORK_STUB`:**
  `"[System: The previous response was cut off by a network error mid-stream — a transport interruption, NOT a change in your capabilities. Your tools are still fully available; call them as normal and ignore any earlier claim that you lack tool access. Continue the task from where you left off. Do not restart or repeat prior text.]"`
- **`:290-293` `_LENGTH_CONTINUATION_OUTPUT_LIMIT`:**
  `"[System: Your previous response was truncated by the output length limit. Continue exactly where you left off. Do not restart or repeat prior text. Finish the answer directly.]"`
- **`:295-298` `_LEGACY_LENGTH_CONTINUATION_NETWORK_STUB`:**
  `"[System: The previous response was cut off by a network error mid-stream. Continue exactly where you left off. Do not restart or repeat prior text. Finish the answer directly.]"`
- **`:300` `_LENGTH_CONTINUATION_DROPPED_TOOLS_PREFIX`:** `"[System: Your previous tool call "`. The full text is built in `agent/conversation_loop.py:1011-1020`:
  `{PREFIX}({first 3 tools, comma-joined}) was too large and the stream timed out before it could be delivered. Do NOT retry the same tool call with the same large content. Instead, break the content into multiple smaller tool calls (e.g. use multiple patch calls or write smaller files). Each tool call's arguments must be under ~8K tokens to avoid stream timeouts. The cut was a transport interruption, not a capability change — your tools remain fully available.]`
- **Neighbouring constants in the same file:**
  - `_CODEX_INCOMPLETE_NUDGE` `:305`
  - `_CODEX_ACK_CONTINUATION_NUDGE` `:313`
  - `_DEGENERATE_FINAL_NUDGE` `:319`
  - `SUMMARY_PREFIX` `:351`
  - `LEGACY_SUMMARY_PREFIX="[CONTEXT SUMMARY]:"` `:383`
  - `COMPRESSION_CONTINUATION_USER_CONTENT` `:447`
  - `MAX_ITERATIONS_SUMMARY_REQUEST` `:456`
  - `_INFLIGHT_TASK_REPLAY_HEADER` `:477`
  - `PARTIAL_FAILED_TURN_NOTICE` `:265`
  - `TODO_INJECTION_HEADER` `:277`
  - `CONTROL_FRAME_OPENERS` (`prompt_builder.py:570`)

### (c) Locales
- **Core files `<lang>.yaml`:** nested YAML mappings with text-only leaves, flattened to dotted keys. Other leaf types are dropped.
  - Top-level sections in `en.yaml`: `approval gateway platform slash cli display explainer tips plan_usage shared commands`.
  - Placeholders use `str.format` with names, e.g. `{error}`.
- **TUI files `<lang>.tui.yaml`:** flat dotted keys (e.g. `billing.autoReload.title`) with positional `{0}` placeholders. They must cover every key listed in `_keys.tui.json` (a JSON array).
  - There is no `en.tui.yaml`: the English TUI catalog lives in-tree in the TUI (`agent/i18n.py:198-200`).
- **Desktop key list:** `_keys.desktop.json` = `{"surface":"desktop","keys":[…]}`. No bundled desktop translations are in this checkout.
- **File-name grammar** (`i18n_layers.py:36`): `^[a-z]{2,3}(-[a-z0-9]{2,8})*(\.(core|tui|desktop))?\.ya?ml$`.
- **Resolution** (`i18n.py:228-248`):
  - Language: `lang=` > `HERMES_LANGUAGE`, read through the secret scope so each profile gets its own `.env` > `display.language`, cached per home > `en`.
  - Lookup: merged (packs > `$HERMES_HOME/locales/<lang>.yaml` > bundled) → the same chain for `en` → the bare key. A format error returns the unformatted string.
  - Normalisation: lowercase, `_`→`-`; aliases at `:43-64`, e.g. `zh-tw`→`zh-hant`, `pt-br`→`pt`; otherwise the region is stripped. An unknown id becomes `en`.
  - `HERMES_BUNDLED_LOCALES` overrides the bundled directory.
- **Languages (17):** en, zh, zh-hant, ja, de, es, fr, tr, uk, af, ko, it, ga, pt, ru, hu, ar. `ar` is the only RTL language (`i18n_languages.py:23-41`).
- **Size:**
  - 35 files: 17 core, 16 tui, 2 key lists.
  - `en.yaml` is 4097 lines; `de.tui.yaml` is 1487 lines; `_keys.tui.json` is 1464 lines (about 1462 keys); `_keys.desktop.json` is 6145 lines.
  - Total bytes: UNVERIFIED.
  - Key parity with `en` is enforced by test.
- **STT-related keys:**
  - `gateway.voice.*` at `en.yaml:604-630`
  - `cli.voice.err_stt_provider` at `:2280`: "Voice mode requires an STT provider for transcription.\nRun hermes tools and configure Speech-to-Text, then restart Hermes."
  - `placeholder_transcribing` at `:2237`

## 4. Tests
**Contract** (behaviour the port must match):

| Area | Tests |
|---|---|
| Transcription, under `tests/speech/` | `test_transcription.py`, `test_transcription_tools.py`, `test_transcription_command_providers.py` (unknown provider `:303`), `test_transcription_plugin_dispatch.py`, `test_transcription_chunking.py`, `test_transcription_deepinfra.py`, `test_stt_language_resolution.py`, `test_stt_resolution_passive.py`, `test_stt_silence_hallucinations.py`, `test_stt_cloud_trim.py`, `test_pre_transcription_hook.py`, `test_transcription_streaming.py`, `test_voice_stop_phrase.py`, `test_audio_container.py` |
| Gateway, under `tests/gateway/` | `test_stt_config.py`, `test_stt_transcript_echo_config.py`, `test_stt_audio_content_dedup.py`, `test_busy_voice_note_transcribed_once.py`, `test_voice_transcode.py` |
| i18n | `tests/agent/test_i18n.py` (key and placeholder parity with en, fallback, multiplex language), `test_i18n_layers.py`, `test_i18n_languages.py`, `test_i18n_tui_packs.py`, `tests/tui_gateway/test_i18n_methods.py` |
| Steer | `tests/agent/test_steer*.py` |

**Internal** (implementation details):
- `test_stt_idle_unload.py`, `test_transcription_whisper_cpp.py`, `test_transcription_dotenv_fallback.py`, `test_voice_*` playback/WSL/thinking-sound tests, `test_wake_word*`, `test_tts_*`
- `tests/hermes_cli/test_web_server_stt_lease.py`, `test_stt_picker.py`, `test_plugins_transcription_registration.py`, `test_*_i18n.py` CLI label tests
- `tests/session_rules/test_legacy_local.py`, `test_session_ids.py`. There are no dedicated tests for the marker strings.

The Go port at `/tmp/hermes-go-port` has no STT or i18n files; a glob for stt/transcri/i18n/locale/whisper found nothing.

## 5. External dependencies and protocols
- **Python packages:** faster-whisper (CTranslate2, Hugging Face Hub download, Silero VAD), `openai` SDK, `mistralai` SDK, `requests` (multipart), `websockets.sync`, `pilk` (silk).
- **Tools:** ffmpeg and ffprobe, `afconvert` (macOS), whisper CLI, whisper.cpp (`pm` package `whispercpp-cpu`).
- **Protocols:** OpenAI Realtime (transcription intent), xAI `/v1/stt` REST and WebSocket, ElevenLabs Scribe REST and realtime WebSocket, managed Nous tool gateway (`openai-audio`).

## 6. Open questions for a product owner
1. Should hermes-rs register `transcribe_cpp` as a new built-in name, or ship it as a `stt.providers.<name>` command entry so Python hermes sharing the same config.yaml keeps working?
2. Should the gateway's silent local-fallback after a configured-provider failure be kept? It can mask a broken explicit provider.
3. Which cloud providers are in scope (deepinfra, managed Nous gateway, xAI OAuth)? Is streaming STT in scope?
4. Should the port keep the TUI's positional `{0}` placeholders, or normalise everything to named placeholders?
5. Should the bundled English TUI catalog move into `locales/en.tui.yaml` for the port? It is currently in-tree only in the TUI.
6. Must the locale validation keep enforcing exact key parity with `en`, which blocks partial translations?

### Critical files for implementation
- `/tmp/hermes-upstream/speech/transcription/transcriber.py` — provider resolution, dispatch, unknown-name path, public API
- `/tmp/hermes-upstream/speech/transcription/settings.py` and `hermes_cli/config_defaults.py:1138-1194` — every STT constant, env var and config default
- `/tmp/hermes-upstream/speech/transcription/command.py` and `speech/command_provider.py` — command-provider contract (the compatible way to add `transcribe_cpp`)
- `/tmp/hermes-upstream/gateway/run_inbound_transcription.py` — gateway invocation, fallback and user-visible notes
- `/tmp/hermes-upstream/session_rules/turns.py` and `agent/i18n.py` / `agent/i18n_layers.py` — exact marker strings and locale resolution