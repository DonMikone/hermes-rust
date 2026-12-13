use super::*;
use chrono::TimeZone;
use serde_json::json;

fn cfg(tree: Value) -> Config {
    Config { tree }
}

fn clock() -> Clock {
    // Go internal/prompt fixedNow: 2026-10-04 09:30 CST (UTC-6)
    let tz = FixedOffset::west_opt(6 * 3600).unwrap();
    Clock {
        now: tz.with_ymd_and_hms(2026, 10, 4, 9, 30, 0).unwrap(),
        zone_bits: vec!["CST".into(), "UTC-06:00".into()],
    }
}

fn no_env(_: &str) -> Option<String> {
    None
}

struct Fx {
    config: Config,
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
    tools: BTreeSet<String>,
    clock: Clock,
    memory: Vec<String>,
    skills: String,
}

impl Fx {
    fn new() -> Fx {
        Fx {
            config: cfg(json!({})),
            home: tempfile::tempdir().unwrap(),
            cwd: tempfile::tempdir().unwrap(),
            tools: BTreeSet::new(),
            clock: clock(),
            memory: vec![],
            skills: String::new(),
        }
    }

    fn inputs(&self) -> PromptInputs<'_> {
        PromptInputs {
            config: &self.config,
            home: self.home.path(),
            context_cwd: Some(self.cwd.path()),
            runtime_cwd: self.cwd.path(),
            platform: "cli",
            model: "m",
            provider: "anthropic",
            session_id: "s1",
            root_session_id: None,
            pass_session_id: false,
            tools: &self.tools,
            system_message: None,
            skip_context_files: false,
            load_soul_identity: true,
            oneshot: false,
            context_length: None,
            memory_blocks: &self.memory,
            memory_enabled: true,
            user_profile_enabled: true,
            skills_index: &self.skills,
            clock: &self.clock,
            session_start: None,
            env: &no_env,
        }
    }
}

// Go TestBuildDefaultIdentityAndTimestamp.
// upstream drift: system_prompt.py:793-848 — the stable tier also carries the help guidance and
// the CLI platform hint; the volatile tier adds the profile line and the runtime block.
#[test]
fn default_identity_and_timestamp() {
    let fx = Fx::new();
    let p = build(&fx.inputs());
    assert!(p.stable.starts_with(&format!(
        "{}\n\n{}",
        s("DEFAULT_AGENT_IDENTITY"),
        s("HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS")
    )));
    assert!(
        p.stable
            .ends_with(value("PLATFORM_HINTS")["cli"].as_str().unwrap().trim())
    );
    assert!(
        !p.stable.contains(s("STEER_CHANNEL_NOTE")),
        "no tools → no steer note"
    );
    assert_eq!(p.context, "");
    let ts = "Conversation started: Sunday, October 04, 2026 (CST, UTC-06:00)\nModel: m\nProvider: anthropic\nPlatform: cli";
    assert!(
        p.volatile
            .contains(&format!("\n\n{ts}\n\n{RUNTIME_ENVIRONMENT_HEADING}")),
        "{}",
        p.volatile
    );
    assert!(p.volatile.trim_end().ends_with(RUNTIME_ENVIRONMENT_END));
    assert_eq!(p.to_string(), format!("{}\n\n{}", p.stable, p.volatile));
}

// Go TestBuildPlacesGuidanceAndMemory: tool guidance joined with spaces; skills index then memory
// lead the volatile tier.
#[test]
fn places_guidance_and_memory() {
    let mut fx = Fx::new();
    fx.tools = ["memory", "session_search"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    fx.skills = "## Skills".into();
    fx.memory = vec!["MEM".into(), "USER".into()];
    let p = build(&fx.inputs());
    let joined = format!(
        "{} {}",
        memory_guidance(true, true, false),
        s("SESSION_SEARCH_GUIDANCE")
    );
    assert!(
        p.stable.contains(&format!("\n\n{joined}\n\n")),
        "{}",
        p.stable
    );
    assert!(p.stable.contains(s("STEER_CHANNEL_NOTE")));
    assert!(
        p.volatile
            .starts_with("## Skills\n\nMEM\n\nUSER\n\nActive Hermes profile: default.")
    );
}

// Go TestBuildSoulReplacesIdentity
#[test]
fn soul_replaces_identity() {
    let fx = Fx::new();
    std::fs::write(fx.home.path().join("SOUL.md"), "\u{feff}  You are Pip.  \n").unwrap();
    let p = build(&fx.inputs());
    assert!(p.stable.starts_with("You are Pip.\n\n"));
    assert!(!p.stable.contains(s("DEFAULT_AGENT_IDENTITY")));
}

// Go TestBuildIsByteStable
#[test]
fn byte_stable() {
    let fx = Fx::new();
    std::fs::write(fx.cwd.path().join("AGENTS.md"), "rules").unwrap();
    let (a, b) = (build(&fx.inputs()), build(&fx.inputs()));
    assert_eq!(a.to_string(), b.to_string());
    assert!(a.context.contains("## AGENTS.md\n\nrules"));
}

#[test]
fn skip_context_files_still_loads_soul_when_asked() {
    let fx = Fx::new();
    std::fs::write(fx.home.path().join("SOUL.md"), "Pip").unwrap();
    std::fs::write(fx.cwd.path().join("AGENTS.md"), "rules").unwrap();
    let mut i = fx.inputs();
    i.skip_context_files = true;
    let p = build(&i);
    assert!(p.stable.starts_with("Pip"));
    assert_eq!(p.context, "");
    i.load_soul_identity = false;
    assert!(build(&i).stable.starts_with(s("DEFAULT_AGENT_IDENTITY")));
}

// tests/agent/test_platform_hint_overrides.py
#[test]
fn platform_hint_overrides() {
    let tools = BTreeSet::new();
    let base = value("PLATFORM_HINTS")["cli"].as_str().unwrap();
    let c = cfg(json!({"platform_hints": {"cli": "extra"}}));
    assert_eq!(
        platform_hint(&c, "cli", &tools, &no_env),
        format!("{base}\n\nextra").trim()
    );
    let c = cfg(json!({"platform_hints": {"cli": {"replace": "mine", "append": "more"}}}));
    assert_eq!(platform_hint(&c, "cli", &tools, &no_env), "mine\n\nmore");
    let c = cfg(json!({"platform_hints": {"cli": 5}}));
    assert_eq!(platform_hint(&c, "cli", &tools, &no_env), base);
    let tg = platform_hint(&cfg(json!({})), "telegram", &tools, &no_env);
    assert!(!tg.contains("tappable buttons"));
    let with_clarify: BTreeSet<String> = ["clarify".to_string()].into();
    assert!(
        platform_hint(&cfg(json!({})), "telegram", &with_clarify, &no_env)
            .contains("tappable buttons")
    );
    let rich = cfg(json!({"platforms": {"telegram": {"extra": {"rich_messages": true}}}}));
    assert!(
        platform_hint(&rich, "telegram", &tools, &no_env)
            .ends_with(s("TELEGRAM_RICH_MESSAGES_HINT"))
    );
}

#[test]
fn cron_delivery_hint() {
    let env = |k: &str| (k == "HERMES_CRON_AUTO_DELIVER_PLATFORM").then(|| "Discord".to_string());
    let h = platform_hint(&cfg(json!({})), "cron", &BTreeSet::new(), &env);
    assert!(h.contains("\n\nDelivery destination (discord): You are in a Discord server"));
}

#[test]
fn model_gates() {
    let d = ["gpt", "qwen"];
    assert!(model_gate(None, "GPT-5", &d));
    assert!(!model_gate(Some(&json!("auto")), "claude", &d));
    assert!(model_gate(Some(&json!("always")), "claude", &d));
    assert!(!model_gate(Some(&json!(false)), "gpt", &d));
    assert!(model_gate(Some(&json!(["Claude"])), "claude-opus", &d));
}

#[test]
fn enforcement_and_execution_guidance_follow_model() {
    let mut fx = Fx::new();
    fx.tools = ["read_file".to_string()].into();
    let mut i = fx.inputs();
    i.model = "gpt-5";
    let p = build(&i);
    assert!(p.stable.contains(s("TOOL_USE_ENFORCEMENT_GUIDANCE")));
    let exec = execution_guidance_text(&fx.tools);
    assert!(p.stable.contains(&exec));
    assert!(
        !exec.contains("use terminal (e.g. date)"),
        "lines naming absent tools are dropped"
    );
    i.model = "claude";
    assert!(
        !build(&i)
            .stable
            .contains(s("TOOL_USE_ENFORCEMENT_GUIDANCE"))
    );
}

#[test]
fn steer_note_absent_for_cron_and_oneshot() {
    let mut fx = Fx::new();
    fx.tools = ["terminal".to_string()].into();
    let mut i = fx.inputs();
    assert!(build(&i).stable.contains(s("STEER_CHANNEL_NOTE")));
    i.oneshot = true;
    assert!(!build(&i).stable.contains(s("STEER_CHANNEL_NOTE")));
    i.oneshot = false;
    i.platform = "cron";
    assert!(!build(&i).stable.contains(s("STEER_CHANNEL_NOTE")));
}

#[test]
fn help_guidance_skill_variant_needs_skill_view_and_hermes_agent_skill() {
    let mut fx = Fx::new();
    fx.tools = ["skill_view".to_string()].into();
    fx.skills = "## Skills\n  - hermes-agent: how to use hermes".into();
    assert!(
        build(&fx.inputs())
            .stable
            .contains(s("HERMES_AGENT_HELP_GUIDANCE"))
    );
    fx.skills = "## Skills\n  - other: x".into();
    assert!(
        build(&fx.inputs())
            .stable
            .contains(s("HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS"))
    );
}

#[test]
fn timestamp_uses_session_stamp_and_adds_today_line() {
    let fx = Fx::new();
    let mut i = fx.inputs();
    i.session_id = "20261001_080000_abcd";
    i.pass_session_id = true;
    let line = timestamp_line(&i);
    assert!(
        line.starts_with("Conversation started: Thursday, October 01, 2026")
            || line.starts_with("Conversation started: Wednesday, September 30, 2026"),
        "{line}"
    );
    assert!(line.contains("\nToday's date (as of the last context rebuild): Sunday, October 04, 2026 — trust this over the start date"));
    assert!(line.contains("\nSession ID: 20261001_080000_abcd\nModel: m"));
}

#[test]
fn profile_line_names_profile_home() {
    let root = Path::new("/h/.hermes");
    assert!(active_profile_line(root).starts_with("Active Hermes profile: default. Other profiles (if any) live under /h/.hermes/profiles/<name>/."));
    let work = root.join("profiles").join("work");
    let p = active_profile_line(&work);
    let want = format!(
        "Active Hermes profile: work. This session reads and writes {}/. The default profile's data lives at {}/skills/",
        work.display(),
        root.display()
    );
    assert!(p.starts_with(&want), "{p}");
}

#[test]
fn runtime_block_round_trips_cwd() {
    let fx = Fx::new();
    let p = build(&fx.inputs()).to_string();
    assert_eq!(
        runtime_host_value(&p, "Current working directory").as_deref(),
        Some(fx.cwd.path().to_str().unwrap())
    );
}
