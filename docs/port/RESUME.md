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

## Wave 3: done (paused before Wave 4)
- gateway (incl. multiplex profiles and owner verbs `sessions.*`/`cron.*`), platforms (Telegram, Discord, Webhook) and api (OpenAI API, dashboard backend) are finished and ponytail-reviewed. Last check: 346 tests passed, 0 failed, clippy clean.
- Rooms remain skipped: Desktop-only (evidence in hermes-gateway testmap/report: `tui_gateway/contracts/groups_bot_relay.py`, `gateway/hosted_rooms.py:1-9`).
- Open API gaps (for Wave 6/PARITY): no provider catalog fetch, no 50 ms delta batching, no `before_cursor`, profile description = first line of SOUL.md, system stats without memory/disk, dashboard status/stop via pid file, and the route-conflict check under a `/model` override.

## Next: Wave 4
Resume `HermesCli` and `TuiAgent` (only just started before the rate limit; scaffolding is in the wip commit). Note: `RunOptions.services` needs `serve_api` (see the ApiCrate report); `hermes_platforms::build_adapters` + `yaml_bridges`. Then Wave 5 and Wave 6; at the end, review, push and watch CI.
