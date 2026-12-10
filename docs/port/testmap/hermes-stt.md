# Testmap: hermes-stt

Upstream @ b071c23b, `tests/speech/` and `tests/gateway/` (per `inv-InvSpeechRules.md` §5). The Go port has no STT tests.

| Upstream test file | Rust location | Notes |
|---|---|---|
| `tests/speech/test_transcription_command_providers.py` | `src/template.rs` tests (rendering table dumped from upstream `render_command_template`, cmd.exe refusal), `src/command.rs` tests (resolution rules, timeout/format fallbacks, output file > stdout, exit/timeout/no-output/missing-file envelopes), `src/transcriber.rs::unknown_provider_reports_not_registered` (`:303`) | |
| `tests/speech/test_transcription.py` | `src/cloud.rs` tests (OpenAI multipart shape, `languages[]` for gpt-transcribe, status error envelope, transcript normalization, keyless local base_url), `src/transcriber.rs` tests (model defaults, disabled, unsupported format) | SDK-mock specifics (client close, exception classes) not translated: no SDK. |
| `tests/speech/test_transcription_tools.py` | `src/cloud.rs` (`rest_provider_errors_and_empty_transcript`, `elevenlabs_error_detail_shapes`) | xAI OAuth refresh-retry cases skipped: provider OAuth is out (PARITY). |
| `tests/speech/test_transcription_chunking.py` | `src/chunking.rs` tests (limits, cut points, hallucination filter) | ffmpeg-driven split covered by logic tests only. |
| `tests/speech/test_stt_cloud_trim.py` | `src/audio.rs::trim_settings_defaults_and_overrides` | ffmpeg invocations not mocked. |
| `tests/speech/test_stt_language_resolution.py` | `src/settings.rs::language_resolution_order` | |
| `tests/speech/test_stt_silence_hallucinations.py` | `src/chunking.rs::hallucinations` | |
| `tests/speech/test_transcription_deepinfra.py` | `src/cloud.rs::openai_shape_sends_multipart_and_reads_json` (deepinfra label path) | Live catalog fetch not tested. |
| `tests/speech/test_stt_resolution_passive.py` | not translated | Tests faster-whisper lazy-install passivity; local faster-whisper is out. |
| `tests/speech/test_transcription_plugin_dispatch.py`, `test_pre_transcription_hook.py` | not translated | Python plugin system is out. |
| `tests/speech/test_transcription_streaming.py` | not translated | Live streaming STT belongs to voice mode, not in this crate. |
| `tests/speech/test_audio_container.py` | not translated | Container sniffing lives with gateway media handling. |
| `tests/speech/test_stt_idle_unload.py`, `test_transcription_whisper_cpp.py`, `test_transcription_dotenv_fallback.py` | not translated | internal / out (faster-whisper, managed whisper.cpp). |
| `tests/gateway/test_stt_config.py`, `test_stt_transcript_echo_config.py`, `test_stt_audio_content_dedup.py`, `test_busy_voice_note_transcribed_once.py`, `test_voice_transcode.py` | → hermes-gateway | Gateway-side behaviour. |

## Rust-own tests (local transcribe.cpp)
`src/local.rs`: platform→package mapping incl. windows arm64 error, unknown quant error text, language outside the 14 → auto, missing GGUF → `run 'hermes-rs stt install'`, config changes, FFI struct sizes vs header, SHA mismatch aborts and deletes the download (local axum server), install extracts the native tarball and deletes other quants.

Manual end-to-end: `STT_E2E_HOME=/tmp/x cargo run -p hermes-stt --example stt_e2e -- /tmp/t.aiff de` (downloads ~335 MB).
