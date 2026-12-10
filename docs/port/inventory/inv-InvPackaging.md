# Packaging, release, install and Docker: upstream (b071c23b) vs the Go port (bda3a363)

## Summary
- **The two installers do different jobs.** Upstream `scripts/install.sh` installs from source in about 1,386 lines of bash. It clones the git repo, downloads a pinned `uv` (sha256 checked), bootstraps Python, runs `pm` to install dependencies, builds the products, edits shell rc files, then runs `hermes setup` and `hermes gateway install`. The Go port's installer only downloads a prebuilt binary from GitHub Releases. Almost nothing in upstream's installer applies to a single static binary. The parts a Rust port can carry over are: the PATH wiring into shell rc files, the stdout glyph style, the `HERMES_HOME` dirs and the `.env`/`config.yaml` seeding, and the "stable release = latest `vX.Y.Z`" lookup.
- **The Go packaging rows** (`/tmp/hermes-go-port/docs/PARITY.md:112-121`):

  | Row | Status |
  |---|---|
  | Single CGO-free binary | done |
  | Dockerfile (distroless) | done |
  | One-line install scripts | done |
  | `doctor` | partial |
  | goreleaser + CI | done |
  | `setup` | out |

  `update` and `uninstall` have no row, so they are out of scope for this vertical.
- **The Go Docker image has two limitations to lift:**
  - It has no shell, so the local `terminal` tool cannot run (`Dockerfile:2-4`).
  - It has no `docker` CLI either. The Go docker backend runs `exec.LookPath("docker")` (`internal/tools/terminal/docker.go:89`), so the Docker backend fails inside the image too. The Dockerfile comment saying "use the Docker terminal backend" is wrong.

  Upstream's image ships `bash`, `git`, `docker-cli`, `ripgrep`, `curl`, `openssh-client` and `tmux` (`Dockerfile:68-71,206-217`).
- **Sharing one volume with an upstream container is unsafe today.** The data paths differ (`/data` vs `/opt/data`), so do the UIDs (65532 vs 10000), and upstream requires SQLite ≥3.51.3.
- **Method limits:**
  - Upstream's `.github/workflows/`, `.dockerignore`, `pyproject.toml`, `scripts/install.ps1`, `pm/` and its installer tests are not in the sparse checkout. Anything about them is marked UNVERIFIED.
  - I could not run commands, so nothing here was executed.

## 1. Upstream entry points
| Piece | Location | Role |
|---|---|---|
| Source installer | `scripts/install.sh:1-1386` | stages `prerequisites repository venv python-deps config products setup gateway complete` (`:541-543`) |
| PATH wiring | `install.sh:1121-1159` (`append_shell_path`, `wire_shell_path`), `:1271-1286` (`print_path_reload_hint`) | |
| Home seeding | `install.sh:1182-1194` (`stage_config`) | |
| Completion marker | `install.sh:1252-1268` (`stage_complete`) | |
| Image | `Dockerfile:1-596` | multi-stage, debian trixie, s6-overlay |
| PID-1 dispatch | `docker/entrypoint-dispatch.sh` → `/init` → `docker/main-wrapper.sh` | |
| Boot hook | `docker/stage2-hook.sh` (877 lines), wired as `/etc/cont-init.d/01-hermes-setup` (`Dockerfile:463-466`) | |
| `docker exec` UID drop | `docker/hermes-exec-shim.sh` → `/opt/hermes/bin/hermes` | |
| Legacy tini entrypoint | `docker/tini-shim.sh` → `/usr/bin/tini` | |
| Login PATH fix | `docker/profile-hermes-path.sh` → `/etc/profile.d/hermes.sh` | |
| `--version` output | `hermes_cli/_startup_fast.py:221-269` (`print_fast_version_info`) | |
| Install method | `hermes_cli/config.py:262-306` (`detect_install_method`), `:327-341` (update command by method) | |
| Update refusal | `hermes_cli/update_contract.py:91-145` (`evaluate_update_admission`); Docker message `config.py:346-373` | |
| Stamp reader | `hermes_cli/version_info.py:131-183` | |
| Launcher publication | `hermes_cli/_launchers.py:1060-1085` → `~/.local/bin/{hermes,hermes-acp,hermes-agent}` | |
| Uninstall rc cleanup | `hermes_cli/uninstall.py:122-165`; wrapper removal `:168-190` | |

## 2. Feature checklist

### 2a. Install scripts (Go behaviour → Rust mirror)
Go `scripts/install.sh`, POSIX `sh`, `set -eu`:
- **Env vars (`:6-17`):**
  - `HERMES_GO_VERSION`: default latest.
  - `HERMES_GO_INSTALL_DIR`: default `$HOME/.local/bin`.
  - `HERMES_GO_DOWNLOAD_URL`: default `https://github.com/umi008/hermes-agent-go/releases/download`.
- **Output format:** every line goes to stderr as `hermes-go install: <msg>`. Errors are `hermes-go install: error: <msg>`, exit 1 (`:19-20`).
- **Fetch:** `curl -fsSL -o FILE URL`, falling back to `wget -q -O FILE URL`. If neither exists: die `curl or wget is required` (`:23-31`).
- **Hash:** `sha256sum`, falling back to `shasum -a 256`. If neither exists: die `sha256sum or shasum is required to verify the download` (`:33-41`).
- **OS mapping (`uname -s`):**
  - `Linux` → `linux`, `Darwin` → `darwin`.
  - `MINGW*|MSYS*|CYGWIN*` → die `on Windows use scripts/install.ps1 from PowerShell`.
  - Anything else → `unsupported OS: X` (`:43-48`).
- **Arch mapping (`uname -m`):** `x86_64|amd64` → `amd64`; `aarch64|arm64` → `arm64`; anything else → `unsupported architecture: X` (`:49-53`).
- **Latest version:** `GET https://api.github.com/repos/$REPO/releases/latest`, then sed out `"tag_name"`. Failure → `could not find the latest release; set HERMES_GO_VERSION`. A missing `v` prefix is added (`:55-61`). `/releases/latest` already excludes prereleases.
- **Archive name:** `hermes-go_${version#v}_${os}_${arch}.tar.gz`. It is staged to `$INSTALL_DIR/.hermes-go.new`; traps remove the temp dir and the staged file on EXIT, and INT/TERM exit 1 (`:63-67`).
- **Verification flow (`:69-77`):**
  1. Download `$URL/$version/$archive`. Failure → `download failed: <url>`.
  2. Download `$URL/$version/checksums.txt`. Failure → `download failed: checksums.txt`.
  3. `want = awk '$2 == archive {print $1}'`. If empty → `<archive> is not listed in checksums.txt`.
  4. `got = sha256`. If different → `checksum mismatch for <archive> (want W, got G); nothing was installed`.
- **Install (`:79-85`):**
  1. `tar -xzf archive -C tmp hermes-go` (binary at the archive root). Failure → `archive has no hermes-go binary`.
  2. `mkdir -p`, `cp` to the staged path, `chmod 755`, `mv -f` to `$INSTALL_DIR/hermes-go`. This is an atomic replace, so a running binary is never half-written.
  3. Print `installed $(hermes-go version) to <path>`.
- **PATH (`:87-92`):** if `$INSTALL_DIR` is not on `$PATH`, print `<dir> is not on your PATH; add this to your shell profile:` and then `  export PATH="<dir>:$PATH"`. The Go script does not edit any rc file.
- **Last line:** `next: set a provider key (e.g. OPENROUTER_API_KEY) and run: hermes-go doctor`.

Go `scripts/install.ps1`:
- The whole script is wrapped in `& { … }` and errors throw instead of calling `exit`, so the `iex` shell stays open (`:11-13`). TLS 1.2 is forced; progress output is off.
- **Install dir:** default `%LOCALAPPDATA%\hermes-go\bin`.
- **Env vars:**
  - `HERMES_GO_NO_MODIFY_PATH=1` leaves the user PATH alone.
  - `HERMES_GO_ENV_KEY` is a test hook: an HKCU subkey, default `Environment` (`:83-86`).
- **Arch:** `PROCESSOR_ARCHITEW6432` or `PROCESSOR_ARCHITECTURE`; `AMD64` → `amd64`, `ARM64` → `arm64`.
- **Latest version:** `Invoke-RestMethod` on the same releases API, reading `.tag_name`.
- **Archive:** `hermes-go_<ver>_windows_<arch>.zip`, downloaded into `%TEMP%\hermes-go-<guid>`.
- **Checksum:** split `checksums.txt` on whitespace, match `parts[1] == archive`, compare against `Get-FileHash SHA256`. Both sides are lowercased. The error strings match `install.sh`.
- **Install:** `Expand-Archive`, require `hermes-go.exe`, then `Copy-Item -Force`. There is no staged rename on Windows.
- **PATH:**
  - Reads the raw `HKCU\Environment\Path` with `DoNotExpandEnvironmentNames` and compares entries with trailing `\` trimmed.
  - Appends `;<dir>` and writes it as `ExpandString`.
  - Broadcasts the change by setting and then clearing the user var `HERMES_GO_INSTALL`.
  - Updates the current session's `$env:Path`.
  - Prints `added <dir> to your user PATH; open a new terminal to pick it up`. With the opt-out it prints `… is not on your PATH; add it to use hermes-go from any shell` (`:81-114`).
- **Updating** means rerunning the script; **uninstalling** means deleting the binary (`GETTING_STARTED.md:72`).

**Lifting the gaps vs upstream.** Upstream `install.sh` edits shell rc files (`:1121-1159`). The Rust POSIX installer should do the same:
- **Guarded line:** `case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) export PATH="$HOME/.local/bin:$PATH" ;; esac`.
- **Skip regex** (the line is not added when this already matches): `^[[:space:]]*([^#[:space:]].*)?PATH=.*\.local/bin`.
- **Block written:** `\n# <comment>\n<line>\n`, then print `added ~/.local/bin to PATH in <rc>`.
- **Which files, by shell:**
  - zsh: `~/.zshrc` and `~/.zprofile`.
  - fish: `~/.config/fish/config.fish` with `fish_add_path "$HOME/.local/bin"`; skip regex `^[[:space:]]*fish_add_path.*\.local/bin`.
  - Anything else: `~/.bashrc` and `~/.profile`, plus `~/.bash_profile` and `~/.bash_login` only if they already exist.
- **Reload hint:** `Reload your shell to use hermes: open a new terminal, or run: source ~/.zshrc | source ~/.config/fish/config.fish | source ~/.bashrc | . ~/.profile` (`:1271-1286`). Skip it when `~/.local/bin` is already on PATH.
- **Upstream flags/env that do not apply** (they are for the Python or source install): `--channel stable|main` / `HERMES_INSTALL_CHANNEL`, `--branch`, `--commit`, `--dir`, `--hermes-home`, `--manifest`, `--stage`, `--json`, `--non-interactive`, `--skip-browser`, `--include-desktop`, gateway-service flags, `HERMES_REPO_URL`, `HERMES_INSTALL_DIR`, `UV_NO_CONFIG=1` (`:24-115`).

**Upstream output style** (`install.sh:124-136`): colour only when stdout is a TTY and `NO_COLOR` is unset. Glyphs:
- `→ msg` log
- `✓ msg` success (green)
- `⚠ msg` warning (yellow)
- `✗ msg` error (red, stderr)

The banner box reads `☤ Hermes Agent Installer` (`:204-211`).

**Home seeding** (`stage_config`, `:1182-1194`), if the Rust installer seeds a home:
- `mkdir -p $HERMES_HOME/{cron,sessions,logs,pairing,hooks,image_cache,audio_cache,memories,skills}`.
- `.env`: create from `.env.example`, otherwise `touch`, then `chmod 600`.
- `config.yaml`: copy from `cli-config.yaml.example` only if it is missing.

The Go port never writes `config.yaml` (owner decision in `odd/tasks/v8-distribution.md` assumptions), so this conflicts with the Go port: see open question 1.

**Upstream install log and receipts.** The install log is `$HERMES_HOME/logs/install.log` (`:118`). The installer also writes a receipt to `$HERMES_HOME/telemetry/shared_metrics/pending_installs/<id>.json` (`:157-167`). Verdict: `skip`. It is telemetry tied to Python's shared-metrics reader.

### 2b. Version command
- **Go:** `hermes-go version` / `--version` prints `hermes-go <ver>\n` with exit 0 (`cmd/hermes-go/run.go:99-101`; test `run_test.go:233-248`).
  - The version is injected with `-ldflags "-X main.version={{.Version}}"`. GoReleaser passes the tag without the `v`. Dev builds print `dev`.
  - For `go install @vX.Y.Z` it falls back to the module version; pseudo-versions, `(devel)` and `+dirty` stay `dev` (`run.go:53-75`).
- **Upstream:** `hermes --version` / `-V` prints several lines: `Hermes Agent v<derived> (<release_date>)`, `Install directory: …`, `Install method: …`, `Python: …`, `OpenAI SDK: …`, then update status (`_startup_fast.py:221-269`). The `version` subcommand was removed (`:275-276`).

### 2c. Release artifacts (Go `.goreleaser.yaml`)
- GoReleaser v2, `project_name: hermes-go`.
- **Build:** `CGO_ENABLED=0`, `-trimpath`, `-s -w -X main.version={{ .Version }}`.
- **Targets:** goos `linux, darwin, windows` × goarch `amd64, arm64`, which is 6 targets.
- **Archives:** `tar.gz`; `zip` on Windows. Contents: the binary plus `LICENSE`, `NOTICE`, `README.md`.
  - The name template is the default: `{{ProjectName}}_{{Version}}_{{Os}}_{{Arch}}`.
  - There is no wrapping directory: `install.sh` extracts the bare member `hermes-go`.
- **Checksums:** one file named `checksums.txt`, in sha256sum format `<hex>  <file>` (the GoReleaser default; the format is UNVERIFIED but implied by the awk `$2` match).
- **Changelog:** generated from git, ascending, excluding `^docs:` and `^test:`.
- **Asset names to mirror in Rust** (proposed project name `hermes-rs`):
  - `hermes-rs_<X.Y.Z>_{linux,darwin}_{amd64,arm64}.tar.gz`
  - `hermes-rs_<X.Y.Z>_windows_{amd64,arm64}.zip`
  - `checksums.txt`
  - Tags are `vX.Y.Z`; the version inside file names has no `v`.

### 2d. CI and release (Go `.github/workflows/`)
- **`ci.yml`:**
  - Triggers: push to `main` and `dev`, and pull requests; `permissions: contents: read`.
  - Job `test`: matrix `[ubuntu-latest, windows-latest]`. Steps: `go vet ./...`, then `go test -race ./...` with `HERMES_GO_DOCKER_TESTS=1` on Ubuntu only (`internal/tools/terminal/docker_test.go:53-54` skips without it), then `CGO_ENABLED=0 go build ./...`.
  - Job `lint`: `golangci-lint-action@v8`, version `v2.15.0`.
  - Job `docker`:
    1. `docker build --build-arg VERSION=ci -t hermes-go:ci .`
    2. Smoke: `test "$(docker run --rm hermes-go:ci version)" = "hermes-go ci"`
    3. `docker run --rm hermes-go:ci cron list`
    4. `docker run --rm hermes-go:ci cron add --schedule 30m --prompt smoke`
- **`release.yml`:**
  - Trigger: tags `v*`; `contents: write`.
  - Job `goreleaser`: `checkout` with `fetch-depth: 0`, then `go test ./...`, then `goreleaser-action@v6` with `version "~> v2"` and `args: release --clean`, using `GITHUB_TOKEN`.
  - Job `image` (`needs: goreleaser`, `packages: write`):
    - Uses buildx and logs in to `ghcr.io` with `github.actor` / `GITHUB_TOKEN`.
    - `metadata-action` image `ghcr.io/${{ github.repository_owner }}/hermes-go`, with tags `type=semver,pattern={{version}}` and `type=raw,value=latest,enable=${{ !contains(github.ref_name, '-') }}`. Prerelease tags do not move `latest`.
    - `build-push-action@v6`, `platforms: linux/amd64,linux/arm64`, `build-args: VERSION=<meta version>`.
- **Upstream** `.github/workflows/docker.yml` builds both the plain and `-desktop` variants and runs `scripts/write_install_stamp.py` before `docker build` (`Dockerfile:85-90,400-405`). The file itself was not in the checkout: UNVERIFIED. The published upstream image is `nousresearch/hermes-agent` on Docker Hub (`config.py:327,351-367`).

### 2e. Docker images
**Go `Dockerfile`:**
- Build stage `golang:1.27` on `--platform=$BUILDPLATFORM`, cross-compiled with `TARGETOS`/`TARGETARCH`; `ARG VERSION=dev`. It runs `mkdir /out/data`.
- Runtime image is `gcr.io/distroless/static-debian12:nonroot` (UID/GID 65532).
- Binary at `/usr/local/bin/hermes-go`.
- `/data` is chowned to `65532:65532`; `ENV HERMES_HOME=/data`; `VOLUME ["/data"]`; `EXPOSE 8787`.
- `ENTRYPOINT ["/usr/local/bin/hermes-go"]`, `CMD ["--help"]`.
- `.dockerignore` contains `.git .codegraph dist bin *.exe odd`.
- README usage:
  - `docker run --rm -it -v hermes:/data ghcr.io/umi008/hermes-go chat`
  - `serve --addr 0.0.0.0:8787` needs `HERMES_API_KEY` (`README.md:84-92`; `serve.go:138` error `refusing to serve %s without an API key: set api_server.api_key in config.yaml or HERMES_API_KEY`).

**Upstream `Dockerfile`, behaviours visible to users:**
- **Base and SQLite:** `debian:trixie-20261020@sha256:4c2527…` (`:7,48`). It builds its own SQLite 3.53.4 with FTS5 and other flags (`:8-44`) and checks at build time that the version is ≥3.51.3 (WAL-reset bug) and that the FTS5 trigram tokenizer works (`:120-130`).
- **User and dirs:** user `hermes` UID 10000, home `/opt/data` (`:179-180`). Install tree `/opt/hermes` is root-owned and read-only (`:390-400`).
- **ENV:**
  - `HERMES_HOME=/opt/data`, `HERMES_WRITE_SAFE_ROOT=/opt/data` (`:505-506`)
  - `XDG_RUNTIME_DIR=/tmp/hermes-runtime` (`:517`)
  - `PATH=/opt/hermes/bin:/opt/hermes/.venv/bin:/opt/data/.local/bin:$PATH` (`:542`)
  - `VOLUME ["/opt/data"]` (`:557`)
- **Supervision:** s6-overlay 3.2.3.0 with sha256-pinned tarballs (`:152-176`). `ENTRYPOINT ["/opt/hermes/docker/entrypoint-dispatch.sh"]` with an empty `CMD` (`:595-596`).
- **Stamps:**
  - `/opt/hermes/.install_method` contains `docker` (`:409`).
  - Fallback `/opt/hermes/install-stamp.json`: `{"schemaVersion":2,"commit":"000…0","distribution":"docker","source":"fallback","updateMechanism":"external"}` (`:426-429`).
  - `/etc/hermes/image-provenance.json`, mode 0444: `{"deployment_kind":"image","image":"nousresearch/hermes-agent","manager":"docker","revision":<commit|null>,"schema":1,"version":<pyproject version>}` (`:432-433`).
- **Dispatch:** if PID 1, it runs `exec /init main-wrapper.sh "$@"`; when attached to a TTY it also sets `S6_LOGGING=2` and `S6_CMD_USE_TERMINAL=1`. If not PID 1 it prints `[hermes] WARNING: container entrypoint is not PID 1; skipping s6-overlay /init …`, then runs `stage2-hook.sh` and the wrapper (`entrypoint-dispatch.sh:17-33`).
- **main-wrapper routing:**
  - no args → `hermes`
  - first arg starting with `-` → `hermes <args>`
  - first arg found by `command -v` → exec it directly
  - anything else → `hermes <args>`
  - Root drops to the `hermes` user via `s6-setuidgid`; `HOME=/opt/data`.
  - It refuses an arbitrary `--user` UID with a multi-line `[hermes] ERROR: container started with --user …` message (`main-wrapper.sh:41-63,84-100`).
- **stage2-hook** (runs as root at boot):
  - UID/GID remap from `HERMES_UID`/`HERMES_GID`, with aliases `PUID`/`PGID` (`:104-189`). Adds `hermes` to the group that owns the docker socket (`:240-246`).
  - Targeted chown of these subdirs: `cron sessions logs hooks memories skills skins plans workspace home profiles pairing platforms/pairing` (`:315`). Also every boot: `profiles cron installs cache/uv platforms/pairing pairing` (`:335`).
  - Top-level files chowned: `auth.json auth.lock .env state.db{,-shm,-wal} hermes_state.db response_store.db{,-shm,-wal} gateway.pid gateway.lock gateway_state.json processes.json active_profile` (`:375-389`).
  - `config.yaml` is set to 640 (`:393-401`).
  - It creates `backups cron sessions logs logs/gateways hooks memories skills skins plans workspace home pairing platforms/pairing` (`:409-423`).
  - It deletes a `docker` value from `$HERMES_HOME/.install_method` (`:458-463`).
  - First boot only: seeds `.env` (umask 077), `config.yaml` from `cli-config.yaml.example`, and `SOUL.md` from `docker/SOUL.md` (`:466-482`).
  - Generates `API_SERVER_KEY=<64 hex>` into `.env` when neither the environment nor `.env` has one. The api_server needs ≥16 chars (`:524-584`).
  - Sets `.env` to 600 (`:650-657`).
  - Runs config migrations unless `HERMES_SKIP_CONFIG_MIGRATION=1` (`:686+`).
- **exec shim:** a root `docker exec … hermes` drops to UID 10000 unless `HERMES_DOCKER_EXEC_AS_ROOT=1|true|yes`. Errors: `hermes-shim: … not found` (exit 127/126) (`hermes-exec-shim.sh:48-91`).
- **Dashboard service:** env `HERMES_DASHBOARD`, `HERMES_DASHBOARD_HOST=0.0.0.0`, `HERMES_DASHBOARD_PORT=9119`. The dashboard is out of scope for the Rust port.
- **`hermes update` inside the image:** prints `_DOCKER_UPDATE_MESSAGE`, which starts `✗ ``hermes update`` doesn't apply inside the Docker container.`, and exits with code 2 (`config.py:346-373`; `test_cmd_update_docker.py:32-52`).

### 2f. NOTICE and LICENSE
- **Go `LICENSE`:** MIT, `Copyright (c) 2026 umi008`.
- **Go `NOTICE`:** `hermes-agent-go / Copyright (c) 2026 umi008 / independent, scoped Go port of Hermes Agent / Hermes Agent Copyright (c) 2025 Nous Research https://github.com/NousResearch/hermes-agent Licensed under the MIT License / … reference commit bda3a363e9695e3f63fce4a7ca85ba17b5fecb61, 2026-10-24 … not affiliated with or endorsed by Nous Research.`
- **Upstream `LICENSE`:** MIT, `Copyright (c) 2025 Nous Research`, plus a **"Third-Party Credentials and Fork Notice"** (`LICENSE:25-32`). It says forks must not reuse Nous Research's Google Cloud OAuth Client ID. The Rust NOTICE should cite pin `b071c23b08aaf0a03b78b010df03ebee072cc793` and repeat this credentials clause.

## 3. Formats and hazards when sharing `~/.hermes`
- **Binary name.** Upstream publishes the launchers `~/.local/bin/{hermes,hermes-agent,hermes-acp}` (`_launchers.py:1073-1083,1297-1302`). It also has `/usr/local/bin` and `<default root>/bin` (repair only). The Rust binary must not be called `hermes`; use `hermes-rs`. Upstream uninstall removes `~/.local/bin/hermes*` when the file content contains `hermes_cli` or `hermes-agent` (`uninstall.py:168-190`). A Rust binary named `hermes-agent` could be deleted; whether a binary file decodes as utf-8 there is UNVERIFIED.
- **RC lines.** Python's `remove_path_from_shell_configs` drops any line containing `# Hermes Agent` or `# hermes-agent`, the PATH line after it, and **any** line containing `hermes` together with `PATH=` (`uninstall.py:136-150`).
  - A Rust rc block using the upstream comment `# Hermes Agent command` gets removed when Python is uninstalled. That breaks PATH for `hermes-rs` if both live in `~/.local/bin`.
  - Recommendation: use a distinct comment, e.g. `# hermes-rs`. Note that it still contains `hermes`, so only the comment line is affected. Keep the PATH line free of the word `hermes`, which the upstream `~/.local/bin` line already is.
  - Upstream's skip regex treats an existing `~/.local/bin` PATH line as "already set up", so both installers share one rc line.
- **`$HERMES_HOME/.install_method`.** Do not write it. A legacy value `docker` is ignored outside containers and deleted by stage2 (`config.py:285-287`; `stage2-hook.sh:458-463`).
- **`install-stamp.json` and `.hermes-bootstrap-complete`** belong to Python install trees. They are not stored under `HERMES_HOME`, so there is no conflict.
- **Docker volume sharing.**
  - Upstream mounts `/opt/data` and runs as UID 10000; Go uses `/data` and UID 65532. A volume shared with an upstream container would be unwritable for 65532. Upstream's stage2 also re-chowns its listed dirs and files to 10000 on every boot.
  - Recommendation for the Rust image: `HERMES_HOME=/opt/data`, UID 10000 user `hermes`, and honour `HERMES_UID`/`HERMES_GID`/`PUID`/`PGID`.
- **SQLite.** Upstream refuses SQLite older than 3.51.3 because of the WAL-reset corruption bug, and requires the FTS5 `trigram` tokenizer (`Dockerfile:1-4,120-130`). The bundled SQLite in Rust (rusqlite `bundled`) must be ≥3.51.3 with FTS5 enabled, or concurrent WAL access to `state.db` alongside Python is unsafe.
- **`.env` permissions.** Upstream keeps `.env` at 0600 (`install.sh:1187`; `stage2-hook.sh:650-657`). An installer that seeds files must keep that mode.

## 4. Delta vs the Go port
| Item | Upstream now | Verdict |
|---|---|---|
| Installer model | Source clone + pm + Python (Go reference era similar; now pm-owned with a pinned uv) | skip: Python runtime only. Keep a prebuilt-binary installer like Go's. |
| Shell rc PATH editing | `wire_shell_path` (`:1138-1159`) | **port**: lifts Go's print-only hint, with the hazard rules in §3 |
| Reload hint wording | `:1271-1286` | port |
| Stable channel = latest `vX.Y.Z` (regex `^v(0\|[1-9][0-9]{0,2})\.(0\|[1-9][0-9]*)\.(0\|[1-9][0-9]*)$`); fallback: API → `/releases/latest` Location header → `git ls-remote` (`:707-730`) | | **port** the API → HTML-redirect fallback for "latest", since API rate limits break Go's single path. The `git ls-remote` step: skip, no git dependency for a binary installer. |
| Install receipts / telemetry | `:157-167` | skip: Python shared-metrics consumer |
| Image: Go distroless, no shell, no docker CLI | Debian with bash, git, rg, docker-cli, tmux, ssh, curl | **port** (lift the limitation): Debian-slim or similar runtime with `bash`, `git`, `ripgrep`, `docker-cli`, `ca-certificates`, `curl`, `openssh-client` |
| `HERMES_HOME=/opt/data`, UID 10000, `HERMES_UID`/`PUID` remap, targeted chown, dir seeding, `.env` 0600 | stage2-hook | **port** the subset: remap, the chown lists, the mkdir list, `.env` 0600. This needs a root entrypoint plus privilege drop (e.g. `gosu`/`setpriv`) instead of s6. |
| s6-overlay supervision, dashboard service, profile-gateway slots, tini shim | | skip: dashboard is out of scope; supervision is for Python multi-service. The tini shim only matters for upstream catalog templates. |
| Entrypoint routing (no args → main cmd; executable passthrough; else subcommand) | main-wrapper | **port**: this replaces Go's `CMD ["--help"]` |
| `docker exec` as root drops to hermes UID | exec shim | port if the image runs as root at boot; otherwise n/a |
| `API_SERVER_KEY` autogen into `.env` | stage2 `:524-584` | **port** only if the Rust API server reads `API_SERVER_KEY` (upstream default port **8642**, `api_server.py:171-172`; Go uses `HERMES_API_KEY` and 8787). Cross-vertical with the API server. |
| SOUL.md / config seed on first boot | stage2 `:466-482` | conflicts with the Go "never write config.yaml" decision; see open questions |
| `.install_method` + `install-stamp.json` + image provenance | | skip writing the Python-tree stamps; `/etc/hermes/image-provenance.json` is Python-tree identity, so skip |
| `hermes update` refusal inside the image | exit 2 + message | skip: no `update` row in Go PARITY. Document "re-pull image / rerun installer" instead. |
| Config migration at boot | stage2 | skip: Go PARITY "Config migrations: out" |
| SQLite ≥3.51.3 + FTS5 trigram guard | | **port**: build-time or startup assert |
| LICENSE fork-credentials clause | `LICENSE:25-32` | port into NOTICE |
| `doctor` partial | `hermes_cli/doctor*.py` (doctor_connectivity, doctor_platform, doctor_state, doctor_tools, doctor_live, doctor_config) | belongs to the doctor vertical; Go limitations to lift: connectivity, platform and state checks, `--fix` (`PARITY.md:119`) |

## 5. Tests
**Upstream (contract = translate to Rust; internal = don't):**
| File | Tests | Class |
|---|---|---|
| `tests/hermes_cli/test_cmd_update_docker.py` | 1 | internal (mocks `detect_install_method`; `update` is out of scope) |
| `tests/hermes_cli/test_version_info.py` | ≥10 | internal (Python stamp/git identity) |
| `tests/hermes_cli/test_update_contract.py` | ≥10 | internal |
| `tests/hermes_cli/test_uninstall_shell_configs.py` | 6 | contract-as-hazard: the rc-cleanup rules the Rust rc block must survive (§3) |
| `tests/tools/test_stage2_hook_*.py` (api_server_keygen 10+, seed_one_symlinks ≥6, symlink_chown ≥3, boot_collect, nous_routing_env, remote_config_skip) | | contract **only if** the Rust image reuses the same boot-hook semantics (keygen never overwrites an operator key; refuse symlinked targets; `.env` 0600 under any umask). Otherwise internal. |
| `tests/tools/test_docker_s6_tree_ownership.py` (3), `tests/hermes_cli/test_gateway_s6_dispatch.py`, `test_doctor_s6_supervision.py`, `test_profiles_s6_hooks.py` | | internal (s6) |

Upstream installer tests (`tests/scripts/…` or similar) are not in the sparse checkout: UNVERIFIED.

**Go tests:**
- `cmd/hermes-go/run_test.go` `TestVersion` → `"hermes-go 1.2.3\n"` for `version` and `--version`.
- `cmd/hermes-go/doctor_test.go` (version line `ok dev`).
- `internal/tools/terminal/docker_test.go` (gated by `HERMES_GO_DOCKER_TESTS`).
- The install scripts have **no automated tests**. They were checked by hand: latest, pinned, tampered checksum, missing version, and the PATH write against a scratch HKCU key (`odd/tasks/v8-distribution.md` L4). A Rust port should add script tests against a local `HERMES_RS_DOWNLOAD_URL` file server: tampered checksum → nothing installed; asset missing from `checksums.txt`; v-prefix normalisation; atomic replace; idempotent rc edit.
- CI docker smoke commands: see §2d.
- No fixture dump scripts exist for this vertical.

## 6. External dependencies and protocols
- **GitHub REST:** `GET https://api.github.com/repos/<owner>/<repo>/releases/latest` reads the `tag_name` field; upstream adds `Accept: application/vnd.github+json` (`install.sh:712`). Fallback: `HEAD https://github.com/<owner>/<repo>/releases/latest`, parse `Location: …/releases/tag/<tag>`.
- **Asset download:** `<base>/<tag>/<asset>`, with base default `https://github.com/<repo>/releases/download`.
- **GHCR:** `ghcr.io/<owner>/<image>`, auth `GITHUB_TOKEN`, `packages: write`.
- **Build toolchain:** buildx, multi-arch `linux/amd64,linux/arm64`, cross-compiled without emulation. The Rust analogue is `cargo-zigbuild`/`cross` or per-arch runners: UNVERIFIED choice.
- **Release tooling:** `goreleaser` v2 → Rust analogue `cargo-dist` or a custom matrix; the asset naming in §2c must be preserved either way.
- **Docker image base:** a distroless/static `nonroot` runtime cannot host the terminal tool.

## 7. Open questions for the product owner
1. Should the Rust installer or image seed `config.yaml`, `.env` and `SOUL.md` like upstream (`install.sh:1182-1194`, stage2), or keep Go's "never write `config.yaml`" decision?
2. Docker image layout: match upstream (`/opt/data`, UID 10000, Debian with a shell and the docker CLI, root-boot privilege drop) so volumes can be shared with `nousresearch/hermes-agent`, or keep Go's distroless/`/data`?
3. Binary and asset name (`hermes-rs`?), env-var prefix (`HERMES_RS_VERSION`, `HERMES_RS_INSTALL_DIR`, `HERMES_RS_DOWNLOAD_URL`, `HERMES_RS_NO_MODIFY_PATH`), GHCR owner, and the raw-script URL host.
4. Should the POSIX installer edit shell rc files by default (upstream does), with an opt-out env like the Windows `NO_MODIFY_PATH`?
5. Homebrew, Scoop, signing and SBOM: Go explicitly excluded them. Keep them excluded?

### Critical Files for Implementation
- `/tmp/hermes-go-port/scripts/install.sh` — exact verification and atomic-install flow to mirror
- `/tmp/hermes-go-port/scripts/install.ps1` — Windows zip, registry PATH and `iex`-safe error handling
- `/tmp/hermes-go-port/.goreleaser.yaml` and `.github/workflows/release.yml` — asset naming, checksums, multi-arch GHCR tags
- `/tmp/hermes-upstream/scripts/install.sh:1121-1159,1271-1286` — shell rc PATH wiring and reload hint to port
- `/tmp/hermes-upstream/Dockerfile` with `docker/main-wrapper.sh` and `docker/stage2-hook.sh` — home path, UID and ownership contract for volume compatibility