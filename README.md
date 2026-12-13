# hermes-rs: Hermes Agent in Rust

**hermes-rs** is a fast, low-memory Rust port of [Nous Research's Hermes Agent](https://github.com/NousResearch/hermes-agent): a self-improving AI agent with persistent memory, skills, MCP, a Telegram/Discord/webhook gateway, cron jobs and an OpenAI-compatible API server — shipped as a single static binary.

```sh
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
```

[![CI](https://github.com/donmikone/hermes-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/donmikone/hermes-rust/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/donmikone/hermes-rust)](https://github.com/donmikone/hermes-rust/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[Deutsch](README_de.md) · [Website](https://donmikone.github.io/hermes-rust/) · [Parity matrix](docs/PARITY.md)

## Contents

- [Features](#features)
- [Benchmarks](#benchmarks)
- [Compatibility](#compatibility)
- [Installation](#installation)
- [Onboarding](#onboarding)
- [Usage](#usage)
- [Deployment](#deployment)
- [Troubleshooting](#troubleshooting)
- [FAQ](#faq)
- [License and affiliation](#license-and-affiliation)

## Features

- **One static binary**, quick startup and low RAM; no Python, no Node.
- **Drop-in Hermes home**: reads and writes the same `config.yaml`, `.env`, `SOUL.md`, `memories/`, `skills/`, `cron/` and `state.db` (schema v35) as upstream Hermes Agent @ [`b071c23b`](https://github.com/NousResearch/hermes-agent/tree/b071c23b08aaf0a03b78b010df03ebee072cc793).
- **Providers**: every upstream provider profile compiled in (OpenRouter, Anthropic, OpenAI, DeepSeek, …), custom OpenAI-compatible endpoints, fallback chains with cooldown, prompt caching, Responses API.
- **Agent loop** with tool batching, interrupt/steer, context compression with lineage, background review, sub-agents (`delegate_task`), shell hooks.
- **Tools**: files (incl. PDF/DOCX/XLSX/PPTX/EPUB extraction), terminal (local and Docker), web search/extract, todo, clarify, session search, skills, cron — with smart command approval.
- **Memory backends**: upstream `MEMORY.md`/`USER.md`, an OKF Markdown wiki, or SQLite with full-text search.
- **MCP client**: stdio, streamable HTTP, SSE; sampling, elicitation, OAuth, event tools.
- **Gateway**: Telegram, Discord and webhooks, pairing, delivery ledger, multi-profile hosting.
- **OpenAI-compatible API**: `/v1/chat/completions`, `/v1/responses`, `/v1/runs`, `/v1/models`.
- **Interfaces**: REPL, full-screen TUI (`--tui`), optional Svelte web dashboard.
- **Local speech-to-text** in 14 languages via transcribe.cpp, or cloud STT.

## Benchmarks

Measured with `scripts/bench.sh` on 2026-12-13 (Apple M2 Max, 32 GB RAM, macOS 26.6.2) against a local mock provider, so the numbers measure the agent, not a model. Method and notes: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

| | Python Hermes (upstream @ b071c23b, Python 3.14.5) | hermes-go 0.2.0 | hermes-rs 0.1.0 |
|---|---|---|---|
| `--version` (ms, mean ± σ) | 627.8 ± 85.5 | 9.4 ± 2.7 | 5.7 ± 0.4 |
| One-shot `chat -q hi` vs mock provider (ms) | 1609.4 ± 129.4 | 18.1 ± 0.6 | 18.8 ± 5.3 |
| Peak RSS of the one-shot process (MiB) | 169.8 | 25.9 | 14.5 |
| Idle RSS of the long-lived process after 10 s (MiB) | 322.6 | 24.7 | 17.9 |
| Binary size (MiB) | — | 19.5 | 40.8 |
| Install size (MiB) | 234.4 (venv) | 19.5 | 40.8 |

Idle RSS: the gateway owner (`gateway run`, no platforms) for Python and Rust; `hermes-go serve` for Go, which has no owner.

## Compatibility

hermes-rs uses the **same Hermes home** as Python Hermes (`~/.hermes`, or `HERMES_HOME`, or a profile under `profiles/<name>/`). Both can be installed side by side.

- Only one process owns a profile at a time (gateway, state, cron). The first `hermes-rs` process becomes the owner; further `hermes-rs` processes (CLI, TUI, dashboard) attach to it as clients.
- If a **Python** Hermes gateway owns the profile, every `hermes-rs` command that needs the agent, state, cron, gateway, API or dashboard refuses to start with exit code `3`:

  ```text
  hermes-rs: a Python Hermes gateway (pid <PID>) owns this profile (<HOME>). Stop it first (hermes gateway stop) or use another profile (-p).
  ```
- `state.db` with a schema version other than 35 opens read-only. `config.yaml` older than version 57 triggers a warning; hermes-rs never migrates — run upstream `hermes` once.
- Rust-only settings live under the `hermes_rs:` key, which Python Hermes ignores.

See [docs/PARITY.md](docs/PARITY.md) for every feature row and [docs/WIRE_FORMATS.md](docs/WIRE_FORMATS.md) for the shared file formats.

## Installation

### Linux and macOS (one-liner)

```sh
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
# mirror:
curl -fsSL https://donmikone.github.io/hermes-rust/install.sh | sh
```

The installer downloads the release archive for your platform, verifies it against `checksums.txt`, installs `hermes-rs` atomically, adds the directory to `PATH` in your shell rc file and finally runs `hermes-rs setup` if a terminal is available. Environment variables:

| Variable | Default | Effect |
|---|---|---|
| `HERMES_RS_VERSION` | latest | Release tag to install, e.g. `v0.1.0` |
| `HERMES_RS_INSTALL_DIR` | `~/.local/bin` | Target directory |
| `HERMES_RS_DOWNLOAD_URL` | GitHub releases | Base URL of the release assets |
| `HERMES_RS_NO_MODIFY_PATH` | unset | `1` leaves shell rc files alone |
| `HERMES_RS_SKIP_SETUP` | unset | `1` skips `hermes-rs setup` after install |

```sh
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh \
  | HERMES_RS_VERSION=v0.1.0 HERMES_RS_INSTALL_DIR=/usr/local/bin HERMES_RS_SKIP_SETUP=1 sh
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.ps1 | iex
```

Installs to `%LOCALAPPDATA%\hermes-rs\bin` and adds it to the user `PATH`. Supports `HERMES_RS_VERSION`, `HERMES_RS_INSTALL_DIR`, `HERMES_RS_DOWNLOAD_URL` and `HERMES_RS_NO_MODIFY_PATH`.

### Manual download

Release assets: `hermes-rs_<version>_<linux|darwin|windows>_<amd64|arm64>.tar.gz` (Windows: `.zip`), `hermes-rs-webui_<version>.tar.gz` and `checksums.txt`.

```sh
V=0.1.0; A=hermes-rs_${V}_linux_amd64.tar.gz
curl -fLO https://github.com/donmikone/hermes-rust/releases/download/v$V/$A
curl -fLO https://github.com/donmikone/hermes-rust/releases/download/v$V/checksums.txt
sha256sum --ignore-missing -c checksums.txt     # macOS: shasum -a 256 --ignore-missing -c checksums.txt
tar xzf $A && install -m 755 hermes-rs ~/.local/bin/
```

### Cargo

```sh
cargo install --git https://github.com/donmikone/hermes-rust hermes-rust
```

### Build from source

```sh
git clone https://github.com/donmikone/hermes-rust && cd hermes-rust
cargo build --release
./target/release/hermes-rs --version
```

The optional web UI is built separately: `cd webui && pnpm install && pnpm build`.

### Docker

```sh
docker run -it --rm -v hermes-data:/opt/data ghcr.io/donmikone/hermes-rust:latest setup
docker run -d --name hermes --restart unless-stopped -v hermes-data:/opt/data ghcr.io/donmikone/hermes-rust:latest
```

The image (`linux/amd64`, `linux/arm64`) runs as UID 10000 with `HERMES_HOME=/opt/data`; the default command is `gateway run`.

## Onboarding

`hermes-rs setup` runs automatically on the first start without `config.yaml` (and at the end of the installer). Flags: `--non-interactive`, `--reset`, `--reconfigure`, `--quick`. It writes only upstream keys plus `hermes_rs.*`:

| # | Question | Written to |
|---|---|---|
| 1 | Provider, API key, model | `model.provider`, `model.default` (custom: `model.base_url`, `model.api_key: ${HERMES_MODEL_API_KEY}`); the key goes to `.env` (e.g. `OPENROUTER_API_KEY`) |
| 2 | Memory backend: `builtin`, `okf`, `sqlite` | `hermes_rs.memory.backend` (switch with import, see [Memory](#memory-backends)) |
| 3 | Memory/User size (builtin) or prompt budget for index/USER (okf, sqlite): Small 2,200/1,375 · **Medium 4,400/2,750** · Large 8,800/5,500 · Custom (chars, ~2.75 chars per token) | `memory.memory_char_limit`, `memory.user_char_limit` |
| 4 | Concise mode (default no) | `hermes_rs.agent.concise` |
| 5 | Web UI (default no), host and port | `hermes_rs.webui.enabled`, `.host`, `.port` |
| 6 | Local STT: quantization (`Q4_K_M` 335 MB, `Q5_K_M` 386 MB, `Q6_K` 421 MB, **`Q8_0` 528 MB**, `F16`/`BF16` 942 MB), shows the 14 languages, default language; then runs `stt install` | `hermes_rs.stt.quant`, `stt.provider`, `stt.providers.transcribe_cpp`, `stt.language` |
| 7 | Telegram/Discord (optional): bot token, allowed user IDs | `.env`: `TELEGRAM_BOT_TOKEN`, `TELEGRAM_ALLOWED_USERS`, `DISCORD_BOT_TOKEN`, `DISCORD_ALLOWED_USERS`; `platforms.<name>.enabled: true` |

## Usage

### REPL, TUI and one-shot

```sh
hermes-rs                          # interactive REPL (history in ~/.hermes/.hermes_history)
hermes-rs --tui                    # full-screen TUI
hermes-rs chat -q "Summarize README.md"        # single query
hermes-rs -z "What is 2+2?"        # one-shot: prints only the final answer
hermes-rs -c                       # continue the most recent session
hermes-rs -r latest                # resume by ID, title or 'latest'
hermes-rs -m anthropic/claude-sonnet-4.6 --provider openrouter
hermes-rs --yolo                   # skip dangerous-command approval prompts
```

`--cli` forces the REPL even if `display.interface: tui` is set.

### Slash commands

Type `/` in the REPL or TUI for autocompletion; `/help` lists everything. This table is generated from the built-in registry (upstream `hermes_cli/commands.py`). "CLI" = REPL/TUI only, "gateway" = messaging platforms only, "out of scope" = prints a "not available in hermes-rs" notice.

<details><summary>All slash commands</summary>

| Command | Aliases | Arguments | Category | Description | Where |
|---|---|---|---|---|---|
| `/start` |  |  | Session | Acknowledge platform start pings without a reply | gateway |
| `/new` | `/reset` | `[name]` | Session | Start a new session (fresh session ID + history) | both |
| `/topic` |  | `[off\|help\|session-id]` | Session | Enable or inspect Telegram DM topic sessions | gateway |
| `/clear` |  |  | Session | Clear screen and start a new session | CLI |
| `/redraw` |  |  | Session | Force a full UI repaint (recovers from terminal drift) | CLI |
| `/history` |  |  | Session | Show conversation history | CLI |
| `/save` |  | `<json\|md\|html> [filename] [redact]` | Session | Export the current conversation (bare /save shows usage) | both |
| `/retry` |  |  | Session | Retry the last message (resend to agent) | both |
| `/prompt` | `/compose` | `[initial text]` | Session | Compose your next prompt in $EDITOR (markdown), then send it | CLI |
| `/undo` |  | `[N]` | Session | Back up N user turns and re-prompt (default 1) | both |
| `/rewind` |  | `[N \| fork N]` | Session | Rewind to an earlier prompt to edit & resend it, or fork from there (Esc Esc) | CLI |
| `/title` |  | `[name]` | Session | Set a title for the current session | both |
| `/handoff` |  | `<platform>` | Session | Hand off this session to a messaging platform (Telegram, Discord, etc.) | out of scope |
| `/branch` | `/fork` | `[--here] [name]` | Session | Branch the current session (new thread on Discord/Telegram/Slack/Matrix; --here stays here) | both |
| `/worktree` |  | `[new [name]\|list\|prune [--dry-run]]` | Session | Show, list, create, or prune isolated git worktrees | out of scope |
| `/compress` | `/compact` | `[here [N] \| focus topic \| --preview\|--dry-run]` | Session | Compress conversation context (add 'here [N]' to keep recent N turns; --preview shows what would happen) | both |
| `/rollback` |  | `[number] [--all]` | Session | List or restore filesystem checkpoints (restores keep your hand-edits; --all overrides) | both |
| `/backup` |  | `[snapshot [list\|create [label]\|restore <id>\|prune [N]] \| export [profile] [-o out.tar.gz] \| import <archive.tar.gz> [--name <name>]]` | Session | State snapshots and shareable profile archives (snapshot, export, import) | out of scope |
| `/stop` |  |  | Session | Interrupt the running turn and stop this session's background subagents and processes | both |
| `/discard` |  |  | Session | Drop a turn lost when Hermes restarted so this chat's queue runs again | both |
| `/pause` |  | `[reason \| off]` | Session | Pause new work globally (emergency stop); '/pause off' resumes | both |
| `/approve` |  | `[session\|always]` | Session | Approve a pending dangerous command | gateway |
| `/deny` |  | `[all] [reason]` | Session | Deny a pending dangerous command (optionally with a reason) | gateway |
| `/bg` |  | `<prompt>` | Session | Run a prompt in a separate background session | both |
| `/btw` |  | `<question>` | Session | Ask a side question about the current conversation without interrupting it | both |
| `/agents` | `/tasks` |  | Session | Show active agents and running tasks | both |
| `/journey` | `/learning`, `/memory-graph` | `[list\|delete <id>\|edit <id>]` | Session | Open the learning journey timeline | out of scope |
| `/queue` | `/q` | `[<prompt>\|list\|edit N <prompt>\|rm N\|move A B\|clear]` | Session | Queue a prompt for the next turn, or list/edit/rm/move/clear queued prompts | both |
| `/steer` | `/s` | `<prompt>` | Session | Inject a message after the next tool call without interrupting | both |
| `/goal` |  | `[text \| -- <text> \| draft <text> \| show \| add <criterion> \| remove <N\|all> \| subgoals \| gate add <cmd> \| pause \| resume \| clear \| status \| wait <pid> \| unwait]` | Session | Set a standing goal Hermes works on across turns until achieved | both |
| `/refine` |  | `[focus instructions]` | Session | Review this conversation now and save lessons to memory/skills | both |
| `/review` |  | `[review instructions]` | Session | Spawn an independent subagent to review the work just discussed (PR, code, docs) | both |
| `/loop` |  | `[interval] <prompt> [--times N] [--forever] [--later] [--until <condition>] \| status \| pause \| resume \| stop` | Session | Re-run a prompt on a recurring interval in this session | both |
| `/plan` |  | `[task]` | Session | Write a markdown implementation plan to .hermes/plans/ without executing anything | both |
| `/moa` |  | `<prompt>` | Session | Run one prompt through the default Mixture of Agents preset, then restore your model | out of scope |
| `/status` |  |  | Session | Show session, model, token, and context info | both |
| `/context` | `/ctx` | `[all]` | Session | Show detailed context window view with usage gauge, category breakdown, compression stats, and throughput | both |
| `/whoami` |  |  | Info | Show your slash command access (admin / user) | both |
| `/profile` |  |  | Info | Show active profile name and home directory | both |
| `/sethome` |  |  | Session | Set this chat as the home channel | gateway |
| `/resume` |  | `[name\|id\|number \| all \| full \| search <query>]` | Session | Browse previous sessions or resume one | both |
| `/config` |  |  | Configuration | Show current configuration | CLI |
| `/model` |  | `[model\|reset] [--provider name] [--reasoning level] [--global\|--session] [--refresh] \| --runtime [auto\|codex_app_server]` | Configuration | Switch model (session-scoped; --global to persist) | both |
| `/personality` |  | `[name]` | Configuration | Set a predefined personality | both |
| `/statusbar` | `/sb` | `[battery [on\|off\|status] \| indicator [ascii\|emoji\|kaomoji\|unicode]]` | Configuration | Toggle the context/model status bar | CLI |
| `/timestamps` | `/ts` | `[on\|off\|status]` | Configuration | Toggle [HH:MM] timestamps on messages and /history | CLI |
| `/diff` |  | `[staged\|all\|session] [--stat] [path...]` | Info | Show git changes in the working directory | both |
| `/verbose` |  | `[off\|new\|all\|verbose]` | Configuration | Cycle tool progress display: off -> new -> all -> verbose | CLI |
| `/footer` |  | `[on\|off\|status]` | Configuration | Toggle gateway runtime-metadata footer on final replies | both |
| `/mute` |  | `[duration]` | Session | Silence this chat (no replies) until you send /mute again | gateway |
| `/yolo` |  |  | Configuration | Toggle YOLO mode (skip all dangerous command approvals) | both |
| `/approvals` |  | `[manual\|smart\|off]` | Configuration | Show or set the persistent dangerous-command approval mode | both |
| `/reasoning` |  | `[level\|show\|hide\|full\|clamp] [--global]` | Configuration | Manage reasoning effort and display | both |
| `/fast` |  | `[normal\|fast\|auto\|cold\|ultrafast\|status] [--global]` | Configuration | Fast mode — OpenAI Priority Processing / Anthropic Fast Mode (normal/fast/auto/cold/ultrafast) | both |
| `/skin` |  | `[name]` | Configuration | Show or change the display skin/theme | CLI |
| `/voice` |  | `[on\|off\|tts\|status]` | Configuration | Toggle voice mode | out of scope |
| `/wake` |  | `[on\|off\|status]` | Configuration | Toggle the 'Hey Hermes' wake word listener | out of scope |
| `/busy` |  | `[queue\|steer\|interrupt\|status]` | Configuration | Control how messages behave while Hermes is working | both |
| `/autoprune` |  | `[on\|off\|later\|status]` | Configuration | Turn automatic pruning of old sessions on or off | both |
| `/tools` |  | `[list\|disable\|enable] [name...]` | Tools & Skills | Manage tools: /tools [list\|disable\|enable] [name...] | CLI |
| `/mcp` |  |  | Tools & Skills | Manage MCP servers and tools interactively | CLI |
| `/toolsets` |  |  | Tools & Skills | List available toolsets | CLI |
| `/skills` |  |  | Tools & Skills | Search, install, inspect, or manage skills | CLI |
| `/memory` |  | `[pending\|approve\|reject\|approval] [id\|on\|off]` | Tools & Skills | Review pending memory writes / toggle the approval gate | both |
| `/bundles` |  |  | Tools & Skills | List skill bundles (aliases /<name> for multiple skills) | both |
| `/pet` |  | `[toggle\|list\|scale <n>\|hatch <description>\|<slug>]` | Tools & Skills | Toggle or adopt a petdex mascot (/pet, /pet list, /pet <slug>) | out of scope |
| `/learn` |  | `<what to learn from>` | Tools & Skills | Learn a reusable skill from anything you describe (dirs, URLs, this chat, notes) | both |
| `/init` |  | `[notes]` | Tools & Skills | Generate or update AGENTS.md project instructions from a repo scan | both |
| `/cron` |  | `[subcommand]` | Tools & Skills | Manage scheduled tasks | CLI |
| `/suggestions` | `/suggest` | `[accept\|dismiss N \| catalog]` | Tools & Skills | Review suggested automations (accept/dismiss) | out of scope |
| `/blueprint` | `/bp` | `[name] [slot=value ...]` | Tools & Skills | Set up an automation from a blueprint template | out of scope |
| `/curator` |  | `[subcommand]` | Tools & Skills | Background skill maintenance (status, run, pin, archive, list-archived) | out of scope |
| `/kanban` |  | `[subcommand]` | Tools & Skills | Multi-profile collaboration board (tasks, links, comments) | out of scope |
| `/reload` |  | `[mcp\|skills]` | Tools & Skills | Reload .env (terminal), MCP servers (mcp) or the skills list (skills) | both |
| `/browser` |  | `[connect\|disconnect\|status]` | Tools & Skills | Connect browser tools to your live Chromium-family browser via CDP | out of scope |
| `/plugins` |  | `[update\|auto-update [on\|off]]` | Tools & Skills | List installed plugins and their status | out of scope |
| `/help` |  | `[<page>\|skills\|<filter>]` | Info | Show available commands (/help skills lists skill commands, /help <text> filters) | both |
| `/palette` |  |  | Info | Open the fuzzy command palette (also Ctrl+P) | out of scope |
| `/restart` |  |  | Session | Gracefully restart the gateway after draining active runs | gateway |
| `/usage` |  | `[reset [--force]]` | Info | Show token usage and rate limits; `reset` redeems a banked Codex limit reset | both |
| `/login` |  |  | Info | Sign in with a Nous account (keeps your connectors) | out of scope |
| `/billing` |  | `[topup\|upgrade]` | Info | Your Nous balance and plan; `topup` adds credits, `upgrade` changes your plan | out of scope |
| `/insights` |  | `[days]` | Info | Show usage insights and analytics | both |
| `/platforms` |  | `[list\|pause <name>\|resume <name>]` | Info | Show messaging platform status; pause or resume a failing platform's reconnects | both |
| `/copy` |  | `[number]` | Info | Copy the last assistant response to clipboard | CLI |
| `/paste` |  |  | Info | Attach clipboard image from your clipboard | CLI |
| `/image` |  | `<path>` | Info | Attach a local image file for your next prompt | CLI |
| `/update` |  |  | Info | Update Hermes Agent to the latest version | out of scope |
| `/version` | `/v` |  | Info | Show Hermes Agent version | both |
| `/debug` |  | `[upload\|nous upload\|local]` | Info | Debug report (versions, config keys, error counts; no log text): shows the privacy notice; /debug upload shares links | both |
| `/quit` | `/exit` | `[--delete]` | Exit | Exit the CLI (use --delete to also remove session history) | CLI |

</details>

### Models and providers

```sh
hermes-rs model                    # interactive provider/model picker
hermes-rs config set model.provider openrouter
hermes-rs config set model.default anthropic/claude-sonnet-4.6
hermes-rs config set OPENROUTER_API_KEY sk-or-...     # UPPER_SNAKE keys go to .env
```

Custom OpenAI-compatible endpoint and fallback chain in `config.yaml`:

```yaml
model:
  provider: custom
  base_url: http://127.0.0.1:8080/v1
  default: my-model
  api_key: ${HERMES_MODEL_API_KEY}
providers:
  my-gateway:
    base_url: https://gateway.example.com/v1
    api_key: ${MY_GATEWAY_KEY}
fallback_providers:
  - provider: openrouter
    model: deepseek/deepseek-chat
```

API keys only: provider OAuth logins and credential pools are not supported.

### Profiles

```sh
hermes-rs profile create work --clone      # copy config, .env, SOUL.md, skills
hermes-rs profile list
hermes-rs -p work                          # run with a profile
hermes-rs profile use work                 # make it the sticky default
```

### Memory backends

| Backend | Storage | Prompt |
|---|---|---|
| `builtin` (default) | `memories/MEMORY.md`, `USER.md` — upstream format | full entries |
| `okf` | Markdown wiki `memories/wiki/` (OKF v0.3) | index of articles + USER facts |
| `sqlite` | `memories/memory.db` with FTS5 | index of articles + USER facts |

```sh
hermes-rs memory status
hermes-rs memory backend okf --import      # or --no-import; asks when omitted
hermes-rs memory backend builtin           # back to the upstream format
```

Originals are backed up to `memories/backup-<timestamp>/`. With `okf`/`sqlite`, articles are mirrored into `MEMORY.md`/`USER.md` so Python Hermes keeps working, and edits Python makes there are imported back. Each article is limited by `hermes_rs.memory.article_char_limit` (default 8000).

### Skills

```sh
hermes-rs skills list
hermes-rs skills audit                     # security-scan installed skills
hermes-rs skills uninstall <name>
```

Skills live in `~/.hermes/skills/<category>/<name>/SKILL.md`; the agent can create and patch its own skills. The skills hub is not part of hermes-rs.

### Tools, toolsets and approvals

```sh
hermes-rs tools list
hermes-rs tools disable web --platform cli
hermes-rs tools enable web
hermes-rs chat -t terminal,file -q "list large files"
```

Dangerous commands need approval. `approvals.mode` is `smart` (an LLM judges flagged commands), `manual` or `off`; `--yolo` disables prompts for one run. Docker sandboxing: `terminal.backend: docker`.

### MCP servers

```sh
hermes-rs mcp add time -- uvx mcp-server-time
hermes-rs mcp add notion --url https://mcp.notion.com/mcp --auth oauth
hermes-rs mcp login notion
hermes-rs mcp list
hermes-rs mcp test time
```

### Hooks

Shell hooks in `config.yaml` receive a JSON payload on stdin; first use asks for consent (`--accept-hooks` approves non-interactively).

```yaml
hooks:
  pre_tool_call:
    - matcher: "terminal|patch"
      command: ~/.hermes/hooks/guard.sh
      timeout: 10
```

```sh
hermes-rs hooks list
hermes-rs hooks test pre_tool_call
hermes-rs hooks doctor
```

### Cron jobs

```sh
hermes-rs cron create "0 9 * * *" "Summarize my unread GitHub notifications" --name morning --deliver telegram
hermes-rs cron create 30m "Check the build status" --deliver local
hermes-rs cron list --all
hermes-rs cron runs <job_id>
hermes-rs cron pause <job_id>
```

Jobs run inside the gateway (`hermes-rs gateway run`); `hermes-rs cron tick` runs due jobs once. Delivery targets: `origin`, `local`, `telegram`, `discord`, `<platform>:<chat_id>`.

### Messaging gateway

```sh
hermes-rs config set TELEGRAM_BOT_TOKEN 123456:ABC...
hermes-rs config set DISCORD_BOT_TOKEN ...
hermes-rs gateway setup                    # interactive platform setup
hermes-rs gateway run                      # foreground
hermes-rs gateway status
```

**Pairing**: without `TELEGRAM_ALLOWED_USERS`/`DISCORD_ALLOWED_USERS`, unknown users receive a pairing code:

```sh
hermes-rs pairing list
hermes-rs pairing approve telegram ABCD1234
hermes-rs pairing revoke telegram 123456789
```

**Webhooks**: enable with `WEBHOOK_ENABLED=true` (port 8644), then add routes:

```sh
hermes-rs webhook subscribe github-push --events push --signature github \
  --prompt "Summarize the push to {repository.full_name}" --deliver telegram
hermes-rs webhook list
hermes-rs webhook test github-push
```

### OpenAI-compatible API server

Set a key of at least 16 characters; the gateway then serves the API on port 8642 (`API_SERVER_PORT`, `API_SERVER_HOST` override):

```sh
hermes-rs config set API_SERVER_KEY "$(openssl rand -hex 24)"
hermes-rs gateway run
```

```sh
curl http://127.0.0.1:8642/v1/models -H "Authorization: Bearer $API_SERVER_KEY"
curl http://127.0.0.1:8642/v1/chat/completions \
  -H "Authorization: Bearer $API_SERVER_KEY" -H "Content-Type: application/json" \
  -d '{"model":"hermes-agent","messages":[{"role":"user","content":"Hello"}],"stream":false}'
curl http://127.0.0.1:8642/v1/responses \
  -H "Authorization: Bearer $API_SERVER_KEY" -H "Content-Type: application/json" \
  -d '{"model":"hermes-agent","input":"What time is it?"}'
```

Also available: `/v1/runs` (with approvals, clarify, steer and `Idempotency-Key`), `/v1/capabilities`, `/v1/skills`, `/v1/toolsets`, `/health`, `/api/sessions`, `/api/jobs`. The response header `X-Hermes-Session-Id` names the stored session.

### Web UI

The dashboard is a separate download (release asset `hermes-rs-webui_<version>.tar.gz`, SHA-256 verified, unpacked to `~/.hermes/cache/webui/<version>/`).

```sh
hermes-rs config set hermes_rs.webui.enabled true
hermes-rs dashboard                        # prints a one-time launch link and opens the browser
hermes-rs dashboard --no-open --host 127.0.0.1 --port 9119
hermes-rs dashboard password --username admin     # sets dashboard.basic_auth
hermes-rs dashboard --status
hermes-rs dashboard --stop
```

Pages: chat, sessions, cron, skills, profiles, config, keys, models, logs, pairing, webhooks, channels, MCP, analytics, system. Set a password before binding to anything but loopback.

### Local speech-to-text

```sh
hermes-rs stt install                      # default quant Q8_0 (528 MB)
hermes-rs stt install --quant Q4_K_M --language de
hermes-rs stt languages
hermes-rs stt transcribe --input note.ogg --output note.txt --language en
```

Downloads the transcribe.cpp v0.6.0 runtime and `cohere-transcribe-2.0-nano-<QUANT>.gguf` to `~/.hermes/cache/stt/` (SHA-256 pinned) and configures it as the upstream command provider, so voice notes in Telegram/Discord are transcribed locally. Requires `ffmpeg`. Supported platforms: Linux x86_64/aarch64, macOS arm64/x86_64, Windows x86_64. Languages: en, fr, de, it, es, pt, el, nl, pl, zh, ja, ko, vi, ar (others → auto-detect).

### Configuration reference `hermes_rs.*`

```yaml
hermes_rs:
  webui: {enabled: false, host: "127.0.0.1", port: 9119}
  memory: {backend: builtin, article_char_limit: 8000}   # builtin | okf | sqlite
  agent: {concise: false}      # short, precise answers in the user's language
  stt: {quant: Q8_0}           # Q4_K_M | Q5_K_M | Q6_K | Q8_0 | F16 | BF16
```

```sh
hermes-rs config show
hermes-rs config get memory.memory_enabled
hermes-rs config set hermes_rs.agent.concise true
hermes-rs config unset hermes_rs.agent.concise
hermes-rs config path
```

### Logs and doctor

```sh
hermes-rs logs                             # agent.log, last 50 lines
hermes-rs logs gateway -f
hermes-rs logs errors --since 1h --level WARNING
hermes-rs doctor
hermes-rs status --full
```

## Deployment

### VPS (Linux, systemd)

```sh
# 1. as root: create an unprivileged user
adduser --disabled-password hermes
loginctl enable-linger hermes              # keep user services running after logout
# 2. as that user
su - hermes
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
. ~/.profile                               # or open a new shell
hermes-rs setup
hermes-rs gateway install                  # writes ~/.config/systemd/user/hermes-gateway.service
hermes-rs gateway status
journalctl --user -u hermes-gateway -f
```

`gateway install --system --run-as-user hermes` installs a system unit instead. For the example home `/home/hermes/.hermes`, the generated user unit is:

```ini
[Unit]
Description=Hermes Agent Gateway - Messaging Platform Integration
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart="/home/hermes/.local/bin/hermes-rs" "gateway" "run"
WorkingDirectory=/home/hermes/.hermes
Environment="PATH=/home/hermes/.local/bin:/usr/local/bin:/usr/bin:/bin"

Environment="HERMES_HOME=/home/hermes/.hermes"
Environment="HERMES_SUPERVISED_CHILD=1"
Restart=always
RestartSec=5
RestartForceExitStatus=75
SuccessExitStatus=75
RestartPreventExitStatus=78
KillMode=mixed
KillSignal=SIGTERM
ExecReload=/bin/kill -USR1 $MAINPID
TimeoutStopSec=70
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=default.target
```

### macOS (launchd)

```sh
hermes-rs gateway install                  # writes ~/Library/LaunchAgents/ai.hermes.gateway.plist
hermes-rs gateway status
hermes-rs logs gateway -f
```

Generated plist for the example home `/Users/me/.hermes`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>ai.hermes.gateway</string>

    <key>ProgramArguments</key>
    <array>
        <string>/Users/me/.local/bin/hermes-rs</string>
        <string>gateway</string>
        <string>run</string>
        <string>--external-supervisor</string>
    </array>
    
    <key>WorkingDirectory</key>
    <string>/Users/me/.hermes</string>
    
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/Users/me/.local/bin:/usr/local/bin:/usr/bin:/bin</string>

        <key>HERMES_HOME</key>
        <string>/Users/me/.hermes</string>
        <key>HERMES_SUPERVISED_CHILD</key>
        <string>1</string>
    </dict>

    <key>LimitLoadToSessionType</key>
    <array>
        <string>Aqua</string>
        <string>Background</string>
    </array>
    
    <key>RunAtLoad</key>
    <true/>
    
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>

    <key>ThrottleInterval</key>
    <integer>30</integer>

    <key>ExitTimeOut</key>
    <integer>60</integer>

    <key>StandardOutPath</key>
    <string>/Users/me/.hermes/logs/gateway.log</string>
    
    <key>StandardErrorPath</key>
    <string>/Users/me/.hermes/logs/gateway.error.log</string>
</dict>
</plist>
```

Named profiles get their own unit (`hermes-gateway-<profile>`, `ai.hermes.gateway-<profile>`).

### Docker

```sh
docker run -it --rm -v hermes-data:/opt/data ghcr.io/donmikone/hermes-rust:latest setup
docker run -d --name hermes --restart unless-stopped \
  -v hermes-data:/opt/data --env-file hermes.env -p 127.0.0.1:8642:8642 \
  ghcr.io/donmikone/hermes-rust:latest
```

`compose.yaml`:

```yaml
services:
  hermes:
    image: ghcr.io/donmikone/hermes-rust:latest
    restart: unless-stopped
    env_file: hermes.env            # e.g. OPENROUTER_API_KEY, TELEGRAM_BOT_TOKEN, API_SERVER_KEY
    environment:
      API_SERVER_HOST: 0.0.0.0
    ports:
      - "127.0.0.1:8642:8642"
    volumes:
      - hermes-data:/opt/data
      # Optional, for terminal.backend: docker. Grants root-equivalent access to the host!
      # - /var/run/docker.sock:/var/run/docker.sock
volumes:
  hermes-data:
```

Mounting the Docker socket lets the agent control the host's Docker daemon; only do it on a dedicated machine.

### Reverse proxy (Caddy)

```caddy
api.example.com {
    reverse_proxy 127.0.0.1:8642
}
hermes.example.com {
    reverse_proxy 127.0.0.1:9119
}
```

Caddy handles TLS automatically. Never expose the API server or dashboard publicly without authentication: the API requires `API_SERVER_KEY`; protect the dashboard with `hermes-rs dashboard password` (`dashboard.basic_auth`).

### Updates

Rerun the installer (optionally with `HERMES_RS_VERSION`), or `docker pull ghcr.io/donmikone/hermes-rust:latest` and recreate the container. Then `hermes-rs gateway restart`.

### Backup and restore

Everything lives in the Hermes home. Stop the gateway first, then:

```sh
hermes-rs gateway stop
tar czf hermes-backup.tgz -C ~ .hermes
# restore
tar xzf hermes-backup.tgz -C ~ && hermes-rs gateway start
```

### Uninstall

```sh
hermes-rs gateway uninstall
rm ~/.local/bin/hermes-rs
# remove the "# hermes-rs command" PATH lines from ~/.bashrc, ~/.zshrc or ~/.profile
rm -rf ~/.hermes                           # optional: deletes all data (shared with Python Hermes!)
```

### Running alongside Python Hermes, migration

hermes-rs and Python Hermes can share one home; just don't run both gateways for the same profile (hermes-rs exits with code 3 while the Python gateway runs). To migrate, `hermes gateway stop`, then `hermes-rs gateway install`. To go back, `hermes-rs gateway uninstall` and start the Python gateway; with an `okf`/`sqlite` memory backend, switch back with `hermes-rs memory backend builtin` first.

## Troubleshooting

| Symptom | Fix |
|---|---|
| Exit code 3, "a Python Hermes gateway … owns this profile" | Stop it with `hermes gateway stop` or use another profile (`-p`). |
| `config.yaml is version <N>; current is 57` | Run upstream `hermes` once to migrate; hermes-rs does not migrate. |
| `state.db schema v<N> differs from supported v35; opened read-only` | Same: run upstream `hermes` once. |
| `Web UI is disabled …` | `hermes-rs config set hermes_rs.webui.enabled true`. |
| Port 8642/9119 in use | `hermes-rs dashboard --status` / `--stop`, or change `API_SERVER_PORT` / `--port`. |
| `run 'hermes-rs stt install'` | The model for `hermes_rs.stt.quant` is missing; install it. |
| STT not supported on Windows arm64 | Use a cloud STT provider (`stt.provider`). |
| Anything else | `hermes-rs doctor`, `hermes-rs logs errors`. |

## FAQ

**How does hermes-rs differ from Hermes Agent?** It is an unofficial Rust reimplementation of the CLI, gateway, API and dashboard backend. It uses much less memory and starts instantly, but leaves out some upstream features (see [PARITY](docs/PARITY.md)).

**Can I run it in parallel with Python Hermes?** Yes, on the same home. Only one gateway may own a profile; hermes-rs refuses to start (exit 3) while a Python gateway owns it.

**How much RAM does it need?** About 15 MiB peak for a one-shot run and 18 MiB for an idle gateway owner on macOS arm64 (Python Hermes: 170/323 MiB); see [Benchmarks](#benchmarks) and [docs/BENCHMARKS.md](docs/BENCHMARKS.md); the binary has no runtime besides itself.

**Which models are supported?** Every provider compiled into upstream's registry with an API key, plus any OpenAI-compatible endpoint (vLLM, llama.cpp, Ollama, LM Studio, …).

**Does it work on Windows?** Yes, x86_64 and arm64 binaries are released; install with `install.ps1`. Local STT needs x86_64.

**What about privacy?** Data stays in your Hermes home; only the LLM provider you configure sees prompts. Local STT transcribes voice notes on-device.

**Are plugins, browser automation or code execution supported?** No, these are out of scope; see [PARITY](docs/PARITY.md#out-of-scope).

**How do I update?** Rerun the installer; there is no `update` command.

## License and affiliation

Unofficial Rust port of Hermes Agent by Nous Research; not affiliated with or endorsed by Nous Research. Upstream: <https://github.com/NousResearch/hermes-agent> @ `b071c23b`. MIT License — see [LICENSE](LICENSE) and [NOTICE](NOTICE).
