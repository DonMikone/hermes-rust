# Vertical report: Hermes home, profiles, config, secrets, CLI shell and doctor

Upstream pin: `b071c23b08`. Go port reference: `bda3a363e9`. All upstream paths are under `/tmp/hermes-upstream`; all Go paths are under `/tmp/hermes-go-port`.

## Summary

- **Home and profile resolution.** This lives in `hermes_constants.py` and in `hermes_cli/main.py::_apply_profile_override` / `hermes_cli/_parser.py::scan_profile_flag`. Upstream now requires more than the Go port checks:
  - A named profile is "live" only if its directory carries an identity marker file and has no tombstone (`profiles/.deleted/<name>`).
  - The sticky `active_profile` is skipped under gateway supervisors.
  - A stale sticky profile allows a few recovery commands.
  - `sudo` resolves profiles against the invoking user's home.
  - Go only checks `os.Stat(dir).IsDir()`.
- **`config.yaml` version.** `_config_version` is now **57** (`hermes_cli/config_defaults.py:2663`). Go documented 52. The migration floor is still `SUPPORT_FLOOR_VERSION = 12` (`hermes_cli/config_migrations.py:27`).
- **YAML dialect.** Upstream parses YAML **1.1** with ruamel and rejects duplicate keys (`hermes_yaml.py:1-4,61-81`). Go uses yaml.v3 (YAML 1.2), so `on/off/yes/no/y/n` read differently. This is a correctness hazard for Rust too: serde_yaml and yaml-rust are YAML 1.2.
- **Config writes.** Writes are comment-preserving ruamel round-trips: atomic, mode 0600, defaults stripped, `${VAR}` templates restored. They are guarded: a write refuses to proceed when the last read failed, when the read was empty but the file has since filled, or when the write would drop keys by omission. "Good" backups go to `backups/config/` and serve as last-known-good when the file is later corrupt.
- **`.env` reading.** All reads now go through **python-dotenv** (`hermes_cli/dotenv_parser.py`, `hermes_cli/profile_env.py:136`). That means multi-line quoted values, `${VAR}` and `${VAR:-default}` interpolation, UTF-16 BOM, NUL stripping and latin-1 fallback. The small tokenizer Go copied (`agent/secret_scope.py:294`) is now only a compatibility shim.
- **`hermes config` and `doctor`.** Both are large:
  - `doctor` runs 33 ordered checks (`hermes_cli/doctor.py:107-128`), many Python, desktop or update specific.
  - `config get/set/unset` route `UPPER_SNAKE` names to `.env`.
  - `config set` coerces scalars (bool/null/int/float/list/mapping), refuses wrong prefixes and container-type mismatches, and redirects some keys.
- **Version command.** There is no `hermes version` subcommand upstream. Only `--version`/`-V` exists (`hermes_cli/_startup_fast.py:282-286`).
- **Unavailable method.** `utils.py` is missing from the sparse checkout. These are therefore UNVERIFIED in their exact behaviour: `atomic_roundtrip_yaml_save`, `atomic_roundtrip_yaml_update`, `fast_safe_load`, `file_signature`, `racy_content_digest`, `atomic_replace`, `mkstemp_beside`. Their contracts are described in docstrings at `hermes_cli/config_backend.py:8-17,213-238` and `hermes_cli/config.py:2316`.

---

## 1. Upstream entry points

| Concern | Symbol | Location |
|---|---|---|
| Expand HERMES_HOME (expanduser after expandvars) | `_expand_hermes_home` | `hermes_constants.py:68` |
| Platform default home + `HERMES_DATA_DIR_SUFFIX` + `LOCALAPPDATA` | `_platform_default_hermes_home` | `hermes_constants.py:73-81` |
| Root of a home | `_hermes_root_of`, `profile_layout_root`, `_apply_pardir` | `hermes_constants.py:134-163` |
| Effective home (override → `HERMES_HOME` → default) + one-time fallback warning | `get_hermes_home`, `get_process_hermes_home`, `_warn_profile_fallback_once` | `hermes_constants.py:218-307` |
| Root (memoized) | `get_default_hermes_root` | `hermes_constants.py:357` |
| Tombstones, identity markers, liveness, profile id regex | see names | `hermes_constants.py:373-530` |
| Mkdir guard (refuse creating a deleted/missing named profile) | `_refuse_retired_profile_home` audit hook, `assert_named_profile_home_live`, `mkdir_under_hermes_home` | `hermes_constants.py:548-660` |
| `-p`/`--profile` pre-parse | `scan_profile_flag` | `hermes_cli/_parser.py:440-480` |
| Apply profile before any import | `_apply_profile_override` | `hermes_cli/main.py:432-503`, called at `:510` |
| Supervisor gate | `_under_gateway_supervisor` | `hermes_cli/main.py:371-392` |
| sudo profile resolution | `_resolve_sudo_user_profile_env` | `hermes_cli/main.py:353` |
| Stale-sticky recovery commands | `is_stale_profile_recovery_command` | `hermes_cli/main_profile_recovery.py` |
| Profile helpers | `normalize/validate_profile_name`, `get_profile_dir`, `profile_exists`, `get/set_active_profile`, `get_active_profile_name`, `resolve_profile_env` | `hermes_cli/profiles.py:372-458,1943-2000,2311-2338` |
| Load `.env` after profile resolution | `load_hermes_dotenv(project_env=...)` | `hermes_cli/main.py:539` → `hermes_cli/env_loader.py:924-1063` |
| Early config bridges | `security.redact_secrets` → `HERMES_REDACT_SECRETS`; `network.force_ipv4` | `hermes_cli/main.py:544-571` |
| Config loading | `load_config` / `_load_config_impl` | `hermes_cli/config.py:1812,1998-2085` |
| Effective loader (no defaults; used by gateway, cron, doctor) | `load_user_config_effective` | `hermes_cli/config_effective.py:138` |
| CLI-only defaults on top of `load_config` | `load_cli_config` | `hermes_cli/cli_config_load.py:101-196` |
| Save | `save_config` → `atomic_config_replace` → `_write_config_state` → `config_backend.write_config_document` → `FileBackend.write_path` | `hermes_cli/config.py:2150-2194,1767-1809`; `hermes_cli/config_backend.py:227-238` |
| `hermes config` dispatch | `config_command` | `hermes_cli/config.py:3545-3585`; parser at `hermes_cli/subcommands/config.py` |
| Doctor | `run_doctor` over `DOCTOR_CHECKS` | `hermes_cli/doctor.py:107-198`; parser at `hermes_cli/subcommands/doctor.py` |
| Top-level parser and `chat` subparser | `build_top_level_parser`, `_add_top_level_flags`, `_build_chat_parser` | `hermes_cli/_parser.py:146-332,385`; wiring at `hermes_cli/main.py:2997-3101` |
| Version output | `print_fast_version_info` | `hermes_cli/_startup_fast.py:222-279` |
| SOUL.md | `load_soul_md` | `agent/prompt_builder.py:1527-1575` |
| SOUL.md seeding | `_ensure_default_soul_md` | `hermes_cli/config.py:523`; text in `hermes_cli/default_soul.py` |
| Project context files | `build_context_files_prompt` | `agent/prompt_builder.py:1773-1806` |

**Startup flow:**
1. `_apply_profile_override` sets `HERMES_HOME`.
2. `.env` loads (`load_hermes_dotenv`, `main.py:539`).
3. The early effective-config read sets the env bridges.
4. argparse runs (`_parse_cli_args`, `main.py:3104`). With no subcommand it defaults to chat (`_default_to_chat`).
5. `load_config()` calls `ensure_hermes_home()`, which creates the subdirectories and seeds SOUL.md (`config.py:565`; `config_home.py:61-87`).

---

## 2. Feature checklist

### 2a. Home resolution

- **Platform default** (`hermes_constants.py:73-81`):
  - POSIX: `~/.hermes{HERMES_DATA_DIR_SUFFIX}`.
  - Windows: `%LOCALAPPDATA%\hermes{suffix}` (stripped; empty → `~/AppData/Local/hermes{suffix}`).
  - The suffix is appended literally.
- **Effective home** (`hermes_constants.py:249-307`):
  - Order: context override → `HERMES_HOME` (stripped, expanded) → platform default.
  - When `HERMES_HOME` is unset and `<default>/active_profile` names a non-default profile, a one-shot stderr warning appears, starting `[HERMES_HOME fallback] HERMES_HOME is unset but active profile is '<x>'. Falling back to <path>, which is the DEFAULT profile …` (`hermes_constants.py:218-246`).
- **Root rules** (`hermes_constants.py:134-163,357`):
  - If `HERMES_HOME` resolves under the native home (`resolve()`, so symlinks are followed), the root is the native home.
  - Otherwise, if `HERMES_HOME` is `<x>/profiles/<n>` (with `..` applied the POSIX way), the root is `<x>`.
  - Otherwise the root is `HERMES_HOME` itself.
- **Environment references** (`hermes_constants.py:165`, used to evaluate another process's environment at `:168-197`): `%NAME%`, `${NAME}` and `$NAME` (the name may contain `-`).
- **Display form:** `display_hermes_home` shows `~/<relative posix path>`, or the absolute path when outside `~` (`hermes_constants.py:861-873`).
- **Managed install** (`hermes_constants.py:1120-1140`):
  - Triggered by env `HERMES_MANAGED`, or a `<home>/.managed` marker.
  - `true`/`1`/`yes`/empty → `nixos`.
  - `brew`/`homebrew` and `false/0/no/off` → not managed.
  - When managed, config/`.env` writes refuse with a "managed" message (`config.py:385-396`).
- **Permissions** (`hermes_constants.py:1192-1233`; `config.py:495-504`):
  - Directories 0700 via `apply_secure_dir_policy`. `HERMES_HOME_MODE` (octal) overrides.
  - `HERMES_UID`/`HERMES_GID` trigger a chown.
  - Skipped when managed. In a container, or with `HERMES_CONTAINER`/`HERMES_SKIP_CHMOD`, only an explicit mode applies.
  - Files 0600 via `_secure_file`, skipped when managed or in a container.
- **`ensure_hermes_home`** (memoized per path; `config.py:559-583`; `config_home.py`):
  - Refuses a tombstoned or missing named home first.
  - Creates `cron sessions logs logs/curator memories pairing hooks image_cache audio_cache skills`.
  - Seeds `SOUL.md` with `DEFAULT_SOUL_MD` when absent or a known legacy template (`default_soul.py:9-79`).
  - Errors with `HomeInitializationError("Cannot initialize Hermes directory …")`.
  - Never creates the target of a symlinked directory (`config_home.py:28-55`).
- **Scratch dir:** `<home>/cache/scratch`; `TMPDIR`/`TMP`/`TEMP` are exported there at boot (`hermes_constants.py:1045-1049,1259`; `main.py:512-516`). It has its own prune, so the scope verdict belongs to whichever vertical owns terminals.

### 2b. Profiles, active_profile and tombstones

- **Id grammar:** `PROFILE_ID_RE = ^[a-z0-9][a-z0-9_-]{0,63}$` (`hermes_constants.py:465`).
  - `normalize_profile_name` strips, lowercases, and maps casefold `default` → `default`. It raises on empty input or a non-string (`profiles.py:372-397`).
- **Reserved names** (create only): `hermes default test tmp root sudo`. Subcommand names: `chat model gateway setup whatsapp login logout status cron doctor dump config pairing skills tools mcp connectors sessions insights version update uninstall profile plugins acp` (`profiles.py:281-290`).
- **`get_profile_dir`:** `default` → root; otherwise `<root>/profiles/<canon>`, validated by the regex only, so the reserved list is not applied (`profiles.py:443-455`).
- **Liveness:** `named_profile_is_live` = is a directory **and** has an identity marker **and** is not tombstoned (`hermes_constants.py:497-503`).
  - Identity markers: any of `config.yaml .env SOUL.md profile.yaml auth.json state.db` that is a file or a symlink, dangling links included (`hermes_constants.py:463,468-473`).
- **Tombstone:** `<root>/profiles/.deleted/<name>` (beside the profile, not inside it; `hermes_constants.py:373,446`).
  - Content is `incomplete\n` or `deleted\n` (`:506-527`).
  - `named_profile_delete_incomplete`: the directory exists, is tombstoned, and either still has identity files or the record is not `deleted` (`:510-520`).
  - Refusal message: `Deletion of profile '<n>' did not finish: <dir> still holds its files. Keep it with \`hermes profile rename <n> <new-name>\`, or finish deleting it with \`hermes profile delete <n>\`.` (`profiles_remove.py:16-24`).
- **Mkdir guard:** creating a missing named home whose tombstone exists raises `FileNotFoundError("Profile '<n>' was deleted or renamed; create it again with \`hermes profile create <n>\`")` (`hermes_constants.py:548-588`).
  - `mkdir_under_hermes_home` never creates the named home itself, only its descendants (`:604-660`).
  - Missing-home message: `Named profile home does not exist: <home>. Create the profile explicitly before using it.` (`:604-613`).
- **Sticky `active_profile`:** `<root>/active_profile`.
  - Read as utf-8-sig and stripped; empty, missing or unreadable → `default` (`profiles.py:1943-1952`).
  - Write: canonicalize, require the profile to exist, write `<canon>\n` atomically via `active_profile.tmp` and rename; `default` deletes the file (`profiles.py:1955-1967`).
- **`get_active_profile_name`** (`profiles.py:1978-1992`): `default` when the home is the root; `<n>` when it is `profiles/<n>`; otherwise `custom`.
- **`_apply_profile_override`** (`main.py:432-503`):
  1. Scan `-p`/`--profile <v>`/`--profile=<v>` anywhere in argv. Scanning stops at `--` and inside `mcp add … --args`. The value is casefolded (`_parser.py:440-480`).
     - If the value fails the regex **before** the first subcommand token, it is not option-like (no leading `-`, no `:`), and argv[0] is not pytest, the process exits 2 with `Error: '<v>' is not a valid profile name. Use lowercase letters, numbers, '-' or '_', starting with a letter or number, up to 64 characters (for example: <suggest>). Then run \`hermes profile create <suggest>\`.` followed by `Run \`hermes profile list\` to see your profiles.` (`_parser.py:426-431`; `profiles.py:350-369`).
     - After a subcommand, a bad value is skipped silently.
  2. With no flag: if `HERMES_HOME` is profile-shaped (`profile_layout_root(p) != p`), trust it and return.
  3. With no flag, and not under a supervisor, not a desktop SSH backend, and not an s6 `gateway run`: read `<root>/active_profile`; a value other than `default` becomes the sticky profile.
     - Supervisor markers: `HERMES_SUPERVISED_CHILD`, `HERMES_S6_SUPERVISED_CHILD`, `INVOCATION_ID` (only for the `gateway` command), or a truthy `HERMES_GATEWAY_EXTERNAL_SUPERVISOR`/`HERMES_GATEWAY_PROFILE_PIN` (`main.py:371-392`).
  4. `resolve_profile_env` (`profiles.py:2321-2338`):
     - Root = `profile_layout_root(HERMES_HOME)`, or the default root, keeping the configured spelling.
     - `default` → root.
     - Otherwise `root/profiles/<c>`, which must be live, else `Profile '<c>' does not exist. Create it with: hermes profile create <c>` (or the delete-incomplete message).
  5. If not found: try the sudo invoker's `~/.hermes/profiles/<n>` (`main.py:353-368`).
     - If the profile came from the sticky file and the command is a recovery command (`profile list`, `profile use default`, or an `uninstall` without `--data`/`--full`), run in default and print `Warning: saved profile '<n>' no longer exists; running this recovery command in the default profile.`
     - Otherwise exit 1 with `Error: Saved profile '<n>' no longer exists. Switch back with: hermes profile use default`.
  6. A `ValueError` or other error exits 1 (`Error: profile override failed (…)` for the latter).
  7. Set `HERMES_HOME` and strip the consumed tokens from argv.
- **Profile skeleton** (profile create): `memories sessions skills skins logs plans workspace cron home` (`profiles.py:46`).
- **Listing:** `list_profile_names` = `default` plus live directories that match the regex, are not named `default`, and do not start with `.`, sorted (`profiles.py:486-521`).

### 2c. config.yaml

- **Path:** `<home>/config.yaml` (`config.py:429`).
- **Ignore and safe mode:** `HERMES_IGNORE_USER_CONFIG == "1"` (exactly) means the user file is ignored (`config_backend.py:175-177`). The flags that set it:
  - `--ignore-user-config` sets it (`main.py:2671-2674`).
  - `--safe-mode` also sets `HERMES_SAFE_MODE=1` and `HERMES_IGNORE_RULES=1` (`main.py:2662-2668`).
  - While ignored, writes raise `config.yaml is ignored in this run (--ignore-user-config, --safe-mode): start Hermes without it to change settings` (`config_backend.py:180-188`).
- **Parse:**
  - The file is read as `utf-8-sig`.
  - The parser is ruamel YAML 1.1 (`safe_load`, C first, then pure). Duplicate keys are a parse error (`hermes_yaml.py:61-81`; `config_backend.py:207-210`).
  - The top level must be a mapping. An empty document reads as `{}`.
- **Load pipeline (`load_config`)** (`config.py:2040-2085`):
  - `ensure_hermes_home()`.
  - A non-mapping `agent:` section reads as `{}` with a warning naming the key and the value's type (`config_read_errors.py:118-132`).
  - Root `max_turns` moves to `agent.max_turns`.
  - `_deep_merge(DEFAULT_CONFIG, user)` (`config.py:1334-1349`): dict over dict recurses; a `None` over a dict section is ignored; anything else replaces.
  - Then `apply_user_moa_presets`, `_canonicalize_config` (max_turns plus model-key canonicalization; `config.py:1550-1568`; `config_model_section.py`), `_expand_env_vars`, and the managed overlay last.
- **Env refs** (`config.py:1366-1419`):
  - Regex `\${([^}]+)}`. `${VAR}` and `${env:VAR}` are expanded in string values only.
  - `${<src>:…}` (pattern `^[a-z][a-z0-9_-]*:`) is left verbatim and logs a warning that it is not resolvable.
  - An unset variable stays verbatim. For `env:` forms this also logs `Config ref … is not set (check ~/.hermes/.env); keeping the literal placeholder`.
- **Managed overlay** (`config.py:1955-1967`; `managed_scope.py:34-75`):
  - Directory: `$HERMES_MANAGED_DIR` (when it exists), else `/etc/hermes` (POSIX; none on Windows).
  - Its `config.yaml` deep-merges over user values (managed wins). Its `.env` loads last with override.
- **Parse failure** (`config.py:1913-1952`; `config_read_errors.py:72-105`):
  - Serve the in-process last-known-good config, else the newest `backups/config/config.yaml.good.*`, else defaults.
  - Write a `corrupt` backup.
  - Print once per file signature to stderr: `⚠️  hermes config: Your settings file (<path>) has a formatting error at <line:col>. <fallback msg> <repair>` plus a `Details:` line.
  - For non-interactive `-q`/`-z` runs, `require_parseable_user_config` raises instead: `Hermes stopped because your settings file (<path>) has a formatting error … Fix it with \`hermes config edit\` and check with \`hermes config check\`, or add --ignore-user-config to run once with default settings. A copy of the broken file is at <backup>.` (`config.py:434-466`; `main.py:2677-2693`).
- **Backups** (`config_backups.py`):
  - Directory `<home>/backups/config/`, file name `config.yaml.<reason>.<YYYYMMDD-HHMMSS>`. Reasons: `good`, `corrupt`, `pre-shrink`.
  - Keep 5 per reason; skip a copy byte-identical to the newest for that reason; files are 0600.
  - Legacy siblings are moved in: `config.yaml.bak.[0-9]*`, `config.yaml.corrupt.*.bak`, `config.yaml.bak-pre-migrate-*`.
  - Each successful load writes a `good` backup (`config.py:2061-2066`).
  - `pre-shrink` is written when the file is ≥ 1024 bytes and a save drops any of `model/plugins/delegation` or at least half of the top-level keys.
- **Save (`save_config`)** (`config.py:2150-2194`):
  1. Refuse when managed.
  2. Refuse saving a `FailedConfigRead` (`config_read_errors.py:240-251`).
  3. Strip managed keys, printing `Note: N managed setting(s) were not saved …`.
  4. Fail-closed read of the raw file.
  5. Canonicalize; restore `${VAR}` templates where the value is unchanged (`config.py:1461-1497`; named list items are matched by `name`).
  6. Strip default values (`config.py:1516-1537`). `_config_version` is always kept; any leaf path present in the raw file is kept; dictionaries left empty are dropped.
  7. Refuse an empty-read overwrite (`config_read_errors.py:208-232`).
  8. `note_first_stamp`.
  9. `backup_before_shrink`.
  10. Atomic ruamel round-trip write. When the file is created, `_SECURITY_COMMENT` and `_FALLBACK_COMMENT` blocks are appended (`config.py:2088-2147`).
  11. chmod 0600; `drop_other_access` strips the "other" permission bits (`config_backend.py:191-210`).
- **Round-trip emitter settings** (`hermes_yaml.py:129,187-197`): indent mapping 2 / sequence 4 / offset 2, width 2³¹−1 (no folding), quotes and comments preserved, YAML 1.1 resolver (so `"off"`-like strings stay quoted).
- **Additive vs full writes:** `atomic_config_write` refuses deletion by omission with `omitted config paths: …` (`config.py:1742-1801`). `atomic_config_replace` allows it.
- **Version and floor:**
  - `_config_version: 57` (`config_defaults.py:2663`).
  - `check_config_version` reads the raw stamp; a missing key reads as 0, a missing file as latest (`config_version_stamp.py:26-81`).
  - A stamp above latest prints `config.yaml is at version N, written by a newer Hermes (this build knows up to 57)…` (`:66-72`).
  - Below the floor: `This config predates version 12 (~2 years old) and can no longer be auto-migrated…` (`config_migrations.py:39-51`).
  - Migration registry: `MIGRATIONS` (`config_migrations.py:950-1090`). The row for migrations is `out`.
- **Corrupt-file probe on non-interactive runs:** `_guard_noninteractive_user_config` (`main.py:2677`).

### 2d. .env

- **Path:** `<home>/.env` (`config.py:469`).
- **Read** (`profile_env.py:136-180`; `dotenv_parser.py:19-120`):
  - Decode: UTF-16 BOM → utf-16; else utf-8-sig; invalid UTF-8 → latin-1; NULs stripped.
  - Tokenize with python-dotenv `DotEnv(interpolate=False).parse()`: `export ` prefix, `#` comments, single/double quotes, multi-line quoted values, bare `KEY` → `None` (dropped from the dict). Later keys win.
- **Runtime load** (`env_loader.py:924-1063`; `:608-646`):
  - `<home>/.env` loads with **override** (it beats shell exports). Values are interpolated (`${VAR}`, `${VAR:-default}`) against the pre-dotenv environment plus earlier lines of the same file.
  - `.op.env` loads with no override, only when `OP_SERVICE_ACCOUNT_TOKEN` is unset.
  - The project `.env` overrides only when the home has no `.env`.
  - The managed `.env` loads last with override.
  - `terminal.*` from config is re-applied last.
  - Launch-only keys (`HERMES_MANAGED_DIR HERMES_HOME GATEWAY_STATUS_REPORT_URL HERMES_INSTALL_STATE_DIR HERMES_POOL_CLAIM_SECRET`, any case) are ignored with a warning (`hermes_constants.py:1094-1105`).
- **Sanitize on load** (`env_loader.py:788-860`):
  - UTF-16 is rewritten as UTF-8; a UTF-32 file is left untouched with a warning.
  - NULs are stripped; non-comment lines are trimmed.
  - The rewrite is atomic.
- **Write (`save_env_value`)** (`config.py:2443-2466`):
  - Refused when managed or when the key is managed.
  - Name must match `^[A-Za-z_][A-Za-z0-9_]*$` and avoid the denylist: `LD_*`, `DYLD_*`, `GIT_CONFIG_*`, `PATH`, `EDITOR`, `PYTHONPATH`, `HERMES_HOME`, `HERMES_YOLO_MODE`, … (`config.py:103-168`).
  - Lock: `flock`/`msvcrt` on `<.env>.lock` with a 15 s timeout, error `Timed out waiting for the environment file lock (<path>)` (`config.py:2287-2313`).
  - The existing line is matched by `KEY=`, `export KEY=` or `KEY = v` (case-insensitive on Windows) and replaced in place; otherwise the entry is appended with a newline fix (`config.py:2357-2376`).
  - Quoting: a value containing `#`, `"`, `'` or any whitespace becomes `"…"` with `\` and `"` escaped (`config.py:2346-2354`).
  - Atomic write via temp file, fsync and rename. The existing mode is preserved; a new file gets 0600.
  - The new value is published to the process environment.
- **Remove (`remove_env_value`):** whole python-dotenv assignments when there are multi-line or quoted names; otherwise line by line (`config.py:2478-2500`; `env_loader.py:874`).

### 2e. `hermes config`

| Subcommand | Behaviour |
|---|---|
| (none) / `show` | `show_config()` (`config_show.py:165-215`). Sections, in order: managed banner, Paths, API Keys (fixed list; `redact_key`), Model, Display, Terminal, Timezone, Context Compression, Auxiliary overrides, Messaging Platforms, Skill Settings. |
| `edit` | Seeds a missing file from `cli-config.yaml.example` (else stripped defaults). Editor: `$EDITOR` → `$VISUAL` → nano/vim/vi/code/notepad (`config.py:2632-2659`; seeding at `:507-520`). |
| `get <key> [--json] [--raw]` | Details below. |
| `set [--force] <key> <value>` | Details below. |
| `unset <key>` | Same routing as `set`. Removes empty parent dictionaries. Also removes the bridged env var. Missing key → `Config key not set: <key>`, exit 1 (`config.py:3207-3255`). |
| `path` / `env-path` | Print the path. |
| `check` / `migrate` | `config.py:3330-3418`. Migrations are an `out` row. |

**`get <key> [--json] [--raw]`** (`config.py:3156-3204`):
- An env-shaped key reads the environment or `.env`.
- Otherwise it reads `load_config()` using escape-aware, greedy literal-dot navigation (`config.py:645-858`).
- Missing → `Config key not set: <key>`, exit 1.
- Secrets are masked unless `--raw` is given or `security.redact_secrets` is false.
- Output format (`config.py:885-895`): bool → `true`/`false`, None → `null`, dict/list → YAML; `--json` → `json.dumps`.
- An unknown nested key prints a "not a recognized config key" warning on stderr.

**`set [--force] <key> <value>`** (`config.py:3034-3153`):
- Validation and routing:
  - A key that is empty, has surrounding whitespace, or has an empty path segment is refused.
  - A managed key is refused.
  - A credential-shaped key goes to `.env` and prints `✓ Set K in <env>`. "Credential-shaped" means no dot, and either in `_ENV_CONFIG_KEYS`, or ending `_API_KEY`/`_TOKEN`/`_SECRET`, or starting `TERMINAL_SSH` (`config.py:859-882`).
  - Any other bare `^[A-Z][A-Z0-9_]*$` name, or a registered env name, also goes to `.env` and removes any top-level config.yaml copy (`config_env_routing.py:61-87`).
- Redirects:
  - `gateway.platforms.<p>.<f>` → `platforms.<p>.<f>`.
  - `platforms.<p>.<display_key>` → `display.platforms.<p>.<k>`.
- Schema validation refuses a key under the wrong prefix unless `--force`.
- Coercion (`config_set_scalars.py`; `config.py:2824-2863`):
  - String-default keys keep the value verbatim.
  - `true/yes/on/false/no/off/null/none/~` are recognised.
  - Quoted bool words are unquoted for bool keys.
  - Exact int, then float (only a lossless Decimal round-trip; no NaN or inf).
  - A YAML/JSON list or mapping literal is parsed; invalid structured input → error, exit 1.
- Write guards:
  - A scalar `model` becomes `{default: …}` before a `model.*` sub-key is written.
  - Section-overwrite guard.
  - Container-type guard (`agent.disabled_toolsets`, `skills.disabled`: a bare string becomes a one-item list).
  - Stale-route notice.
  - `api_base` → `model.base_url`.
- After the write:
  - Raw config written with `atomic_config_replace`.
  - Mirrors `terminal.*` into the `.env` env var (except `cwd`).
  - Prints `✓ Set <key> = <masked> in <dest>`.
  - Unknown key notice: `⚠ '<key>' is not a recognized config key — it was saved anyway, …`.

### 2f. doctor

- **Flags:** `--fix`, `--live`, `--ack ADVISORY_ID`.
- **Run:** sets `HERMES_INTERACTIVE=1` (setdefault), prints a banner, runs the checks in order, then `--live` probes, then the summary.
- **Exit code:** `int(bool(issues or manual_issues))`. Warnings without issues exit 0 (`doctor.py:173-198`).
- **Row glyphs:** `  ✓ text dim(detail)`, `⚠`, `✗`, info `    → text`; section headers `◆ Title` (`doctor_report.py`).
- **Summary lines** (`doctor.py:149-170`):
  - `Fixed N issue(s).` / ` M issue(s) require manual intervention.`
  - `Found N issue(s) to address:` followed by a numbered list.
  - `Tip: run 'hermes doctor --fix' to auto-fix what's possible.`
  - `All checks passed! 🎉`

Port verdicts for each check (`doctor.py:107-128`):

| # | Section / check | Behaviour (cite) | Rust verdict |
|---|---|---|---|
| 1 | Security Advisories | `doctor_platform.py:407` | skip: advisories are about Python package versions (UNVERIFIED content) |
| 2 | MCP Server Security | suspicious stdio commands (`doctor_config.py:148-162`) | port (MCP is done) |
| 3 | Python Environment | `doctor_platform.py:450` | skip: Python-only |
| 4 | SSL / CA Certificates | `doctor_platform.py:243,496` | port: CA bundle check, generic |
| 5 | Required Packages | pip packages (`:501-518`) | skip: Python-only |
| 6 | web dashboard import | `:548` | skip: dashboard is out |
| 7 | Configuration Files: `.env` | managed-scope line; `.env` exists → credential source, else warn plus issue `Run 'hermes setup' to configure API keys`; missing → fail; `--fix` touches it with 0600 (`doctor_config.py:132-194`) | port |
| 8 | config.yaml | Exists → `_validate_model_config` (unknown provider; vendor slug vs provider; missing credentials) and `_validate_auxiliary_config`. Missing: `--fix` seeds from template, else warn `(using defaults)` (`:398-531`) | port (template seeding needs a decision, see Q2) |
| 9 | config drift | Steps: version (newer → manual issue; outdated → issue, `--fix` runs `migrate_config`); stale root `provider`/`base_url` (`--fix` moves them under `model`); `HERMES_MAX_ITERATIONS` ghost in `.env` (`--fix` removes it); deprecations (warn only; `_DEPRECATED_CONFIG_KEYS`/`_ENV_VARS` at `:16-33`); structure; legacy `custom_providers`; update-channel records (`:550-810`) | port all except running migrations (see Q1) and update-channel records (skip: update pipeline is Python-only) |
| 10 | Retired Model / xAI retirement / Session Reset | `:813-852` | port the model-retirement table only if the provider vertical carries it; otherwise skip (UNVERIFIED data source) |
| 11 | Auth Providers | Nous/Codex/MiniMax/xAI OAuth status (`doctor.py:66-90`) | skip: OAuth is out |
| 12 | Dashboard Sign-in | `doctor_config.py:855+` | skip: dashboard is out |
| 13 | Directory Structure | Home plus `cron sessions logs skills` (+ `memories` when memory is on); `--fix` mkdir; scratch-dir report plus cache hogs ≥ 1 GiB; SOUL.md (`--fix` writes the basic template `# Hermes Agent Persona…`); MEMORY.md/USER.md sizes (`doctor_state.py:191-283`) | port (skip `check_legacy_desktop_checkout`) |
| 14 | state.db | Session count, FTS write-health probe, structural/schema repair (`--fix`), stats, WAL > 50 MB warning (`--fix` checkpoint only with exclusive ownership), retired-WAL holders (`:290-490`) | port; repair depends on the state vertical |
| 15 | cron store | Writable probe; low free space (`:494-506`) | port |
| 16 | checkpoint store | `:510` | skip unless the checkpoints feature is ported (Go has none) |
| 17 | gateway supervision | systemd/launchd/s6 (`doctor_platform.py:600`) | skip: service install is not in Go scope (UNVERIFIED) |
| 18 | Web Surface & Sessions | `doctor_web_surface.py` | skip: dashboard is out |
| 19 | command installation / PATH | `doctor_platform.py:610+` | port a minimal check that `hermes` is on PATH (UNVERIFIED details) |
| 20 | External Tools: git + rg | `doctor_tools.py:186-201` | port |
| 21 | terminal backend | Driven by `TERMINAL_ENV`: docker (`docker version`), ssh (`ssh -o ConnectTimeout=5 -o BatchMode=yes … echo ok`), daytona/vercel/plugin; container note (`:204-335`) | port local + docker; ssh/daytona/vercel skip (backends are out) |
| 22 | node and browser / npm audit | `:397-496` | skip: browser is out, Node is not a runtime |
| 23 | API Connectivity | Probes run in parallel (8 workers): IPv6 route (2 s TCP to the OpenRouter host; skipped when `network.force_ipv4`), OpenRouter `GET {OPENROUTER_BASE_URL}/models` Bearer (401/402/429 messages), Anthropic (`GET https://api.anthropic.com/v1/models`, `x-api-key` or OAuth Bearer + betas, `anthropic-version: 2023-06-01`; third-party base → `POST <base>/v1/messages` max_tokens=1), 16 static API-key providers + provider profiles `GET <models_url>` Bearer, Bedrock, Azure Entra, GitHub token `GET https://api.github.com/rate_limit` (`doctor_connectivity.py:58-517`) | port (Bedrock/Azure Entra skip: transports are out) |
| 24 | Tool Availability | Toolset check, web search/extract rows, partly-stripped toolsets (`doctor_tools.py:500-540`) | port |
| 25 | Skills Hub / Memory Provider | `doctor_state.py:575-640` | skip: hub and memory plugins are out |
| 26 | plugins disabled by update / in both lists | `:643-674` | skip: Python plugins are out |
| 27 | NeMo Relay Plugins | `doctor_config.py:94` | skip |
| 28 | Profiles | Named profiles: gateway running, model, missing config, no `.env`, no alias; orphan wrapper scripts in `~/.local/bin` (`hermes -p X`); duplicate platform credentials across profiles (`doctor_state.py:677-710`) | port (alias/wrapper rows only if `hermes profile alias` is ported) |
| — | `--live` | Firecrawl/FAL/browser/MCP (initialize + tools/list)/TTS/STT probes (`doctor_live.py`) | port the MCP probe only; the others are out of scope |
| — | `--ack` | Persists an advisory ack in config (`doctor.py:131-146`) | skip with #1 |

### 2g. Top-level CLI surface (the parts that map to Go's commands)

- **Top-level flags** (`_parser.py:146-221`):
  - `--version/-V`
  - `-z/--oneshot PROMPT`, `--usage-file PATH`
  - `-m/--model` (env `HERMES_INFERENCE_MODEL`), `--provider`, `--reasoning LEVEL` (none, minimal, low, medium, high, xhigh, max, ultra), `-t/--toolsets`
  - `-r/--resume SESSION|latest`, `--no-restore-cwd`, `--in DIR`, `-c/--continue [NAME]`, `-w/--worktree`
  - `--accept-hooks` (also `HERMES_ACCEPT_HOOKS=1`, `hooks_auto_accept`), `-s/--skills` (repeat or comma), `--yolo`, `--pass-session-id`, `--checkpoints`
  - `--ignore-user-config`, `--ignore-rules`, `--safe-mode`
  - `--tui`, `--native/--tui-native`, `--cli`, `--dev`
  - `-p/--profile`, consumed before argparse.
- **`chat` subcommand** (`_parser.py:224-332`):
  - Adds `-q/--query` (mutually exclusive with `--query-file PATH|-`), `--oneshot` (dest `oneshot_exit`), `--image`, `--base-url`, `--api-key`, `-v`, `-Q/--quiet`, `--format text|stream-json`, `--create-if-missing`, `--max-turns N`, `--run-budget SECONDS`, `--source`.
  - Shared flags use `SUPPRESS` defaults so a value given at the top level is not clobbered by the subparser.
- **No subcommand** → chat (`main.py:3133-3137`).
- **Unknown command** → `hermes: '<v>' is not a \`hermes\` command.` plus `Did you mean: …?` and `Run \`hermes --help\` to see all commands.`, exit 2 (`_parser.py:356-382`).
- **`-z` exit codes:** 130 interrupted; 2 failed or partial or `completed: false`; 1 empty response; 0 otherwise. The `--usage-file` JSON keys are listed at `oneshot.py:23-27` (`oneshot.py:92-110,135-158`).
- **`--version` output** (`_startup_fast.py:222-279`):
  - Banner label, or `Hermes Agent v<ver> (<release_date>)` with `__release_date__ = "2026.9.24"` (`hermes_cli/__init__.py:5`).
  - `Install directory: …`, `Install method: …`, `Python: …`, `OpenAI SDK: …`.
  - Update status line.
- **Upstream equivalents of Go's commands:**
  - `serve` (OpenAI API) → upstream this is the `api_server` gateway platform: `API_SERVER_KEY` (required, strength-checked), `API_SERVER_HOST`/`API_SERVER_PORT`, default 8642 (`gateway/platforms/api_server.py:5,182-185,3841-3895`).
  - `hermes serve` upstream is the dashboard backend (`subcommands/dashboard.py:81,129`), which is not the same thing.
  - `tui` → `--tui`.
  - `model`/`tools`/`skills`/`config`/`gateway`/`cron`/`doctor` are subcommands wired at `main.py:3009-3080`.

### 2h. SOUL.md and context files

- **SOUL.md:** `<HERMES_HOME>/SOUL.md` only. It is always injected unless `skip_soul` is set (it is then already in identity slot #1) (`prompt_builder.py:1527-1575`).
  - Threat scan: warn-only when the user wrote it; blocking when a `distribution.yaml` manifest owns it.
  - Read with a timeout from `context_file_read_timeout` (default 5 s) (`:43-77`).
- **Project context:** only **one** type loads, the first with non-empty content wins (`prompt_builder.py:1683-1806`):
  1. `.hermes.md` then `HERMES.md`: the nearest one walking up to the git root (cwd only when there is no git root). YAML frontmatter is stripped.
  2. AGENTS chain from the git root down to cwd. Per directory the first non-empty of `AGENTS.override.md`, `AGENTS.md`, `agents.md`. Identical content is deduplicated.
  3. `CLAUDE.md` then `claude.md` (cwd only).
  4. `.cursorrules` plus `.cursor/rules/*.mdc` (cwd, concatenated).
- **Output framing:** `# Project Context\n\nThe following project context files have been loaded and should be followed:\n\n` followed by sections of the form `## <label>`.
- **Size caps:** `context_file_max_chars`; otherwise the dynamic cap is `max(20000, min(ctx*CHARS_PER_TOKEN*0.06, 500000))` (`:1043-1060`). Truncation keeps 0.7 head and 0.2 tail.
- **Disabling:** `--ignore-rules` (`HERMES_IGNORE_RULES=1`) skips context files.
- **Fallback directory:** when cwd falls back into the install tree, project context is suppressed (`:1710-1719`).

---

## 3. Wire and on-disk formats; hazards when sharing `~/.hermes` with Python

| File | Format | Hazard |
|---|---|---|
| `<root>/active_profile` | `<name>\n`, written via `active_profile.tmp` and rename; read utf-8-sig | Tolerate a BOM and CRLF; write atomically. |
| `<root>/profiles/.deleted/<name>` | `incomplete\n` / `deleted\n` | Never mkdir a tombstoned home (Python's audit hook blocks this in-process only). |
| `config.yaml` | YAML 1.1, comment-preserving, 0600; `_config_version` int | (a) Rust must read YAML 1.1 booleans (`yes/no/on/off/y/n`) and reject duplicate keys, or values diverge from Python. (b) Writes must round-trip comments and quotes, or `hermes`'s comment-preservation contract is broken. (c) There is no cross-process lock on config.yaml: in-process `_CONFIG_LOCK` only; cross-process CAS is deferred to "ConfigStore" (`config_migrations.py:96-99`). A concurrent Python writer can lose a write, so re-read immediately before the read-modify-write. (d) Never write a stamp above 57; Python will refuse to migrate it. (e) Python's `load_config` writes `backups/config/*.good.*` and creates subdirectories and SOUL.md: a Rust process will observe these. |
| `backups/config/config.yaml.<reason>.<YYYYMMDD-HHMMSS>` | Byte copy, 0600, 5 per reason | The last-known-good reader takes the newest `good` copy only. |
| `.env` | python-dotenv grammar; writer quoting rules from §2d; lock `<home>/.env.lock` (flock/msvcrt) | Rust must take the same `flock` on `.env.lock` when writing. It must parse multi-line quoted values, or keys go missing. Interpolation of `${VAR}` and `${VAR:-d}` happens at load, not in the stored file. |
| `<home>/SOUL.md` | Text; auto-seeded and upgraded in place when it matches a legacy template | Seeding must use the same `DEFAULT_SOUL_MD` bytes, or Python sees a "customized" file. |
| `/etc/hermes/{config.yaml,.env}` or `$HERMES_MANAGED_DIR` | Managed overlay | Read only. |
| `<home>/.managed` | Marker text | Read only. |
| Go's own `hermes-go/state.db`, `hermes-go/memories` | Upstream schema at a private path (`PROGRESS.md:141,191`) | Doctor's state check must target whichever store Rust actually uses (Q4). |

---

## 4. Delta vs the Go port

| Area | Change | Verdict |
|---|---|---|
| `_config_version` | Go's docs say 52 (`WIRE_FORMATS.md:44`); upstream is now 57. New steps: 53 `agent.clarify_timeout` 3600→90; 54 `prompt_caching.cache_ttl` "5m" seeded → removed; 55 left-core Labs record; 56 MoA codex gpt-5.5 → gpt-6.1-sol; 57 `delegation.max_iterations` 250 → unset. Go's code warns only below 12 (`internal/config/config.go:21,67`). | Port: read any version ≥ 12; warn below 12 with upstream's `support_floor_message`; warn above 57 with `newer_stamp_message`. The migrations themselves stay out. |
| YAML dialect | Go uses yaml.v3 (YAML 1.2); upstream is ruamel YAML 1.1 with duplicate-key rejection | Port YAML 1.1 semantics. This is a Go bug, so do not copy Go here. |
| `.env` tokenizer | Go mirrors `secret_scope._parse_env_value` (simple per-line tokenizer). Upstream reads with python-dotenv plus `${VAR}`/`${VAR:-d}` interpolation against the pre-dotenv env and earlier lines, UTF-16/NUL handling, and the sanitize-on-load rewrite. | Port the full grammar and interpolation. Sanitize-on-load rewrites the user's file: port, because Python does it anyway. |
| `.env` precedence | Go: `.env` overrides the process env (`Overlay`). Upstream adds `.op.env` (no override), project `.env` (gaps only), managed `.env` (last, override) and ignored launch-only keys. | Port, except: project `.env` is skip (it is the Python checkout's dev file); `.op.env` port (plain file). |
| Profile liveness | Go: directory exists. Upstream: identity marker and not tombstoned; incomplete-delete message; sudo fallback; recovery-command allowance; supervisor markers skip the sticky profile; `HERMES_HOME` profile-shape check with `..` applied the POSIX way. | Port all. sudo fallback: port on POSIX. |
| `-p` parsing | Go: a per-command flag (`-p`/`-profile`). Upstream: global pre-parse anywhere in argv, casefold, `--profile=`, exit 2 with the exact message when invalid before the subcommand. | Port. |
| Sticky-stale message | Go: `saved profile %q no longer exists, switch back with \`hermes profile use default\`` (`internal/home/home.go:139`). Upstream: `Error: Saved profile '<n>' no longer exists. Switch back with: hermes profile use default`. | Port upstream's text. |
| Root resolution | Go `RootOf` compares paths lexically (`home.go:73-82`). Upstream uses `resolve()`, which follows symlinks, plus `..` semantics. | Port upstream. |
| Fallback warning | `[HERMES_HOME fallback] …` once per process | Port. |
| Config load extras | Last-known-good from `backups/config`, `good` backup on every load, `ensure_hermes_home` creates directories and seeds SOUL.md, `section_mapping` warnings, `${src:…}` warning, managed overlay | Port all. The Go port never writes, so this is a behaviour change (Q3). |
| `HERMES_IGNORE_USER_CONFIG`, `--safe-mode`, `--ignore-rules` | Absent in Go | Port. |
| Config backend seam (`HERMES_CONFIG_BACKEND=remote`) | New, plugin-provided (`config_backend.py:1-20`) | Skip: remote backends are Python plugins. Behave as `FileBackend` only. |
| Config save path | Go never writes config.yaml | Port `save_config` semantics if `config set`/`doctor --fix` are in scope (Q2). |
| `hermes config get/set/unset/show/path/env-path/check` | Absent in Go | Port, if Q2 says yes; `migrate`: skip, because migrations are out. |
| Doctor | Go: 7 offline checks, one-line `status check detail` format, `-p` flag, "N required checks failed." Upstream: format, ordering, sections, `--fix`, exit-on-any-issue semantics. | Port the "port" rows of §2f in upstream's format and exit semantics. |
| Version | Go: `version` subcommand + `--version` → `hermes-go X`. Upstream: no subcommand, multi-line output with update status. | Keep `--version`/`-V` with upstream's line layout, substituting Rust-relevant fields for the Python/OpenAI SDK lines (Q5). |
| Context files | Upstream: `AGENTS.override.md`, the git-root → cwd chain, a 5 s read timeout, a dynamic cap, install-tree suppression | Port; the system-prompt vertical owns the shared code. |
| Doctor's Python-only checks | Python env, packages, npm, update provenance, desktop | Skip: meaningful only for the Python/Node runtime. |

---

## 5. Tests

**Upstream, `tests/hermes_cli/`.** There are 105 files matching `*config*` and 30 matching `*doctor*`, plus profile, env and parser files. Translation candidates ("contract" = observable behaviour or format):

| File | Class |
|---|---|
| `test_apply_profile_override.py`, `test_data_dir_suffix.py`, `test_deleted_profile_tombstone.py`, `test_retired_profile_home_guard.py`, `test_profile_id_grammar_owner.py`, `test_parser_help_home.py`, `test_argparse_flag_propagation.py`, `test_top_level_value_flags_parity.py`, `test_home_init_soul_symlink.py`, `test_ensure_hermes_home_memo.py` (contract part only), `test_ensure_hermes_home_uid.py`, `test_home_directory_diagnostics.py` | contract |
| `test_dotenv_parser.py` (the first 6 cases: bare key, empty assignment, BOM/latin-1/multiline, outside reads), `test_env_loader.py`, `test_env_loader_self_reference.py`, `test_env_sanitize_on_load.py`, `test_env_write_normalization.py`, `test_remove_env_value_multiline.py`, `test_env_writer_launch_only.py`, `test_env_write_race.py` (lock semantics) | contract |
| `test_config.py`, `test_config_env_expansion.py`, `test_config_env_refs.py`, `test_config_env_ref_parity.py`, `test_config_backups.py`, `test_config_lkg_backup.py`, `test_config_save_integrity.py`, `test_config_yaml_comment_preservation.py`, `test_config_write_permissions.py`, `test_config_copy_permissions.py`, `test_config_read_guard.py`, `test_config_strict_read.py`, `test_config_agent_section.py`, `test_config_dotted_key_names.py`, `test_config_set_coercion.py`, `test_config_set_list_values.py`, `test_config_set_platforms_redirect.py`, `test_set_config_value.py`, `test_config_put_unset.py`, `test_config_platform_env_routing.py`, `test_config_redacted_credentials.py`, `test_config_runtime_keys.py`, `test_config_validation.py`, `test_config_effective.py`, `test_config_loader_e2e.py`, `test_config_edit_seed.py`, `test_show_config_credential.py`, `test_ignore_user_config_flags.py`, `test_noninteractive_config_guard.py`, `test_managed_scope_config.py`, `test_managed_scope_env.py`, `test_managed_scope_cli_config.py`, `test_config_unversioned_migration.py` (stamp reading only), `test_config_check_diagnostics.py` | contract |
| `test_doctor.py`, `test_doctor_exit_status.py`, `test_doctor_ipv6_probe.py`, `test_doctor_github_token_probe.py`, `test_doctor_anthropic_base_url.py`, `test_doctor_dedicated_provider_skip.py`, `test_doctor_no_proxy_ipv6.py`, `test_doctor_cache_hogs.py`, `test_doctor_terminal_backends.py`, `test_doctor_wal_checkpoint_guard.py`, `test_doctor_wal_holder_guard.py`, `test_doctor_structural_corruption.py`, `test_doctor_live.py` (MCP part) | contract |
| `test_version_command.py`, `test_version_info.py` | contract (output layout only) |
| `tests/agent/test_prompt_builder.py` (context-file sections), `test_context_file_sources.py`, `test_soul_md_profile_isolation.py` | contract |
| `test_config_cache_signature.py`, `test_config_lock_free_cache_hit.py`, `test_read_raw_config_readonly.py`, `test_config_rmw_lock.py`, `test_config_backend*.py`, `test_config_worker_save_deletion.py`, `test_config_migration_*.py` (12 files), `test_config_retired_key_migrations.py`, `test_config_stamp_independent_migrations.py`, `test_web_*`/`test_profile_*` create/delete/rename/distribution/service, `test_doctor_web_dashboard_import.py`, `test_doctor_pm_store_probe.py`, `test_doctor_update_provenance.py`, `test_doctor_legacy_checkout.py`, `test_doctor_s6_supervision.py`, `test_doctor_relay_plugins.py`, `test_doctor_plugins_in_both_lists.py`, `test_doctor_bedrock_imds.py`, `test_doctor_azure_foundry_probe.py`, `test_doctor_npm`/`audit_remedy`, `test_plugin_doctor_*` | internal or out of scope → do not translate |

- `tests/contracts/` and `tests/conformance/`: none belong to this vertical (they are persistence and gateway).
- **Go tests to translate:**
  - `internal/home/home_test.go`: TestDefault, TestRootOf, TestNormalizeProfileName, TestResolve. Update for liveness, symlinks and messages.
  - `internal/config/config_test.go`: 7 tests. Add YAML 1.1 cases.
  - `internal/config/env_test.go`: 4 tests. Extend to the python-dotenv grammar.
  - `cmd/hermes-go/doctor_test.go`: 10 tests. Rewrite to upstream's output format.
  - `cmd/hermes-go/version_test.go` and `run_test.go::TestVersion`.
  - There are no Go `testdata` fixtures or dump scripts for this vertical (only `internal/hooks/testdata/dump_upstream.py` exists, for hooks).

## 6. External dependencies and protocols

- **YAML 1.1 parser and comment-preserving emitter.** Rust has no ruamel equivalent; options are `yaml-rust2` with a custom resolver, or a CST editor (UNVERIFIED crate fit).
- **python-dotenv grammar**, including `${VAR}` and `${VAR:-default}`.
- **File locking:** `flock` (POSIX) or `LockFileEx` (Windows) on `.env.lock`, 15 s timeout.
- **Doctor HTTP probes** (10 s timeout, `User-Agent: hermes-cli/<ver>`):
  - `GET https://openrouter.ai/api/v1/models` (base `OPENROUTER_BASE_URL`, UNVERIFIED exact value at `hermes_constants.py:1649`), Bearer.
  - `GET https://api.anthropic.com/v1/models`, with `x-api-key` and `anthropic-version: 2023-06-01`; OAuth tokens use Bearer plus `anthropic-beta`.
  - `POST <base>/v1/messages` with `{"model":…,"max_tokens":1,"messages":[{"role":"user","content":"ping"}]}`.
  - Each static provider's `/models` URL (`doctor_connectivity.py:66-86`). Gemini uses `x-goog-api-key`. Kimi `sk-kimi-` keys use `https://api.kimi.com/coding/v1` with UA `claude-code/0.1.0`.
  - `GET https://api.github.com/rate_limit` with `Accept: application/vnd.github+json`.
  - IPv6: TCP connect to port 443 of the OpenRouter host, 2 s.

## 7. Open questions for the product owner

1. **Doctor `--fix` and migrations.** Migrations are an `out` row, but upstream's doctor `--fix` runs `migrate_config`. Should Rust (a) only report "Run 'hermes doctor --fix' or 'hermes setup' to migrate config", (b) shell out to Python `hermes`, or (c) port the migrations?
2. **Writing `config.yaml`.** Go's stance is "the port never writes config.yaml" (`PARITY.md:120`). Are `hermes config set/unset/edit`, doctor `--fix` seeding, the stale-root-key move, and `active_profile` writes in scope? `hermes profile use/list/create/delete` has no Go row.
3. **Side effects on load.** Should Rust replicate upstream's load-time writes into a shared home (`ensure_hermes_home` directories plus SOUL.md seed, `backups/config/*.good`, `.env` sanitize rewrite)? Go deliberately writes nothing to upstream files.
4. **State store for doctor.** Does Rust keep Go's private `hermes-go/state.db`, or use the shared `state.db`? This decides which file doctor's state.db, WAL and repair checks inspect and repair.
5. **Version output.** Which fields replace `Python:` / `OpenAI SDK:` / `Install method:` / update status in `--version`? Should a `version` subcommand be kept for Go compatibility, given upstream removed it?

### Critical Files for Implementation
- `/tmp/hermes-upstream/hermes_constants.py`: home/root resolution, tombstones, identity markers, profile id regex, permissions policy (lines 68-660, 1094-1260).
- `/tmp/hermes-upstream/hermes_cli/main.py` together with `/tmp/hermes-upstream/hermes_cli/_parser.py`: profile pre-parse, the top-level and chat flag surface, safe-mode and ignore-config wiring.
- `/tmp/hermes-upstream/hermes_cli/config.py` (plus `config_backups.py`, `config_read_errors.py`, `hermes_yaml.py`): load, merge, expand, save, `.env` writers, `config get/set/unset`.
- `/tmp/hermes-upstream/hermes_cli/dotenv_parser.py` and `/tmp/hermes-upstream/hermes_cli/env_loader.py`: the `.env` grammar, interpolation, precedence and sanitize.
- `/tmp/hermes-upstream/hermes_cli/doctor.py` with `doctor_config.py`, `doctor_state.py`, `doctor_tools.py`, `doctor_connectivity.py`: check order, messages, `--fix` and probes.