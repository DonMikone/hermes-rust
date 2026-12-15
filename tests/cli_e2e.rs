//! End-to-end checks of the built `hermes-rs` binary (plan Verification §3), each in a fresh
//! `HERMES_HOME`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_hermes-rs");

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Home {
        let p = std::env::temp_dir().join(format!(
            "hermes-rs-e2e-{tag}-{}-{}",
            std::process::id(),
            uuid_ish()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Home(p.canonicalize().unwrap())
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("HERMES_HOME", &self.0)
            .env_remove("HERMES_TUI")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // Stop an on-demand owner this test may have started, then clean up.
        let _ = Command::new(BIN)
            .args(["gateway", "stop"])
            .env("HERMES_HOME", &self.0)
            .output();
        if let Ok(s) = std::fs::read_to_string(self.0.join("gateway.pid"))
            && let Some(pid) = s
                .split(|c: char| !c.is_ascii_digit())
                .find(|t| !t.is_empty())
        {
            let _ = Command::new("kill").arg(pid).output();
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn uuid_ish() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn version_does_not_touch_home() {
    let h = Home::new("version");
    let o = h.run(&["--version"]);
    assert!(o.status.success());
    assert!(
        stdout(&o).starts_with(&format!(
            "hermes-rs {} (upstream b071c23b, rustc ",
            env!("CARGO_PKG_VERSION")
        )),
        "{}",
        stdout(&o)
    );
    assert!(
        std::fs::read_dir(&h.0).unwrap().next().is_none(),
        "--version created files"
    );
}

#[test]
fn yaml11_off_reads_false() {
    let h = Home::new("yaml");
    std::fs::write(h.path("config.yaml"), "memory:\n  memory_enabled: off\n").unwrap();
    let o = h.run(&["config", "get", "memory.memory_enabled"]);
    // upstream drift: `config get` prints YAML scalars (`false`) at the pin, not Python `False`.
    assert_eq!(stdout(&o).trim(), "false");
}

#[test]
fn config_set_changes_one_line() {
    let h = Home::new("set");
    let before = "# top comment\nagent:\n  # keep me\n  max_turns: 90\nmodel: x # trailing\n";
    std::fs::write(h.path("config.yaml"), before).unwrap();
    let o = h.run(&["config", "set", "agent.max_turns", "5"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let after = std::fs::read_to_string(h.path("config.yaml")).unwrap();
    let diff: Vec<(&str, &str)> = before
        .lines()
        .zip(after.lines())
        .filter(|(a, b)| a != b)
        .collect();
    assert_eq!(diff, vec![("  max_turns: 90", "  max_turns: 5")]);
    assert_eq!(before.lines().count(), after.lines().count());
}

#[test]
fn memory_backend_okf_imports_entries() {
    let h = Home::new("okf");
    std::fs::create_dir_all(h.path("memories")).unwrap();
    std::fs::write(
        h.path("memories/MEMORY.md"),
        "alpha fact\n§\nbeta fact\n§\ngamma fact",
    )
    .unwrap();
    let o = h.run(&["memory", "backend", "okf", "--import"]);
    assert!(
        o.status.success(),
        "{}{}",
        stdout(&o),
        String::from_utf8_lossy(&o.stderr)
    );
    let files: Vec<_> = std::fs::read_dir(h.path("memories/wiki/memory"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name() != "index.md")
        .collect();
    assert_eq!(files.len(), 3);
    let index = std::fs::read_to_string(h.path("memories/wiki/memory/index.md")).unwrap();
    assert_eq!(
        index.lines().filter(|l| l.starts_with("* ")).count(),
        3,
        "{index}"
    );
    assert!(std::fs::read_dir(h.path("memories")).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("backup-")
    }));
    let mirror = std::fs::read_to_string(h.path("memories/MEMORY.md")).unwrap();
    assert_eq!(mirror.matches('§').count(), 2, "{mirror}");
    let cfg = std::fs::read_to_string(h.path("config.yaml")).unwrap();
    assert!(cfg.contains("backend: okf"), "{cfg}");
}

#[test]
fn dashboard_disabled_exits_1_without_download() {
    let h = Home::new("dash");
    let o = h.run(&["dashboard", "--no-open"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr)
            .trim()
            .lines()
            .last()
            .unwrap_or(""),
        "Web UI is disabled. Enable it with 'hermes-rs config set hermes_rs.webui.enabled true' or rerun 'hermes-rs setup'."
    );
    assert!(!h.path("cache/webui").exists());
}

/// A one-answer OpenAI-compatible endpoint (SSE when `stream: true`).
fn mock_provider(answer: &'static str) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                if r.read_line(&mut first).is_err() {
                    return;
                }
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = r.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body);
                let usage =
                    r#""usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}"#;
                let (ctype, payload) = if first.contains("/models") {
                    (
                        "application/json",
                        r#"{"object":"list","data":[{"id":"mock-model","object":"model"}]}"#
                            .to_string(),
                    )
                } else if body.contains("\"stream\":true") || body.contains("\"stream\": true") {
                    let c1 = format!(
                        r#"{{"id":"m","object":"chat.completion.chunk","model":"mock-model","choices":[{{"index":0,"delta":{{"role":"assistant","content":"{answer}"}},"finish_reason":null}}]}}"#
                    );
                    let c2 = format!(
                        r#"{{"id":"m","object":"chat.completion.chunk","model":"mock-model","choices":[{{"index":0,"delta":{{}},"finish_reason":"stop"}}],{usage}}}"#
                    );
                    (
                        "text/event-stream",
                        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n"),
                    )
                } else {
                    (
                        "application/json",
                        format!(
                            r#"{{"id":"m","object":"chat.completion","model":"mock-model","choices":[{{"index":0,"message":{{"role":"assistant","content":"{answer}"}},"finish_reason":"stop"}}],{usage}}}"#
                        ),
                    )
                };
                let mut s = s;
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            });
        }
    });
    port
}

fn sqlite_scalar(db: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3").arg(db).arg(sql).output();
    o.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

#[test]
fn chat_one_shot_through_the_owner() {
    let port = mock_provider("Hello from mock");
    let h = Home::new("chat");
    std::fs::write(
        h.path("config.yaml"),
        format!("model:\n  provider: custom\n  base_url: http://127.0.0.1:{port}/v1\n  default: mock-model\n"),
    )
    .unwrap();
    std::fs::write(h.path(".env"), "HERMES_MODEL_API_KEY=test-key\n").unwrap();
    let o = h.run(&["chat", "-q", "hello"]);
    let out = stdout(&o);
    assert!(
        o.status.success(),
        "{out}\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(out.contains("Hello from mock"), "{out}");
    let q = h.run(&["-z", "again"]);
    assert_eq!(stdout(&q).trim(), "Hello from mock");
    // Only verified when the sqlite3 CLI is installed.
    if Command::new("sqlite3").arg("-version").output().is_ok() {
        let db = h.path("state.db");
        assert_eq!(
            sqlite_scalar(&db, "select version from schema_version"),
            "35"
        );
        assert_eq!(sqlite_scalar(&db, "select count(*) from sessions"), "2");
    }
}

/// RevCliPkg #8: `-V` after a value flag prints the version instead of starting a chat.
#[test]
fn version_after_value_flag() {
    let h = Home::new("ver2");
    let o = h.run(&["--model", "x", "-V"]);
    assert!(o.status.success());
    assert!(stdout(&o).starts_with("hermes-rs "));
    assert!(!h.path("config.yaml").exists());
}

/// RevCliPkg #11: `gateway install --decline` records the opt-out.
#[test]
fn gateway_install_decline_is_recorded() {
    let h = Home::new("decline");
    let o = h.run(&["gateway", "install", "--decline"]);
    assert!(o.status.success(), "{o:?}");
    let cfg = std::fs::read_to_string(h.path("config.yaml")).unwrap();
    assert!(cfg.contains("service_install_choice: decline"), "{cfg}");
}

/// RevCliPkg #9 (`_guard_noninteractive_user_config`): a broken config fails a one-shot with exit 2.
#[test]
fn oneshot_refuses_broken_config() {
    let h = Home::new("brokencfg");
    std::fs::write(h.path("config.yaml"), "model: [unclosed\n").unwrap();
    let o = h.run(&["chat", "-q", "hi"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("formatting error"));
    assert!(!h.path("gateway.pid").exists());
}

/// RevCliPkg #3 (`test_unsupported_launch_options_fail_before_connection`): refused before any
/// owner starts.
#[test]
fn unsupported_launch_option_exits_2_without_owner() {
    let h = Home::new("unsupported");
    std::fs::write(h.path("config.yaml"), "{}\n").unwrap();
    let o = h.run(&["chat", "-q", "hi", "--run-budget", "30"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("--run-budget: use"));
    let o = h.run(&["chat", "-q", "hi", "--safe-mode"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("pass --model explicitly"));
    assert!(!h.path("gateway.pid").exists());
}

/// RevCliPkg #12: cloning from a missing profile is an error, not a silent empty clone.
#[test]
fn profile_clone_from_missing_fails() {
    let h = Home::new("clonemiss");
    let o = Command::new(BIN)
        .args(["profile", "create", "work", "--clone-from", "nosuch"])
        .env("HOME", &h.0)
        .env_remove("HERMES_HOME")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stdout(&o).contains("Source profile 'nosuch' does not exist"));
}

/// RevCliPkg #6: `memory reset` on an article backend erases the articles, not just the mirror.
#[test]
fn memory_reset_clears_article_backends() {
    for backend in ["okf", "sqlite"] {
        let h = Home::new("reset");
        std::fs::create_dir_all(h.path("memories")).unwrap();
        std::fs::write(h.path("memories/MEMORY.md"), "alpha fact\n§\nbeta fact").unwrap();
        std::fs::write(h.path("memories/USER.md"), "likes tea").unwrap();
        assert!(
            h.run(&["memory", "backend", backend, "--import"])
                .status
                .success()
        );
        let o = h.run(&["memory", "reset", "--yes", "--target", "memory"]);
        assert!(o.status.success(), "{o:?}");
        assert!(stdout(&o).contains("Removed 2 articles"), "{}", stdout(&o));
        let mirror = std::fs::read_to_string(h.path("memories/MEMORY.md")).unwrap_or_default();
        assert!(!mirror.contains("alpha"), "{backend}: {mirror}");
        // A second reset finds nothing left; user facts survive a memory-only reset.
        let o = h.run(&["memory", "reset", "--yes", "--target", "memory"]);
        assert!(stdout(&o).contains("Nothing to reset"), "{}", stdout(&o));
        let o = h.run(&["memory", "reset", "--yes", "--target", "user"]);
        assert!(stdout(&o).contains("Removed 1 articles"), "{}", stdout(&o));
    }
}

/// Slack rejects long descriptions outside 175-4000 characters; upstream exits 2 before output.
#[test]
fn slack_manifest_short_long_description_exits_2() {
    let h = Home::new("slack-manifest");
    let o = h.run(&["slack", "manifest", "--long-description", &"x".repeat(100)]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(o.stdout.is_empty());
    assert!(String::from_utf8_lossy(&o.stderr).contains("at least 175 characters (got 100)"));
}
