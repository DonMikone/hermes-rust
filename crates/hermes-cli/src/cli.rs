//! The `hermes-rs` argument tree (upstream `hermes_cli/_parser.py` + `subcommands/*.py`, in-scope
//! commands only, same names and flags).

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug, Default)]
#[command(
    name = "hermes-rs",
    about = "Hermes Agent (Rust port) - AI assistant with tool-calling capabilities",
    disable_version_flag = true,
    args_conflicts_with_subcommands = false
)]
pub(crate) struct Cli {
    /// Show version and exit
    #[arg(short = 'V', long = "version")]
    pub(crate) version: bool,
    /// Use a named profile (consumed before parsing; sets HERMES_HOME)
    #[arg(short = 'p', long = "profile", value_name = "NAME", global = true)]
    pub(crate) profile: Option<String>,
    /// One-shot mode: send a single prompt and print ONLY the final response text to stdout.
    #[arg(short = 'z', long = "oneshot", value_name = "PROMPT")]
    pub(crate) oneshot: Option<String>,
    /// One-shot mode only: write a JSON usage report to PATH after the run
    #[arg(long = "usage-file", value_name = "PATH")]
    pub(crate) usage_file: Option<String>,
    #[command(flatten)]
    pub(crate) common: Common,
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

/// Flags shared by the top level and `chat`.
#[derive(Args, Debug, Default, Clone)]
pub(crate) struct Common {
    /// Model override for this invocation (e.g. anthropic/claude-sonnet-4.6)
    #[arg(short = 'm', long = "model")]
    pub(crate) model: Option<String>,
    /// Provider override for this invocation (e.g. openrouter, anthropic)
    #[arg(long = "provider")]
    pub(crate) provider: Option<String>,
    /// Reasoning effort: none, minimal, low, medium, high, xhigh, max, or ultra
    #[arg(long = "reasoning", value_name = "LEVEL")]
    pub(crate) reasoning: Option<String>,
    /// Comma-separated toolsets to enable for this invocation
    #[arg(short = 't', long = "toolsets")]
    pub(crate) toolsets: Option<String>,
    /// Resume a previous session by ID or title, or 'latest' for the most recent session
    #[arg(short = 'r', long = "resume", value_name = "SESSION")]
    pub(crate) resume: Option<String>,
    /// Don't cd into a resumed session's recorded working directory.
    #[arg(long = "no-restore-cwd")]
    pub(crate) no_restore_cwd: bool,
    /// Change into DIR before starting or resuming
    #[arg(long = "in", value_name = "DIR")]
    pub(crate) in_dir: Option<String>,
    /// Resume a session by name, or the most recent if no name given
    #[arg(short = 'c', long = "continue", value_name = "SESSION_NAME", num_args = 0..=1, default_missing_value = "")]
    pub(crate) continue_: Option<String>,
    /// Run in an isolated git worktree (for parallel agents)
    #[arg(short = 'w', long = "worktree")]
    pub(crate) worktree: bool,
    /// Auto-approve any unseen shell hooks declared in config.yaml without a TTY prompt
    #[arg(long = "accept-hooks")]
    pub(crate) accept_hooks: bool,
    /// Preload one or more skills for the session (repeat flag or comma-separate)
    #[arg(short = 's', long = "skills")]
    pub(crate) skills: Vec<String>,
    /// Bypass all dangerous command approval prompts (use at your own risk)
    #[arg(long = "yolo")]
    pub(crate) yolo: bool,
    /// Include the session ID in the agent's system prompt
    #[arg(long = "pass-session-id")]
    pub(crate) pass_session_id: bool,
    /// Enable filesystem checkpoints before destructive file operations
    #[arg(long = "checkpoints")]
    pub(crate) checkpoints: bool,
    /// Ignore config.yaml and fall back to built-in defaults (credentials in .env still load)
    #[arg(long = "ignore-user-config")]
    pub(crate) ignore_user_config: bool,
    /// Skip auto-injection of AGENTS.md, SOUL.md, .cursorrules, memory, and preloaded skills
    #[arg(long = "ignore-rules")]
    pub(crate) ignore_rules: bool,
    /// Troubleshooting mode: disable ALL customizations
    #[arg(long = "safe-mode")]
    pub(crate) safe_mode: bool,
    /// Launch the modern TUI instead of the classic REPL
    #[arg(long = "tui")]
    pub(crate) tui: bool,
    /// With --tui: use native terminal scrollback and disable mouse tracking
    #[arg(long = "native", visible_alias = "tui-native")]
    pub(crate) native: bool,
    /// Force the classic REPL (overrides display.interface=tui)
    #[arg(long = "cli")]
    pub(crate) cli: bool,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// Interactive chat with the agent
    Chat(ChatArgs),
    /// Select default model and provider
    Model(ModelArgs),
    /// Manage the messaging gateway
    Gateway(GatewayArgs),
    /// Interactive setup wizard
    Setup(SetupArgs),
    /// Show status of all components
    Status(StatusArgs),
    /// Cron job management
    Cron(CronArgs),
    /// Manage webhook subscriptions
    Webhook(WebhookArgs),
    /// Inspect and manage shell hooks
    Hooks(HooksArgs),
    /// Check configuration and dependencies
    Doctor(DoctorArgs),
    /// View and edit configuration
    Config(ConfigArgs),
    /// Manage DM pairing codes for user authorization
    Pairing(PairingArgs),
    /// Search, install, configure, and manage skills
    Skills(SkillsArgs),
    /// Manage memory backends
    Memory(MemoryArgs),
    /// Configure which tools are enabled per platform
    Tools(ToolsArgs),
    /// Manage MCP servers
    Mcp(McpArgs),
    /// Manage session history (list, rename, export, prune, delete)
    Sessions(SessionsArgs),
    /// Show usage insights and analytics
    Insights(InsightsArgs),
    /// Manage profiles — multiple isolated Hermes instances
    Profile(ProfileArgs),
    /// View and filter Hermes log files
    Logs(LogsArgs),
    /// Start the web UI dashboard
    Dashboard(DashboardArgs),
    /// Local speech-to-text (transcribe.cpp)
    Stt(SttArgs),
    /// Slack integration helpers (manifest generation, etc.)
    Slack(SlackArgs),
    /// Emergency stop: hold cron dispatch and new gateway turns until `resume`
    Pause {
        /// Optional reason stored in the sentinel and shown to users
        #[arg(long)]
        reason: Option<String>,
    },
    /// Lift the emergency stop set by `pause`
    Resume,
}

#[derive(Args, Debug, Default, Clone)]
pub(crate) struct ChatArgs {
    /// Query to run (non-TTY or with --oneshot: answer and exit)
    #[arg(short = 'q', long = "query")]
    pub(crate) query: Option<String>,
    /// Read the single query from a file ('-' reads stdin)
    #[arg(long = "query-file", value_name = "PATH")]
    pub(crate) query_file: Option<String>,
    /// With -q/--query-file: answer the query and exit
    #[arg(long = "oneshot")]
    pub(crate) oneshot: bool,
    /// Optional local image path to attach to a single query
    #[arg(long = "image")]
    pub(crate) image: Option<String>,
    /// OpenAI-compatible endpoint for --provider custom
    #[arg(long = "base-url", value_name = "URL")]
    pub(crate) base_url: Option<String>,
    /// API key for this launch only; not persisted.
    #[arg(long = "api-key", value_name = "KEY")]
    pub(crate) api_key: Option<String>,
    /// Verbose output
    #[arg(short = 'v', long = "verbose")]
    pub(crate) verbose: bool,
    /// Quiet mode for programmatic use: only the final response (and session id on stderr)
    #[arg(short = 'Q', long = "quiet")]
    pub(crate) quiet: bool,
    /// Output format for single-query mode
    #[arg(long = "format", value_enum, default_value_t = OutputFormat::Text)]
    pub(crate) format: OutputFormat,
    /// With -c/--continue <name>: create the session if no session matches
    #[arg(long = "create-if-missing")]
    pub(crate) create_if_missing: bool,
    /// Maximum tool-calling iterations per conversation turn
    #[arg(long = "max-turns", value_name = "N")]
    pub(crate) max_turns: Option<u32>,
    /// Optional wall-clock budget in seconds for each conversation run
    #[arg(long = "run-budget", value_name = "SECONDS")]
    pub(crate) run_budget: Option<f64>,
    /// Session source tag for filtering (default: cli)
    #[arg(long = "source")]
    pub(crate) source: Option<String>,
    #[command(flatten)]
    pub(crate) common: Common,
}

#[derive(ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    #[default]
    Text,
    StreamJson,
}

#[derive(Args, Debug)]
pub(crate) struct ModelArgs {
    /// Wipe the model picker cache and re-fetch provider model lists
    #[arg(long)]
    pub(crate) refresh: bool,
}

#[derive(Args, Debug)]
pub(crate) struct GatewayArgs {
    /// Auto-approve unseen shell hooks without a TTY prompt
    #[arg(long = "accept-hooks")]
    pub(crate) accept_hooks: bool,
    #[command(subcommand)]
    pub(crate) command: Option<GatewayCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum GatewayCmd {
    /// Run gateway in foreground
    Run {
        /// Increase stderr log verbosity (-v=INFO, -vv=DEBUG)
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,
        /// Suppress all stderr log output
        #[arg(short, long)]
        quiet: bool,
        /// Replace any existing gateway instance
        #[arg(long)]
        replace: bool,
        /// Start even when a service already supervises this profile
        #[arg(long)]
        force: bool,
        #[arg(long = "no-supervise")]
        no_supervise: bool,
        /// Declare that an external process manager owns this foreground gateway
        #[arg(long = "external-supervisor")]
        external_supervisor: bool,
        #[arg(long = "accept-hooks")]
        accept_hooks: bool,
        /// Exit once idle (on-demand owner started by a client)
        #[arg(long = "idle-exit", hide = true)]
        idle_exit: bool,
        /// Sessions only: no messaging platforms, no cron ticker
        #[arg(long = "sessions-only", hide = true)]
        sessions_only: bool,
    },
    /// Ensure a gateway is running and print one JSON result
    Ensure {
        #[arg(long)]
        json: bool,
        /// Total startup deadline in seconds
        #[arg(long, default_value = "60")]
        timeout: f64,
    },
    /// Discover (and optionally start) this profile's gateway
    Attach {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        start: bool,
        #[arg(long)]
        recover: bool,
        #[arg(long, default_value = "60")]
        timeout: f64,
    },
    /// Report the gateway service state as JSON
    ServiceStatus {
        #[arg(long)]
        json: bool,
    },
    /// Start the gateway service
    Start {
        #[arg(long)]
        system: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        force: bool,
    },
    /// Stop the gateway service
    Stop {
        #[arg(long)]
        system: bool,
        #[arg(long)]
        all: bool,
        #[arg(short = 'y', long = "yes", visible_alias = "interrupt")]
        yes: bool,
    },
    /// Restart the gateway service
    Restart {
        #[arg(long)]
        system: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        force: bool,
        #[arg(short = 'y', long = "yes", visible_alias = "interrupt")]
        yes: bool,
        #[arg(long)]
        detach: bool,
    },
    /// Show gateway status
    Status {
        #[arg(long)]
        deep: bool,
        #[arg(short = 'l', long = "full")]
        full: bool,
        #[arg(long)]
        system: bool,
    },
    /// Install gateway as a systemd/launchd background service
    Install {
        #[arg(long)]
        force: bool,
        #[arg(long)]
        system: bool,
        #[arg(long = "run-as-user")]
        run_as_user: Option<String>,
        #[arg(long = "start-now", overrides_with = "no_start_now")]
        start_now: bool,
        #[arg(long = "no-start-now")]
        no_start_now: bool,
        #[arg(long = "start-on-login", overrides_with = "no_start_on_login")]
        start_on_login: bool,
        #[arg(long = "no-start-on-login")]
        no_start_on_login: bool,
        #[arg(long = "if-missing")]
        if_missing: bool,
        #[arg(long = "force-unit-path")]
        force_unit_path: bool,
        #[arg(long)]
        decline: bool,
    },
    /// Uninstall gateway service
    Uninstall {
        #[arg(long)]
        system: bool,
        #[arg(long)]
        decline: bool,
        #[arg(long = "keep-running")]
        keep_running: bool,
    },
    /// List gateways across profiles
    List,
    /// Configure messaging platforms
    Setup,
}

#[derive(Args, Debug)]
pub(crate) struct SetupArgs {
    /// Run a specific setup section instead of the full wizard
    #[arg(value_parser = ["model", "memory", "agent", "webui", "stt", "gateway"])]
    pub(crate) section: Option<String>,
    /// Non-interactive mode (use defaults/env vars)
    #[arg(long = "non-interactive")]
    pub(crate) non_interactive: bool,
    /// Reset configuration to defaults
    #[arg(long)]
    pub(crate) reset: bool,
    /// Re-run the full wizard, showing current values as defaults
    #[arg(long)]
    pub(crate) reconfigure: bool,
    /// Only prompt for items that are missing or unset
    #[arg(long)]
    pub(crate) quick: bool,
}

#[derive(Args, Debug)]
pub(crate) struct StatusArgs {
    /// Show every section (keys redacted)
    #[arg(long = "full", visible_alias = "all")]
    pub(crate) full: bool,
    /// Run deep checks (implies --full)
    #[arg(long)]
    pub(crate) deep: bool,
}

#[derive(Args, Debug)]
pub(crate) struct CronArgs {
    #[arg(long = "accept-hooks")]
    pub(crate) accept_hooks: bool,
    #[command(subcommand)]
    pub(crate) command: Option<CronCmd>,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct CronJobFields {
    /// Optional human-friendly job name
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Delivery target: origin, local, telegram, discord, platform:chat_id, or bot-chat[:profile]
    #[arg(long)]
    pub(crate) deliver: Option<String>,
    /// Override target for FAILURE notices only
    #[arg(long = "failure-deliver")]
    pub(crate) failure_deliver: Option<String>,
    /// Optional repeat count
    #[arg(long)]
    pub(crate) repeat: Option<String>,
    /// Runs missed while the machine was off
    #[arg(long = "catch-up", value_parser = ["on", "off"])]
    pub(crate) catch_up: Option<String>,
    /// Wrap this job's output in the cron header/footer
    #[arg(long = "wrap-response", overrides_with = "no_wrap_response")]
    pub(crate) wrap_response: bool,
    /// Deliver this job's output raw
    #[arg(long = "no-wrap-response")]
    pub(crate) no_wrap_response: bool,
    /// Attach a skill. Repeat to add multiple skills.
    #[arg(long = "skill")]
    pub(crate) skill: Vec<String>,
    /// Path to a script under ~/.hermes/scripts/
    #[arg(long)]
    pub(crate) script: Option<String>,
    /// Monitor mode: source script
    #[arg(long = "monitor-script")]
    pub(crate) monitor_script: Option<String>,
    /// Monitor mode: http(s) URL
    #[arg(long = "monitor-url")]
    pub(crate) monitor_url: Option<String>,
    /// Absolute path for the job to run from
    #[arg(long)]
    pub(crate) workdir: Option<String>,
    /// Pin this job to a specific inference model
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Lock the CURRENT main agent model onto this job
    #[arg(long)]
    pub(crate) pin: bool,
    /// Inference provider paired with --model
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Pin this job's reasoning effort
    #[arg(long = "reasoning-effort")]
    pub(crate) reasoning_effort: Option<String>,
    /// Python interpreter for a .py script
    #[arg(long)]
    pub(crate) interpreter: Option<String>,
    /// IANA zone for this job's schedule
    #[arg(long)]
    pub(crate) timezone: Option<String>,
    /// Catch-up window override in minutes (0-1440)
    #[arg(long = "grace-minutes")]
    pub(crate) grace_minutes: Option<String>,
    /// Each run sees the job's own previous output
    #[arg(long)]
    pub(crate) continuity: bool,
}

#[derive(Subcommand, Debug)]
pub(crate) enum CronCmd {
    /// List scheduled jobs
    List {
        /// Include disabled and completed jobs
        #[arg(long)]
        all: bool,
    },
    /// Create a scheduled job
    #[command(visible_alias = "add")]
    Create {
        /// Schedule like '30m', 'every 2h', or '0 9 * * *'
        schedule: String,
        /// Optional self-contained prompt or task instruction
        prompt: Option<String>,
        #[command(flatten)]
        fields: CronJobFields,
        /// Skip the LLM entirely — run --script and deliver its stdout
        #[arg(long = "no-agent")]
        no_agent: bool,
        /// Create disabled
        #[arg(long)]
        paused: bool,
        /// Auditable reason; requires --paused.
        #[arg(long = "paused-reason")]
        paused_reason: Option<String>,
    },
    /// Edit an existing job
    Edit {
        job_id: String,
        #[arg(long)]
        schedule: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        #[command(flatten)]
        fields: CronJobFields,
        #[arg(long = "inherit-wrap-response")]
        inherit_wrap_response: bool,
        #[arg(long = "add-skill")]
        add_skill: Vec<String>,
        #[arg(long = "remove-skill")]
        remove_skill: Vec<String>,
        #[arg(long = "clear-skills")]
        clear_skills: bool,
        #[arg(long = "no-agent", overrides_with = "agent")]
        no_agent: bool,
        #[arg(long = "agent")]
        agent: bool,
        #[arg(long = "no-continuity")]
        no_continuity: bool,
        #[arg(long)]
        unpin: bool,
    },
    /// Pause a job
    Pause { job_id: String },
    /// Resume a paused job
    Resume {
        job_id: String,
        /// Re-arm at an ISO-8601 time
        #[arg(long)]
        at: Option<String>,
        /// Re-arm to run now
        #[arg(long = "run-now")]
        run_now: bool,
    },
    /// Run a job on the next scheduler tick
    Run { job_id: String },
    /// Cancel a running job execution
    Cancel {
        job_id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Remove a scheduled job
    #[command(visible_aliases = ["rm", "delete"])]
    Remove { job_id: String },
    /// Check if cron scheduler is running
    Status,
    /// Show a job's recent runs
    #[command(visible_alias = "history")]
    Runs {
        job_id: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Job notepad (get/set/delete/list)
    Notepad {
        job_id: String,
        #[arg(value_parser = ["get", "set", "delete", "list"])]
        notepad_action: Option<String>,
        key: Option<String>,
        value: Option<String>,
    },
    /// Diagnose the cron setup
    Doctor,
    /// Run due jobs once and exit
    Tick {
        #[arg(long = "accept-hooks")]
        accept_hooks: bool,
    },
}

#[derive(Args, Debug)]
pub(crate) struct WebhookArgs {
    #[command(subcommand)]
    pub(crate) command: Option<WebhookCmd>,
}

#[derive(Args, Debug, Clone)]
pub(crate) struct WebhookSubscribe {
    /// Route name (used in URL: /webhooks/<name>)
    pub(crate) name: String,
    /// Prompt template with {dot.notation} payload refs
    #[arg(long, default_value = "")]
    pub(crate) prompt: String,
    /// Comma-separated event types to accept
    #[arg(long, default_value = "")]
    pub(crate) events: String,
    /// What this subscription does
    #[arg(long, default_value = "")]
    pub(crate) description: String,
    /// Comma-separated skill names to load
    #[arg(long, default_value = "")]
    pub(crate) skills: String,
    /// Delivery target name: log, telegram, discord, etc.
    #[arg(long, default_value = "log")]
    pub(crate) deliver: String,
    /// Target chat ID for cross-platform delivery
    #[arg(long = "deliver-chat-id", default_value = "")]
    pub(crate) deliver_chat_id: String,
    /// HMAC secret (auto-generated if omitted)
    #[arg(long, default_value = "")]
    pub(crate) secret: String,
    /// Signature scheme this route accepts
    #[arg(long, value_parser = ["generic", "github", "gitlab", "linear"])]
    pub(crate) signature: Option<String>,
    /// Bind the route to a multiplexed profile
    #[arg(long = "route-profile", value_name = "PROFILE")]
    pub(crate) route_profile: Option<String>,
    /// Skip the agent — deliver the rendered prompt directly
    #[arg(long = "deliver-only")]
    pub(crate) deliver_only: bool,
    /// Also write each delivered message into the target chat's session
    #[arg(long = "mirror-to-session")]
    pub(crate) mirror_to_session: bool,
    /// Filter/transform script under ~/.hermes/scripts/
    #[arg(long, default_value = "")]
    pub(crate) script: String,
    /// Fire an existing cron job when this route receives an event
    #[arg(long = "cron-job", default_value = "")]
    pub(crate) cron_job: String,
}

// Parsed once per process; boxing the large variant buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub(crate) enum WebhookCmd {
    /// Add or update a webhook subscription
    #[command(visible_alias = "add")]
    Subscribe(WebhookSubscribe),
    /// List webhook subscriptions
    #[command(visible_alias = "ls")]
    List,
    /// Remove a subscription
    #[command(visible_alias = "rm")]
    Remove { name: String },
    /// Send a signed test payload to a subscription
    Test {
        name: String,
        #[arg(long, default_value = "")]
        payload: String,
    },
}

#[derive(Args, Debug)]
pub(crate) struct HooksArgs {
    #[command(subcommand)]
    pub(crate) command: Option<HooksCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum HooksCmd {
    /// List configured shell hooks
    #[command(visible_alias = "ls")]
    List,
    /// Fire a hook event with a synthetic payload
    Test {
        event: String,
        #[arg(long = "for-tool")]
        for_tool: Option<String>,
        #[arg(long = "payload-file")]
        payload_file: Option<String>,
    },
    /// Revoke consent for a hook command
    #[command(visible_aliases = ["remove", "rm"])]
    Revoke { command: String },
    /// Validate hook configuration
    Doctor,
}

#[derive(Args, Debug)]
pub(crate) struct DoctorArgs {
    /// Attempt to fix issues automatically
    #[arg(long)]
    pub(crate) fix: bool,
    /// Run one bounded, read-only real-call health probe per configured tool backend
    #[arg(long)]
    pub(crate) live: bool,
    /// Acknowledge a security advisory by ID and exit
    #[arg(long, value_name = "ADVISORY_ID")]
    pub(crate) ack: Option<String>,
}

#[derive(Args, Debug)]
pub(crate) struct ConfigArgs {
    #[command(subcommand)]
    pub(crate) command: Option<ConfigCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ConfigCmd {
    /// Show current configuration
    Show,
    /// Open config file in editor
    Edit,
    /// Get a configuration value
    Get {
        key: Option<String>,
        /// Print value as JSON
        #[arg(long)]
        json: bool,
        /// Print credential values unmasked
        #[arg(long)]
        raw: bool,
    },
    /// Set a configuration value
    Set {
        key: Option<String>,
        value: Option<String>,
        /// Write a key the running version doesn't recognize
        #[arg(long)]
        force: bool,
    },
    /// Remove a configuration value
    Unset { key: Option<String> },
    /// Print config file path
    Path,
    /// Print .env file path
    EnvPath,
    /// Check for missing/outdated config
    Check,
    /// Update config with new options
    Migrate,
}

#[derive(Args, Debug)]
pub(crate) struct PairingArgs {
    #[command(subcommand)]
    pub(crate) command: Option<PairingCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum PairingCmd {
    /// Show pending + approved users
    List,
    /// Approve a pairing code
    Approve { platform: String, code: String },
    /// Revoke user access
    Revoke { platform: String, user_id: String },
    /// Clear all pending codes
    ClearPending,
}

#[derive(Args, Debug)]
pub(crate) struct SkillsArgs {
    #[command(subcommand)]
    pub(crate) command: Option<SkillsCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SkillsCmd {
    /// List installed skills
    List {
        #[arg(long, default_value = "all", value_parser = ["all", "hub", "builtin", "local"])]
        source: String,
        /// Hide disabled skills
        #[arg(long = "enabled-only")]
        enabled_only: bool,
    },
    /// Security-scan installed skills
    Audit {
        name: Option<String>,
        #[arg(long)]
        deep: bool,
    },
    /// Remove a skill
    Uninstall {
        name: String,
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Trust project skills of a checkout
    Trust { path: Option<String> },
    /// Untrust project skills of a checkout
    Untrust { path: Option<String> },
}

#[derive(Args, Debug)]
pub(crate) struct MemoryArgs {
    #[command(subcommand)]
    pub(crate) command: Option<MemoryCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum MemoryCmd {
    /// Show memory status
    Status,
    /// Disable memory (builtin store stays on disk)
    Off,
    /// Erase stored memories
    Reset {
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        #[arg(long, default_value = "all", value_parser = ["all", "memory", "user"])]
        target: String,
    },
    /// Switch the memory backend (builtin | okf | sqlite)
    Backend {
        #[arg(value_parser = ["builtin", "okf", "sqlite"])]
        backend: String,
        /// Import existing entries into the new backend
        #[arg(long, overrides_with = "no_import")]
        import: bool,
        /// Start the new backend without importing
        #[arg(long = "no-import")]
        no_import: bool,
    },
}

#[derive(Args, Debug)]
pub(crate) struct ToolsArgs {
    /// Print a summary of enabled tools per platform and exit
    #[arg(long)]
    pub(crate) summary: bool,
    #[command(subcommand)]
    pub(crate) command: Option<ToolsCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ToolsCmd {
    /// Show enabled toolsets
    List {
        #[arg(long, default_value = "cli")]
        platform: String,
    },
    /// Disable toolsets or MCP tools (server:tool)
    Disable {
        #[arg(required = true)]
        names: Vec<String>,
        #[arg(long, default_value = "cli")]
        platform: String,
    },
    /// Enable toolsets or MCP tools (server:tool)
    Enable {
        #[arg(required = true)]
        names: Vec<String>,
        #[arg(long, default_value = "cli")]
        platform: String,
    },
}

#[derive(Args, Debug)]
pub(crate) struct McpArgs {
    #[command(subcommand)]
    pub(crate) command: Option<McpCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum McpCmd {
    /// Add an MCP server
    Add {
        name: String,
        /// Endpoint URL or `-- <cmd> [args...]`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        target: Vec<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long, num_args = 0.., allow_hyphen_values = true)]
        args: Vec<String>,
        #[arg(long, value_parser = ["oauth", "header"])]
        auth: Option<String>,
        #[arg(long)]
        preset: Option<String>,
        #[arg(long, num_args = 0..)]
        env: Vec<String>,
    },
    /// Remove an MCP server
    #[command(visible_alias = "rm")]
    Remove { name: String },
    /// List MCP servers
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one server
    Get {
        name: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        probe: bool,
    },
    /// Connect and list tools
    Test { name: String },
    /// Authenticate an OAuth server
    #[command(visible_alias = "reauth")]
    Login {
        name: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, value_parser = ["browser", "device"])]
        flow: Option<String>,
    },
    /// Clear stored tokens
    Logout {
        name: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Enable a server
    Enable { name: String },
    /// Disable a server
    Disable { name: String },
}

#[derive(Args, Debug)]
pub(crate) struct SessionsArgs {
    #[command(subcommand)]
    pub(crate) command: Option<SessionsCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SessionsCmd {
    /// List recent sessions
    List {
        #[arg(long)]
        source: Option<String>,
        /// Show every source and sessions with no messages
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long, value_name = "NEEDLE")]
        workspace: Option<String>,
    },
    /// Export sessions
    Export {
        output: Option<String>,
        #[arg(long, default_value = "jsonl", value_parser = ["jsonl", "md", "html"])]
        format: String,
        #[arg(long = "session-id")]
        session_id: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        redact: bool,
    },
    /// Delete a session
    Delete {
        session_id: String,
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Delete old sessions
    Prune {
        #[arg(long = "older-than", value_name = "AGE")]
        older_than: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Show session store statistics
    Stats,
    /// Rename a session
    Rename {
        session_id: String,
        #[arg(required = true)]
        title: Vec<String>,
    },
    /// Pin sessions
    Pin {
        #[arg(required = true)]
        session_ids: Vec<String>,
    },
    /// Unpin sessions
    Unpin {
        #[arg(required = true)]
        session_ids: Vec<String>,
    },
}

#[derive(Args, Debug)]
pub(crate) struct InsightsArgs {
    /// Number of days to analyze
    #[arg(long, default_value_t = 30)]
    pub(crate) days: i64,
    /// Filter by platform (cli, telegram, discord, etc.)
    #[arg(long)]
    pub(crate) source: Option<String>,
}

#[derive(Args, Debug)]
pub(crate) struct ProfileArgs {
    #[command(subcommand)]
    pub(crate) command: Option<ProfileCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ProfileCmd {
    /// List all profiles
    List,
    /// Set sticky default profile
    Use { profile_name: String },
    /// Create a new profile
    Create {
        profile_name: String,
        /// Copy config.yaml, .env, SOUL.md, and skills from the active profile
        #[arg(long)]
        clone: bool,
        /// Full copy of the active profile
        #[arg(long = "clone-all")]
        clone_all: bool,
        /// Source profile to clone from
        #[arg(long = "clone-from", value_name = "SOURCE")]
        clone_from: Option<String>,
        #[arg(long = "no-alias")]
        no_alias: bool,
        #[arg(long = "no-skills")]
        no_skills: bool,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a profile
    Delete {
        profile_name: String,
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Show profile details
    Show { profile_name: String },
    /// Rename a profile
    Rename { old_name: String, new_name: String },
}

#[derive(Args, Debug)]
pub(crate) struct LogsArgs {
    /// Log to view: agent (default), errors, gateway, gui
    pub(crate) log_name: Option<String>,
    /// Number of lines to show
    #[arg(short = 'n', long = "lines", default_value_t = 50)]
    pub(crate) lines: usize,
    /// Follow the log in real time (like tail -f)
    #[arg(short = 'f', long)]
    pub(crate) follow: bool,
    /// Minimum log level to show (DEBUG, INFO, WARNING, ERROR)
    #[arg(long, value_name = "LEVEL")]
    pub(crate) level: Option<String>,
    /// Filter lines containing this session ID substring
    #[arg(long, value_name = "ID")]
    pub(crate) session: Option<String>,
    /// Show lines since TIME ago (e.g. 1h, 30m, 2d)
    #[arg(long, value_name = "TIME")]
    pub(crate) since: Option<String>,
    /// Filter by component: gateway, agent, tools, cli, cron, gui
    #[arg(long, value_name = "NAME")]
    pub(crate) component: Option<String>,
}

#[derive(Args, Debug)]
pub(crate) struct DashboardArgs {
    /// Port (default 9119, 0 for auto-assign by OS)
    #[arg(long, default_value_t = 9119)]
    pub(crate) port: u16,
    /// Host (default 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    pub(crate) host: String,
    /// Stop all running Hermes web server processes and exit
    #[arg(long)]
    pub(crate) stop: bool,
    /// List running Hermes web server processes and exit
    #[arg(long)]
    pub(crate) status: bool,
    /// Don't open browser automatically
    #[arg(long = "no-open")]
    pub(crate) no_open: bool,
    #[command(subcommand)]
    pub(crate) command: Option<DashboardCmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum DashboardCmd {
    /// Set the dashboard sign-in password (dashboard.basic_auth)
    Password {
        #[arg(long)]
        username: Option<String>,
        /// Read the password from the first line of standard input
        #[arg(long = "password-stdin")]
        password_stdin: bool,
    },
}

#[derive(Args, Debug)]
pub(crate) struct SttArgs {
    #[command(subcommand)]
    pub(crate) command: SttCmd,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SttCmd {
    /// Download transcribe.cpp and the cohere-transcribe model into <home>/cache/stt/
    Install {
        /// Model quantization (Q4_K_M, Q5_K_M, Q6_K, Q8_0, F16, BF16)
        #[arg(long)]
        quant: Option<String>,
        /// Default transcription language (one of the 14 supported codes)
        #[arg(long)]
        language: Option<String>,
    },
    /// Transcribe an audio file with the local model
    Transcribe {
        #[arg(long)]
        input: String,
        #[arg(long)]
        output: String,
        #[arg(long, default_value = "")]
        language: String,
    },
    /// List the supported languages
    Languages,
}

#[derive(Args, Debug)]
pub(crate) struct SlackArgs {
    #[command(subcommand)]
    pub(crate) command: SlackCmd,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SlackCmd {
    /// Print or write a Slack app manifest with every gateway command registered as a native
    /// slash (/btw, /stop, /model, ...)
    Manifest(SlackManifestArgs),
}

#[derive(Args, Debug)]
pub(crate) struct SlackManifestArgs {
    /// Write manifest to a file instead of stdout. With no PATH writes to
    /// $HERMES_HOME/slack-manifest.json.
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
    pub(crate) write: Option<Option<std::path::PathBuf>>,
    /// Bot display name (default: "Hermes")
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Bot description shown in Slack's app directory.
    #[arg(long)]
    pub(crate) description: Option<String>,
    /// Set Slack's long app description (175-4,000 characters).
    #[arg(long, value_name = "TEXT", conflicts_with = "long_description_file")]
    pub(crate) long_description: Option<String>,
    /// Read Slack's long app description from a UTF-8 text file (175-4,000 characters).
    #[arg(long, value_name = "PATH")]
    pub(crate) long_description_file: Option<std::path::PathBuf>,
    /// Emit only the features.slash_commands array (for merging into an existing manifest
    /// manually).
    #[arg(long)]
    pub(crate) slashes_only: bool,
    /// Omit Slack AI Assistant mode (assistant_view, assistant:write scope,
    /// assistant_thread_* events).
    #[arg(long, conflicts_with = "agent_view")]
    pub(crate) no_assistant: bool,
    /// Emit Slack's Agent messaging experience (agent_view, app_home_opened + message.im)
    /// instead of the legacy assistant_view experience. Cannot be reversed in Slack.
    #[arg(long)]
    pub(crate) agent_view: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn tree_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_upstream_spellings() {
        let p =
            |a: &[&str]| Cli::try_parse_from(std::iter::once("hermes-rs").chain(a.iter().copied()));
        let c = p(&["chat", "-q", "hello", "-m", "x", "--yolo"]).unwrap();
        let Some(Command::Chat(chat)) = c.command else {
            panic!()
        };
        assert_eq!(chat.query.as_deref(), Some("hello"));
        assert_eq!(chat.common.model.as_deref(), Some("x"));
        assert!(chat.common.yolo);
        let c = p(&["-c"]).unwrap();
        assert_eq!(c.common.continue_.as_deref(), Some(""));
        let c = p(&["--continue", "work"]).unwrap();
        assert_eq!(c.common.continue_.as_deref(), Some("work"));
        assert!(p(&["cron", "add", "30m", "do it", "--deliver", "local"]).is_ok());
        assert!(p(&["memory", "backend", "okf", "--import"]).is_ok());
        assert!(p(&["memory", "backend", "bogus"]).is_err());
        assert!(
            p(&[
                "gateway",
                "run",
                "--quiet",
                "--idle-exit",
                "--sessions-only"
            ])
            .is_ok()
        );
        assert!(p(&["gateway", "stop", "--interrupt"]).is_ok());
        assert!(p(&["mcp", "add", "fs", "--", "npx", "-y", "server"]).is_ok());
        assert!(p(&["dashboard", "password", "--password-stdin"]).is_ok());
        assert!(p(&["stt", "install", "--quant", "Q4_K_M"]).is_ok());
        assert!(p(&["hooks", "rm", "echo hi"]).is_ok());
        // No `version` subcommand.
        assert!(p(&["version"]).is_err());
    }
}
