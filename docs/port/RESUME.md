# Resume notes (temporary, delete before release)

Paused on 2026-12-11 after an API rate limit. Plan: `local://hermes-rust-plan.md` (session artifact).

## Done and committed
- Wave 0, Wave 1 (core, state, llm), Wave 2 (tools, memory, mcp, stt, agent), cron, packaging files, web UI, hermes-gateway.
- Ponytail review applied: core, state, memory, stt. The hermes-llm `resolve::Ctx.env` Send fix plus the matching hermes-agent `runtime.rs` simplification are applied, and the tests are green.

## Interrupted (rate limit); resume each agent with "continue where you stopped"
| Agent | Work | State |
|---|---|---|
| PlatformsCrate | `crates/hermes-platforms` (Telegram, Discord, Webhook) | WIP, committed as a wip checkpoint |
| HermesCli | `crates/hermes-cli` (clap, REPL, setup, doctor, commands) | just started |
| TuiAgent | `crates/hermes-cli/src/tui` | just started |
| ApiCrate | `crates/hermes-api` (API server, dashboard backend) | just started |
| GatewayCrate | follow-up: multiplex profiles, rooms check, 2 Go test gaps | not started |
| PtReviewTools, PtReviewAgent, PtReviewLlmMcpCron | Wave 2 ponytail reviews | PtReviewAgent partly applied; the others not started |

## Still to do afterwards
Wave 3 review and commit; Wave 4 (CLI, TUI, dashboard routes); Wave 5 (interop.sh, bench.sh, README/README_de, final PARITY/TESTMAP/WIRE_FORMATS); Wave 6 (reviews, audit, push, CI, tag, release, installer checks). At the end, review, push and watch CI.
