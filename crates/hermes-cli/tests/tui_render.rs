//! TUI rendering on `ratatui::backend::TestBackend`: string asserts on the buffer.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hermes_cli::history::FileHistory;
use hermes_cli::skin::Skin;
use hermes_cli::tui::keys::{self, Effect, Input};
use hermes_cli::tui::state::App;
use hermes_cli::tui::theme::Theme;
use hermes_cli::tui::view;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use serde_json::{Value, json};

struct Fixture {
    _dir: tempfile::TempDir,
    app: App,
    input: Input,
    theme: Theme,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let input = Input::new(
        FileHistory::open(dir.path().join(".hermes_history")),
        Vec::new(),
    );
    let mut app = App::new(true, false);
    app.load_snapshot(
        &json!({"session_id": "s1", "stored_session_id": "st1", "replay_epoch": "e",
        "last_sequence": 0, "messages": [], "info": {"model": "test-model"}}),
    );
    Fixture {
        theme: Theme::new(Skin::load(dir.path(), "default")),
        _dir: dir,
        app,
        input,
    }
}

fn feed(app: &mut App, ty: &str, payload: Value) {
    let seq = app.last_seq + 1;
    app.apply(&json!({"type": ty, "session_id": "s1", "replay_epoch": "e", "seq": seq, "payload": payload}));
}

fn render(f: &Fixture, w: u16, h: u16) -> (String, ratatui::buffer::Buffer) {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|fr| view::draw(fr, &f.app, &f.input, &f.theme, 0))
        .unwrap();
    let buf = t.backend().buffer().clone();
    let text = (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, buf)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn streaming_message_renders_markdown_with_cursor_then_settles() {
    let mut f = fixture();
    f.input.composer.set("draft");
    feed(&mut f.app, "session.info", json!({"running": true}));
    f.app.user("say hi");
    feed(&mut f.app, "message.delta", json!({"text": "Hello **wor"}));
    feed(&mut f.app, "message.delta", json!({"text": "ld**"}));
    let (screen, _) = render(&f, 60, 12);
    assert!(screen.contains("❯ say hi"), "{screen}");
    assert!(screen.contains("Hello world▍"), "{screen}");
    assert!(screen.contains("running…"), "{screen}");
    assert!(screen.contains("❯ draft"), "{screen}");
    feed(
        &mut f.app,
        "message.complete",
        json!({"text": "Hello world", "status": "complete"}),
    );
    feed(&mut f.app, "session.info", json!({"running": false}));
    let (screen, _) = render(&f, 60, 12);
    assert!(
        screen.contains("Hello world") && !screen.contains('▍'),
        "{screen}"
    );
    assert!(
        screen.contains("ready") && screen.contains("test-model"),
        "{screen}"
    );
}

#[test]
fn tool_panel_shows_running_then_result() {
    let mut f = fixture();
    feed(
        &mut f.app,
        "tool.start",
        json!({"tool_id": "t1", "name": "terminal", "preview": "ls -la"}),
    );
    feed(
        &mut f.app,
        "tool.progress",
        json!({"tool_id": "t1", "name": "terminal", "progress": 2.0, "message": "reading"}),
    );
    let (screen, _) = render(&f, 60, 10);
    assert!(screen.contains("┊ ⠋ terminal ls -la"), "{screen}");
    assert!(screen.contains("┊   reading"), "{screen}");
    feed(
        &mut f.app,
        "tool.complete",
        json!({"tool_id": "t1", "name": "terminal", "duration_s": 1.5, "summary": "3 files", "result": {"output": "a b c"}}),
    );
    let (screen, _) = render(&f, 60, 10);
    assert!(screen.contains("┊ ✓ terminal ls -la  1.5s"), "{screen}");
    assert!(
        screen.contains("┊   3 files") && !screen.contains("reading"),
        "{screen}"
    );
}

#[test]
fn approval_dialog_renders_choices_and_answers_by_number() {
    let mut f = fixture();
    feed(
        &mut f.app,
        "approval.request",
        json!({"kind": "approval", "prompt_id": "p1",
        "command": "rm -rf /tmp/x", "description": "recursive delete",
        "choices": ["once", "deny", "session", "always"], "timeout_s": 60}),
    );
    let (screen, _) = render(&f, 80, 24);
    for want in [
        "⚠ approval required · recursive delete",
        "rm -rf /tmp/x",
        "▸ 1. Allow once",
        "2. Allow this session",
        "3. Always allow",
        "4. Deny",
        "5. No, and tell Hermes what to do instead",
        "↑/↓ select · Enter confirm · 1-5 quick pick · Esc/Ctrl+C deny",
    ] {
        assert!(screen.contains(want), "missing {want:?}\n{screen}");
    }
    assert!(
        !screen.contains("❯"),
        "the dialog replaces the composer\n{screen}"
    );
    let effect = keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Char('2')), 20);
    assert_eq!(
        effect,
        Some(Effect::Respond {
            kind: "approval",
            prompt_id: "p1".into(),
            answer: "session".into(),
            steer: None
        })
    );
    // "Tell Hermes": typed instruction steers, then denies.
    keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Char('5')), 20);
    for c in "use trash".chars() {
        keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Char(c)), 20);
    }
    let (screen, _) = render(&f, 80, 24);
    assert!(screen.contains("> use trash"), "{screen}");
    let effect = keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Enter), 20);
    assert_eq!(
        effect,
        Some(Effect::Respond {
            kind: "approval",
            prompt_id: "p1".into(),
            answer: "deny".into(),
            steer: Some("use trash".into())
        })
    );
}

#[test]
fn clarify_dialog_offers_choices_plus_other() {
    let mut f = fixture();
    feed(
        &mut f.app,
        "clarify.request",
        json!({"kind": "clarify", "prompt_id": "c1",
        "question": "Which database?", "choices": ["sqlite", "postgres"], "multi_select": false}),
    );
    let (screen, _) = render(&f, 80, 24);
    for want in [
        "ask 1 question",
        "▸ Which database?",
        "▸ 1. sqlite",
        "2. postgres",
        "3. Other (type your answer)",
        "0/1 answered · ↑/↓ select · Enter confirm and continue",
    ] {
        assert!(screen.contains(want), "missing {want:?}\n{screen}");
    }
    for k in [KeyCode::Down, KeyCode::Down, KeyCode::Enter] {
        assert_eq!(keys::handle_key(&mut f.app, &mut f.input, key(k), 20), None);
    }
    for c in "duckdb".chars() {
        keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Char(c)), 20);
    }
    let (screen, _) = render(&f, 80, 24);
    assert!(
        screen.contains("> duckdb") && screen.contains("Enter confirm and continue · Esc back"),
        "{screen}"
    );
    assert_eq!(
        keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Enter), 20),
        Some(Effect::Respond {
            kind: "clarify",
            prompt_id: "c1".into(),
            answer: "duckdb".into(),
            steer: None
        })
    );
}

#[test]
fn slash_autocomplete_popup_and_tab_completion() {
    let mut f = fixture();
    for c in "/hel".chars() {
        keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Char(c)), 20);
    }
    assert!(!f.input.completions.is_empty());
    let (screen, buf) = render(&f, 80, 16);
    let row = screen
        .lines()
        .position(|l| l.contains("/help"))
        .unwrap_or_else(|| panic!("{screen}"));
    assert_eq!(
        buf[(1, row as u16)].bg,
        f.theme.menu_current_bg,
        "the first candidate is highlighted"
    );
    keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Tab), 20);
    assert_eq!(f.input.composer.text, "/help");
    assert!(
        f.input.completions.is_empty(),
        "an exact single match closes the popup"
    );
    let effect = keys::handle_key(&mut f.app, &mut f.input, key(KeyCode::Enter), 20);
    assert_eq!(effect, Some(Effect::Slash("/help".into())));
}

#[test]
fn user_skin_colors_status_bar_and_prompt_symbol() {
    let mut f = fixture();
    let home = f._dir.path();
    std::fs::create_dir_all(home.join("skins")).unwrap();
    std::fs::write(
        home.join("skins/neon.yaml"),
        "name: neon\ncolors:\n  status_bar_bg: '#112233'\n  input_rule: '#00ff00'\nbranding:\n  prompt_symbol: 'λ'\ntool_prefix: '>'\n",
    )
    .unwrap();
    f.theme = Theme::new(Skin::load(home, "neon"));
    feed(
        &mut f.app,
        "tool.complete",
        json!({"tool_id": "t1", "name": "grep", "result": {}}),
    );
    let (screen, buf) = render(&f, 40, 8);
    let last = 7u16;
    assert_eq!(
        buf[(0, last)].bg,
        Color::Rgb(0x11, 0x22, 0x33),
        "status bar background"
    );
    assert_eq!(buf[(39, last)].bg, Color::Rgb(0x11, 0x22, 0x33));
    let rule = screen.lines().position(|l| l.starts_with('─')).unwrap() as u16;
    assert_eq!(buf[(0, rule)].fg, Color::Rgb(0, 255, 0), "input rule color");
    assert!(
        screen.contains("> ✓ grep"),
        "tool prefix from skin\n{screen}"
    );
    assert!(screen.lines().any(|l| l.starts_with("λ")), "{screen}");
}
