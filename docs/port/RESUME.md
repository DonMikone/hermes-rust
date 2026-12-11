# Resume notes (temporary, delete before release)

Paused on 2026-12-11 after an API rate limit. Plan: `local://hermes-rust-plan.md` (session artifact).

## Done and committed
- Wave 0, Wave 1 (core, state, llm), Wave 2 (tools, memory, mcp, stt, agent), cron, packaging files, web UI, hermes-gateway.
- Wave 2 ponytail reviews are complete for every finished crate. In the last check, clippy was clean and 1067 tests passed with 0 failures (core, state, llm, tools, memory, mcp, stt, agent, cron, gateway).
- Fixed after the reviews: `python_json_dumps` now writes `\b`/`\f` like Python, and `hermes-llm` `usage::truthy` uses core's Python truthiness.

## Open review notes (for Wave 6)
- `display_hermes_home` exists twice (`hermes-tools` skills::util and `hermes-core` home) and the two behave differently. Align both with upstream.
- `session_search::profile_root` duplicates `hermes_core::home::profile_layout_*`.
- A few `pub` items in hermes-tools are unused. Delete them in the final audit if nothing consumes them.
- The disk was full (`target/` was 32 GB). Build with `CARGO_INCREMENTAL=0` or run `cargo clean` regularly.

## Interrupted (rate limit); resume each agent with "continue where you stopped"
| Agent | Work | State |
|---|---|---|
| PlatformsCrate | `crates/hermes-platforms` (Telegram, Discord, Webhook) | WIP, committed as a wip checkpoint |
| HermesCli | `crates/hermes-cli` (clap, REPL, setup, doctor, commands) | just started |
| TuiAgent | `crates/hermes-cli/src/tui` | just started |
| ApiCrate | `crates/hermes-api` (API server, dashboard backend) | just started |
| GatewayCrate | follow-up: multiplex profiles, rooms check, 2 Go test gaps | not started |

## Still to do afterwards
Wave 3 review and commit; Wave 4 (CLI, TUI, dashboard routes); Wave 5 (interop.sh, bench.sh, README/README_de, final PARITY/TESTMAP/WIRE_FORMATS); Wave 6 (reviews, audit, push, CI, tag, release, installer checks). At the end, review, push and watch CI.
