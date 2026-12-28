# hermes-rs: Hermes Agent in Rust

**hermes-rs** ist ein schneller, speichersparender Rust-Port von [Nous Researchs Hermes Agent](https://github.com/NousResearch/hermes-agent): ein selbstlernender KI-Agent mit dauerhaftem Gedächtnis, Skills, MCP, Telegram-/Discord-/Mattermost-/Slack-/Webhook-Gateway, Cron-Jobs und OpenAI-kompatiblem API-Server — als eine einzige statische Binärdatei.

```sh
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
```

[![CI](https://github.com/donmikone/hermes-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/donmikone/hermes-rust/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/donmikone/hermes-rust)](https://github.com/donmikone/hermes-rust/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[English](README.md) · [Website](https://donmikone.github.io/hermes-rust/) · [Paritätsmatrix](docs/PARITY.md)

## Inhalt

- [Über das Projekt und Motivation](#über-das-projekt-und-motivation)
- [Funktionen](#funktionen)
- [Benchmarks](#benchmarks)
- [Kompatibilität](#kompatibilität)
- [Installation](#installation)
- [Onboarding](#onboarding)
- [Benutzung](#benutzung)
- [Deployment](#deployment)
- [Fehlerbehebung](#fehlerbehebung)
- [FAQ](#faq)
- [Lizenz und Zugehörigkeit](#lizenz-und-zugehörigkeit)

## Über das Projekt und Motivation

[Hermes Agent](https://github.com/NousResearch/hermes-agent) von Nous Research ist ein sich selbst verbessernder persönlicher KI-Agent: Er merkt sich Dinge über dich und seine Umgebung, schreibt und nutzt Skills wieder, spricht über Terminal, Telegram, Discord, Mattermost, Slack oder eine API mit dir und führt geplante Aufgaben selbstständig aus. Er ist in Python geschrieben und kommt als rund 230 MB große virtuelle Umgebung, die im Leerlauf etwa 300 MB RAM braucht.

hermes-rs portiert denselben Agenten nach Rust, damit er dort läuft, wo Python zu schwer ist: kleine VPS, Raspberry Pi, Container und Heimserver im Dauerbetrieb. Ziele, in dieser Reihenfolge:

1. **Gleiches Verhalten, gleiche Dateien.** hermes-rs folgt Upstream auf einem festen Commit und liest/schreibt dasselbe Hermes-Home; du kannst zwischen beiden Implementierungen wechseln oder beide parallel nutzen. Abweichungen stehen Zeile für Zeile in [docs/PARITY.md](docs/PARITY.md).
2. **Geschwindigkeit und Speicher.** Eine statische Binärdatei, Start in Millisekunden, etwa 15–20 MB RSS für das dauerhaft laufende Gateway (siehe [Benchmarks](#benchmarks)).
3. **Einfacher Betrieb.** Installation per Einzeiler, geführtes `hermes-rs setup`, systemd/launchd-Units über `hermes-rs gateway install` und ein Docker-Image.

Schwere optionale Teile – Web-Dashboard und lokale Spracherkennung – werden erst geladen, wenn du sie aktivierst. Es ist ein inoffizieller Community-Port und nicht mit Nous Research verbunden.

## Funktionen

- **Eine statische Binärdatei**, schneller Start, wenig RAM; kein Python, kein Node.
- **Gleiches Hermes-Home**: liest und schreibt dieselben Dateien `config.yaml`, `.env`, `SOUL.md`, `memories/`, `skills/`, `cron/` und `state.db` (Schema v35) wie Upstream Hermes Agent @ [`b071c23b`](https://github.com/NousResearch/hermes-agent/tree/b071c23b08aaf0a03b78b010df03ebee072cc793).
- **Provider**: alle Upstream-Provider-Profile einkompiliert (OpenRouter, Anthropic, OpenAI, DeepSeek, …), eigene OpenAI-kompatible Endpunkte, Fallback-Ketten mit Cooldown, Prompt-Caching, Responses-API.
- **Agent-Loop** mit Tool-Batching, Unterbrechen/Steuern, Kontextkompression mit Lineage, Background-Review, Subagenten (`delegate_task`), Shell-Hooks.
- **Tools**: Dateien (inkl. Textextraktion aus PDF/DOCX/XLSX/PPTX/EPUB), Terminal (lokal und Docker), Websuche/-extraktion, Todo, Rückfragen, Sitzungssuche, Skills, Cron — mit smarter Befehlsfreigabe.
- **Memory-Backends**: Upstream-`MEMORY.md`/`USER.md`, ein OKF-Markdown-Wiki oder SQLite mit Volltextsuche.
- **MCP-Client**: stdio, Streamable HTTP, SSE; Sampling, Elicitation, OAuth, Event-Tools.
- **Gateway**: Telegram, Discord, Mattermost, Slack und Webhooks, Pairing, Delivery-Ledger, Multi-Profil-Hosting.
- **OpenAI-kompatible API**: `/v1/chat/completions`, `/v1/responses`, `/v1/runs`, `/v1/models`.
- **Oberflächen**: REPL, Vollbild-TUI (`--tui`), optionales Svelte-Web-Dashboard.
- **Lokale Spracherkennung** in 14 Sprachen über transcribe.cpp, oder Cloud-STT.

## Benchmarks

Gemessen mit `scripts/bench.sh` am 13.12.2026 (Apple M2 Max, 32 GB RAM, macOS 26.6.2) gegen einen lokalen Mock-Provider; gemessen wird also der Agent, nicht ein Modell. Methode und Anmerkungen: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

| | Python Hermes (upstream @ b071c23b, Python 3.14.5) | hermes-go 0.2.0 | hermes-rs 0.1.0 |
|---|---|---|---|
| `--version` (ms, Mittel ± σ) | 627.8 ± 85.5 | 9.4 ± 2.7 | 5.7 ± 0.4 |
| One-Shot `chat -q hi` gegen Mock-Provider (ms) | 1609.4 ± 129.4 | 18.1 ± 0.6 | 18.8 ± 5.3 |
| Spitzen-RSS des One-Shot-Prozesses (MiB) | 169.8 | 25.9 | 14.5 |
| Idle-RSS des langlebigen Prozesses nach 10 s (MiB) | 322.6 | 24.7 | 17.9 |
| Binärgröße (MiB) | — | 19.5 | 40.8 |
| Installationsgröße (MiB) | 234.4 (venv) | 19.5 | 40.8 |

Idle-RSS: der Gateway-Owner (`gateway run`, ohne Plattformen) bei Python und Rust; `hermes-go serve` bei Go, das keinen Owner kennt.

## Kompatibilität

hermes-rs nutzt **dasselbe Hermes-Home** wie Python-Hermes (`~/.hermes`, `HERMES_HOME` oder ein Profil unter `profiles/<name>/`). Beide lassen sich nebeneinander installieren.

- Ein Profil hat immer genau einen Owner (Gateway, State, Cron). Der erste `hermes-rs`-Prozess wird Owner; weitere `hermes-rs`-Prozesse (CLI, TUI, Dashboard) verbinden sich als Client mit ihm.
- Gehört das Profil einem **Python**-Hermes-Gateway, verweigert jeder `hermes-rs`-Befehl, der Agent, State, Cron, Gateway, API oder Dashboard braucht, den Start mit Exit-Code `3`:

  ```text
  hermes-rs: a Python Hermes gateway (pid <PID>) owns this profile (<HOME>). Stop it first (hermes gateway stop) or use another profile (-p).
  ```
- Eine `state.db` mit anderer Schema-Version als 35 wird nur lesend geöffnet. Eine `config.yaml` älter als Version 57 erzeugt eine Warnung; hermes-rs migriert nie — einmal Upstream-`hermes` starten.
- Rust-eigene Einstellungen liegen unter dem Key `hermes_rs:`, den Python-Hermes ignoriert.

Alle Funktionszeilen stehen in [docs/PARITY.md](docs/PARITY.md), die gemeinsamen Dateiformate in [docs/WIRE_FORMATS.md](docs/WIRE_FORMATS.md).

## Installation

### Linux und macOS (Einzeiler)

```sh
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
# Spiegel:
curl -fsSL https://donmikone.github.io/hermes-rust/install.sh | sh
```

Der Installer lädt das Release-Archiv für deine Plattform, prüft es gegen `checksums.txt`, installiert `hermes-rs` atomar, trägt das Verzeichnis in die `PATH`-Variable deiner Shell-rc-Datei ein und startet zum Schluss `hermes-rs setup`, wenn ein Terminal verfügbar ist. Umgebungsvariablen:

| Variable | Standard | Wirkung |
|---|---|---|
| `HERMES_RS_VERSION` | neueste | Zu installierender Release-Tag, z. B. `v0.1.0` |
| `HERMES_RS_INSTALL_DIR` | `~/.local/bin` | Zielverzeichnis |
| `HERMES_RS_DOWNLOAD_URL` | GitHub-Releases | Basis-URL der Release-Assets |
| `HERMES_RS_NO_MODIFY_PATH` | nicht gesetzt | `1` lässt Shell-rc-Dateien unverändert |
| `HERMES_RS_SKIP_SETUP` | nicht gesetzt | `1` überspringt `hermes-rs setup` nach der Installation |

```sh
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh \
  | HERMES_RS_VERSION=v0.1.0 HERMES_RS_INSTALL_DIR=/usr/local/bin HERMES_RS_SKIP_SETUP=1 sh
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.ps1 | iex
```

Installiert nach `%LOCALAPPDATA%\hermes-rs\bin` und ergänzt den Benutzer-`PATH`. Unterstützt `HERMES_RS_VERSION`, `HERMES_RS_INSTALL_DIR`, `HERMES_RS_DOWNLOAD_URL` und `HERMES_RS_NO_MODIFY_PATH`.

### Manueller Download

Release-Assets: `hermes-rs_<version>_<os>_<arch>.tar.gz` (Windows: `.zip`; Linux-glibc-Builds: `_gnu.tar.gz`), `hermes-rs-webui_<version>.tar.gz` und `checksums.txt`. Die Linux-musl-Builds sind statisch und laufen auf jeder Distribution; die gnu-Builds laden die lokalen STT-Bibliotheken. `install.sh` wählt auf glibc ≥ 2.28 automatisch gnu (überschreiben: `HERMES_RS_LIBC=musl|gnu`).

| OS | `<arch>` | Rust-Target | Typische Hardware |
|---|---|---|---|
| `linux` | `amd64` | `x86_64-unknown-linux-musl` | PCs, Server, VPS |
| `linux` | `arm64` | `aarch64-unknown-linux-musl` | Raspberry Pi 3/4/5 und Zero 2 W (64-Bit-System), ARM-Server |
| `linux` | `amd64` (gnu) | `x86_64-unknown-linux-gnu` (glibc ≥ 2.28) | Standard auf glibc-Systemen; nötig für lokales STT |
| `linux` | `arm64` (gnu) | `aarch64-unknown-linux-gnu` (glibc ≥ 2.28) | Standard auf glibc-Systemen; nötig für lokales STT |
| `linux` | `armv7` | `armv7-unknown-linux-musleabihf` | Raspberry Pi 2/3/4/5 und Zero 2 W mit 32-Bit-Raspberry-Pi-OS, andere ARMv7-Boards |
| `linux` | `386` | `i686-unknown-linux-musl` | 32-Bit-x86-PCs |
| `linux` | `riscv64` | `riscv64gc-unknown-linux-musl` | RISC-V-Boards (VisionFive 2, Milk-V) |
| `darwin` | `amd64` | `x86_64-apple-darwin` | Intel-Macs |
| `darwin` | `arm64` | `aarch64-apple-darwin` | Apple-Silicon-Macs |
| `windows` | `amd64` | `x86_64-pc-windows-msvc` | Windows x64 |
| `windows` | `arm64` | `aarch64-pc-windows-msvc` | Windows on ARM |
| `windows` | `386` | `i686-pc-windows-msvc` | 32-Bit-Windows |

ARMv6 (Raspberry Pi 1 und Zero/Zero W) wird nicht unterstützt.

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

### Aus dem Quelltext bauen

```sh
git clone https://github.com/donmikone/hermes-rust && cd hermes-rust
cargo build --release
./target/release/hermes-rs --version
```

Die optionale Web-UI wird separat gebaut: `cd webui && pnpm install && pnpm build`.

### Docker

```sh
docker run -it --rm -v hermes-data:/opt/data ghcr.io/donmikone/hermes-rust:latest setup
docker run -d --name hermes --restart unless-stopped -v hermes-data:/opt/data ghcr.io/donmikone/hermes-rust:latest
```

Das Image (`linux/amd64`, `linux/arm64`, `linux/arm/v7`, `linux/386`, `linux/riscv64`) läuft als UID 10000 mit `HERMES_HOME=/opt/data`; Standardbefehl ist `gateway run`.

## Onboarding

`hermes-rs setup` startet automatisch beim ersten Aufruf ohne `config.yaml` (und am Ende des Installers). Flags: `--non-interactive`, `--reset`, `--reconfigure`, `--quick`. Es schreibt nur Upstream-Keys und `hermes_rs.*`:

| # | Frage | Geschrieben nach |
|---|---|---|
| 1 | Provider, API-Key, Modell | `model.provider`, `model.default` (custom: `model.base_url`, `model.api_key: ${HERMES_MODEL_API_KEY}`); der Key landet in `.env` (z. B. `OPENROUTER_API_KEY`) |
| 2 | Memory-Backend: `builtin`, `okf`, `sqlite` | `hermes_rs.memory.backend` (Wechsel mit Import, siehe [Memory](#memory-backends)) |
| 3 | Memory/User-Größe (builtin) bzw. Prompt-Budget für Index/USER (okf, sqlite): Klein 2.200/1.375 · **Mittel 4.400/2.750** · Groß 8.800/5.500 · Benutzerdefiniert (Zeichen, ~2,75 Zeichen pro Token) | `memory.memory_char_limit`, `memory.user_char_limit` |
| 4 | Kurz-Modus (Standard nein) | `hermes_rs.agent.concise` |
| 5 | Web-UI (Standard nein), Host und Port | `hermes_rs.webui.enabled`, `.host`, `.port` |
| 6 | Lokales STT: Quantisierung (`Q4_K_M` 335 MB, `Q5_K_M` 386 MB, `Q6_K` 421 MB, **`Q8_0` 528 MB**, `F16`/`BF16` 942 MB), zeigt die 14 Sprachen, Standardsprache; danach läuft `stt install` | `hermes_rs.stt.quant`, `stt.provider`, `stt.providers.transcribe_cpp`, `stt.language` |
| 7 | Telegram/Discord/Mattermost/Slack (optional): Bot-Token, erlaubte User-IDs (bei Mattermost zusätzlich die Server-URL, bei Slack das App-Token; Slack schreibt vorher `slack-manifest.json`) | `.env`: `TELEGRAM_BOT_TOKEN`, `TELEGRAM_ALLOWED_USERS`, `DISCORD_BOT_TOKEN`, `DISCORD_ALLOWED_USERS`, `MATTERMOST_URL`, `MATTERMOST_TOKEN`, `MATTERMOST_ALLOWED_USERS`, `SLACK_BOT_TOKEN`, `SLACK_APP_TOKEN`, `SLACK_ALLOWED_USERS`; `platforms.<name>.enabled: true` |

Die Dialogtexte des Assistenten sind englisch.

## Benutzung

### REPL, TUI und One-Shot

```sh
hermes-rs                          # interaktive REPL (Verlauf in ~/.hermes/.hermes_history)
hermes-rs --tui                    # Vollbild-TUI
hermes-rs chat -q "Fasse README.md zusammen"   # einzelne Anfrage
hermes-rs -z "Was ist 2+2?"        # One-Shot: gibt nur die Antwort aus
hermes-rs -c                       # letzte Sitzung fortsetzen
hermes-rs -r latest                # per ID, Titel oder 'latest' fortsetzen
hermes-rs -m anthropic/claude-sonnet-4.6 --provider openrouter
hermes-rs --yolo                   # keine Freigabe-Abfragen für gefährliche Befehle
```

`--cli` erzwingt die REPL, auch wenn `display.interface: tui` gesetzt ist.

### Slash-Commands

In REPL oder TUI `/` tippen für Autovervollständigung; `/help` listet alles. Die Tabelle ist aus der eingebauten Registry (Upstream `hermes_cli/commands.py`) generiert. „CLI“ = nur REPL/TUI, „gateway“ = nur Messaging-Plattformen, „out of scope“ = gibt einen „not available in hermes-rs“-Hinweis aus.

<details><summary>Alle Slash-Commands</summary>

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

### Modelle und Provider

```sh
hermes-rs model                    # interaktive Provider-/Modellauswahl
hermes-rs config set model.provider openrouter
hermes-rs config set model.default anthropic/claude-sonnet-4.6
hermes-rs config set OPENROUTER_API_KEY sk-or-...     # UPPER_SNAKE-Keys landen in .env
```

Eigener OpenAI-kompatibler Endpunkt und Fallback-Kette in `config.yaml`:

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

Nur API-Keys: Provider-OAuth-Logins und Credential-Pools werden nicht unterstützt.

### Profile

```sh
hermes-rs profile create work --clone      # Config, .env, SOUL.md, Skills kopieren
hermes-rs profile list
hermes-rs -p work                          # mit Profil starten
hermes-rs profile use work                 # als Standard festlegen
```

### Memory-Backends

| Backend | Speicher | Im Prompt |
|---|---|---|
| `builtin` (Standard) | `memories/MEMORY.md`, `USER.md` — Upstream-Format | vollständige Einträge |
| `okf` | Markdown-Wiki `memories/wiki/` (OKF v0.3) | Artikel-Index + USER-Fakten |
| `sqlite` | `memories/memory.db` mit FTS5 | Artikel-Index + USER-Fakten |

```sh
hermes-rs memory status
hermes-rs memory backend okf --import      # oder --no-import; ohne Flag wird gefragt
hermes-rs memory backend builtin           # zurück zum Upstream-Format
```

Originale werden nach `memories/backup-<Zeitstempel>/` gesichert. Bei `okf`/`sqlite` werden Artikel nach `MEMORY.md`/`USER.md` gespiegelt, damit Python-Hermes weiter funktioniert; dortige Änderungen von Python werden zurückimportiert. Jeder Artikel ist durch `hermes_rs.memory.article_char_limit` begrenzt (Standard 8000).

### Skills

```sh
hermes-rs skills list
hermes-rs skills audit                     # installierte Skills auf Sicherheit prüfen
hermes-rs skills uninstall <name>
```

Skills liegen unter `~/.hermes/skills/<kategorie>/<name>/SKILL.md`; der Agent kann eigene Skills anlegen und ändern. Der Skills-Hub ist nicht Teil von hermes-rs.

### Tools, Toolsets und Freigaben

```sh
hermes-rs tools list
hermes-rs tools disable web --platform cli
hermes-rs tools enable web
hermes-rs chat -t terminal,file -q "große Dateien auflisten"
```

Gefährliche Befehle brauchen eine Freigabe. `approvals.mode` ist `smart` (ein LLM bewertet markierte Befehle), `manual` oder `off`; `--yolo` schaltet Abfragen für einen Lauf ab. Docker-Sandbox: `terminal.backend: docker`.

### MCP-Server

```sh
hermes-rs mcp add time -- uvx mcp-server-time
hermes-rs mcp add notion --url https://mcp.notion.com/mcp --auth oauth
hermes-rs mcp login notion
hermes-rs mcp list
hermes-rs mcp test time
```

### Hooks

Shell-Hooks in `config.yaml` erhalten ein JSON-Payload auf stdin; beim ersten Einsatz wird nach Zustimmung gefragt (`--accept-hooks` stimmt nicht-interaktiv zu).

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

### Cron-Jobs

```sh
hermes-rs cron create "0 9 * * *" "Fasse meine ungelesenen GitHub-Benachrichtigungen zusammen" --name morning --deliver telegram
hermes-rs cron create 30m "Build-Status prüfen" --deliver local
hermes-rs cron list --all
hermes-rs cron runs <job_id>
hermes-rs cron pause <job_id>
```

Jobs laufen im Gateway (`hermes-rs gateway run`); `hermes-rs cron tick` führt fällige Jobs einmal aus. Zustellziele: `origin`, `local`, `telegram`, `discord`, `mattermost`, `slack`, `<plattform>:<chat_id>` (Slack auch `slack:<channel_id>:<thread_ts>` und `slack:<user_id>`).

### Messaging-Gateway

```sh
hermes-rs config set TELEGRAM_BOT_TOKEN 123456:ABC...
hermes-rs config set DISCORD_BOT_TOKEN ...
hermes-rs config set MATTERMOST_URL https://mm.example.com
hermes-rs config set MATTERMOST_TOKEN ...
hermes-rs config set SLACK_BOT_TOKEN xoxb-...
hermes-rs config set SLACK_APP_TOKEN xapp-...
hermes-rs gateway setup                    # interaktive Plattform-Einrichtung
hermes-rs gateway run                      # im Vordergrund
hermes-rs gateway status
```

**Pairing**: Ohne `TELEGRAM_ALLOWED_USERS`/`DISCORD_ALLOWED_USERS`/`MATTERMOST_ALLOWED_USERS`/`SLACK_ALLOWED_USERS` erhalten unbekannte Nutzer einen Pairing-Code:

```sh
hermes-rs pairing list
hermes-rs pairing approve telegram ABCD1234
hermes-rs pairing revoke telegram 123456789
```

**Mattermost**: In Mattermost einen Bot-Account anlegen (Integrationen → Bot-Accounts → Bot-Account hinzufügen) und das Token kopieren. `MATTERMOST_URL`, `MATTERMOST_TOKEN` und `MATTERMOST_ALLOWED_USERS` (kommagetrennte User-IDs) setzen, dann den Bot in die gewünschten Kanäle einladen. In Kanälen antwortet der Bot nur auf @Erwähnung (änderbar mit `MATTERMOST_REQUIRE_MENTION=false`, `MATTERMOST_FREE_RESPONSE_CHANNELS` und `MATTERMOST_ALLOWED_CHANNELS`); `MATTERMOST_REPLY_MODE=thread` antwortet im Thread. Bilder, Audio und Dokumente an den Bot erreichen den Agenten.

**Slack**: Das App-Manifest mit `hermes-rs slack manifest --write` erzeugen (schreibt `~/.hermes/slack-manifest.json`; ohne `--write` wird das JSON ausgegeben). Auf https://api.slack.com/apps Create New App → From an app manifest wählen und das Manifest einfügen; Socket Mode schaltet das Manifest ein. Ein App-Level-Token mit dem Scope `connections:write` anlegen (Basic Information → App-Level Tokens), die App im Workspace installieren, dann `SLACK_BOT_TOKEN` (`xoxb-…`), `SLACK_APP_TOKEN` (`xapp-…`) und `SLACK_ALLOWED_USERS` (kommagetrennte Member-IDs wie `U01ABC2DEF3`) setzen und den Bot mit `/invite @Hermes` in Kanäle einladen. In Kanälen antwortet der Bot auf @Erwähnung im Thread; `/hermes <befehl>` und die nativen Slash-Commands aus dem Manifest funktionieren ebenfalls. Nach einem Update `hermes-rs slack manifest --write` erneut ausführen, damit neue Befehle registriert werden.

**Webhooks**: mit `WEBHOOK_ENABLED=true` aktivieren (Port 8644), dann Routen anlegen:

```sh
hermes-rs webhook subscribe github-push --events push --signature github \
  --prompt "Fasse den Push nach {repository.full_name} zusammen" --deliver telegram
hermes-rs webhook list
hermes-rs webhook test github-push
```

### OpenAI-kompatibler API-Server

Einen Key mit mindestens 16 Zeichen setzen; dann bedient das Gateway die API auf Port 8642 (`API_SERVER_PORT`, `API_SERVER_HOST` überschreiben das):

```sh
hermes-rs config set API_SERVER_KEY "$(openssl rand -hex 24)"
hermes-rs gateway run
```

```sh
curl http://127.0.0.1:8642/v1/models -H "Authorization: Bearer $API_SERVER_KEY"
curl http://127.0.0.1:8642/v1/chat/completions \
  -H "Authorization: Bearer $API_SERVER_KEY" -H "Content-Type: application/json" \
  -d '{"model":"hermes-agent","messages":[{"role":"user","content":"Hallo"}],"stream":false}'
curl http://127.0.0.1:8642/v1/responses \
  -H "Authorization: Bearer $API_SERVER_KEY" -H "Content-Type: application/json" \
  -d '{"model":"hermes-agent","input":"Wie spät ist es?"}'
```

Außerdem: `/v1/runs` (mit Freigaben, Rückfragen, Steuern und `Idempotency-Key`), `/v1/capabilities`, `/v1/skills`, `/v1/toolsets`, `/health`, `/api/sessions`, `/api/jobs`. Der Response-Header `X-Hermes-Session-Id` nennt die gespeicherte Sitzung.

### Web-UI

Das Dashboard ist ein separater Download (Release-Asset `hermes-rs-webui_<version>.tar.gz`, per SHA-256 geprüft, entpackt nach `~/.hermes/cache/webui/<version>/`).

```sh
hermes-rs config set hermes_rs.webui.enabled true
hermes-rs dashboard                        # gibt einen Einmal-Link aus und öffnet den Browser
hermes-rs dashboard --no-open --host 127.0.0.1 --port 9119
hermes-rs dashboard password --username admin     # setzt dashboard.basic_auth
hermes-rs dashboard --status
hermes-rs dashboard --stop
```

Seiten: Chat, Sessions, Cron, Skills, Profile, Config, Keys, Modelle, Logs, Pairing, Webhooks, Channels, MCP, Analytics, System. Vor dem Binden an etwas anderes als Loopback ein Passwort setzen.

### Lokale Spracherkennung

```sh
hermes-rs stt install                      # Standard-Quantisierung Q8_0 (528 MB)
hermes-rs stt install --quant Q4_K_M --language de
hermes-rs stt languages
hermes-rs stt transcribe --input notiz.ogg --output notiz.txt --language de
```

Lädt die transcribe.cpp-v0.6.0-Laufzeit und `cohere-transcribe-2.0-nano-<QUANT>.gguf` nach `~/.hermes/cache/stt/` (SHA-256 gepinnt) und richtet sie als Upstream-Command-Provider ein, sodass Sprachnachrichten aus Telegram/Discord lokal transkribiert werden. Benötigt `ffmpeg`. Plattformen: Linux x86_64/aarch64 (nur glibc-Build: der statische musl-Build kann die Bibliotheken nicht laden; `install.sh` wählt auf glibc ≥ 2.28 den glibc-Build), macOS arm64/x86_64, Windows x86_64 (transcribe.cpp liefert keine anderen Builds; anderswo meldet `stt install` die Plattform als nicht unterstützt). Sprachen: en, fr, de, it, es, pt, el, nl, pl, zh, ja, ko, vi, ar (andere → automatische Erkennung).

### Konfigurationsreferenz `hermes_rs.*`

```yaml
hermes_rs:
  webui: {enabled: false, host: "127.0.0.1", port: 9119}
  memory: {backend: builtin, article_char_limit: 8000}   # builtin | okf | sqlite
  agent: {concise: false}      # kurze, präzise Antworten in der Sprache des Nutzers
  stt: {quant: Q8_0}           # Q4_K_M | Q5_K_M | Q6_K | Q8_0 | F16 | BF16
  gateway: {operators: {}}     # {telegram: ["123"]}: nur diese Nutzer dürfen approve, deny, pause, sethome
```

```sh
hermes-rs config show
hermes-rs config get memory.memory_enabled
hermes-rs config set hermes_rs.agent.concise true
hermes-rs config unset hermes_rs.agent.concise
hermes-rs config path
```

### Logs und doctor

```sh
hermes-rs logs                             # agent.log, letzte 50 Zeilen
hermes-rs logs gateway -f
hermes-rs logs errors --since 1h --level WARNING
hermes-rs doctor
hermes-rs status --full
```

## Deployment

### VPS (Linux, systemd)

```sh
# 1. als root: unprivilegierten Benutzer anlegen
adduser --disabled-password hermes
loginctl enable-linger hermes              # User-Services laufen nach dem Logout weiter
# 2. als dieser Benutzer
su - hermes
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
. ~/.profile                               # oder neue Shell öffnen
hermes-rs setup
hermes-rs gateway install                  # schreibt ~/.config/systemd/user/hermes-gateway.service
hermes-rs gateway status
journalctl --user -u hermes-gateway -f
```

`gateway install --system --run-as-user hermes` installiert stattdessen eine System-Unit. Für das Beispiel-Home `/home/hermes/.hermes` sieht die erzeugte User-Unit so aus:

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

### Raspberry Pi

Pi 2, 3, 4, 5 und Zero 2 W werden mit 64-Bit- und 32-Bit-Raspberry-Pi-OS (und Ubuntu Server) unterstützt. Der Installer wählt den Build anhand von `uname -m`: `aarch64` nutzt `linux_arm64`, `armv7l`/`armv8l` (32-Bit-System) nutzt `linux_armv7`. Die ARMv6-Modelle Pi 1 und Zero/Zero W (`armv6l`) werden nicht unterstützt.

```sh
uname -m          # aarch64, armv7l oder armv8l
curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
hermes-rs setup
hermes-rs gateway install      # systemd-User-Service, siehe VPS-Schritte oben
sudo loginctl enable-linger "$USER"
```

Das Gateway braucht im Leerlauf etwa 20 MB RSS, ein Pi mit 1 GB hat also reichlich Platz. Lokale Spracherkennung (`hermes-rs stt install`) läuft mit 64-Bit-System auf der CPU; `Q4_K_M` ist das kleinste und schnellste Modell. Auf einem 32-Bit-System einen Cloud-STT-Provider nutzen (`stt.provider`).

### macOS (launchd)

```sh
hermes-rs gateway install                  # schreibt ~/Library/LaunchAgents/ai.hermes.gateway.plist
hermes-rs gateway status
hermes-rs logs gateway -f
```

Erzeugte plist für das Beispiel-Home `/Users/me/.hermes`:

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

Benannte Profile bekommen eine eigene Unit (`hermes-gateway-<profil>`, `ai.hermes.gateway-<profil>`).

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
    env_file: hermes.env            # z. B. OPENROUTER_API_KEY, TELEGRAM_BOT_TOKEN, API_SERVER_KEY
    environment:
      API_SERVER_HOST: 0.0.0.0
    ports:
      - "127.0.0.1:8642:8642"
    volumes:
      - hermes-data:/opt/data
      # Optional für terminal.backend: docker. Entspricht Root-Zugriff auf den Host!
      # - /var/run/docker.sock:/var/run/docker.sock
volumes:
  hermes-data:
```

Mit dem eingebundenen Docker-Socket steuert der Agent den Docker-Daemon des Hosts; nur auf einer dedizierten Maschine verwenden.

### Reverse-Proxy (Caddy)

```caddy
api.example.com {
    reverse_proxy 127.0.0.1:8642
}
hermes.example.com {
    reverse_proxy 127.0.0.1:9119
}
```

Caddy kümmert sich automatisch um TLS. API-Server und Dashboard nie ungeschützt öffentlich machen: Die API verlangt `API_SERVER_KEY`; das Dashboard mit `hermes-rs dashboard password` (`dashboard.basic_auth`) schützen.

### Updates

Installer erneut ausführen (optional mit `HERMES_RS_VERSION`) oder `docker pull ghcr.io/donmikone/hermes-rust:latest` und den Container neu erstellen. Danach `hermes-rs gateway restart`.

### Backup und Wiederherstellung

Alles liegt im Hermes-Home. Erst das Gateway stoppen, dann:

```sh
hermes-rs gateway stop
tar czf hermes-backup.tgz -C ~ .hermes
# Wiederherstellen
tar xzf hermes-backup.tgz -C ~ && hermes-rs gateway start
```

### Deinstallation

```sh
hermes-rs gateway uninstall
rm ~/.local/bin/hermes-rs
# die "# hermes-rs command"-PATH-Zeilen aus ~/.bashrc, ~/.zshrc bzw. ~/.profile entfernen
rm -rf ~/.hermes                           # optional: löscht alle Daten (auch die von Python-Hermes!)
```

### Parallelbetrieb mit Python-Hermes, Migration

hermes-rs und Python-Hermes können sich ein Home teilen; nur nicht beide Gateways für dasselbe Profil betreiben (hermes-rs endet mit Exit-Code 3, solange das Python-Gateway läuft). Migration: `hermes gateway stop`, dann `hermes-rs gateway install`. Zurück: `hermes-rs gateway uninstall` und das Python-Gateway starten; bei `okf`/`sqlite` vorher mit `hermes-rs memory backend builtin` zurückwechseln.

## Fehlerbehebung

| Symptom | Lösung |
|---|---|
| Exit-Code 3, „a Python Hermes gateway … owns this profile“ | Mit `hermes gateway stop` stoppen oder ein anderes Profil nutzen (`-p`). |
| `config.yaml is version <N>; current is 57` | Einmal Upstream-`hermes` zum Migrieren starten; hermes-rs migriert nicht. |
| `state.db schema v<N> differs from supported v35; opened read-only` | Ebenso: einmal Upstream-`hermes` starten. |
| `Web UI is disabled …` | `hermes-rs config set hermes_rs.webui.enabled true`. |
| Port 8642/9119 belegt | `hermes-rs dashboard --status` / `--stop`, oder `API_SERVER_PORT` / `--port` ändern. |
| `run 'hermes-rs stt install'` | Das Modell zu `hermes_rs.stt.quant` fehlt; installieren. |
| STT auf Windows arm64, 32-Bit oder RISC-V nicht unterstützt | Einen Cloud-STT-Provider nutzen (`stt.provider`). |
| Alles andere | `hermes-rs doctor`, `hermes-rs logs errors`. |

## FAQ

**Worin unterscheidet sich hermes-rs von Hermes Agent?** Es ist eine inoffizielle Rust-Neuimplementierung von CLI, Gateway, API und Dashboard-Backend. Es braucht deutlich weniger Speicher und startet sofort, lässt aber einige Upstream-Funktionen weg (siehe [PARITY](docs/PARITY.md)).

**Kann ich es parallel zu Python-Hermes nutzen?** Ja, auf demselben Home. Nur ein Gateway darf ein Profil besitzen; hermes-rs startet nicht (Exit 3), solange ein Python-Gateway es besitzt.

**Wie viel RAM braucht es?** Etwa 15 MiB Spitze für einen One-Shot-Lauf und 18 MiB für einen untätigen Gateway-Owner auf macOS arm64 (Python-Hermes: 170/323 MiB); siehe [Benchmarks](#benchmarks) und [docs/BENCHMARKS.md](docs/BENCHMARKS.md); außer der Binärdatei gibt es keine Laufzeitumgebung.

**Welche Modelle werden unterstützt?** Jeder in Upstreams Registry einkompilierte Provider mit API-Key, dazu jeder OpenAI-kompatible Endpunkt (vLLM, llama.cpp, Ollama, LM Studio, …).

**Läuft es unter Windows?** Ja, es gibt x86_64-, arm64- und 32-Bit-x86-Binaries; Installation mit `install.ps1`. Lokales STT braucht x86_64.

**Wie steht es um den Datenschutz?** Die Daten bleiben im Hermes-Home; nur der konfigurierte LLM-Provider sieht die Prompts. Lokales STT transkribiert Sprachnachrichten auf dem Gerät.

**Werden Plugins, Browser-Automation oder Code-Ausführung unterstützt?** Nein, diese sind außerhalb des Umfangs; siehe [PARITY](docs/PARITY.md#out-of-scope).

**Wie aktualisiere ich?** Den Installer erneut ausführen; einen `update`-Befehl gibt es nicht.

## Lizenz und Zugehörigkeit

Inoffizieller Rust-Port von Hermes Agent von Nous Research; nicht mit Nous Research verbunden und nicht von Nous Research unterstützt. Upstream: <https://github.com/NousResearch/hermes-agent> @ `b071c23b`. MIT-Lizenz — siehe [LICENSE](LICENSE) und [NOTICE](NOTICE).
