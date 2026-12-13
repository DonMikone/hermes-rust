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

## Next: Wave 5
Wave 4 is done and ponytail-reviewed (cli, tui, webui, plus the newly added slash features: /rollback, /diff session, /branch, /goal, /loop, /btw, /review, /bundles, /autoprune). Whole-workspace `cargo test` is green: 1385 passed, 0 failed, clippy clean.
Open items found during review, carried to Wave 6/PARITY: cron notepad CLI messages don't match upstream; `/prompt` editor defaults to vi instead of nano (no `#!` header handling); `/skin <name>` doesn't live-recolour or print `colors_updated`; TUI light/dark skin choice doesn't probe the real terminal background (env vars only); 18 slash commands are deliberately out of scope (kanban, browser, voice, wake, login, billing, curator, plugins, pet, journey, suggestions, blueprint, moa, update, worktree, backup, palette, handoff) and need `out` rows; /review and /btw aux-route fallback simplified (goal judge sees 0 active delegations, old /heartbeat rows unused, bundle members skip template preprocessing).
Wave 5 done: interop.sh (exit 0, 8 checks), bench.sh + docs/BENCHMARKS.md, testmap-check.sh, merged docs/port/TESTMAP.md (single source; split files removed), final README/README_de, PARITY.md (113 done, 6 partial, 42 out), WIRE_FORMATS.md, site refresh. Interop fixed a memory switch-back write-order bug.
Next: Wave 6 (reviewer pass incl. skim of TESTMAP "Inventory cross-check" table, ponytail-audit, debt ledger, full diff self-review, all checks, push `main` (repo DonMikone/hermes-rust exists; current state on branch `wip`), topics + Pages, watch CI, tag v0.1.0, watch release, installer checks, social-preview manual step, final report). Delete this file before release.
